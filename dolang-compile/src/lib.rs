//! The Do compiler frontend: source to bytecode, and type checking.
//!
//! [`Config::unit`] parses and elaborates a source file into a [`Unit`], and
//! [`Unit::emit`] writes its bytecode. [`typeck::Check`] checks a set of units
//! together. The design is in this crate's `ARCHITECTURE.md`.

#![deny(warnings)]

pub(crate) mod ast;
pub(crate) mod cfg;
pub(crate) mod constant;
pub mod diag;
pub(crate) mod doc;
pub(crate) mod elab;
pub(crate) mod emit;
pub(crate) mod flow;
pub(crate) mod lex;
pub(crate) mod lower;
pub(crate) mod parse;
pub(crate) mod resolvety;
pub(crate) mod sig;
pub mod source;
pub(crate) mod sym;
pub mod typeck;
mod unit_id;
pub use unit_id::UnitId;

use std::{
    borrow::Cow,
    convert::Infallible,
    error,
    fmt::{self, Display},
    io::{self, Write},
    mem,
    num::NonZero,
    ops::{ControlFlow, Range},
    path::Path,
    slice,
};

use crate::{ast::visit, lex::Comment};

use self::{
    ast::visit::{Node as AstNode, NodeKind},
    elab::Elaborater,
    emit::Emitter,
    lex::Lexer,
    lower::Lowerer,
    parse::Parser,
    source::{Diag, Diags, File},
};

pub use ast::{Context, visit::Token};

#[cfg(feature = "debug")]
use dolang_util::debug_eprintln;
use dolang_util::{
    frozen::Frozen,
    intern::{self, BinTable},
    mono::MonoVec,
};

use ast::Res;

const STD_PRELUDE: &[&str] = &[
    "Array",
    "Bin",
    "BinBuf",
    "Bool",
    "Dict",
    "Float",
    "Func",
    "Int",
    "Iter",
    "Iterable",
    "Range",
    "Pack",
    "Record",
    "Set",
    "Sink",
    "Sinkable",
    "Str",
    "StrBuf",
    "Struct",
    "Sym",
    "Tuple",
    "Type",
    "Value",
    "abstract",
    "array",
    "bool",
    "class",
    "dbg",
    "dict",
    "discard",
    "exhaustive",
    "fields",
    "final",
    "float",
    "getter",
    "impl",
    "int",
    "mixable",
    "pack",
    "record",
    "setter",
    "static",
    "str",
    "struct",
    "sym",
    "tuple",
    "type",
    "unsealed",
];

const STD_TYPE_PRELUDE: &[&str] = &[
    "Never",
    "Union",
    "Seq",
    "AssignSeq",
    "MutSeq",
    "Map",
    "AssignMap",
    "MutMap",
    "Mixed",
    "AssignMixed",
    "MutMixed",
    "Index",
    "Assign",
    "Spread",
    "Unpack",
    "BaseIterable",
    "BaseIter",
    "BaseSinkable",
    "BaseSink",
    "UnpackIter",
    "UnpackIterable",
    "Verbatim",
    "SeqRest",
    "MixedRest",
    "BaseArray",
    "BaseDict",
    "BaseRecord",
    "Impl",
    "Meta",
];

#[derive(Debug)]
enum ErrorInfo {
    Fail,
    Io(io::Error),
    DuplicateModule(String),
    Unresolved,
    NotModule,
    NotExportable,
    NotRequested,
    NoSource,
    MissingImport(String),
    MissingNominee(String),
    Typelib(typeck::typelib::Invalid),
    Pipes(String),
}

/// Kind of compilation error.
#[derive(Debug)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Compilation failed; consult diagnostics.
    Fail,
    /// I/O error emitting bytecode.
    Io,
    /// Two units checked together are the same module.
    DuplicateModule,
    /// A unit to check was compiled without [`Config::typecheck`].
    Unresolved,
    /// A typelib was requested of a unit that is not a module.
    NotModule,
    /// A typelib was requested of a module whose public interface names private
    /// declarations.
    NotExportable,
    /// A typelib was requested of a check whose builder wasn't asked for typelibs.
    NotRequested,
    /// A typelib was requested of a unit checked from its typelib.
    NoSource,
    /// A typelib was requested of a module that imports a module not checked with
    /// it, or that is or imports `strand` when the module of a pipe type the check
    /// nominates wasn't checked with it.
    MissingImport,
    /// A typelib is malformed, or of a version this checker doesn't read.
    Typelib,
    /// A typelib was written by a check that nominated other pipe or script
    /// channel types.
    Pipes,
}

/// Compile error
#[derive(Debug)]
pub struct Error(ErrorInfo);

impl Error {
    /// Get kind of error
    pub fn kind(&self) -> ErrorKind {
        match &self.0 {
            ErrorInfo::Fail => ErrorKind::Fail,
            ErrorInfo::Io(_) => ErrorKind::Io,
            ErrorInfo::DuplicateModule(_) => ErrorKind::DuplicateModule,
            ErrorInfo::Unresolved => ErrorKind::Unresolved,
            ErrorInfo::NotModule => ErrorKind::NotModule,
            ErrorInfo::NotExportable => ErrorKind::NotExportable,
            ErrorInfo::NotRequested => ErrorKind::NotRequested,
            ErrorInfo::NoSource => ErrorKind::NoSource,
            ErrorInfo::MissingImport(_) | ErrorInfo::MissingNominee(_) => ErrorKind::MissingImport,
            ErrorInfo::Typelib(_) => ErrorKind::Typelib,
            ErrorInfo::Pipes(_) => ErrorKind::Pipes,
        }
    }

    /// Get underlying [`io::Error`], if applicable
    pub fn as_io(&self) -> Option<&io::Error> {
        match &self.0 {
            ErrorInfo::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Error(ErrorInfo::Io(value))
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            ErrorInfo::Fail => "compilation failed".fmt(f),
            ErrorInfo::Io(e) => e.fmt(f),
            ErrorInfo::DuplicateModule(name) => write!(f, "duplicate module `{name}`"),
            ErrorInfo::Unresolved => "unit types were not resolved".fmt(f),
            ErrorInfo::NotModule => "only a module has a typelib".fmt(f),
            ErrorInfo::NotExportable => "the module's interface cannot be exported".fmt(f),
            ErrorInfo::NotRequested => "the check was not asked for typelibs".fmt(f),
            ErrorInfo::NoSource => "the unit was checked from its typelib".fmt(f),
            ErrorInfo::MissingImport(name) => {
                write!(f, "imported module `{name}` was not checked")
            }
            ErrorInfo::MissingNominee(name) => {
                write!(f, "module `{name}` of a nominated type was not checked")
            }
            ErrorInfo::Typelib(invalid) => invalid.fmt(f),
            ErrorInfo::Pipes(module) => {
                write!(
                    f,
                    "typelib of `{module}` was written with other nominated types"
                )
            }
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match &self.0 {
            ErrorInfo::Fail
            | ErrorInfo::DuplicateModule(_)
            | ErrorInfo::Unresolved
            | ErrorInfo::NotModule
            | ErrorInfo::NotExportable
            | ErrorInfo::NotRequested
            | ErrorInfo::NoSource
            | ErrorInfo::MissingImport(_)
            | ErrorInfo::MissingNominee(_)
            | ErrorInfo::Typelib(_)
            | ErrorInfo::Pipes(_) => None,
            ErrorInfo::Io(error) => Some(error),
        }
    }
}

impl From<lower::Error> for Error {
    fn from(_: lower::Error) -> Self {
        Self(ErrorInfo::Fail)
    }
}

/// Identity of a document node.
///
/// Compare and hash these to relate tokens to the declarations they refer to;
/// the representation is deliberately opaque.  Obtain nodes from
/// [`Unit::nodes`] and [`Unit::node`].
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct NodeId(NonZero<u32>);

/// Token emitter
pub trait EmitToken {
    /// Emit token
    ///
    /// `node` identifies the declaration the token refers to, if any.  Resolve
    /// it with [`Unit::node`].
    fn emit(&mut self, token: Token, span: diag::Span, node: Option<NodeId>, context: Context);
}

/// Callback function as token emitter
impl<F> EmitToken for F
where
    F: FnMut(Token, diag::Span, Option<NodeId>, Context),
{
    fn emit(&mut self, token: Token, span: diag::Span, node: Option<NodeId>, context: Context) {
        self(token, span, node, context)
    }
}

struct VisitAdapter<'a, 'e> {
    file: &'a File<'a>,
    emit: &'e mut dyn EmitToken,
}

struct CallAdapter<'a, 'b, 'e> {
    parent: &'b mut VisitAdapter<'a, 'e>,
    seen_arg0: bool,
}

