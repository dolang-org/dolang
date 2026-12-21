//! The declaration surface: what elaboration reads of the checked units, copied out
//! of their syntax trees by collection.
//!
//! Nothing here refers to a syntax tree or to source text. Spans are kept for
//! diagnostics, a name refers through its link to what linking resolved it to, and
//! what is declared is spelled through each unit's string table, so a unit's surface
//! means the same thing whether or not its source is at hand. A typelib omits every
//! span but those that locate a definition or an import.
//!
//! What a later pass finds of a written form, such as the type it is interned as,
//! is kept in a slot on the form. Slots are relaxed atomics, filled before the
//! tables are shared, and are not serialized.

use std::fmt::{self, Write};

use dolang_util::intern::AtomicId;

use super::Tables;
use crate::{
    RestKind,
    ast::SpecialMethod,
    diag::Span,
    typeck::r#type::{DeclId, TypeTag, UnitId},
};

/// A string of a unit's string table
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StrId(u32);

impl StrId {
    pub(crate) fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).expect("a unit's string table fits in a u32"))
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// A site of a shard's [`sites`](super::Shard::sites)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SiteId(u32);

impl SiteId {
    pub(crate) fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).expect("the sites fit in a u32"))
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// An entry of a shard's [`links`](super::Shard::links): something a unit's names refer to, as
/// collection resolved it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LinkId(u32);

impl LinkId {
    pub(crate) fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).expect("the links fit in a u32"))
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// A module of a unit's module table
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ModuleId(u32);

impl ModuleId {
    pub(crate) fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).expect("a unit's module table fits in a u32"))
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// The type a written form was interned as, filled by population
pub(crate) type Interned = AtomicId<TypeTag>;

/// A name as written, and where
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Name {
    pub(crate) span: Span,
    pub(crate) text: StrId,
}

/// A possibly dotted name written to refer to something. A typelib keeps only what
/// it refers to, not how it is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ref {
    /// The name with any fields dotted onto it
    pub(crate) span: Span,
    /// What it refers to, with its fields; absent where collection resolved nothing
    pub(crate) link: Option<LinkId>,
}

/// A symbol a type is written with, such as a key or a symbol constant, and where.
/// A typelib omits the span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Symbol {
    pub(crate) span: Span,
    pub(crate) text: StrId,
}

impl From<Name> for Symbol {
    fn from(name: Name) -> Self {
        Self {
            span: name.span,
            text: name.text,
        }
    }
}

/// A type expression
#[derive(Clone)]
pub(crate) enum TypeExpr {
    /// A possibly dotted name, e.g. `Str` or `time.Duration`
    Name(Ref),
    /// A constant, or `None` for an expression that isn't one a type can be
    Const { span: Span, value: Option<ConstLit> },
    /// Type arguments applied to a type, e.g. `Array[Int]`
    App {
        span: Span,
        base: Box<TypeExpr>,
        args: Vec<TypeParam>,
        /// Its type, interned in the group it is written in
        interned: Interned,
    },
    /// A schema, e.g. `{name: Str, ?port: Int}`
    Schema {
        span: Span,
        params: Vec<TypeParam>,
        /// Whether it is written vertically, after `$`
        vertical: bool,
    },
    /// A parenthesized type
    Group { span: Span, ty: Box<TypeExpr> },
    /// A tuple type, e.g. `(Int, Str)`: `std.Tuple` of the schema of its items
    Tuple { span: Span, params: Vec<TypeParam> },
    /// A `Pack` type, e.g. `(name: Str, Int)`: `std.Pack` of the schema of its
    /// items
    Pack { span: Span, params: Vec<TypeParam> },
    /// A union, e.g. `Str | Path`
    Union { span: Span, members: Vec<TypeExpr> },
    /// A function type, e.g. `(Int, ?Int) -> Int`
    Func {
        span: Span,
        params: Vec<TypeParam>,
        /// The type of the `<` implicit parameter, giving the ambient input
        input: Option<Box<TypeExpr>>,
        /// The type of the `>` implicit parameter, giving the ambient output
        output: Option<Box<TypeExpr>>,
        ret: Box<TypeExpr>,
        /// Its type, interned in the group it is written in
        interned: Interned,
    },
    /// A function type quantified over the binders of an anonymous
    /// [`Quantifier`] declaration, e.g. `@[T] (T) -> T`. The
    /// function is ungrouped.
    Quantified {
        span: Span,
        decl: DeclId,
        func: Box<TypeExpr>,
    },
    /// A type that could not be interpreted
    Error { span: Span },
}