struct CallIdentAdapter<'a, 'b, 'e>(&'b mut VisitAdapter<'a, 'e>);

impl visit::Visit for CallIdentAdapter<'_, '_, '_> {
    type Break = Infallible;

    fn node<T: AstNode + ?Sized>(&mut self, node: &T) -> ControlFlow<Self::Break> {
        self.0.node(node)
    }

    fn token(
        &mut self,
        _token: Token,
        span: source::Span,
        node: Option<doc::Id>,
    ) -> ControlFlow<Self::Break> {
        self.0
            .emit_token(Token::Variable, span, node, Context::Call)
    }
}

struct MethodAdapter<'a, 'b, 'e>(&'b mut VisitAdapter<'a, 'e>);

impl visit::Visit for MethodAdapter<'_, '_, '_> {
    type Break = Infallible;

    fn node<T: AstNode + ?Sized>(&mut self, node: &T) -> ControlFlow<Self::Break> {
        self.0.node(node)
    }

    fn token(
        &mut self,
        token: Token,
        span: source::Span,
        node: Option<doc::Id>,
    ) -> ControlFlow<Self::Break> {
        let context = match token {
            Token::Field => Context::Call,
            _ => Context::None,
        };
        self.0.emit_token(token, span, node, context)
    }
}

impl visit::Visit for CallAdapter<'_, '_, '_> {
    type Break = Infallible;

    fn node<T: AstNode + ?Sized>(&mut self, node: &T) -> ControlFlow<Self::Break> {
        if self.seen_arg0 {
            node.accept(self.parent)
        } else {
            self.seen_arg0 = true;
            match node.kind() {
                NodeKind::Index | NodeKind::Call => node.accept(&mut CallAdapter {
                    parent: self.parent,
                    seen_arg0: false,
                }),
                NodeKind::Ident => node.accept(&mut CallIdentAdapter(self.parent)),
                NodeKind::Field => node.accept(&mut MethodAdapter(self.parent)),
                _ => node.accept(self.parent),
            }
        }
    }

    fn token(
        &mut self,
        token: Token,
        span: source::Span,
        node: Option<doc::Id>,
    ) -> ControlFlow<Self::Break> {
        self.parent.emit_token(token, span, node, Context::None)
    }
}

fn public_node_id(id: doc::Id) -> NodeId {
    NodeId(id.get())
}

fn internal_node_id(id: NodeId) -> doc::Id {
    doc::Id::new(id.0)
}

/// A document node: the root, a declaration or a construct recorded by document indexing.
///
/// This is a view onto the unit that produced it rather than a copy, so it is
/// cheap to pass around and its spans are resolved only when asked for.
#[derive(Copy, Clone)]
pub struct Node<'a> {
    file: &'a File<'a>,
    table: &'a doc::Table,
    node: &'a doc::Node,
}

impl<'a> Node<'a> {
    /// The node this one is lexically inside, if any.
    ///
    /// Parentage is a containment relation: top-level nodes belong to the root,
    /// a method's parent is its class, and a parameter's is its function.
    pub fn parent(&self) -> Option<NodeId> {
        self.node.parent.map(public_node_id)
    }

    /// The nodes whose [`parent`](Node::parent) is this one.
    ///
    /// The order is unspecified; order siblings by [`Node::span`].
    pub fn children(&self) -> impl Iterator<Item = NodeId> + 'a {
        self.table.children(self.node).map(public_node_id)
    }

    /// The extent of the whole construct, or `None` for a prelude binding, which
    /// has no source text.
    ///
    /// This runs from the first decorator, or `pub`, or the keyword — whichever
    /// comes first — through the end of the body, so a construct contains
    /// everything written inside it.
    ///
    /// Order siblings by this; nothing depends on the order nodes are yielded.
    pub fn span(&self) -> Option<diag::Span> {
        self.node.span.map(|span| self.file.locate(span))
    }

    /// The name this node declares, where it declares one.
    ///
    /// This is what go-to-definition jumps to and what an outline selects.  A
    /// node that declares nothing has none, and neither does a prelude
    /// binding, which is declared by configuration rather than by source text.
    pub fn definition(&self) -> Option<diag::Span> {
        self.node
            .kind
            .definition()
            .map(|span| self.file.locate(span))
    }

    /// The doc comment block attached to this node, if any.
    ///
    /// A comment block documents the declaration written directly below it,
    /// decorators notwithstanding. The root instead carries an initial block
    /// beginning on the first line, or immediately after a `#!` line. The span
    /// covers the block as written — `#` markers, indentation and all — for the
    /// consumer to render as it sees fit.
    pub fn doc(&self) -> Option<diag::Span> {
        self.node.doc.map(|span| self.file.locate(span))
    }

    /// What this node is, with whatever else varies by that.
    pub fn kind(&self) -> Kind<'a> {
        let span = |span: &source::Span| self.file.locate(*span);
        match &self.node.kind {
            doc::Kind::Root => Kind::Root,
            doc::Kind::Class {
                name,
                is_pub,
                type_only,
            } => Kind::Class {
                name: span(name),
                is_pub: *is_pub,
                type_only: *type_only,
            },
            doc::Kind::Function {
                name,
                is_pub,
                type_only,
            } => Kind::Function {
                name: span(name),
                is_pub: *is_pub,
                type_only: *type_only,
            },
            doc::Kind::Method {
                name,
                is_pub,
                type_only,
            } => Kind::Method {
                name: span(name),
                is_pub: *is_pub,
                type_only: *type_only,
            },
            doc::Kind::SpecialMethod { name, type_only } => Kind::SpecialMethod {
                name: span(name),
                type_only: *type_only,
            },
            doc::Kind::Field { name, is_pub } => Kind::Field {
                name: span(name),
                is_pub: *is_pub,
            },
            doc::Kind::Bind { name, is_pub } => Kind::Bind {
                name: span(name),
                is_pub: *is_pub,
            },
            doc::Kind::Alias {
                name,
                is_pub,
                opaque,
            } => Kind::Alias {
                name: span(name),
                is_pub: *is_pub,
                opaque: *opaque,
            },
            doc::Kind::Family { name, is_pub } => Kind::Family {
                name: span(name),
                is_pub: *is_pub,
            },
            doc::Kind::Case { result } => Kind::Case {
                result: result.map(public_node_id),
            },
            doc::Kind::Alternative { body } => Kind::Alternative {
                body: public_node_id(*body),
            },
            doc::Kind::PositionalParam { name, default } => Kind::PositionalParam {
                name: span(name),
                default: default.as_ref().map(span),
            },
            doc::Kind::KeyParam { key, name, default } => Kind::KeyParam {
                key: span(key),
                name: span(name),
                default: default.as_ref().map(span),
            },
            doc::Kind::RestParam {
                kind,
                name,
                type_ellipsis,
            } => Kind::RestParam {
                kind: *kind,
                name: name.as_ref().map(span),
                type_ellipsis: type_ellipsis.as_ref().map(span),
            },
            doc::Kind::SelfParam { name } => Kind::SelfParam { name: span(name) },
            doc::Kind::ImplicitParam { kind } => Kind::ImplicitParam { kind: *kind },
            doc::Kind::ImportModule {
                module,
                name,
                is_pub,
                type_only,
            } => Kind::ImportModule {
                module: span(module),
                name: span(name),
                is_pub: *is_pub,
                type_only: *type_only,
            },
            doc::Kind::ImportItem {
                module,
                item,
                name,
                is_pub,
                type_only,
            } => Kind::ImportItem {
                module: span(module),
                item: span(item),
                name: span(name),
                is_pub: *is_pub,
                type_only: *type_only,
            },
            doc::Kind::PreludeModule(prelude) => Kind::PreludeModule {
                module: &prelude.module,
                name: &prelude.name,
            },
            doc::Kind::PreludeItem(prelude) => Kind::PreludeItem {
                module: &prelude.module,
                item: &prelude.item,
                name: &prelude.name,
                type_only: prelude.type_only,
            },
            doc::Kind::Lambda => Kind::Lambda,
            doc::Kind::If => Kind::If,
            doc::Kind::Else => Kind::Else,
            doc::Kind::Arm => Kind::Arm,
            doc::Kind::While => Kind::While,
            doc::Kind::Loop => Kind::Loop,
            doc::Kind::For => Kind::For,
            doc::Kind::Try => Kind::Try,
            doc::Kind::Catch => Kind::Catch,
            doc::Kind::Finally => Kind::Finally,
            doc::Kind::ForElem => Kind::ForElem,
            doc::Kind::IfElem => Kind::IfElem,
            doc::Kind::Decorator { target, callee } => Kind::Decorator {
                target: target.map(public_node_id),
                callee: callee.map(public_node_id),
            },
            doc::Kind::Break { target } => Kind::Break {
                target: target.map(public_node_id),
            },
            doc::Kind::Continue { target } => Kind::Continue {
                target: target.map(public_node_id),
            },
            doc::Kind::Return { target } => Kind::Return {
                target: target.map(public_node_id),
            },
            doc::Kind::Type { expr, type_only } => Kind::Type {
                expr: public_node_id(*expr),
                type_only: *type_only,
            },
            doc::Kind::Binder {
                name,
                kind,
                bound,
                default,
            } => Kind::Binder {
                name: span(name),
                kind: *kind,
                bound: bound.map(public_node_id),
                default: default.map(public_node_id),
            },
            doc::Kind::NameType { head, target } => Kind::NameType {
                head: span(head),
                target: target.map(public_node_id),
            },
            doc::Kind::ConstType(value) => Kind::ConstType(match value {
                doc::TypeConst::Sym(name) => TypeConst::Sym(name),
                doc::TypeConst::Str(value) => TypeConst::Str(value),
                doc::TypeConst::Int(value) => TypeConst::Int(*value),
                doc::TypeConst::Bool(value) => TypeConst::Bool(*value),
                doc::TypeConst::Nil => TypeConst::Nil,
            }),
            doc::Kind::AppType { base, args } => Kind::AppType {
                base: public_node_id(*base),
                args: NodeIds(args.iter()),
            },
            doc::Kind::SchemaType { items } => Kind::SchemaType {
                items: NodeIds(items.iter()),
            },
            doc::Kind::ParensType { items } => Kind::ParensType {
                items: NodeIds(items.iter()),
            },
            doc::Kind::UnionType { members } => Kind::UnionType {
                members: NodeIds(members.iter()),
            },
            doc::Kind::FuncType {
                items,
                input,
                output,
                ret,
            } => Kind::FuncType {
                items: NodeIds(items.iter()),
                input: input.map(public_node_id),
                output: output.map(public_node_id),
                ret: public_node_id(*ret),
            },
            doc::Kind::QuantType { binders, func } => Kind::QuantType {
                binders: NodeIds(binders.iter()),
                func: public_node_id(*func),
            },
            doc::Kind::TypeItem { kind, ty } => Kind::TypeItem {
                kind: match kind {
                    doc::TypeItemKind::Pos { quant } => TypeItemKind::Pos { quant: *quant },
                    doc::TypeItemKind::Key { quant, key, key_ty } => TypeItemKind::Key {
                        quant: *quant,
                        key: span(key),
                        key_ty: key_ty.map(public_node_id),
                    },
                    doc::TypeItemKind::AnyPos => TypeItemKind::AnyPos,
                    doc::TypeItemKind::AnyKey => TypeItemKind::AnyKey,
                    doc::TypeItemKind::Open => TypeItemKind::Open,
                },
                ty: ty.map(public_node_id),
            },
        }
    }
}