/// A literal a constant type stands for
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ConstLit {
    Str(StrId),
    Int(i128),
    Bool(bool),
    Nil,
    Sym(Symbol),
}

/// An item a schema, a function type's parameters or type arguments declare
#[derive(Clone)]
pub(crate) enum TypeParam {
    /// `T`, `?T`, `*T`, or `...S`
    Pos {
        quant: Option<TypeQuant>,
        ty: TypeExpr,
    },
    /// `key: T`, `?key: T`, `*key: T`, or `...(K): V`
    Key {
        quant: Option<TypeQuant>,
        key: TypeKey,
        ty: TypeExpr,
        /// A keyed `...` pattern's mapping, as the schema `{...(K): V}`, once
        /// populated, so well-formedness can check its packs
        mapping: Interned,
    },
    /// `*` alone, admitting any positional item, spanning it
    AnyPos(Span),
    /// `**V`, or `**` alone, admitting any keyed item, spanning the `**`
    AnyKey(Span, Option<TypeExpr>),
    /// `...` alone, spanning it
    Open(Span),
}

/// How many of an element a schema item admits
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypeQuant {
    /// `?`
    Opt,
    /// `*`
    Star,
    /// `...`, including a schema's items
    Include,
}

#[derive(Clone)]
pub(crate) enum TypeKey {
    /// A bareword key, which is a symbol
    Sym(Symbol),
    /// A key given by a type
    Type(Box<TypeExpr>),
}

impl TypeExpr {
    pub(crate) fn span(&self) -> Span {
        match self {
            TypeExpr::Name(name) => name.span,
            TypeExpr::Const { span, .. }
            | TypeExpr::App { span, .. }
            | TypeExpr::Schema { span, .. }
            | TypeExpr::Group { span, .. }
            | TypeExpr::Tuple { span, .. }
            | TypeExpr::Pack { span, .. }
            | TypeExpr::Union { span, .. }
            | TypeExpr::Func { span, .. }
            | TypeExpr::Quantified { span, .. }
            | TypeExpr::Error { span } => *span,
        }
    }

    /// Visit each name within the type.
    pub(crate) fn names<'a>(&'a self, f: &mut impl FnMut(&'a Ref)) {
        self.each_node(&mut |ty| {
            if let TypeExpr::Name(name) = ty {
                f(name);
            }
        });
    }

    /// Visit the type and each type within it, outermost first.
    pub(crate) fn each_node<'a>(&'a self, f: &mut impl FnMut(&'a TypeExpr)) {
        self.each_node_in(None, &mut |ty, _| f(ty));
    }

    /// Visit the type and each type within it, outermost first, with the
    /// declaration signature whose binder group each is interpreted in, which for
    /// the type is `group`
    pub(crate) fn each_node_in<'a>(
        &'a self,
        group: Option<(DeclId, usize)>,
        f: &mut impl FnMut(&'a TypeExpr, Option<(DeclId, usize)>),
    ) {
        f(self, group);
        match self {
            TypeExpr::Name(_) | TypeExpr::Const { .. } | TypeExpr::Error { .. } => {}
            TypeExpr::App { base, args, .. } => {
                base.each_node_in(group, f);
                for ty in args.iter().flat_map(TypeParam::tys) {
                    ty.each_node_in(group, f);
                }
            }
            TypeExpr::Schema { params, .. }
            | TypeExpr::Tuple { params, .. }
            | TypeExpr::Pack { params, .. } => {
                for ty in params.iter().flat_map(TypeParam::tys) {
                    ty.each_node_in(group, f);
                }
            }
            TypeExpr::Group { ty, .. } => ty.each_node_in(group, f),
            TypeExpr::Union { members, .. } => {
                for member in members {
                    member.each_node_in(group, f);
                }
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                for ty in params.iter().flat_map(TypeParam::tys) {
                    ty.each_node_in(group, f);
                }
                for ty in [input, output].into_iter().flatten() {
                    ty.each_node_in(group, f);
                }
                ret.each_node_in(group, f);
            }
            TypeExpr::Quantified { decl, func, .. } => func.each_node_in(Some((*decl, 0)), f),
        }
    }