/// What a [`Node`] is, together with everything that varies by that.
///
/// This is deliberately at the granularity of the language rather than the
/// parser: `:foo` and `foo: local` parameters are both [`Kind::KeyParam`],
/// for instance, leaving the parser free to re-split them.
#[non_exhaustive]
pub enum Kind<'a> {
    /// The complete source document. All other top-level nodes are its children.
    Root,

    /// A class declaration.  Its superclasses are [`Kind::Type`] children.
    Class {
        /// The class name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
        /// A protocol, declared `@class Name`, which exists only in types
        type_only: bool,
    },
    /// A `def` at statement level
    Function {
        /// The function name
        name: diag::Span,
        /// Declared `pub`, or for an overload, whether its implementation is
        is_pub: bool,
        /// An overload signature, declared `@def name`, which has no body
        type_only: bool,
    },
    /// A `def` in a class body.  Its class is its parent.
    Method {
        /// The method name
        name: diag::Span,
        /// Declared `pub`, or for an overload, whether its implementation is
        is_pub: bool,
        /// An overload signature or a protocol member, which has no body
        type_only: bool,
    },
    /// A method implementing a protocol.  Its class is its parent.
    ///
    /// A special method is part of the type's interface however it was
    /// declared, so there is no visibility to report.
    SpecialMethod {
        /// The protocol name, including the parentheses it is written in
        name: diag::Span,
        /// An overload signature or a protocol member, which has no body
        type_only: bool,
    },
    /// A field declaration in a class body.  Its class is its parent.
    ///
    /// A declaration naming several fields yields one node per name.
    Field {
        /// The field name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
    },
    /// A `let` or other binding
    Bind {
        /// The bound name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
    },
    /// A type alias
    Alias {
        /// The alias name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
        /// Declared with `...` in place of a type
        opaque: bool,
    },
    /// A schema family, declared with `@match`. Its binders and cases are its
    /// children.
    Family {
        /// The family name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
    },
    /// A case of a schema family, whose parent is the family. Its alternatives are its
    /// children.
    Case {
        /// The application of the family the case gives, if written
        result: Option<NodeId>,
    },
    /// An alternative of a case, whose parent is the case: a `|` and its items, or
    /// the items of a case written on one line. Its binders are its children.
    Alternative {
        /// The schema the alternative matches, which is a child of this node
        body: NodeId,
    },
    /// A positional parameter. Its function is its parent.
    PositionalParam {
        /// The bound name
        name: diag::Span,
        /// The default value expression, if any.  Slice the source for its text.
        default: Option<diag::Span>,
    },
    /// A keyword parameter. Its function is its parent.
    KeyParam {
        /// The key as written, without the `:` sigil
        key: diag::Span,
        /// The bound name
        name: diag::Span,
        /// The default value expression, if any
        default: Option<diag::Span>,
    },
    /// A rest parameter. Its function is its parent.
    RestParam {
        /// Which leftover items it takes
        kind: RestKind,
        /// The bound name; absent for an anonymous rest parameter
        name: Option<diag::Span>,
        /// The explicit expansion marker in the annotation, if present.
        type_ellipsis: Option<diag::Span>,
    },
    /// The `self` parameter of a method
    SelfParam {
        /// The bound name
        name: diag::Span,
    },
    /// `<T` or `>T`, naming an ambient channel the function uses
    ImplicitParam {
        /// Which channel it names
        kind: ImplicitKind,
    },
    /// `import foo` or `import foo: bar`
    ImportModule {
        /// The module path as written
        module: diag::Span,
        /// The bound name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
        /// Imported with `@`, for types only
        type_only: bool,
    },
    /// An item imported from a module
    ImportItem {
        /// The module path as written
        module: diag::Span,
        /// The item name within the module
        item: diag::Span,
        /// The bound name
        name: diag::Span,
        /// Declared `pub`
        is_pub: bool,
        /// Imported with `@`, for types only.  No variable is bound.
        type_only: bool,
    },
    /// A module bound by the prelude, which has no source text
    PreludeModule {
        /// The module path
        module: &'a str,
        /// The bound name
        name: &'a str,
    },
    /// An item bound by the prelude, which has no source text
    PreludeItem {
        /// The module path
        module: &'a str,
        /// The item name within the module
        item: &'a str,
        /// The bound name
        name: &'a str,
        /// Available only in types
        type_only: bool,
    },
    /// A `do` block
    Lambda,
    /// An `if` or `else if` body
    If,
    /// An `else` body
    Else,
    /// A `match` arm: its pattern, guard and body
    Arm,
    /// A `while` body
    While,
    /// A `loop` body
    Loop,
    /// A `for` body
    For,
    /// A `try` body
    Try,
    /// A `catch` handler
    Catch,
    /// A `finally` body
    Finally,
    /// A comprehension `for`
    ForElem,
    /// A comprehension `if`
    IfElem,
    /// A decorator.  What it decorates is its parent.
    Decorator {
        /// The node the decorator expression names, when it is an identifier
        target: Option<NodeId>,
        /// The node the decorator expression calls, when it calls an identifier
        callee: Option<NodeId>,
    },
    /// A `break`
    Break {
        /// The loop broken out of
        target: Option<NodeId>,
    },
    /// A `continue`
    Continue {
        /// The loop continued
        target: Option<NodeId>,
    },
    /// A `return`
    Return {
        /// The function returned from
        target: Option<NodeId>,
    },
    /// A type in an annotation, return type, alias body or superclass list.
    ///
    /// Its parent is what it describes: the parameter, binding or field it
    /// annotates, the function, method or lambda whose return type it is, the
    /// alias it defines, or the class it is a superclass of. A declaration naming
    /// several fields yields one type per field.
    Type {
        /// The type's form, which is a child of this node
        expr: NodeId,
        /// Whether the type is a supertype written with `@`, which the class does not
        /// inherit from at runtime
        type_only: bool,
    },
    /// A binder, a name standing for a type.  The function, method, class, alias,
    /// family or case declaring it is its parent.
    Binder {
        /// The bound name
        name: diag::Span,
        /// How the binder takes a type argument
        kind: BinderKind,
        /// The declared upper bound's form, a child of this node
        bound: Option<NodeId>,
        /// The default type argument's form, a child of this node
        default: Option<NodeId>,
    },
    /// A possibly dotted name as a type, e.g. `Str` or `time.Duration`.
    ///
    /// This and the other type forms are children of whatever refers to them: a
    /// [`Kind::Type`], a [`Kind::Binder`] or an enclosing form. A form's span
    /// includes any parentheses that only group it, which are not a form of their
    /// own.
    NameType {
        /// The first name, which is the one resolved
        head: diag::Span,
        /// The node the first name refers to, where the compiler could resolve it
        target: Option<NodeId>,
    },
    /// A constant type
    ConstType(TypeConst<'a>),
    /// Type arguments applied to a type, e.g. `Array[Int]`
    AppType {
        /// The type the arguments apply to
        base: NodeId,
        /// The [`Kind::TypeItem`] nodes, in the order written
        args: NodeIds<'a>,
    },
    /// A schema, e.g. `{name: Str, ?port: Int}`
    SchemaType {
        /// The [`Kind::TypeItem`] nodes, in the order written
        items: NodeIds<'a>,
    },
    /// A tuple or `Pack` type, e.g. `(Int, Str)` or `(name: Str)`
    ParensType {
        /// The [`Kind::TypeItem`] nodes, in the order written
        items: NodeIds<'a>,
    },
    /// A union, e.g. `(Str | Path)`
    UnionType {
        /// The members, in the order written
        members: NodeIds<'a>,
    },
    /// A function type, e.g. `(Int, ?Int) -> Int`
    FuncType {
        /// The [`Kind::TypeItem`] nodes of the parameters, in the order written
        items: NodeIds<'a>,
        /// The `<` implicit parameter, giving the ambient input
        input: Option<NodeId>,
        /// The `>` implicit parameter, giving the ambient output
        output: Option<NodeId>,
        /// The return type
        ret: NodeId,
    },
    /// A function type quantified over binders, e.g. `(@[T] (T) -> T)`
    QuantType {
        /// The [`Kind::Binder`] nodes, in the order written
        binders: NodeIds<'a>,
        /// The [`Kind::FuncType`] the binders quantify
        func: NodeId,
    },
    /// An item of a schema, a tuple or `Pack` type, a function type's parameters or
    /// type arguments, without a trailing `,`
    TypeItem {
        /// The item's quantifier and element
        kind: TypeItemKind,
        /// The item's type: the element's for [`TypeItemKind::Pos`] and
        /// [`TypeItemKind::Key`], the value type of `**V`, and otherwise absent
        ty: Option<NodeId>,
    },
}

/// How a [`Kind::Binder`] takes a type argument
#[non_exhaustive]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BinderKind {
    /// `T`
    Pos,
    /// `:K`
    Key,
    /// `...R`, `*R` or `**R`, taking any number of further arguments
    Rest(RestKind),
}

/// How many of its element a schema item admits
#[non_exhaustive]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TypeQuant {
    /// `?`: zero or one
    Opt,
    /// `*`: zero or more
    Star,
    /// `...`: the items of the schema the element gives
    Include,
}

/// Which leftover items a rest parameter takes
#[non_exhaustive]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RestKind {
    /// `...name`: positional and keyed items, in order
    Mixed,
    /// `*name`: positional items only
    Pos,
    /// `**name`: keyed items only
    Key,
}

/// Which ambient channel an implicit parameter names
#[non_exhaustive]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ImplicitKind {
    /// `<T`: the input the function reads from
    In,
    /// `>T`: the output the function writes to
    Out,
}

/// A constant type
#[non_exhaustive]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TypeConst<'a> {
    /// A symbol, by name
    Sym(&'a str),
    /// A string
    Str(&'a str),
    /// An integer
    Int(i128),
    /// A boolean
    Bool(bool),
    /// `nil`
    Nil,
}

/// How a [`Kind::TypeItem`] is given
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum TypeItemKind {
    /// `T`, `?T`, `*T` or `...S`
    Pos {
        /// How many of the element the item admits, or `None` for exactly one
        quant: Option<TypeQuant>,
    },
    /// `key: T`, `?key: T` or `*(K): V`, or `:Name` among type arguments
    Key {
        /// How many of the element the item admits, or `None` for exactly one
        quant: Option<TypeQuant>,
        /// The key as written: a bareword for a symbol, or a type such as a quoted string
        /// or a parenthesized name
        key: diag::Span,
        /// The form of the type giving the key, or `None` for a bareword symbol
        key_ty: Option<NodeId>,
    },
    /// `*` alone, for any positional items
    AnyPos,
    /// `**V`, for keyed items of type `V`, or `**` alone, for any keyed items
    AnyKey,
    /// `...` alone, for any items
    Open,
}

/// Iterator over a list of nodes a [`Kind`] refers to, in the order written
#[derive(Clone)]
pub struct NodeIds<'a>(slice::Iter<'a, doc::Id>);

impl Iterator for NodeIds<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().copied().map(public_node_id)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for NodeIds<'_> {}

impl VisitAdapter<'_, '_> {
    fn emit_token(
        &mut self,
        token: Token,
        span: source::Span,
        node: Option<doc::Id>,
        context: Context,
    ) -> ControlFlow<Infallible> {
        let diag_span = self.file.locate(span);
        let node = node.map(public_node_id);
        self.emit.emit(token, diag_span, node, context);
        ControlFlow::Continue(())
    }
}

impl visit::Visit for VisitAdapter<'_, '_> {
    type Break = Infallible;

    fn node<T: AstNode + ?Sized>(&mut self, node: &T) -> ControlFlow<Self::Break> {
        if matches!(node.kind(), NodeKind::Call) {
            node.accept(&mut CallAdapter {
                parent: self,
                seen_arg0: false,
            })
        } else {
            node.accept(self)
        }
    }

    fn token(
        &mut self,
        token: Token,
        span: source::Span,
        node: Option<doc::Id>,
    ) -> ControlFlow<Self::Break> {
        self.emit_token(token, span, node, Context::None)
    }
}

/// Compilation mode
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub enum Mode<'a> {
    /// Compile as script: return value is value of final statement or early return
    Script,
    /// Compile as module: return value is a module of top-level bindings.
    /// Early return is disallowed at top level.
    Module { name: Cow<'a, str> },
    /// Compile in REPL mode:
    /// - Return value is a module of top-level bindings, including private bindings (e.g. imports)
    /// - Early return is disallowed at top level
    /// - Value of final statement is bound to `_`
    Repl,
}

#[derive(Debug, Clone)]
pub(crate) struct PreludeItem {
    item: String,
    bind: String,
    res: Option<Res>,
    /// Available only in types, independently of runtime usage.
    type_only: bool,
    /// Named during type resolution, for document indexing.
    type_used: bool,
    /// Never read by the code, so lowering does not import it. A type may still name it.
    unused: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum PreludeImport {
    Items {
        module: String,
        items: Vec<PreludeItem>,
    },
    ModuleAsIs {
        module: String,
        bind: String,
        res: Option<Res>,
        insert: bool,
        /// As [`PreludeItem::unused`]
        unused: bool,
    },
    ModuleRenamed {
        module: String,
        bind: String,
        res: Option<Res>,
        /// As [`PreludeItem::unused`]
        unused: bool,
    },
}

impl PreludeImport {
    /// The module it imports from
    pub(crate) fn module(&self) -> &str {
        match self {
            PreludeImport::Items { module, .. }
            | PreludeImport::ModuleAsIs { module, .. }
            | PreludeImport::ModuleRenamed { module, .. } => module,
        }
    }

    /// Whether the unit uses what it binds, in code or, once resolved, in a type.
    /// `vars` are the root scope's, whose flags record the types naming a binding
    /// that isn't type-only.
    pub(crate) fn used(&self, vars: &[ast::Var]) -> bool {
        let typed = |res: &Option<Res>| {
            res.is_some_and(|res| {
                res.depth == 0
                    && vars
                        .get(res.index)
                        .is_some_and(|var| var.flags.contains(ast::VarFlags::TYPE_USED))
            })
        };
        match self {
            PreludeImport::Items { items, .. } => items.iter().any(|item| {
                (!item.type_only && !item.unused) || item.type_used || typed(&item.res)
            }),
            PreludeImport::ModuleAsIs { unused, res, .. }
            | PreludeImport::ModuleRenamed { unused, res, .. } => !unused || typed(res),
        }
    }
}

/// Collects the modules import statements name
struct ImportsVisit<'a, 'f> {
    file: &'a File<'f>,
    /// Whether the walk is in an import statement
    import: bool,
    modules: Vec<&'a str>,
}

impl visit::Visit for ImportsVisit<'_, '_> {
    type Break = Infallible;

    fn node<T: AstNode + ?Sized>(&mut self, node: &T) -> ControlFlow<Self::Break> {
        if matches!(node.kind(), NodeKind::Import) {
            self.import = true;
            let flow = node.accept(self);
            self.import = false;
            flow
        } else {
            node.accept(self)
        }
    }

    fn token(
        &mut self,
        token: Token,
        span: source::Span,
        _node: Option<doc::Id>,
    ) -> ControlFlow<Self::Break> {
        // A type's path names modules too, but imports none
        if self.import && matches!(token, Token::ModuleName) {
            self.modules.push(self.file.str(span));
        }
        ControlFlow::Continue(())
    }
}

/// Configured items in their shared resolution order.
pub(crate) fn prelude_items(
    prelude: &[PreludeImport],
) -> impl DoubleEndedIterator<Item = (&str, &PreludeItem)> {
    prelude
        .iter()
        .filter_map(|import| match import {
            PreludeImport::Items { module, items } => Some((module.as_str(), items)),
            _ => None,
        })
        .flat_map(|(module, items)| items.iter().map(move |item| (module, item)))
}

/// Prelude configurer
pub struct Prelude<'a, 'b> {
    config: &'b mut Config<'a>,
}

impl<'a, 'b> Prelude<'a, 'b> {
    fn module_name_first(module: &str) -> &str {
        if let Some((first, _)) = module.split_once(".") {
            first
        } else {
            module
        }
    }

    /// Clear the prelude, including any default imports
    pub fn clear(self) -> Self {
        self.config.prelude.clear();
        self
    }

    /// Imports the named module, as by:
    /// ```do
    /// import module
    /// ```
    pub fn import_module(self, module: impl Into<String>) -> Self {
        let module = module.into();
        let bind = Self::module_name_first(&module).to_owned();

        self.config.prelude.push(PreludeImport::ModuleAsIs {
            module,
            bind,
            res: None,
            unused: false,
            insert: false,
        });
        self
    }

    /// Imports the named module under a different name, as by:
    /// ```do
    /// import module: name
    /// ```
    pub fn import_module_with_name(
        self,
        module: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        self.config.prelude.push(PreludeImport::ModuleRenamed {
            module: module.into(),
            bind: name.into(),
            res: None,
            unused: false,
        });
        self
    }

    /// Import items from a module.  Returns a builder object to configure individual items.
    pub fn import_items(self, module: impl Into<String>) -> Items<'a, 'b> {
        self.config.prelude.push(PreludeImport::Items {
            module: module.into(),
            items: Vec::new(),
        });
        Items {
            config: self.config,
        }
    }
}

/// Item import builder.
#[must_use]
pub struct Items<'a, 'b> {
    config: &'b mut Config<'a>,
}

impl<'a, 'b> Items<'a, 'b> {
    /// Imports the given item, as by:
    /// ```do
    /// import module:
    ///   - item
    /// ```
    pub fn item(self, item: impl Into<String>) -> Self {
        let item = item.into();
        match self.config.prelude.last_mut().unwrap() {
            PreludeImport::Items { items, .. } => items.push(PreludeItem {
                item: item.clone(),
                bind: item,
                res: None,
                unused: false,
                type_only: false,
                type_used: false,
            }),
            _ => unreachable!(),
        };
        self
    }

    /// Imports the given items, as by:
    /// ```do
    /// import module:
    ///   - item
    ///   - ...
    /// ```
    pub fn items(mut self, items: impl IntoIterator<Item = impl Into<String>>) -> Self {
        for item in items.into_iter() {
            self = self.item(item);
        }
        self
    }

    /// Imports the given item under a different name, as by:
    /// ```do
    /// import module:
    ///   item: name
    /// ```
    pub fn item_with_name(self, item: impl Into<String>, name: impl Into<String>) -> Self {
        match self.config.prelude.last_mut().unwrap() {
            PreludeImport::Items { items, .. } => items.push(PreludeItem {
                item: item.into(),
                bind: name.into(),
                res: None,
                unused: false,
                type_only: false,
                type_used: false,
            }),
            _ => unreachable!(),
        };
        self
    }