    /// The type with any parentheses around it removed
    pub(crate) fn ungrouped(&self) -> &TypeExpr {
        let mut ty = self;
        while let TypeExpr::Group { ty: inner, .. } = ty {
            ty = inner;
        }
        ty
    }
}

impl TypeParam {
    /// The item's key type, if it has one, then its type.
    pub(crate) fn tys(&self) -> impl Iterator<Item = &TypeExpr> {
        let (key_ty, ty) = match self {
            TypeParam::Pos { ty, .. } => (None, Some(ty)),
            TypeParam::Key { key, ty, .. } => (
                match key {
                    TypeKey::Sym(_) => None,
                    TypeKey::Type(key_ty) => Some(&**key_ty),
                },
                Some(ty),
            ),
            TypeParam::AnyKey(_, ty) => (None, ty.as_ref()),
            TypeParam::AnyPos(_) | TypeParam::Open(_) => (None, None),
        };
        key_ty.into_iter().chain(ty)
    }

    /// The span of the item's type, or of the item when it has none
    pub(crate) fn span(&self) -> Span {
        match self {
            TypeParam::Pos { ty, .. } | TypeParam::Key { ty, .. } => ty.span(),
            TypeParam::AnyPos(span) | TypeParam::Open(span) => *span,
            TypeParam::AnyKey(span, ty) => ty.as_ref().map_or(*span, TypeExpr::span),
        }
    }

    /// The type of a plain type argument: a lone type or a symbol-keyed one,
    /// admitting exactly one item. Any other item among type arguments goes to a
    /// variadic binder.
    pub(crate) fn plain(&self) -> Option<&TypeExpr> {
        match self {
            TypeParam::Pos { quant: None, ty }
            | TypeParam::Key {
                quant: None,
                key: TypeKey::Sym(_),
                ty,
                ..
            } => Some(ty),
            _ => None,
        }
    }
}