    /// Imports an item for use only in types, as a `- @item` import item does.
    pub fn type_item(self, item: impl Into<String>) -> Self {
        let item = item.into();
        self.type_item_with_name(item.clone(), item)
    }

    /// Imports items for use only in types.
    pub fn type_items(mut self, items: impl IntoIterator<Item = impl Into<String>>) -> Self {
        for item in items {
            self = self.type_item(item);
        }
        self
    }

    /// Imports an item under a different name for use only in types.
    pub fn type_item_with_name(self, item: impl Into<String>, name: impl Into<String>) -> Self {
        match self.config.prelude.last_mut().unwrap() {
            PreludeImport::Items { items, .. } => items.push(PreludeItem {
                item: item.into(),
                bind: name.into(),
                res: None,
                unused: false,
                type_only: true,
                type_used: false,
            }),
            _ => unreachable!(),
        }
        self
    }

    /// Finish item imports.
    ///
    /// Calling this method may be necessary to ensure changes take effect.
    pub fn commit(self) -> Prelude<'a, 'b> {
        Prelude {
            config: self.config,
        }
    }
}

/// Compiler configuration.
///
/// A configuration carries no source, so it may be reused to build any number of
/// [`Unit`]s.
pub struct Config<'a> {
    mode: Mode<'a>,
    prelude: Vec<PreludeImport>,
    recover: bool,
    document: bool,
    typecheck: bool,
    strict: Option<bool>,
}

impl Default for Config<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Config<'a> {
    /// Create a new configuration with the default prelude
    pub fn new() -> Self {
        let mut this = Self {
            mode: Mode::Script,
            prelude: Default::default(),
            recover: false,
            document: false,
            typecheck: false,
            strict: None,
        };
        this.prelude()
            .import_module("std")
            .import_module("strand")
            .import_items("std")
            .items(STD_PRELUDE.iter().copied())
            .type_items(STD_TYPE_PRELUDE.iter().copied())
            .commit()
            .import_items("strand")
            .items(["fork", "pipeline", "stream", "put", "spawn"])
            .type_items(["ScriptIn", "ScriptOut"])
            .commit();
        this
    }

    /// Change compilation mode
    ///
    /// Default: [`Mode::Script`]
    pub fn mode(&mut self, mode: Mode<'a>) -> &mut Self {
        self.mode = mode;
        self
    }

    /// Recover from errors to the greatest extent possible, retaining a partial tree so
    /// that diagnostics and tokens remain available for malformed source.
    ///
    /// A [`Unit`] which recovered from an error cannot be emitted; [`Unit::emit`] will
    /// fail with [`ErrorKind::Fail`].
    ///
    /// Default: `false`
    pub fn recover(&mut self, recover: bool) -> &mut Self {
        self.recover = recover;
        self
    }

    /// Build document structure and annotate semantic tokens with node identities.
    ///
    /// Default: false. When disabled, node queries are empty and tokens carry no identities.
    pub fn document(&mut self, document: bool) -> &mut Self {
        self.document = document;
        self
    }

    /// Resolve type annotations so the unit can be passed to
    /// [`typeck::Check::unit`].
    ///
    /// Default: false. [`Config::document`] also resolves them.
    pub fn typecheck(&mut self, typecheck: bool) -> &mut Self {
        self.typecheck = typecheck;
        self
    }

    /// Check the unit strictly, overriding the preset of any `@check strict` or
    /// `@check gradual` at its top. The settings the `@check` gives after its
    /// preset still apply.
    ///
    /// A strict unit must annotate its defs' parameters and its fields, and its
    /// defs' omitted return types and ambient channels are typed conservatively
    /// rather than dynamically.
    ///
    /// Default: what the unit's `@check` says, or `false`.
    pub fn strict(&mut self, strict: bool) -> &mut Self {
        self.strict = Some(strict);
        self
    }

    /// Configure a prelude, a collection of standard imports which are injected into the code.
    ///
    /// Note that prelude imports which are not referenced by the code are omitted from compilation, even
    /// if importing them would have side effects.
    pub fn prelude(&mut self) -> Prelude<'a, '_> {
        Prelude { config: self }
    }

    /// Parse and elaborate source into a [`Unit`].
    ///
    /// This operation is infallible: errors are recorded in the unit and surfaced through
    /// [`Unit::diagnostics`] and [`Unit::emit`].
    ///
    /// # Arguments
    /// - `path`: The path of the source file; used in backtraces
    /// - `content`: The source text, borrowed or owned; [`Unit::source`] gives it back.
    ///   Decoding it is the caller's job. A unit built from owned source and a
    ///   `Config<'static>` is a `Unit<'static>`, which may be sent and shared between
    ///   threads.
    pub fn unit<'b>(&self, path: &Path, content: impl Into<Cow<'b, str>>) -> Unit<'b>
    where
        'a: 'b,
    {
        let mut compiler = Compiler {
            file: File::new(path, content.into()),
            symtab: sym::Table::new(),
            bintab: BinTable::new(),
            consttab: constant::Table::new(),
            packtab: sig::PackTable::new(),
            unpacktab: sig::UnpackTable::new(),
            mode: self.mode.clone(),
            prelude: self.prelude.clone(),
        };
        let mut prelude = mem::take(&mut compiler.prelude);
        let diags = Diags::new();
        let mut comments = vec![];

        let (mut ast, mut failed) = {
            let mut collect = |span| comments.push(span);
            let mut parser = compiler.parser(&diags, Some(&mut collect as &mut dyn Comment));
            let ast = parser.parse(self.recover);
            let failed = parser.failed();
            (ast, failed)
        };
        let check = ast.0.body.check.as_ref();
        let preset = check.map(|check| check.preset);
        let strict = self
            .strict
            .or(preset.map(|preset| preset == ast::Preset::Strict))
            .unwrap_or(false);
        let mut settings = typeck::settings::Settings::preset(strict);
        for setting in check.iter().flat_map(|check| &check.overrides) {
            settings.apply(setting.setting);
        }
        #[cfg(feature = "debug")]
        if let Err(e) = compiler.export_ast_dot(&ast, false) {
            debug_eprintln!(topic: "dot", "AST DOT export failed: {e}")
        }

        {
            let mut elab = compiler.elaborater(&diags);
            elab.elaborate(&mut ast, &mut prelude);
            failed |= elab.failed();
        }
        #[cfg(feature = "debug")]
        if let Err(e) = compiler.export_ast_dot(&ast, true) {
            debug_eprintln!(topic: "dot", "Resolved AST DOT export failed: {e}")
        }

        compiler.prelude = prelude;
        // Types only matter to documentation and checking, and a unit that failed to
        // elaborate has no scopes to resolve them in
        let resolved = (self.document || self.typecheck) && !failed;
        if resolved {
            resolvety::check(
                &mut ast,
                &mut compiler.prelude,
                &compiler.file,
                &compiler.symtab,
                &compiler.bintab,
                &diags,
            );
        }
        let document = self
            .document
            .then(|| doc::index(&mut ast, &mut compiler.prelude, &compiler.file, &comments));
        Unit {
            document,
            ast,
            comments,
            file: compiler.file,
            mode: compiler.mode,
            prelude: compiler.prelude,
            symtab: Frozen::new(compiler.symtab),
            bintab: Frozen::new(compiler.bintab),
            consttab: Frozen::new(compiler.consttab),
            packtab: Frozen::new(compiler.packtab),
            unpacktab: Frozen::new(compiler.unpacktab),
            diags: diags.freeze(),
            failed,
            resolved,
            strict,
            settings,
        }
    }
}

/// A parsed and elaborated compilation unit.
///
/// A unit retains the compiler state which produced it, so diagnostics are resolved
/// lazily as they are iterated. That state is frozen, so a `Unit<'static>` may be sent
/// and shared between threads.
pub struct Unit<'a> {
    document: Option<doc::Table>,
    ast: ast::Root,
    comments: Vec<source::Span>,
    file: File<'a>,
    mode: Mode<'a>,
    prelude: Vec<PreludeImport>,
    symtab: Frozen<sym::Table>,
    bintab: Frozen<BinTable>,
    consttab: Frozen<constant::Table>,
    packtab: Frozen<sig::PackTable>,
    unpacktab: Frozen<sig::UnpackTable>,
    diags: Frozen<MonoVec<Diag>>,
    failed: bool,
    resolved: bool,
    /// Whether the unit is checked strictly
    strict: bool,
    /// How the unit is checked: its preset, with its `@check`'s overrides
    pub(crate) settings: typeck::settings::Settings,
}

const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Unit<'static>>();
};

impl Unit<'_> {
    /// The source the unit was built from.
    pub fn source(&self) -> &str {
        self.file.content()
    }

    /// Where a span of this unit lies in [`source`](Unit::source), in bytes.
    ///
    /// A span whose column or length was clamped stops short.
    pub fn byte_range(&self, span: diag::Span) -> Range<usize> {
        self.file.byte_range(span)
    }

    /// The span of the bytes `range` of [`source`](Unit::source), the inverse of
    /// [`byte_range`](Unit::byte_range).
    ///
    /// # Panics
    ///
    /// If `range` is out of bounds or doesn't fall on character boundaries.
    pub fn locate(&self, range: Range<usize>) -> diag::Span {
        let content = self.file.content();
        assert!(
            content.is_char_boundary(range.start) && content.is_char_boundary(range.end),
            "a range of the source on character boundaries"
        );
        assert!(range.start <= range.end, "an ordered range");
        self.file.locate(source::Span {
            start: range.start as source::Offset,
            end: range.end as source::Offset,
        })
    }

    /// The name the unit's prelude binds `module`'s item `item` to, unless a
    /// later prelude item binds that name too.
    pub fn prelude_name(&self, module: &str, item: &str) -> Option<&str> {
        let items = || prelude_items(&self.prelude).rev();
        let (_, found) = items().find(|&(from, found)| from == module && found.item == item)?;
        let (_, first) = items().find(|(_, first)| first.bind == found.bind)?;
        std::ptr::eq(first, found).then_some(found.bind.as_str())
    }

    /// Whether the unit's own top level binds `name`, as a variable or a type,
    /// shadowing any prelude item of that name
    pub fn binds(&self, name: &str) -> bool {
        let body = &self.ast.0.body;
        let file = &self.file;
        let var = (body.vars.iter())
            .filter_map(|var| var.origin.name())
            .any(|span| file.str(span) == name);
        let mut ty = false;
        for stmt in &body.stmts {
            stmt.type_decls(&mut |decl| ty |= file.str(decl.name()) == name);
        }
        var || ty
    }

    /// The text of a span of this unit.
    pub fn text(&self, span: diag::Span) -> &str {
        &self.file.content()[self.file.byte_range(span)]
    }

    /// Where a span of this unit ends (exclusive).
    pub fn end(&self, span: diag::Span) -> diag::Pos {
        self.file.end(span)
    }

    /// Whether the unit is checked strictly: as [`Config::strict`] set, or else as
    /// its `@check` says.
    pub fn strict(&self) -> bool {
        self.strict
    }

    /// Iterate diagnostics generated while building the unit.
    ///
    /// Diagnostics are yielded in the order they were generated.
    pub fn diagnostics(&self) -> impl Iterator<Item = diag::Diag> + '_ {
        self.diags.iter().map(|diag| diag.resolve(&self.file))
    }

    /// How many diagnostics [`Unit::diagnostics`] yields.
    pub fn diagnostic_count(&self) -> usize {
        self.diags.len()
    }

    /// The diagnostic at `index` in the order [`Unit::diagnostics`] yields them.
    pub fn diagnostic(&self, index: usize) -> Option<diag::Diag> {
        self.diags.get(index).map(|diag| diag.resolve(&self.file))
    }

    /// Iterate the document nodes of the unit: its declarations and constructs.
    ///
    /// Requires [`Config::document`]. This reads the index and walks no syntax tree, so
    /// structure can be had without emitting tokens at all.  Each node names its
    /// parent, so the order nodes are yielded carries no meaning; order siblings
    /// by [`Node::span`]. A document-enabled unit always contains a [`Kind::Root`],
    /// including when its source is empty.
    pub fn nodes(&self) -> impl Iterator<Item = (NodeId, Node<'_>)> {
        std::iter::successors(self.next_id(None), |id| self.next_id(Some(*id))).map(|id| {
            (
                id,
                self.node(id).expect("next_id only returns surfaced nodes"),
            )
        })
    }

    /// The [`Kind::Root`] node, which every other node descends from.
    ///
    /// Requires [`Config::document`]; without it, there is none.
    pub fn root(&self) -> Option<NodeId> {
        self.next_id(None)
    }

    /// Return the next surfaced node identity after `id`, or the first when absent.
    #[doc(hidden)]
    pub fn next_id(&self, id: Option<NodeId>) -> Option<NodeId> {
        let table = self.document.as_ref()?;
        let next = id.map_or(0, |id| internal_node_id(id).index() + 1);
        (next < table.len()).then(|| public_node_id(doc::Id::from_index(next)))
    }

    /// Look up a single document node, as named by a token or by another node.
    ///
    /// Returns `None` for an identity this unit did not produce.
    pub fn node(&self, id: NodeId) -> Option<Node<'_>> {
        let table = self.document.as_ref()?;
        let id = internal_node_id(id);
        if id.index() >= table.len() {
            return None;
        }
        let node = &table[id];
        Some(Node {
            file: &self.file,
            table,
            node,
        })
    }

    /// The modules the unit imports, sorted and listed once each: those its import
    /// statements name, wherever they are, and those of the prelude bindings it
    /// uses, in code or in types.
    ///
    /// Requires [`Config::typecheck`] or [`Config::document`], whose type
    /// resolution finds the prelude bindings types use; without them, or for a
    /// unit that failed, there are none.
    pub fn imports(&self) -> Option<Vec<&str>> {
        if !self.resolved {
            return None;
        }
        let mut visit = ImportsVisit {
            file: &self.file,
            import: false,
            modules: Vec::new(),
        };
        let ControlFlow::Continue(()) = self.ast.accept(&mut visit);
        let mut modules = visit.modules;
        modules.extend(
            (self.prelude.iter())
                .filter(|import| import.used(&self.ast.0.body.vars))
                .map(PreludeImport::module),
        );
        modules.sort_unstable();
        modules.dedup();
        Some(modules)
    }

    /// Emit semantic tokens for the unit.
    ///
    /// The precise order of emitted tokens is not specified, but will be approximately in
    /// textual order.
    ///
    /// # Arguments
    /// - `tokens`: Where to send semantic tokens.
    pub fn tokens(&self, tokens: &mut impl EmitToken) {
        let ControlFlow::Continue(()) = self.ast.accept(&mut VisitAdapter {
            file: &self.file,
            emit: tokens,
        });
        for comment in self.comments.iter() {
            let content = self.file.str(*comment);
            let slice = content.trim_end();
            tokens.emit(
                Token::Comment,
                self.file.locate(source::Span {
                    start: comment.start,
                    end: comment.start + slice.len() as u32,
                }),
                None,
                ast::Context::None,
            );
        }
    }

    /// Compile the unit, writing bytecode.
    ///
    /// # Arguments
    /// - `write`: Where to write bytecode.
    ///
    /// # Errors
    /// - [`ErrorKind::Fail`]: The unit contains at least one error; consult
    ///   [`Unit::diagnostics`].
    /// - [`ErrorKind::Io`]: Writing bytecode failed with an [`io::Error`].
    pub fn emit(self, write: &mut impl Write) -> Result<(), Error> {
        if self.failed {
            return Err(Error(ErrorInfo::Fail));
        }
        let mut compiler = Compiler {
            file: self.file,
            symtab: self.symtab.into_inner(),
            bintab: self.bintab.into_inner(),
            consttab: self.consttab.into_inner(),
            packtab: self.packtab.into_inner(),
            unpacktab: self.unpacktab.into_inner(),
            mode: self.mode,
            prelude: self.prelude,
        };
        let mut lowerer = compiler.lowerer();
        let graph = lowerer.run(&self.ast)?;
        #[cfg(feature = "debug")]
        if let Err(e) = compiler.export_cfg_dot(&graph) {
            debug_eprintln!(topic: "dot", "DOT export failed: {e}");
        }
        let mut emitter = compiler.emitter(&graph);
        Ok(emitter.emit(write)?)
    }
}