/// A name that stands for a type argument
#[derive(Clone)]
pub(crate) struct Binder {
    pub(crate) kind: BinderKind,
    pub(crate) name: Name,
    pub(crate) bound: Option<SiteId>,
    pub(crate) default: Option<SiteId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BinderKind {
    /// `T`
    Pos,
    /// `:K`
    Key,
    /// `...R`, `*R` or `**R`
    Rest(RestKind),
}

/// A parameter of a def, method or closure
#[derive(Clone)]
pub(crate) struct Param {
    pub(crate) kind: ParamKind,
    /// The bound name; absent for an anonymous rest or a sub-pattern
    pub(crate) name: Option<Name>,
    /// Whether it has a default, which makes it optional
    pub(crate) default: bool,
    pub(crate) annot: Option<SiteId>,
}

#[derive(Clone, Debug)]
pub(crate) enum ParamKind {
    Pos,
    /// Passed by a symbol key
    Key {
        key: Name,
    },
    /// Passed by a constant key, or `None` for one no literal type can stand for
    ConstKey {
        key: Option<ConstLit>,
    },
    /// A rest, whose annotation is a type pattern when `pattern`
    Rest {
        kind: RestKind,
        pattern: bool,
    },
}

/// The signature of a def, method or closure
#[derive(Clone)]
pub(crate) struct Signature {
    pub(crate) params: Vec<Param>,
    /// The annotation of the `<` implicit parameter
    pub(crate) input: Option<SiteId>,
    /// The annotation of the `>` implicit parameter
    pub(crate) output: Option<SiteId>,
    pub(crate) ret: Option<SiteId>,
}

/// A def: a function's implementation or one of its `@def` overloads
#[derive(Clone)]
pub(crate) struct Def {
    pub(crate) name: Name,
    pub(crate) binders: Vec<Binder>,
    pub(crate) sig: Signature,
    /// Whether it is an overload signature, which has no body
    pub(crate) type_only: bool,
    /// Whether it has decorators, which replace its value
    pub(crate) decorated: bool,
}

/// A method of a class
#[derive(Clone)]
pub(crate) struct Method {
    pub(crate) name: Name,
    pub(crate) binders: Vec<Binder>,
    pub(crate) sig: Signature,
    /// Whether it is an `@def` overload signature
    pub(crate) overload: bool,
    pub(crate) special: Option<SpecialMethod>,
    pub(crate) public: bool,
    /// Its namespace, from a `class` or `static` decorator
    pub(crate) scope: MemberScope,
    /// Its decorators, besides `class` and `static`
    pub(crate) decorators: Vec<Decorator>,
    /// Its body, if it has one besides a `...` stub
    pub(crate) body: Option<Span>,
}

/// A decorator, as far as elaboration can tell what it is
#[derive(Clone)]
pub(crate) enum Decorator {
    /// A bare name
    Ident(Ref),
    /// A name called with arguments, on a class: where each is, and its text if it's
    /// a string literal
    Call(Ref, Vec<(Span, Option<Box<str>>)>),
    /// Anything else
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemberScope {
    Instance,
    Class,
    Static,
}

/// A field declaration, naming one or more fields that share an annotation
#[derive(Clone)]
pub(crate) struct Field {
    pub(crate) names: Vec<Name>,
    pub(crate) annot: Option<SiteId>,
    pub(crate) public: bool,
    pub(crate) scope: MemberScope,
}

/// A member of a class body, in source order
#[derive(Clone)]
pub(crate) enum Member {
    Field(Field),
    /// Signature `sig` of the method declaration `decl`
    Method {
        decl: DeclId,
        sig: usize,
    },
}

/// A supertype a class names
#[derive(Clone)]
pub(crate) struct Super {
    pub(crate) head: Ref,
    pub(crate) args: Vec<TypeParam>,
    /// The `[]` of the arguments, if written
    pub(crate) bracket_span: Option<Span>,
    /// Whether it exists only in types
    pub(crate) type_only: bool,
    /// The supertype it names, interned in its class's group
    pub(crate) interned: Interned,
}

/// A class or protocol
#[derive(Clone)]
pub(crate) struct Class {
    pub(crate) binders: Vec<Binder>,
    pub(crate) supers: Vec<Super>,
    pub(crate) members: Vec<Member>,
    pub(crate) decorators: Vec<Decorator>,
}

/// A transparent or opaque alias
#[derive(Clone)]
pub(crate) struct Alias {
    pub(crate) binders: Vec<Binder>,
    /// The aliased type, absent for an opaque alias
    pub(crate) body: Option<SiteId>,
}

/// A schema family: an opaque alias that a schema is matched against by its cases
#[derive(Clone)]
pub(crate) struct Family {
    pub(crate) binders: Vec<Binder>,
    pub(crate) cases: Vec<Case>,
}

/// A case of a schema family
#[derive(Clone)]
pub(crate) struct Case {
    /// The declaration of the binders the case introduces, a [`Quantifier`] inside
    /// the family's group, whose span is the case's
    pub(crate) quantifier: DeclId,
    /// The schema the case matches, in its quantifier's group
    pub(crate) body: SiteId,
    /// The application of the family the case builds, in its quantifier's group.
    /// Absent, it is the family applied to its own binders.
    pub(crate) result: Option<SiteId>,
}

/// The binders of a quantified function type, or of a case of a schema family. It is
/// never lifted: the type is
/// interpreted in a group of its own inside the group it is written in.
#[derive(Clone)]
pub(crate) struct Quantifier {
    /// Where the quantified type is written
    pub(crate) span: Span,
    pub(crate) binders: Vec<Binder>,
    /// Whether its function writes each ambient channel. The implicit binder of
    /// an omitted one follows its written binders.
    pub(crate) written: [bool; 2],
    /// Its type, interned in the group it is written in
    pub(crate) interned: Interned,
    /// For an alternative of a family case whose result others share, its `|` and how
    /// many alternatives share the result
    pub(crate) shared: Option<(Span, usize)>,
}

/// A lambda or field initializer
#[derive(Clone)]
pub(crate) struct Closure {
    /// Where the closure is written
    pub(crate) span: Span,
    /// The binders a `do` block declares
    pub(crate) binders: Vec<Binder>,
    pub(crate) sig: Signature,
}

impl<'u> Tables<'u> {
    /// A string of a unit's string table
    pub(crate) fn str(&self, unit: UnitId, id: StrId) -> &str {
        &self.shards[unit.index()].strings[id.index()]
    }