/// Compiler state backing a [`Unit`].
pub(crate) struct Compiler<'a> {
    file: File<'a>,
    symtab: sym::Table,
    bintab: BinTable,
    consttab: constant::Table,
    packtab: sig::PackTable,
    unpacktab: sig::UnpackTable,
    mode: Mode<'a>,
    prelude: Vec<PreludeImport>,
}

impl Compiler<'_> {
    fn parser<'b>(
        &'b mut self,
        diags: &'b Diags,
        comment: Option<&'b mut dyn Comment>,
    ) -> Parser<'b> {
        Parser::new(Lexer::new(&self.file, diags, comment), &self.file, diags)
    }

    fn elaborater<'b>(&'b mut self, diags: &'b Diags) -> Elaborater<'b> {
        Elaborater::new(
            self.mode.clone(),
            &self.file,
            &self.bintab,
            &self.symtab,
            diags,
        )
    }

    fn lowerer(&mut self) -> Lowerer<'_> {
        Lowerer {
            mode: self.mode.clone(),
            file: &self.file,
            symtab: &self.symtab,
            bintab: &self.bintab,
            consttab: &self.consttab,
            packtab: &self.packtab,
            unpacktab: &self.unpacktab,
            prelude: &self.prelude,
            sentinel_const: Default::default(),
        }
    }

    fn emitter<'b>(&'b self, graph: &'b cfg::Graph) -> Emitter<'b> {
        Emitter {
            file: &self.file,
            graph,
            bintab: &self.bintab,
            symtab: &self.symtab,
            consttab: &self.consttab,
            packtab: &self.packtab,
            unpacktab: &self.unpacktab,
            debugbintab: Default::default(),
            mode: self.mode.clone(),
        }
    }
}

#[cfg(feature = "debug")]
impl Compiler<'_> {
    /// Generate a graphviz DOT representation of an AST
    fn ast_to_dot<N: AstNode + ?Sized>(&self, ast: &N, writer: &mut impl Write) -> io::Result<()> {
        use crate::ast::{dot::DotVisitor, visit::Visit};
        use dot_writer::DotWriter;

        let mut writer = DotWriter::from(writer);
        writer.set_pretty_print(true);
        let mut digraph = writer.digraph();
        let mut visitor = DotVisitor::new(&mut digraph, self);
        match visitor.node(ast) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(e) => Err(e),
        }
    }

    /// Exports an AST to a DOT file under `DOLANG_EXPORT_DOT`, if it is set.
    fn export_ast_dot<N: AstNode + ?Sized>(&self, ast: &N, res: bool) -> io::Result<()> {
        let ext = if res { "res.dot" } else { "ast.dot" };
        if let Some(out) = dot_path(self.file.path(), ext)? {
            self.ast_to_dot(ast, &mut std::fs::File::create(&out)?)?;
            debug_eprintln!(topic: "dot", "AST DOT exported to: {}", out.display());
        }
        Ok(())
    }

    /// Exports a CFG to a DOT file under `DOLANG_EXPORT_DOT`, if it is set.
    fn export_cfg_dot(&mut self, graph: &cfg::Graph) -> io::Result<()> {
        if let Some(out) = dot_path(self.file.path(), "cfg.dot")? {
            graph.dot(self, &mut std::fs::File::create(&out)?)?;
        }
        Ok(())
    }
}

/// The path of the DOT file with extension `ext` exported for `source`, under the
/// directory `DOLANG_EXPORT_DOT` names, or `None` when it is unset.
///
/// The file is named for the source path relative to the working directory, its
/// components joined by `_`. The directory is created if missing.
#[cfg(feature = "debug")]
pub(crate) fn dot_path(source: &Path, ext: &str) -> io::Result<Option<std::path::PathBuf>> {
    use std::path::{self, Component};

    let Some(output) = std::env::var_os("DOLANG_EXPORT_DOT") else {
        return Ok(None);
    };
    let src = path::absolute(source)?;
    let cwd = std::env::current_dir()?;
    let rel = src.strip_prefix(&cwd).unwrap_or(&src);
    let name = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(c) => Some(c.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("_");
    std::fs::create_dir_all(&output)?;
    Ok(Some(Path::new(&output).join(name).with_extension(ext)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn strict(source: &str) -> bool {
        Config::new().unit(Path::new("test.dol"), source).strict()
    }

    #[test]
    fn imports() {
        let source = "\
import a.b c: d
import e:
  - f
@import g
def h()
  import i
  i.j
let k @ L = M
let n @ (N | o.P) = nil
echo hi
";
        let mut config = Config::new();
        config
            .prelude()
            .import_module("unused")
            .import_items("used")
            .item("echo")
            .commit()
            .import_items("typed")
            .type_item("L")
            .commit()
            .import_items("valued")
            .item("M")
            .commit()
            .import_items("named")
            .item("N")
            .commit()
            .import_module("o");
        config.typecheck(true);
        let unit = config.unit(Path::new("test.dol"), source);
        assert_eq!(
            unit.imports(),
            Some(vec![
                "a.b", "c", "e", "g", "i", "named", "o", "typed", "used", "valued"
            ])
        );
        config.typecheck(false);
        assert_eq!(config.unit(Path::new("test.dol"), source).imports(), None);
    }

    #[test]
    fn check_presets() {
        assert!(strict("@check strict\n"));
        assert!(strict(
            "#!/usr/bin/env dolang\n# Docs.\n\n@check strict\n\nlet x = 1\n"
        ));
        assert!(!strict("@check gradual\n"));
        assert!(!strict(""));
        assert!(!strict("# dolang: strict\n"));
    }

    #[test]
    fn config_strict_overrides_check() {
        let mut config = Config::new();
        config.strict(false);
        assert!(
            !config
                .unit(Path::new("test.dol"), "@check strict\n")
                .strict()
        );
        config.strict(true);
        assert!(
            config
                .unit(Path::new("test.dol"), "@check gradual\n")
                .strict()
        );
    }

    #[test]
    fn check_overrides() {
        use typeck::settings::{Level, Unions};

        let unit = Config::new().unit(
            Path::new("test.dol"),
            "@check strict unions: any\n  undecided: quiet\n  unmatchable: error\n",
        );
        assert!(!unit.failed);
        assert_eq!(unit.settings.unions(), Unions::Any);
        assert_eq!(unit.settings.undecided(), Level::Quiet);
        assert_eq!(unit.settings.irrefutable(), Level::Error);
        assert_eq!(unit.settings.unmatchable(), Level::Error);
        assert!(unit.settings.sound_bodies());
    }

    #[test]
    fn config_strict_keeps_overrides() {
        use typeck::settings::Level;

        let mut config = Config::new();
        config.strict(true);
        let unit = config.unit(Path::new("test.dol"), "@check gradual undecided: lint\n");
        assert!(unit.strict());
        assert!(unit.settings.sound_bodies());
        assert_eq!(unit.settings.undecided(), Level::Lint);
    }
}