    /// A name as written in `unit`
    pub(crate) fn name(&self, unit: UnitId, name: impl Into<Symbol>) -> &str {
        self.str(unit, name.into().text)
    }

    /// A name of `unit` as diagnostics quote it: as written. Only a unit with
    /// source has type names.
    pub(crate) fn quote(&self, unit: UnitId, name: Ref) -> String {
        let source = self.info(unit).source.expect("a type name is written");
        source.text(name.span).to_owned()
    }

    /// The type a site interns
    pub(crate) fn site_ty(&self, site: SiteId) -> &TypeExpr {
        &self.site(site).ty
    }

    /// A type expression of `unit`, written in canonical form
    pub(crate) fn print(&self, unit: UnitId, ty: &TypeExpr) -> String {
        let mut out = String::new();
        let _ = Printer { tables: self, unit }.ty(ty, &mut out);
        out
    }
}

/// Writes type expressions in canonical form: one space after each `,` and `:` and
/// around each `|` and `->`, and none elsewhere
struct Printer<'t, 'u> {
    tables: &'t Tables<'u>,
    unit: UnitId,
}

impl Printer<'_, '_> {
    fn name(&self, text: StrId, out: &mut String) -> fmt::Result {
        out.write_str(self.tables.str(self.unit, text))
    }

    fn ty(&self, ty: &TypeExpr, out: &mut String) -> fmt::Result {
        match ty {
            TypeExpr::Name(name) => out.write_str(&self.tables.quote(self.unit, *name)),
            TypeExpr::Const { value, .. } => match value {
                Some(ConstLit::Str(value)) => {
                    write!(out, "{:?}", self.tables.str(self.unit, *value))
                }
                Some(ConstLit::Int(value)) => write!(out, "{value}"),
                Some(ConstLit::Bool(value)) => write!(out, "{value}"),
                Some(ConstLit::Nil) => out.write_str("nil"),
                Some(ConstLit::Sym(name)) => {
                    out.write_char(':')?;
                    self.name(name.text, out)?;
                    out.write_char(':')
                }
                None => out.write_char('?'),
            },
            TypeExpr::App { base, args, .. } => {
                self.ty(base, out)?;
                out.write_char('[')?;
                self.params(args, None, None, out)?;
                out.write_char(']')
            }
            TypeExpr::Schema { params, .. } => {
                out.write_char('{')?;
                self.params(params, None, None, out)?;
                out.write_char('}')
            }
            TypeExpr::Group { ty, .. } => {
                out.write_char('(')?;
                self.ty(ty, out)?;
                out.write_char(')')
            }
            TypeExpr::Tuple { params, .. } | TypeExpr::Pack { params, .. } => {
                out.write_char('(')?;
                self.params(params, None, None, out)?;
                // A lone item without a quantifier would only group without its comma
                if let [TypeParam::Pos { quant: None, .. }] = params[..] {
                    out.write_char(',')?;
                }
                out.write_char(')')
            }
            TypeExpr::Union { members, .. } => {
                for (index, member) in members.iter().enumerate() {
                    if index != 0 {
                        out.write_str(" | ")?;
                    }
                    self.ty(member, out)?;
                }
                Ok(())
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                // A lone parameter needs no list, unless the type would need
                // parentheses that read just as the list's do
                match (&params[..], input, output) {
                    ([TypeParam::Pos { quant: None, ty }], None, None)
                        if !matches!(
                            ty,
                            TypeExpr::Tuple { .. }
                                | TypeExpr::Pack { .. }
                                | TypeExpr::Union { .. }
                                | TypeExpr::Func { .. }
                                | TypeExpr::Quantified { .. }
                        ) =>
                    {
                        self.ty(ty, out)?;
                    }
                    _ => {
                        out.write_char('(')?;
                        self.params(params, input.as_deref(), output.as_deref(), out)?;
                        out.write_char(')')?;
                    }
                }
                out.write_str(" -> ")?;
                self.ty(ret, out)
            }
            TypeExpr::Quantified { decl, func, .. } => {
                out.write_str("@[")?;
                for (index, binder) in self.tables.binders(*decl, 0).iter().enumerate() {
                    if index != 0 {
                        out.write_str(", ")?;
                    }
                    out.write_str(match binder.kind {
                        BinderKind::Pos => "",
                        BinderKind::Key => ":",
                        BinderKind::Rest(RestKind::Mixed) => "...",
                        BinderKind::Rest(RestKind::Pos) => "*",
                        BinderKind::Rest(RestKind::Key) => "**",
                    })?;
                    self.name(binder.name.text, out)?;
                    if let Some(bound) = binder.bound {
                        out.write_str(" @ ")?;
                        self.ty(&self.tables.site(bound).ty, out)?;
                    }
                    if let Some(default) = binder.default {
                        out.write_str(" = ")?;
                        self.ty(&self.tables.site(default).ty, out)?;
                    }
                }
                out.write_str("] ")?;
                self.ty(func, out)
            }
            TypeExpr::Error { .. } => out.write_char('?'),
        }
    }

    fn params(
        &self,
        params: &[TypeParam],
        input: Option<&TypeExpr>,
        output: Option<&TypeExpr>,
        out: &mut String,
    ) -> fmt::Result {
        let mut first = true;
        let mut sep = |out: &mut String| match std::mem::replace(&mut first, false) {
            true => Ok(()),
            false => out.write_str(", "),
        };
        for param in params {
            sep(out)?;
            let quant = |quant, out: &mut String| match quant {
                Some(TypeQuant::Opt) => out.write_char('?'),
                Some(TypeQuant::Star) => out.write_char('*'),
                Some(TypeQuant::Include) => out.write_str("..."),
                None => Ok(()),
            };
            match param {
                TypeParam::Pos { quant: q, ty } => {
                    quant(*q, out)?;
                    self.ty(ty, out)?;
                }
                TypeParam::Key {
                    quant: q, key, ty, ..
                } => {
                    quant(*q, out)?;
                    match key {
                        TypeKey::Sym(name) => self.name(name.text, out)?,
                        TypeKey::Type(key) => self.ty(key, out)?,
                    }
                    out.write_str(": ")?;
                    self.ty(ty, out)?;
                }
                TypeParam::AnyPos(_) => out.write_char('*')?,
                TypeParam::AnyKey(_, ty) => {
                    out.write_str("**")?;
                    if let Some(ty) = ty {
                        self.ty(ty, out)?;
                    }
                }
                TypeParam::Open(_) => out.write_str("...")?,
            }
        }
        for (sigil, ty) in [('<', input), ('>', output)] {
            if let Some(ty) = ty {
                sep(out)?;
                out.write_char(sigil)?;
                self.ty(ty, out)?;
            }
        }
        Ok(())
    }
}
