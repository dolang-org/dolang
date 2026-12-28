//! Elaboration: name resolution and static checks over the parsed AST, in place.
//!
//! Each name use is resolved to a `(index, depth)` pair: a variable of a
//! lexical scope, counted outward. Each variable records where its binding
//! came from ([`Origin`]) and how it's used ([`VarFlags`]): captured, exported,
//! used, and so on.
//! Lowering and the type checker read these and need no side table.
//!
//! Elaboration also rejects what the grammar allows but the language doesn't:
//! a `break`, `continue` or `return` with nowhere to go, `pub` or a schema
//! family below the top level, private access through anything but a receiver,
//! and the like. It warns about unused bindings and a few lints. A unit that
//! fails to elaborate is never lowered.

use std::{
    cell::Cell,
    fmt::{self, Write},
    iter, result,
};

use dolang_util::{intern::BinTable, mono::MonoVec, sort::SortDyn};
use rustc_hash::FxHashMap;

use crate::{
    Mode, PreludeImport,
    ast::{
        self, Alternation, Arg, ArrayElem, Assign, Bind, Block, Class, CondPattern, Def, DictElem,
        Expand, Expr, ExprBody, For, Function, GetVariant, GroupDelim, Ident, If, Import,
        ImportElement, ImportItem, Key, LValue, Let, Loop, Match, Method, NlGuard, NlInfo, Origin,
        Pair, PatBind, PatIdent, PatItem, Pattern, PrimStmt, Res, Return, Root, SideEffect, Single,
        Stmt, Try, TypeAlias, Var, VarFlags, While, visit::Node,
    },
    diag::{AnnotationKind, Severity},
    source::{Annotate, Diagnose, Diags, File, Patch, Span},
    sym,
};

struct Unbound(Span);

struct NestedClass(Span);

impl Diagnose for NestedClass {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str(crate::diag::CLASS_TOP_LEVEL)
    }

    fn span(&self) -> Span {
        self.0
    }
}

impl Diagnose for Unbound {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "unbound identifier")
    }

    fn span(&self) -> Span {
        self.0
    }
}

#[derive(Clone)]
struct ClassFromSamePattern {
    use_span: Span,
    binding_span: Span,
}

impl Diagnose for ClassFromSamePattern {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a type-test class cannot be bound by the same pattern")
    }

    fn span(&self) -> Span {
        self.use_span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Annotate>].into_iter())
    }
}

impl Annotate for ClassFromSamePattern {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
    fn span(&self) -> Span {
        self.binding_span
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "bound here")
    }
}

/// A pattern binds a name it already bound
#[derive(Clone)]
struct DuplicatePatternBinding {
    duplicate: Span,
    previous: Span,
}

impl Diagnose for DuplicatePatternBinding {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a pattern cannot bind the same name twice")
    }

    fn span(&self) -> Span {
        self.duplicate
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Annotate>].into_iter())
    }
}

impl Annotate for DuplicatePatternBinding {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
    fn span(&self) -> Span {
        self.previous
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "first bound here")
    }
}

/// Alternatives that don't all bind a name
#[derive(Clone)]
struct AltNameMismatch {
    name: String,
    /// The alternative that lacks the name
    alternative: Span,
    /// Where the other alternative binds it
    binding: Span,
}

impl Diagnose for AltNameMismatch {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "alternatives must bind the same names, but this one doesn't bind `{}`",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.alternative
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Annotate>].into_iter())
    }
}

impl Annotate for AltNameMismatch {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
    fn span(&self) -> Span {
        self.binding
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "bound here")
    }
}

/// The alternation being elaborated, whose alternatives share one variable for
/// each name
#[derive(Default)]
struct AltFrame {
    /// What the first alternative binds, and where
    first: FxHashMap<sym::Id, (usize, Span)>,
    /// The first alternative, once elaborated
    first_span: Span,
    /// The alternative being elaborated
    current: usize,
    /// What the current alternative has bound, and where, if it isn't the first
    seen: FxHashMap<sym::Id, Span>,
}

/// A `def`/`class` name was used before its own statement was elaborated,
/// without crossing a function/lambda scope boundary in between. Such a use
/// would observe an uninitialized local at runtime, since the binding is
/// only pre-registered (to permit forward/recursive references from nested
/// closures) rather than actually assigned until its statement runs.
#[derive(Clone)]
struct UseBeforeInit {
    use_span: Span,
    decl_span: Option<Span>,
}

impl Diagnose for UseBeforeInit {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "use of binding before its declaration has run")
    }

    fn span(&self) -> Span {
        self.use_span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        if self.decl_span.is_some() {
            Box::new([Box::new(self.clone()) as Box<dyn Annotate>].into_iter())
        } else {
            Box::new([].into_iter())
        }
    }
}

impl Annotate for UseBeforeInit {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }

    fn span(&self) -> Span {
        self.decl_span
            .expect("only constructed when decl_span is Some")
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "declared here, but not yet initialized at this use")
    }
}

struct DuplicateMemberScope(Span);

impl Diagnose for DuplicateMemberScope {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a field may have only one `class` or `static` decorator")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct UnsupportedFieldDecorator(Span);

impl Diagnose for UnsupportedFieldDecorator {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "only the prelude `class` and `static` decorators are supported on a field"
        )
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct BadBreak(Span);

impl Diagnose for BadBreak {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "break outside of loop")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct NestedFamily(Span);

impl Diagnose for NestedFamily {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a schema family may only be declared at the top level")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct InappropriatePub(Span);

impl Diagnose for InappropriatePub {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`pub` may only be used at the top level")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct PubOverload(Span);

impl Diagnose for PubOverload {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a checker-only `def` is exported with its implementation, so it cannot be `pub`"
        )
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct BadContinue(Span);

impl Diagnose for BadContinue {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "continue outside of loop")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct BadReturn {
    span: Span,
    repl: bool,
}

impl Diagnose for BadReturn {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let context = if self.repl { "REPL" } else { "module" };
        write!(w, "return at top level of {context}")
    }

    fn span(&self) -> Span {
        self.span
    }
}

#[derive(Clone)]
struct BadNl {
    span: Span,
    lambda_span: Span,
}

impl Diagnose for BadNl {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "non-local {} not allowed", file.str(self.span))
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Annotate>].into_iter())
    }
}

impl Annotate for BadNl {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }

    #[expect(clippy::misnamed_getters)]
    fn span(&self) -> Span {
        self.lambda_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "this closure is not in argument position")
    }
}

struct Unreachable(Span);

impl Diagnose for Unreachable {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "unreachable statement")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct UnusedVar(Span);

impl Diagnose for UnusedVar {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "unused variable")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct Uncallable {
    span: Span,
    expr_span: Span,
}

impl Diagnose for Uncallable {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "attempt to call non-function value")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        let annotation = Box::new(UncallableHead {
            span: self.expr_span,
        }) as Box<dyn Annotate>;
        Box::new([annotation].into_iter())
    }
}

struct UncallableHead {
    span: Span,
}

impl Annotate for UncallableHead {
    fn span(&self) -> Span {
        self.span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "this expression is never a function")
    }

    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
}

struct BinaryOpAsArg {
    span: Span,
    operator_span: Span,
}

impl Diagnose for BinaryOpAsArg {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "function call where expression may be intended")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            [Box::new(BinaryOpAnnotation {
                span: self.operator_span,
            }) as Box<dyn Annotate>]
            .into_iter(),
        )
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(BinaryOpPatch { span: self.span }) as Box<dyn Patch>].into_iter())
    }
}

struct BinaryOpPatch {
    span: Span,
}

impl Patch for BinaryOpPatch {
    fn span(&self) -> Span {
        self.span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "wrap entire expression in parentheses")
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let original_text = file.str(self.span);
        write!(w, "({})", original_text)
    }
}

// Warning: `!$x` or `!(x)` as a command argument, which is a literal `!`
// rather than negation
struct NotAsArg {
    span: Span,
    operator_span: Span,
    fix: NotFix,
}

enum NotFix {
    // `!$x`: swap `!$` for `$!`
    Dollar,
    // `!(x)` or `!"x"`: wrap the argument in parentheses
    Parens,
    // `!(x y)` lexes as several arguments, so there is no single fix
    None,
}

impl Diagnose for NotAsArg {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "literal string where logical negation may be intended")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            [Box::new(BinaryOpAnnotation {
                span: self.operator_span,
            }) as Box<dyn Annotate>]
            .into_iter(),
        )
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        let patch = match self.fix {
            NotFix::Dollar => Box::new(NotDollarPatch {
                span: Span {
                    start: self.operator_span.start,
                    end: self.operator_span.end + 1,
                },
            }) as Box<dyn Patch>,
            NotFix::Parens => Box::new(BinaryOpPatch { span: self.span }),
            NotFix::None => return Box::new(iter::empty()),
        };
        Box::new([patch].into_iter())
    }
}

struct NotDollarPatch {
    span: Span,
}

impl Patch for NotDollarPatch {
    fn span(&self) -> Span {
        self.span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "place `!` after `$`")
    }

    fn sub(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "$!")
    }
}

struct BinaryOpAnnotation {
    span: Span,
}

impl Annotate for BinaryOpAnnotation {
    fn span(&self) -> Span {
        self.span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "this token is a literal string")
    }

    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
}

// Lint: a `while` whose condition is the literal `true`, which `loop` says
// directly
struct WhileTrue(Span);

impl Diagnose for WhileTrue {
    fn severity(&self) -> Severity {
        Severity::Lint
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`while` with a condition of `true` is a `loop`")
    }

    fn span(&self) -> Span {
        self.0
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(WhileTruePatch(self.0)) as Box<dyn Patch>].into_iter())
    }
}

struct WhileTruePatch(Span);

impl Patch for WhileTruePatch {
    fn span(&self) -> Span {
        self.0
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "write `loop`")
    }

    fn sub(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "loop")
    }
}

// Lint: a bareword argument spelled like a local in scope, which is a
// literal string rather than the variable
struct BarewordLocal {
    span: Span,
    binding: Option<Span>,
}

impl Diagnose for BarewordLocal {
    fn severity(&self) -> Severity {
        Severity::Lint
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let name = file.str(self.span);
        write!(
            w,
            "bareword is the literal string \"{name}\", not the variable `{name}`"
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            self.binding
                .map(|span| Box::new(BarewordBinding(span)) as Box<dyn Annotate>)
                .into_iter(),
        )
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new(
            [
                Box::new(BarewordPatch {
                    span: self.span,
                    quote: false,
                }) as Box<dyn Patch>,
                Box::new(BarewordPatch {
                    span: self.span,
                    quote: true,
                }),
            ]
            .into_iter(),
        )
    }
}

struct BarewordBinding(Span);

impl Annotate for BarewordBinding {
    fn span(&self) -> Span {
        self.0
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "variable bound here")
    }

    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
}

struct BarewordPatch {
    span: Span,
    /// Quote the string rather than reference the variable
    quote: bool,
}

impl Patch for BarewordPatch {
    fn span(&self) -> Span {
        self.span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        if self.quote {
            write!(w, "quote it for the string")
        } else {
            write!(w, "write `$` for the variable")
        }
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let name = file.str(self.span);
        if self.quote {
            write!(w, "\"{name}\"")
        } else {
            write!(w, "${name}")
        }
    }
}

// Error: a key other than a written symbol in a data literal with positional
// items, which makes a record
struct RecordKey {
    span: Span,
}

impl Diagnose for RecordKey {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a literal with positional items is a `Record`, whose keys must be written symbols"
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Box<dyn Iterator<Item = Box<dyn crate::source::Note>>> {
        Box::new([Box::new(RecordKeyNote) as Box<dyn crate::source::Note>].into_iter())
    }
}

struct RecordKeyNote;

impl crate::source::Note for RecordKeyNote {
    fn kind(&self) -> crate::diag::NoteKind {
        crate::diag::NoteKind::Help
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "write `key: value` or `:key:: value`, or spread a computed symbol key from a `Dict`: `...{{$key: value}}`"
        )
    }
}

// Warning: statement with no effect (pure constant)
struct NoEffect {
    span: Span,
}

impl Diagnose for NoEffect {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "statement with no effect")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Box<dyn Iterator<Item = Box<dyn crate::source::Note>>> {
        Box::new([Box::new(NoEffectNote) as Box<dyn crate::source::Note>].into_iter())
    }
}

struct NoEffectNote;

impl crate::source::Note for NoEffectNote {
    fn kind(&self) -> crate::diag::NoteKind {
        crate::diag::NoteKind::Help
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "considering removing this statement")
    }
}

// Warning: statement with no effect (variable reference)
#[derive(Clone)]
struct NoEffectVar {
    span: Span,
    expr_span: Span,
}

impl Diagnose for NoEffectVar {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "statement with no effect")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Patch>].into_iter())
    }
}

impl Patch for NoEffectVar {
    #[expect(clippy::misnamed_getters)]
    fn span(&self) -> Span {
        self.expr_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "add () to make this a call")
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let original = file.str(self.expr_span);
        write!(w, "{}()", original)
    }
}

// Warning: statement with no apparent effect (operations on variables)
#[derive(Clone)]
struct NoApparentEffect {
    span: Span,
    expr_span: Span,
}

impl Diagnose for NoApparentEffect {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "statement with no apparent effect")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Patch>].into_iter())
    }
}

impl Patch for NoApparentEffect {
    #[expect(clippy::misnamed_getters)]
    fn span(&self) -> Span {
        self.expr_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "bind result to _ to suppress warning")
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let original = file.str(self.expr_span);
        write!(w, "let _ = {}", original)
    }
}

// Warning: discarded computation with inner side effects
#[derive(Clone)]
struct DiscardedComputation {
    span: Span,
    expr_span: Span,
}

impl Diagnose for DiscardedComputation {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "result of computation discarded")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Patch>].into_iter())
    }
}

impl Patch for DiscardedComputation {
    #[expect(clippy::misnamed_getters)]
    fn span(&self) -> Span {
        self.expr_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "bind result to _ to suppress warning")
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let original = file.str(self.expr_span);
        write!(w, "let _ = {}", original)
    }
}

#[derive(Clone)]
struct ReceiverAccess {
    span: Span,
    receiver: Option<Span>,
    message: &'static str,
}

impl Diagnose for ReceiverAccess {
    fn severity(&self) -> Severity {
        Severity::Error
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str(self.message)
    }
    fn span(&self) -> Span {
        self.span
    }
    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            self.receiver
                .map(|_| Box::new(self.clone()) as Box<dyn Annotate>)
                .into_iter(),
        )
    }
}

impl Annotate for ReceiverAccess {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
    fn span(&self) -> Span {
        self.receiver.unwrap()
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str("method receiver declared here")
    }
}

/// An assignment to a module an import or the prelude binds, or to a prelude
/// item, which typing takes to keep naming what it imports
#[derive(Clone)]
struct ImportAssign {
    span: Span,
    import: Option<Span>,
}

impl Diagnose for ImportAssign {
    fn severity(&self) -> Severity {
        Severity::Error
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str("imported bindings cannot be reassigned")
    }
    fn span(&self) -> Span {
        self.span
    }
    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            self.import
                .map(|_| Box::new(self.clone()) as Box<dyn Annotate>)
                .into_iter(),
        )
    }
}

impl Annotate for ImportAssign {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
    fn span(&self) -> Span {
        self.import.unwrap()
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str("imported here")
    }
}

/// An assignment to a class's own binding, which names the class when its
/// methods access private members through it
#[derive(Clone)]
struct ClassAssign {
    span: Span,
    class: Option<Span>,
}

impl Diagnose for ClassAssign {
    fn severity(&self) -> Severity {
        Severity::Error
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str("class bindings cannot be reassigned")
    }
    fn span(&self) -> Span {
        self.span
    }
    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            self.class
                .map(|_| Box::new(self.clone()) as Box<dyn Annotate>)
                .into_iter(),
        )
    }
}

impl Annotate for ClassAssign {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }
    fn span(&self) -> Span {
        self.class.unwrap()
    }
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        w.write_str("class declared here")
    }
}

fn ungroup(mut expr: &Expr) -> &Expr {
    while let Expr::Group { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

fn ungroup_mut(mut expr: &mut Expr) -> &mut Expr {
    while let Expr::Group { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

struct NoPrivateField {
    span: Span,
    name: String,
}

impl Diagnose for NoPrivateField {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "no private field `{}` in scope", self.name)
    }

    fn span(&self) -> Span {
        self.span
    }
}

#[derive(Copy, Clone)]
struct PrivateFieldWithoutHash {
    span: Span,
}

impl Patch for PrivateFieldWithoutHash {
    fn span(&self) -> Span {
        Span {
            start: self.span.start,
            end: self.span.start,
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "use `.#` to access private field")
    }

    fn sub(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "#")
    }
}

impl Diagnose for PrivateFieldWithoutHash {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` is private", file.str(self.span))
    }

    fn span(&self) -> Span {
        self.span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(*self) as Box<dyn Patch>].into_iter())
    }
}

type Epoch = u32;

pub(crate) struct Elaborater<'a> {
    mode: Mode<'a>,
    file: &'a File<'a>,
    diags: &'a Diags,
    bintab: &'a BinTable,
    symtab: &'a sym::Table,
    fail: bool,
    epoch: Epoch,
    /// The alternations enclosing the pattern being elaborated, innermost last
    alts: Vec<AltFrame>,
}

/// Where a pattern's bindings land, relative to where it is tested
#[derive(Copy, Clone, PartialEq, Eq)]
enum PatternSite {
    /// In the current scope
    Local,
    /// In the current scope, as module exports (`pub let`)
    Export,
    /// In a branch's own scope, entered after the test. The pattern's classes
    /// are looked up there, so that naming one of its own bindings is
    /// diagnosed, but resolved as if from the enclosing scope, where the test
    /// runs.
    Branch,
}

enum ScopeKind {
    Normal,
    Element,
    Lambda,
    Function,
    Loop,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum CanBranch {
    No,
    BadNl(Span),
    Yes,
}

impl CanBranch {
    fn bad_nl(self, span: Option<Span>) -> Self {
        match (self, span) {
            (Self::Yes, Some(span)) => Self::BadNl(span),
            (other, _) => other,
        }
    }
}

enum Scope<'s> {
    Base,
    Nested {
        kind: ScopeKind,
        receiver: Option<Span>,
        constructor: bool,
        can_break: CanBranch,
        can_continue: CanBranch,
        can_return: CanBranch,
        nl_break: Cell<bool>,
        nl_continue: Cell<bool>,
        nl_return: Cell<Option<usize>>,
        vars: MonoVec<Cell<(Var, Epoch)>>,
        /// Only the variables marked by the current pattern, for linear cleanup.
        pattern_pending: Vec<usize>,
        parent: &'s Scope<'s>,
        index: FxHashMap<sym::Id, usize>,
    },
    Class {
        parent: &'s Scope<'s>,
        /// The name of the class's own binding, when it holds the class
        binding: Option<Span>,
        class_private: FxHashMap<String, sym::Id>,
    },
}

impl<'s> Scope<'s> {
    /// The nearest class's receiver, optionally restricted to this function's
    /// constructor body. Ordinary closures retain private-access authority.
    fn receiver(&self, init: bool) -> Option<Span> {
        match self {
            Self::Base | Self::Class { .. } => None,
            Self::Nested {
                kind,
                receiver,
                constructor,
                parent,
                ..
            } => {
                if init && matches!(kind, ScopeKind::Function | ScopeKind::Lambda) {
                    if *constructor { *receiver } else { None }
                } else {
                    receiver.or_else(|| parent.receiver(init))
                }
            }
        }
    }

    /// The enclosing class's own binding.
    fn class_binding(&self) -> Option<Span> {
        match self {
            Self::Base => None,
            Self::Class { binding, .. } => *binding,
            Self::Nested { parent, .. } => parent.class_binding(),
        }
    }

    /// Whether `expr` may access private members: the method's receiver, or,
    /// outside a constructor's receiver rule, the enclosing class's own binding.
    fn is_receiver(&self, expr: &Expr, init: bool) -> bool {
        let Expr::Ident(ident) = ungroup(expr) else {
            return false;
        };
        let Some(res) = ident.res else {
            return false;
        };
        let var = self.var(res);
        match var.origin {
            Origin::SelfParam(span) => Some(span) == self.receiver(init),
            Origin::Source(span) => {
                !init && var.flags.contains(VarFlags::CLASS) && Some(span) == self.class_binding()
            }
            _ => false,
        }
    }

    fn should_warn_unused(&self, resolver: &Elaborater, var: &Var) -> Option<Span> {
        if var.flags.intersects(VarFlags::USED | VarFlags::EXPORTED)
            || (matches!(resolver.mode, Mode::Repl) && self.is_top_level())
            || self.is_class()
        {
            return None;
        }
        // Prelude and elaborator-invented bindings are not written by the user,
        // so leaving one unused is not something to warn about; neither has a
        // name in the source, so having one is the test.
        let span = var.origin.name()?;
        if resolver.file.str(span).starts_with('_') {
            return None;
        }
        Some(span)
    }
    fn new() -> Self {
        Self::Base
    }

    fn can_break(&'s self) -> CanBranch {
        match self {
            Scope::Base => CanBranch::No,
            Scope::Class { parent, .. } => parent.can_break(),
            Scope::Nested { can_break, .. } => *can_break,
        }
    }

    fn can_continue(&'s self) -> CanBranch {
        match self {
            Scope::Base => CanBranch::No,
            Scope::Class { parent, .. } => parent.can_continue(),
            Scope::Nested { can_continue, .. } => *can_continue,
        }
    }

    fn can_return(&'s self) -> CanBranch {
        match self {
            Scope::Base => CanBranch::No,
            Scope::Class { parent, .. } => parent.can_return(),
            Scope::Nested { can_return, .. } => *can_return,
        }
    }

    fn is_top_level(&self) -> bool {
        matches!(
            self,
            Scope::Nested {
                parent: Scope::Base,
                ..
            }
        )
    }

    fn is_class(&self) -> bool {
        matches!(self, Scope::Class { .. })
    }

    /// The initialized variable bound in source under `id`, without marking it
    /// used. Imports and prelude items don't count, nor do the top level's
    /// classes, `def`s and imported items, which most of its names are.
    fn peek_variable(&self, id: sym::Id) -> Option<Var> {
        match self {
            Scope::Base => None,
            Scope::Class { parent, .. } => parent.peek_variable(id),
            Scope::Nested {
                index,
                vars,
                parent,
                ..
            } => match index.get(&id) {
                Some(&index) => {
                    let (var, _) = vars[index].get();
                    (var.flags.contains(VarFlags::INITIALIZED)
                        && matches!(var.origin, Origin::Source(_) | Origin::SelfParam(_))
                        && !(self.is_top_level()
                            && var.flags.intersects(VarFlags::CLASS | VarFlags::ITEM)))
                    .then_some(var)
                }
                None => parent.peek_variable(id),
            },
        }
    }

    fn nested(&'s self) -> Self {
        Self::Nested {
            kind: ScopeKind::Normal,
            receiver: None,
            constructor: false,
            can_break: self.can_break(),
            can_continue: self.can_continue(),
            can_return: self.can_return(),
            nl_break: Cell::new(false),
            nl_continue: Cell::new(false),
            nl_return: Cell::new(None),
            vars: MonoVec::new(),
            pattern_pending: Vec::new(),
            parent: self,
            index: FxHashMap::default(),
        }
    }

    /// A vertical-layout body has bindings but cannot host a statement guard.
    fn nested_element(&'s self) -> Self {
        Self::Nested {
            kind: ScopeKind::Element,
            receiver: None,
            constructor: false,
            can_break: self.can_break(),
            can_continue: self.can_continue(),
            can_return: self.can_return(),
            nl_break: Cell::new(false),
            nl_continue: Cell::new(false),
            nl_return: Cell::new(None),
            vars: MonoVec::new(),
            pattern_pending: Vec::new(),
            parent: self,
            index: FxHashMap::default(),
        }
    }

    fn nested_loop(&'s self) -> Self {
        Self::Nested {
            kind: ScopeKind::Loop,
            receiver: None,
            constructor: false,
            can_break: CanBranch::Yes,
            can_continue: CanBranch::Yes,
            can_return: self.can_return(),
            nl_break: Cell::new(false),
            nl_continue: Cell::new(false),
            nl_return: Cell::new(None),
            vars: MonoVec::new(),
            pattern_pending: Vec::new(),
            parent: self,
            index: FxHashMap::default(),
        }
    }

    fn function(&'s self, can_return: bool) -> Self {
        Self::Nested {
            kind: ScopeKind::Function,
            receiver: None,
            constructor: false,
            can_break: CanBranch::No,
            can_continue: CanBranch::No,
            can_return: if can_return {
                CanBranch::Yes
            } else {
                CanBranch::No
            },
            nl_break: Cell::new(false),
            nl_continue: Cell::new(false),
            nl_return: Cell::new(None),
            vars: MonoVec::new(),
            pattern_pending: Vec::new(),
            parent: self,
            index: FxHashMap::default(),
        }
    }

    fn class(&'s self, binding: Option<Span>) -> Self {
        Self::Class {
            parent: self,
            binding,
            class_private: FxHashMap::default(),
        }
    }

    /// Count scope depth between the current scope and the nearest enclosing
    /// loop scope. Returns 0 if no function boundary is crossed
    /// (break/continue is local).
    fn nl_break_scope_depth(&self) -> usize {
        let mut scope_depth = 0;
        let mut guard_depth = 0;
        let mut crossed_function = false;
        let mut scope = self;
        loop {
            match scope {
                Scope::Base => return 0,
                Scope::Class { parent, .. } => scope = parent,
                Scope::Nested { kind, parent, .. } => {
                    match kind {
                        ScopeKind::Function | ScopeKind::Lambda => {
                            crossed_function = true;
                            guard_depth = scope_depth + 1;
                        }
                        ScopeKind::Loop => {
                            return if crossed_function { guard_depth } else { 0 };
                        }
                        ScopeKind::Element if crossed_function && guard_depth == scope_depth => {
                            guard_depth += 1;
                        }
                        ScopeKind::Normal | ScopeKind::Element => (),
                    }
                    scope_depth += 1;
                    scope = parent;
                }
            }
        }
    }

    /// Count scope depth between the current scope and the nearest enclosing
    /// def scope. Returns 0 if return is local.
    fn nl_return_scope_depth(&self) -> usize {
        let mut scope_depth: usize = 0;
        let mut crossed_lambda = false;
        let mut guard_depth = 0;
        let mut scope = self;
        loop {
            match scope {
                Scope::Base => return 0,
                Scope::Class { parent, .. } => {
                    scope_depth += 1;
                    scope = parent;
                }
                Scope::Nested { kind, parent, .. } => {
                    match kind {
                        ScopeKind::Function => {
                            return if crossed_lambda { guard_depth } else { 0 };
                        }
                        ScopeKind::Lambda => {
                            crossed_lambda = true;
                            guard_depth = scope_depth + 1;
                        }
                        ScopeKind::Element if crossed_lambda && guard_depth == scope_depth => {
                            guard_depth += 1;
                        }
                        ScopeKind::Loop | ScopeKind::Normal | ScopeKind::Element => (),
                    }
                    scope_depth += 1;
                    scope = parent;
                }
            }
        }
    }

    /// Set the NL break flag on the outermost function boundary scope
    /// before the target loop scope.
    fn mark_nl_break(&self, mut depth: usize) {
        let mut scope = self;
        loop {
            scope = match scope {
                Scope::Base => unreachable!(),
                Scope::Class { parent, .. } => {
                    if depth == 0 {
                        unreachable!();
                    }
                    parent
                }
                Scope::Nested {
                    nl_break, parent, ..
                } => {
                    if depth == 0 {
                        nl_break.set(true);
                        break;
                    }
                    parent
                }
            };
            depth -= 1;
        }
    }

    fn mark_nl_continue(&self, mut depth: usize) {
        let mut scope = self;
        loop {
            scope = match scope {
                Scope::Base => unreachable!(),
                Scope::Class { parent, .. } => {
                    if depth == 0 {
                        unreachable!();
                    }
                    parent
                }
                Scope::Nested {
                    nl_continue,
                    parent,
                    ..
                } => {
                    if depth == 0 {
                        nl_continue.set(true);
                        break;
                    }
                    parent
                }
            };
            depth -= 1;
        }
    }

    fn mark_nl_return(&self, mut depth: usize, epoch: Epoch) -> usize {
        let mut scope = self;
        loop {
            scope = match scope {
                Scope::Base => unreachable!(),
                Scope::Class { parent, .. } => {
                    if depth == 0 {
                        return parent.insert_synthetic(epoch);
                    }
                    parent
                }
                Scope::Nested {
                    nl_return, parent, ..
                } => {
                    if depth == 0 {
                        if let Some(index) = nl_return.get() {
                            return index;
                        } else {
                            let index = scope.insert_synthetic(epoch);
                            nl_return.set(Some(index));
                            return index;
                        }
                    }
                    parent
                }
            };
            depth -= 1;
        }
    }

    /// Take and clear the NL flags. Returns (has_break, has_continue, has_return).
    fn take_nl_state(&self) -> (bool, bool, Option<usize>) {
        match self {
            Scope::Base => (false, false, None),
            Scope::Class { .. } => (false, false, None),
            Scope::Nested {
                nl_break,
                nl_continue,
                nl_return,
                ..
            } => {
                let b = nl_break.replace(false);
                let c = nl_continue.replace(false);
                let r = nl_return.replace(None);
                (b, c, r)
            }
        }
    }

    fn mark_captures_since(&self, epoch: Epoch) {
        match self {
            Scope::Base => (),
            Scope::Class { parent, .. } => parent.mark_captures_since(epoch),
            Scope::Nested {
                kind, vars, parent, ..
            } => {
                for cell in vars.iter() {
                    cell.update(|(mut var, e)| {
                        // Not necessary to update epoch; being marked captured is idempotent
                        if e > epoch {
                            var.flags.insert(VarFlags::CAPTURED);
                        }
                        (var, e)
                    })
                }
                if !matches!(kind, ScopeKind::Function | ScopeKind::Lambda) {
                    parent.mark_captures_since(epoch)
                }
            }
        }
    }

    fn lambda(&'s self, bad_nl: Option<Span>) -> Self {
        Self::Nested {
            kind: ScopeKind::Lambda,
            receiver: None,
            constructor: false,
            can_break: self.can_break().bad_nl(bad_nl),
            can_continue: self.can_continue().bad_nl(bad_nl),
            can_return: self.can_return().bad_nl(bad_nl),
            nl_break: Cell::new(false),
            nl_continue: Cell::new(false),
            nl_return: Cell::new(None),
            vars: MonoVec::new(),
            pattern_pending: Vec::new(),
            parent: self,
            index: FxHashMap::default(),
        }
    }

    fn insert_private_field(&mut self, name: String, sym: sym::Id) {
        match self {
            Scope::Class { class_private, .. } => {
                class_private.insert(name, sym);
            }
            _ => unreachable!("private field insert outside class scope"),
        }
    }

    /// Walk the scope chain to the nearest enclosing class scope and look up
    /// a private field by plain name. Returns `Some(private_sym)` if found.
    /// Always stops at the first class scope (never looks in parent classes).
    fn lookup_private_field(&self, name: &str) -> Option<sym::Id> {
        let mut scope = self;
        loop {
            match scope {
                Scope::Base => return None,
                Scope::Class { class_private, .. } => return class_private.get(name).copied(),
                Scope::Nested { parent, .. } => scope = parent,
            }
        }
    }

    /// Returns true if `name` is registered as a private field in the nearest class scope.
    fn is_private_field(&self, name: &str) -> bool {
        self.lookup_private_field(name).is_some()
    }

    fn insert(&mut self, sym: sym::Id, origin: Origin, epoch: Epoch, exported: bool) -> usize {
        self.insert_with_lookup(sym, sym, origin, epoch, exported, true)
    }

    /// Register a binding for a forward-reference pre-pass before its
    /// initializing statement (`def`/`class`) has actually been elaborated.
    /// A non-capturing use observed before [`Scope::mark_initialized`] is
    /// called for the same index is a hard error.
    fn insert_pending(
        &mut self,
        sym: sym::Id,
        origin: Origin,
        epoch: Epoch,
        exported: bool,
    ) -> usize {
        self.insert_with_lookup(sym, sym, origin, epoch, exported, false)
    }

    fn insert_with_lookup(
        &mut self,
        lookup_sym: sym::Id,
        sym: sym::Id,
        origin: Origin,
        epoch: Epoch,
        exported: bool,
        initialized: bool,
    ) -> usize {
        match self {
            Self::Base => panic!("Can't insert into base scope"),
            Self::Class { .. } => unreachable!("class scope is not lexical"),
            Self::Nested { vars, index, .. } => {
                let i = vars.len();
                let mut flags = VarFlags::empty();
                flags.set(VarFlags::EXPORTED, exported);
                flags.set(VarFlags::INITIALIZED, initialized);
                vars.push(Cell::new((
                    Var {
                        sym,
                        flags,
                        origin,
                        node: None,
                    },
                    epoch,
                )));
                index.insert(lookup_sym, i);
                i
            }
        }
    }

    fn insert_synthetic(&self, epoch: Epoch) -> usize {
        match self {
            Self::Base => panic!("Can't insert into base scope"),
            Self::Class { .. } => unreachable!("class scope is not lexical"),
            Self::Nested { vars, .. } => {
                let i = vars.len();
                vars.push(Cell::new((
                    Var {
                        sym: sym::Id::INVALID,
                        flags: VarFlags::USED | VarFlags::INITIALIZED,
                        origin: Origin::Synthetic,
                        node: None,
                    },
                    epoch,
                )));
                i
            }
        }
    }

    fn mark_pattern_binding(&mut self, index: usize) {
        let Self::Nested {
            vars,
            pattern_pending,
            ..
        } = self
        else {
            unreachable!("pattern bindings have a lexical destination scope")
        };
        vars[index].update(|(mut var, epoch)| {
            var.flags.insert(VarFlags::PATTERN_PENDING);
            (var, epoch)
        });
        pattern_pending.push(index);
    }

    /// Where the pattern being elaborated already bound `sym` in this scope, if
    /// it did
    fn pending_local(&self, sym: sym::Id) -> Option<Span> {
        let Self::Nested { vars, index, .. } = self else {
            return None;
        };
        let var = vars[*index.get(&sym)?].get().0;
        var.flags
            .contains(VarFlags::PATTERN_PENDING)
            .then(|| var.origin.name())
            .flatten()
    }

    /// The names visible in this scope, to restore after elaborating an
    /// alternative
    fn names(&self) -> FxHashMap<sym::Id, usize> {
        match self {
            Self::Nested { index, .. } => index.clone(),
            _ => unreachable!("pattern bindings have a lexical destination scope"),
        }
    }

    fn restore_names(&mut self, names: FxHashMap<sym::Id, usize>) {
        match self {
            Self::Nested { index, .. } => *index = names,
            _ => unreachable!("pattern bindings have a lexical destination scope"),
        }
    }

    /// Make `sym` name an existing variable
    fn rebind(&mut self, sym: sym::Id, var: usize) {
        match self {
            Self::Nested { index, .. } => {
                index.insert(sym, var);
            }
            _ => unreachable!("pattern bindings have a lexical destination scope"),
        }
    }

    fn finish_pattern(&mut self) {
        let Self::Nested {
            vars,
            pattern_pending,
            ..
        } = self
        else {
            return;
        };
        for index in pattern_pending.drain(..) {
            vars[index].update(|(mut var, epoch)| {
                var.flags.remove(VarFlags::PATTERN_PENDING);
                (var, epoch)
            });
        }
    }

    fn pending_pattern_binding(&self, res: Res) -> Option<Span> {
        match self {
            Self::Base => unreachable!(),
            Self::Class { parent, .. } => parent.pending_pattern_binding(res),
            Self::Nested { vars, parent, .. } => {
                if res.depth == 0 {
                    let var = vars[res.index].get().0;
                    var.flags
                        .contains(VarFlags::PATTERN_PENDING)
                        .then(|| var.origin.name())
                        .flatten()
                } else {
                    parent.pending_pattern_binding(Res {
                        depth: res.depth - 1,
                        ..res
                    })
                }
            }
        }
    }

    /// Mark a pending binding (see [`Scope::insert_pending`]) as initialized,
    /// once its statement has been fully elaborated.
    fn mark_initialized(&self, index: usize, epoch: Epoch) {
        match self {
            Self::Base => panic!("Can't mark vars in base scope"),
            Self::Class { .. } => unreachable!("class scope is not lexical"),
            Self::Nested { vars, .. } => {
                vars[index].update(|(mut var, _)| {
                    var.flags.insert(VarFlags::INITIALIZED);
                    (var, epoch)
                });
            }
        }
    }

    /// Mark a binding with `flags`, such as `CLASS` for a class's own, which
    /// cannot be reassigned
    fn mark(&self, index: usize, flags: VarFlags) {
        match self {
            Self::Base => panic!("Can't mark vars in base scope"),
            Self::Class { .. } => unreachable!("class scope is not lexical"),
            Self::Nested { vars, .. } => {
                vars[index].update(|(mut var, epoch)| {
                    var.flags.insert(flags);
                    (var, epoch)
                });
            }
        }
    }

    fn mark_local_used(&self, index: usize, epoch: Epoch) {
        match self {
            Self::Base => panic!("Can't mark vars in base scope"),
            Self::Class { .. } => unreachable!("class scope has no locals"),
            Self::Nested { vars, .. } => {
                vars[index].update(|(mut var, _)| {
                    var.flags.insert(VarFlags::USED);
                    (var, epoch)
                });
            }
        }
    }

    fn mark_local_exported(&self, index: usize, epoch: Epoch) {
        match self {
            Self::Base => panic!("Can't mark vars in base scope"),
            Self::Class { .. } => unreachable!("class scope is not lexical"),
            Self::Nested { vars, .. } => {
                vars[index].update(|(mut var, _)| {
                    var.flags.insert(VarFlags::EXPORTED);
                    (var, epoch)
                });
            }
        }
    }

    fn mark_exported(&self, res: Res, epoch: Epoch) {
        match self {
            Self::Base => unreachable!(),
            Self::Class { parent, .. } => parent.mark_exported(res, epoch),
            Self::Nested { parent, .. } if res.depth > 0 => parent.mark_exported(
                Res {
                    depth: res.depth - 1,
                    ..res
                },
                epoch,
            ),
            Self::Nested { .. } => self.mark_local_exported(res.index, epoch),
        }
    }

    fn resolve_inner(
        &self,
        id: sym::Id,
        capture: bool,
        epoch: Epoch,
    ) -> result::Result<Res, ResolveError> {
        match self {
            Scope::Base => Err(ResolveError::Unbound),
            Scope::Class { parent, .. } => parent.resolve_inner(id, capture, epoch),
            Scope::Nested {
                kind,
                parent,
                index,
                vars,
                ..
            } => {
                if let Some(&index) = index.get(&id) {
                    let (found, _) = vars[index].get();
                    if !capture && !found.flags.contains(VarFlags::INITIALIZED) {
                        return Err(ResolveError::UseBeforeInit(found.origin));
                    }
                    vars[index].update(|(var, _)| {
                        let mut var = var;
                        if capture {
                            var.flags.insert(VarFlags::CAPTURED);
                        }
                        var.flags.insert(VarFlags::USED);
                        (var, epoch)
                    });
                    return Ok(Res {
                        index,
                        depth: 0,
                        node: None,
                    });
                }
                let Res { index, depth, .. } = parent.resolve_inner(
                    id,
                    capture || matches!(kind, ScopeKind::Function | ScopeKind::Lambda),
                    epoch,
                )?;
                Ok(Res {
                    index,
                    depth: depth + 1,
                    node: None,
                })
            }
        }
    }

    fn origin(&self, res: Res) -> Origin {
        self.var(res).origin
    }

    fn var(&self, res: Res) -> Var {
        match self {
            Self::Base => unreachable!(),
            Self::Class { parent, .. } => parent.var(res),
            Self::Nested { vars, parent, .. } => {
                if res.depth == 0 {
                    vars[res.index].get().0
                } else {
                    parent.var(Res {
                        depth: res.depth - 1,
                        ..res
                    })
                }
            }
        }
    }

    fn is_read(&self, index: usize, depth: usize) -> bool {
        match self {
            Scope::Base => panic!("is_read on base scope"),
            Scope::Class { parent, .. } => parent.is_read(index, depth),
            Scope::Nested { vars, parent, .. } => {
                if depth == 0 {
                    vars[index].get().0.flags.contains(VarFlags::USED)
                } else {
                    parent.is_read(index, depth - 1)
                }
            }
        }
    }

    fn resolve(&self, id: sym::Id, epoch: Epoch) -> result::Result<Res, ResolveError> {
        self.resolve_inner(id, false, epoch)
    }

    /// Reuse the binding of a module that an earlier import, or the prelude,
    /// bound under `id` in this scope, as `import a.c` does after `import a.b`.
    /// Any other binding, such as a prelude item, is shadowed instead.
    fn promote(&self, id: sym::Id, origin: Origin, epoch: Epoch) -> Option<Res> {
        let Self::Nested { index, vars, .. } = self else {
            return None;
        };
        let &index = index.get(&id)?;
        let (var, _) = vars[index].get();
        if !matches!(var.origin, Origin::Import(_) | Origin::PreludeModule) {
            return None;
        }
        vars[index].update(|(mut var, _)| {
            var.flags.insert(VarFlags::USED);
            var.origin = origin;
            (var, epoch)
        });
        Some(Res {
            index,
            depth: 0,
            node: None,
        })
    }

    fn finish(self, resolver: &Elaborater, out: &mut Vec<Var>) {
        self.finish_inner(Some(resolver), out);
    }

    /// Drain the locals of a scope nothing runs in, such as the parameters of a
    /// type-only signature. Nothing can read them, so none is reported unused.
    fn finish_quiet(self, out: &mut Vec<Var>) {
        self.finish_inner(None, out);
    }

    fn finish_inner(self, resolver: Option<&Elaborater>, out: &mut Vec<Var>) {
        match self {
            Self::Nested {
                vars: ref locals, ..
            } => {
                for local in locals.iter() {
                    let (var, _) = local.get();
                    if let Some(resolver) = resolver
                        && let Some(span) = self.should_warn_unused(resolver, &var)
                    {
                        resolver.diags.push(UnusedVar(span));
                    }
                    out.push(var);
                }
            }
            _ => panic!("Can't drain locals from non-function scope"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Error;

pub(crate) type Result<T> = result::Result<T, Error>;

enum ResolveError {
    Unbound,
    UseBeforeInit(Origin),
}

impl<'a> Elaborater<'a> {
    // Bump epoch, returning *prior* value
    fn bump_epoch(&mut self) -> Epoch {
        let epoch = self.epoch;
        self.epoch += 1;
        epoch
    }

    fn module_name_first(module: &str) -> &str {
        if let Some((first, _)) = module.split_once(".") {
            first
        } else {
            module
        }
    }

    fn module_span_first(&self, module: Span) -> Span {
        let first = Self::module_name_first(self.file.str(module));
        Span {
            start: module.start,
            end: module.start + first.len() as u32,
        }
    }

    fn visit_ident(&mut self, scope: &mut Scope, node: &mut ast::Ident) -> Result<()> {
        let id = self
            .symtab
            .id(&self.bintab.id_str(self.file.str(node.span)));
        match scope.resolve(id, self.epoch) {
            Ok(res) => node.res = Some(res),
            Err(ResolveError::Unbound) => {
                node.res = None;
                // Handle error but leave a diagnostic and fail later
                self.fail = true;
                self.diags.push(Unbound(node.span));
            }
            Err(ResolveError::UseBeforeInit(decl_origin)) => {
                node.res = None;
                self.fail = true;
                self.diags.push(UseBeforeInit {
                    use_span: node.span,
                    decl_span: decl_origin.name(),
                });
            }
        }
        Ok(())
    }

    fn visit_array_elem(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut ArrayElem,
        is_arg: bool,
    ) -> Result<()> {
        match node {
            ArrayElem::Single(Single { expr, .. }) => {
                self.check_bareword_local(scope, expr);
                self.visit_expr(scope, expr, is_arg)
            }
            ArrayElem::Expand(Expand { expr, .. }) => self.visit_expr(scope, expr, is_arg),
            ArrayElem::If(node) => self.visit_elem_if(scope, node, is_arg, Self::visit_array_elem),
            ArrayElem::For(node) => {
                self.visit_elem_for(scope, node, is_arg, Self::visit_array_elem)
            }
            ArrayElem::Match(node) => {
                self.visit_elem_match(scope, node, is_arg, Self::visit_array_elem)
            }
        }
    }

    fn visit_dict_elem(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut DictElem,
        is_arg: bool,
    ) -> Result<()> {
        match node {
            DictElem::Single(Single { expr, .. }) | DictElem::Key(Key { expr, .. }) => {
                self.check_bareword_local(scope, expr);
                self.visit_expr(scope, expr, is_arg)
            }
            DictElem::Pair(Pair { key, value, .. }) => {
                self.visit_expr(scope, key, is_arg)?;
                self.check_bareword_local(scope, value);
                self.visit_expr(scope, value, is_arg)
            }
            DictElem::Expand(Expand { expr, .. }) => self.visit_expr(scope, expr, is_arg),
            DictElem::If(node) => self.visit_elem_if(scope, node, is_arg, Self::visit_dict_elem),
            DictElem::For(node) => self.visit_elem_for(scope, node, is_arg, Self::visit_dict_elem),
            DictElem::Match(node) => {
                self.visit_elem_match(scope, node, is_arg, Self::visit_dict_elem)
            }
        }
    }

    fn is_binary_operator_literal(literal_content: &str) -> bool {
        matches!(
            literal_content,
            "||" | "&&"
                | "|"
                | "^"
                | "&"
                | "<"
                | "<="
                | ">"
                | ">="
                | "=="
                | "!="
                | "+"
                | "-"
                | "*"
                | "/"
                | "//"
                | "%"
                | "<<"
                | ">>"
        )
    }

    /// Warn about a bareword spelled like a local in scope, which is a literal
    /// string rather than the variable. Quoting it says the string is meant.
    fn check_bareword_local(&self, scope: &Scope<'_>, expr: &Expr) {
        let Expr::Literal(span) = *expr else {
            return;
        };
        let Some(id) = self
            .bintab
            .get_str(self.file.str(span))
            .and_then(|id| self.symtab.get(&id))
        else {
            return;
        };
        if let Some(var) = scope.peek_variable(id) {
            self.diags.push(BarewordLocal {
                span,
                binding: var.origin.name(),
            });
        }
    }

    fn check_not_as_arg(&mut self, expr: &Expr) {
        let Expr::Concat {
            exprs,
            delim_span: None,
            ..
        } = expr
        else {
            return;
        };
        let Some(Expr::Literal(first)) = exprs.first() else {
            return;
        };
        let text = self.file.str(*first);
        let fix = if text == "!" && exprs.len() > 1 {
            // `!$x`, `!"x"`
            let operand = self.file.str(Span {
                start: first.end,
                end: expr.span().end,
            });
            if operand.starts_with('$') {
                NotFix::Dollar
            } else {
                NotFix::Parens
            }
        } else if text.starts_with("!(") {
            // `!(x)` lexes as a literal, since `(` doesn't end one
            if exprs.len() == 1 && text.ends_with(')') {
                NotFix::Parens
            } else {
                NotFix::None
            }
        } else {
            return;
        };
        self.diags.push(NotAsArg {
            span: expr.span(),
            operator_span: Span {
                start: first.start,
                end: first.start + 1,
            },
            fix,
        });
    }

    fn receiver_error(&mut self, scope: &Scope<'_>, span: Span, message: &'static str, init: bool) {
        self.diags.push(ReceiverAccess {
            span,
            receiver: scope.receiver(init),
            message,
        });
        self.fail = true;
    }

    fn visit_expr(&mut self, scope: &mut Scope<'_>, node: &mut Expr, is_arg: bool) -> Result<()> {
        match node {
            Expr::Ident(ident) => self.visit_ident(scope, ident),
            Expr::Group { expr, .. } | Expr::Cast { expr, .. } => {
                self.visit_expr(scope, expr, is_arg)
            }
            Expr::Unary { expr, .. } => self.visit_expr(scope, expr, is_arg),
            Expr::Binary { exprs, .. } => {
                self.visit_expr(scope, &mut exprs[0], is_arg)?;
                self.visit_expr(scope, &mut exprs[1], is_arg)
            }
            Expr::Logical { exprs, .. } => {
                for expr in exprs {
                    self.visit_expr(scope, expr, is_arg)?;
                }
                Ok(())
            }
            Expr::Range { exprs, .. } => {
                if let Some(start) = &mut exprs[0] {
                    self.visit_expr(scope, start, is_arg)?;
                }
                if let Some(end) = &mut exprs[1] {
                    self.visit_expr(scope, end, is_arg)?;
                }
                Ok(())
            }
            Expr::Lambda { func, do_span, .. } => {
                let span = do_span.unwrap_or_else(|| func.span());
                self.visit_lambda(scope, func, if is_arg { None } else { Some(span) })
            }
            Expr::Call { arg0, args, .. } => {
                let init_span = if let Expr::Get {
                    object,
                    field:
                        GetVariant::SpecialMethod {
                            method: ast::SpecialMethod::Init,
                            span,
                            ..
                        },
                    ..
                } = ungroup_mut(arg0)
                {
                    self.visit_expr(scope, object, is_arg)?;
                    Some(*span)
                } else {
                    self.visit_expr(scope, arg0, is_arg)?;
                    None
                };

                for arg in args.iter_mut() {
                    self.visit_cmd_arg(scope, arg)?;
                    if let Arg::Pos(Single { expr, .. }) | Arg::Key(Key { expr, .. }) = arg {
                        self.check_not_as_arg(expr);
                    }
                }

                if let Some(span) = init_span {
                    if scope.receiver(true).is_none() {
                        self.receiver_error(
                            scope,
                            span,
                            "`(init)` calls are only allowed in a constructor body",
                            true,
                        );
                    } else if !matches!(args.first(), Some(Arg::Pos(Single { expr, .. })) if scope.is_receiver(expr, true))
                    {
                        self.receiver_error(
                            scope,
                            args.first().map_or(span, Node::span),
                            "the first argument to `(init)` must be the constructor's receiver",
                            true,
                        );
                    }
                }

                if let Some(Arg::Pos(Single {
                    expr: Expr::Literal(span),
                    ..
                })) = args.first()
                    && args.len() >= 2
                {
                    let span = *span;
                    let content = self.file.str(span);
                    if Self::is_binary_operator_literal(content) {
                        self.diags.push(BinaryOpAsArg {
                            span: node.span(),
                            operator_span: span,
                        });
                    }
                } else if let Expr::Literal(_)
                | Expr::Int(_, _)
                | Expr::VerbatimInt(_, _)
                | Expr::F64(_, _)
                | Expr::VerbatimF64(_, _)
                | Expr::Bool(_, _)
                | Expr::Nil(_)
                | Expr::Sym(_)
                | Expr::Array { .. }
                | Expr::Dict { .. }
                | Expr::Tuple { .. }
                | Expr::Pack { .. }
                | Expr::Concat { .. }
                | Expr::FmtSeq { .. }
                | Expr::FmtParam { .. }
                | Expr::BinConcat { .. } = &**arg0
                {
                    self.diags.push(Uncallable {
                        expr_span: arg0.span(),
                        span: node.span(),
                    });
                }
                Ok(())
            }
            Expr::Get { object, field, .. } => {
                self.visit_expr(scope, object, is_arg)?;
                match field {
                    GetVariant::Private { span, res } => {
                        let name = self.file.str(*span);
                        if let Some(private_sym) = scope.lookup_private_field(name) {
                            *res = Some(private_sym);
                            if !scope.is_receiver(object, false) {
                                self.receiver_error(
                                    scope,
                                    object.span(),
                                    "private members require the enclosing class's receiver",
                                    false,
                                );
                            }
                        } else {
                            self.diags.push(NoPrivateField {
                                span: *span,
                                name: name.to_owned(),
                            });
                            self.fail = true;
                        }
                    }
                    GetVariant::Normal(span) => {
                        // Warn if this looks like accessing a private field on `self`
                        // without using the `.#field` syntax
                        let name = self.file.str(*span);
                        if scope.is_private_field(name) && scope.is_receiver(object, false) {
                            self.diags.push(PrivateFieldWithoutHash { span: *span });
                        }
                    }
                    GetVariant::SpecialMethod {
                        method: ast::SpecialMethod::Init,
                        span,
                        ..
                    } => {
                        self.receiver_error(
                            scope,
                            *span,
                            "`(init)` may only be used as a direct constructor call",
                            true,
                        );
                    }
                    GetVariant::SpecialMethod { .. } => {}
                }
                Ok(())
            }
            Expr::Index { exprs, .. } => {
                self.visit_expr(scope, &mut exprs[0], is_arg)?;
                self.visit_expr(scope, &mut exprs[1], is_arg)?;
                Ok(())
            }
            Expr::Array { elems, .. } | Expr::Tuple { elems, .. } => {
                for elem in elems.iter_mut() {
                    self.visit_array_elem(scope, elem, is_arg)?;
                }
                Ok(())
            }
            Expr::Dict { elems, .. } => {
                if DictElem::has_positional(elems) {
                    DictElem::each_item(elems, &mut |elem| {
                        if let DictElem::Pair(pair) = elem
                            && pair.sym_key().is_none()
                        {
                            self.fail = true;
                            self.diags.push(RecordKey {
                                span: pair.key.span(),
                            });
                        }
                    });
                }
                for elem in elems.iter_mut() {
                    self.visit_dict_elem(scope, elem, is_arg)?;
                }
                Ok(())
            }
            Expr::Pack { args, .. } => {
                for arg in args.iter_mut() {
                    match arg {
                        Arg::Pos(Single { expr, .. })
                        | Arg::Key(Key { expr, .. })
                        | Arg::Expand(Expand { expr, .. }) => {
                            self.visit_expr(scope, expr, is_arg)?
                        }
                        _ => self.visit_cmd_arg(scope, arg)?,
                    }
                }
                Ok(())
            }
            Expr::Concat { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.visit_expr(scope, expr, is_arg)?;
                }
                Ok(())
            }
            Expr::Fmt { value, spec, .. } => {
                self.visit_expr(scope, value, is_arg)?;
                for expr in [&mut spec.width, &mut spec.precision].into_iter().flatten() {
                    self.visit_expr(scope, expr, is_arg)?;
                }
                Ok(())
            }
            // A parameter's name is a symbol, not a reference to anything in
            // scope, so only the dynamic counts are resolved.
            Expr::FmtParam { spec, .. } => {
                for expr in [&mut spec.width, &mut spec.precision].into_iter().flatten() {
                    self.visit_expr(scope, expr, is_arg)?;
                }
                Ok(())
            }
            Expr::FmtSeq { exprs, .. } | Expr::BinConcat { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.visit_expr(scope, expr, is_arg)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn visit_lvalue(&mut self, scope: &mut Scope, node: &mut LValue) -> Result<()> {
        match node {
            LValue::Ident(id) => {
                self.visit_ident(scope, id)?;
                if let Some(res) = id.res {
                    let var = scope.var(res);
                    if var.flags.contains(VarFlags::CLASS) {
                        self.diags.push(ClassAssign {
                            span: id.span,
                            class: var.origin.name(),
                        });
                        self.fail = true;
                    }
                    match var.origin {
                        Origin::SelfParam(receiver) => {
                            self.diags.push(ReceiverAccess {
                                span: id.span,
                                receiver: Some(receiver),
                                message: "method receiver bindings cannot be reassigned",
                            });
                            self.fail = true;
                        }
                        // The REPL threads its environment through the
                        // prelude's items
                        Origin::PreludeItem { .. } if self.mode == Mode::Repl => {
                            scope.mark_exported(res, self.epoch);
                        }
                        Origin::Import(import) => {
                            self.diags.push(ImportAssign {
                                span: id.span,
                                import: Some(import),
                            });
                            self.fail = true;
                        }
                        Origin::PreludeItem { .. } | Origin::PreludeModule => {
                            self.diags.push(ImportAssign {
                                span: id.span,
                                import: None,
                            });
                            self.fail = true;
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            LValue::Field { object, field, .. } => {
                self.visit_expr(scope, object, false)?;
                // Warn if this looks like accessing a private field on `self`
                // without using the `.#field` syntax
                let name = self.file.str(*field);
                if scope.is_private_field(name) && scope.is_receiver(object, false) {
                    self.diags.push(PrivateFieldWithoutHash { span: *field });
                }
                Ok(())
            }
            LValue::PrivateField {
                object, field, res, ..
            } => {
                self.visit_expr(scope, object, false)?;
                let name = self.file.str(*field);
                if let Some(private_sym) = scope.lookup_private_field(name) {
                    *res = Some(private_sym);
                    if !scope.is_receiver(object, false) {
                        self.receiver_error(
                            scope,
                            object.span(),
                            "private members require the enclosing class's receiver",
                            false,
                        );
                    }
                } else {
                    self.diags.push(NoPrivateField {
                        span: *field,
                        name: name.to_owned(),
                    });
                    self.fail = true;
                }
                Ok(())
            }
            LValue::Index { exprs, .. } => {
                self.visit_expr(scope, &mut exprs[0], false)?;
                self.visit_expr(scope, &mut exprs[1], false)
            }
        }
    }

    fn visit_cmd_arg(&mut self, scope: &mut Scope<'_>, node: &mut Arg) -> Result<()> {
        match node {
            Arg::Pos(Single { expr, .. }) | Arg::Key(Key { expr, .. }) => {
                self.check_bareword_local(scope, expr);
                self.visit_expr(scope, expr, true)
            }
            Arg::DynamicKey(Pair { key, value, .. }) => {
                self.visit_expr(scope, key, true)?;
                self.visit_expr(scope, value, true)
            }
            Arg::Expand(Expand { expr, .. }) => self.visit_expr(scope, expr, true),
            Arg::If(node) => self.visit_elem_if(scope, node, false, |this, scope, elem, _| {
                this.visit_cmd_arg(scope, elem)
            }),
            Arg::For(node) => self.visit_elem_for(scope, node, false, |this, scope, elem, _| {
                this.visit_cmd_arg(scope, elem)
            }),
            Arg::Match(node) => {
                self.visit_elem_match(scope, node, false, |this, scope, elem, _| {
                    this.visit_cmd_arg(scope, elem)
                })
            }
        }
    }

    /// Whether `ident` is `_`, which a pattern may bind any number of times
    fn is_wildcard(&self, ident: &Ident) -> bool {
        self.file.str(ident.span) == "_"
    }

    /// Report a name the pattern being elaborated already bound
    fn check_duplicate_binding(&mut self, scope: &Scope<'_>, sym: sym::Id, ident: &Ident) {
        if !self.is_wildcard(ident)
            && let Some(previous) = scope.pending_local(sym)
        {
            self.fail = true;
            self.diags.push(DuplicatePatternBinding {
                duplicate: ident.span,
                previous,
            });
        }
    }

    fn bind_ident(
        &mut self,
        scope: &mut Scope<'_>,
        ident: &mut Ident,
        site: PatternSite,
    ) -> Result<()> {
        let id = self
            .symtab
            .id(&self.bintab.id_str(self.file.str(ident.span)));
        // Alternatives after the first bind the first's variables
        let wildcard = self.is_wildcard(ident);
        let shared = (!wildcard)
            .then(|| self.alts.iter().rposition(|frame| frame.current > 0))
            .flatten();
        // A shared variable was first bound by the first alternative, so look for
        // an earlier binding in this one
        match shared.and_then(|depth| self.alts[depth].seen.get(&id)) {
            Some(&previous) => {
                self.fail = true;
                self.diags.push(DuplicatePatternBinding {
                    duplicate: ident.span,
                    previous,
                });
            }
            None => self.check_duplicate_binding(scope, id, ident),
        }
        let index = match shared {
            Some(depth) => {
                let frame = &mut self.alts[depth];
                frame.seen.insert(id, ident.span);
                match frame.first.get(&id) {
                    Some(&(index, _)) => {
                        scope.rebind(id, index);
                        Some(index)
                    }
                    None => {
                        self.fail = true;
                        self.diags.push(AltNameMismatch {
                            name: self.file.str(ident.span).to_owned(),
                            alternative: frame.first_span,
                            binding: ident.span,
                        });
                        None
                    }
                }
            }
            None => None,
        };
        let export = site == PatternSite::Export;
        let index = index
            .unwrap_or_else(|| scope.insert(id, Origin::Source(ident.span), self.epoch, export));
        if !wildcard {
            let start = shared.map_or(0, |depth| depth + 1);
            for frame in &mut self.alts[start..] {
                frame.first.insert(id, (index, ident.span));
            }
        }
        scope.mark_pattern_binding(index);
        ident.res = Some(Res {
            index,
            depth: 0,
            node: None,
        });
        Ok(())
    }

    /// Elaborate alternatives, each in a lexical scope of its own whose names
    /// share the first alternative's variables
    fn visit_alternation(
        &mut self,
        scope: &mut Scope<'_>,
        alt: &mut Alternation,
        site: PatternSite,
    ) -> Result<()> {
        let names = scope.names();
        self.alts.push(AltFrame::default());
        let mut result = Ok(());
        for (current, pattern) in alt.alts.iter_mut().enumerate() {
            let frame = self.alts.last_mut().unwrap();
            frame.current = current;
            frame.seen.clear();
            scope.restore_names(names.clone());
            result = self.visit_pattern_inner(scope, pattern, site);
            if result.is_err() {
                break;
            }
            let frame = self.alts.last_mut().unwrap();
            if current == 0 {
                frame.first_span = pattern.span();
            } else {
                let mut missing: Vec<_> = frame
                    .first
                    .iter()
                    .filter(|(sym, _)| !frame.seen.contains_key(sym))
                    .map(|(_, &(_, binding))| binding)
                    .collect();
                missing.sort_by_key_dyn(&mut |span| span.start);
                for binding in missing {
                    self.fail = true;
                    self.diags.push(AltNameMismatch {
                        name: self.file.str(binding).to_owned(),
                        alternative: pattern.span(),
                        binding,
                    });
                }
            }
        }
        let frame = self.alts.pop().unwrap();
        // Later siblings see the names bound by every alternative
        scope.restore_names(names);
        for (sym, (index, _)) in frame.first {
            scope.rebind(sym, index);
        }
        result?;
        if alt.alts.iter().any(has_non_const_default) {
            alt.indicator = Some(scope.insert_synthetic(self.epoch));
        }
        Ok(())
    }

    fn visit_let(&mut self, scope: &mut Scope<'_>, node: &mut Let) -> Result<()> {
        if let Some(span) = node.pub_span
            && !scope.is_top_level()
            && !scope.is_class()
        {
            self.diags.push(InappropriatePub(span));
            self.fail = true;
        }

        self.visit_prim_stmt(scope, &mut node.rhs, true)?;
        if let Some((body, _)) = &mut node.else_branch {
            self.visit_block(scope, body)?;
        }

        // In a class body, let bindings are not inserted into the lexical index.
        // Private fields use their unique private sym; pub fields use the plain sym.
        if scope.is_class()
            && let Pattern::Ident(PatIdent { ident, .. }) = &mut node.bind
        {
            let name = self.file.str(ident.span);
            let sym = if node.pub_span.is_none() {
                scope
                    .lookup_private_field(name)
                    .expect("private sym should exist from pre-scan")
            } else {
                self.symtab.id(&self.bintab.id_str(name))
            };
            let origin = Origin::Source(ident.span);
            let lookup_sym = self.symtab.id(&self.bintab.id_str(name));
            let index = scope.insert_with_lookup(lookup_sym, sym, origin, self.epoch, true, true);
            ident.res = Some(Res {
                index,
                depth: 0,
                node: None,
            });
            return Ok(());
        }

        let site = if node.pub_span.is_some() {
            PatternSite::Export
        } else {
            PatternSite::Local
        };
        self.visit_pattern(scope, &mut node.bind, site)?;
        Ok(())
    }

    fn visit_bind(&mut self, scope: &mut Scope<'_>, node: &mut Bind) -> Result<()> {
        self.visit_expr(scope, &mut node.expr, false)?;
        if let Some((body, _)) = &mut node.else_branch {
            self.visit_block(scope, body)?;
        }
        self.visit_pattern(scope, &mut node.bind, PatternSite::Local)?;
        Ok(())
    }

    fn visit_param_non_const_default(
        &mut self,
        scope: &mut Scope<'_>,
        param: &mut PatItem,
    ) -> Result<()> {
        let default = match param {
            PatItem::Pos { default, .. }
            | PatItem::Key { default, .. }
            | PatItem::ConstKey { default, .. } => default,
            PatItem::Rest { .. } => return Ok(()),
        };
        if let Some(default) = default
            && default.fold.is_none()
        {
            self.visit_expr(scope, &mut default.expr, false)?;
        }
        Ok(())
    }

    fn visit_pattern(
        &mut self,
        scope: &mut Scope<'_>,
        pat: &mut Pattern,
        site: PatternSite,
    ) -> Result<()> {
        let result = self.visit_pattern_inner(scope, pat, site);
        scope.finish_pattern();
        result
    }

    fn visit_pattern_inner(
        &mut self,
        scope: &mut Scope<'_>,
        pat: &mut Pattern,
        site: PatternSite,
    ) -> Result<()> {
        match pat {
            Pattern::Constant { .. } => Ok(()),
            Pattern::TypeTest(test) => {
                self.visit_ident(scope, &mut test.class.ident)?;
                if let Some(res) = test.class.ident.res
                    && let Some(binding_span) = scope.pending_pattern_binding(res)
                {
                    self.fail = true;
                    self.diags.push(ClassFromSamePattern {
                        use_span: test.class.ident.span,
                        binding_span,
                    });
                }
                if site == PatternSite::Branch
                    && let Some(res) = &mut test.class.ident.res
                {
                    res.depth = res.depth.saturating_sub(1);
                }
                self.visit_pattern_inner(scope, &mut test.pattern, site)
            }
            Pattern::Ident(PatIdent { ident, default, .. }) => {
                if let Some(default) = default
                    && default.fold.is_none()
                {
                    self.visit_expr(scope, &mut default.expr, false)?;
                }
                self.bind_ident(scope, ident, site)
            }
            Pattern::Alt(alt) => self.visit_alternation(scope, alt, site),
            Pattern::Unpack(params) => {
                for param in params.iter_mut() {
                    self.visit_param_non_const_default(scope, param)?;
                    match param {
                        PatItem::Pos { bind, .. }
                        | PatItem::Key { bind, .. }
                        | PatItem::ConstKey { bind, .. } => match bind {
                            PatBind::Ident(ident) => self.bind_ident(scope, ident, site)?,
                            PatBind::Nested { pattern, .. } => {
                                self.visit_pattern_inner(scope, pattern, site)?
                            }
                        },
                        PatItem::Rest { ident, .. } => {
                            if let Some(ident) = ident {
                                self.bind_ident(scope, ident, site)?
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn visit_assign(&mut self, scope: &mut Scope<'_>, node: &mut Assign) -> Result<()> {
        self.visit_lvalue(scope, &mut node.lhs)?;

        self.visit_prim_stmt(scope, &mut node.rhs, true)
    }

    /// Inject the bindings of a destructuring pattern into `scope`.
    ///
    /// The bindings land at the front of the scope, which lowering relies on to
    /// resolve them positionally.
    fn bind_pattern(&mut self, scope: &mut Scope<'_>, pattern: &mut Pattern) -> Result<()> {
        self.visit_pattern(scope, pattern, PatternSite::Local)
    }

    /// Visit the body of an `if` or `while` branch, injecting the bindings of its
    /// conditional pattern, if any, before the body's own statements.
    ///
    /// The condition itself belongs to the enclosing scope and must already have
    /// been visited there: only the branch body can see the bindings.
    fn visit_branch_body(
        &mut self,
        scope: &mut Scope<'_>,
        bind: Option<&mut CondPattern>,
        body: &mut Block,
        is_loop: bool,
    ) -> Result<()> {
        let mut inner = if is_loop {
            scope.nested_loop()
        } else {
            scope.nested()
        };
        if let Some(bind) = bind {
            self.visit_pattern(&mut inner, &mut bind.pattern, PatternSite::Branch)?;
        }
        self.visit_block_inner(&mut inner, body)?;
        inner.finish(self, &mut body.vars);
        Ok(())
    }

    /// Elaborate an `if` in vertical-element layout, where each branch body is a
    /// list of arguments, array elements, or dict elements rather than a block.
    ///
    /// Structurally identical to [`Self::visit_if`]: each branch body gets a scope
    /// of its own so that a conditional pattern has somewhere to bind.  `visit_elem`
    /// is the caller's per-element visitor, and `is_arg` is threaded through to it.
    fn visit_elem_if<T>(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut If<ExprBody<T>>,
        is_arg: bool,
        visit_elem: fn(&mut Self, &mut Scope<'_>, &mut T, bool) -> Result<()>,
    ) -> Result<()> {
        self.visit_if_with(scope, node, |this, scope, bind, body| {
            this.visit_elem_branch_body(scope, bind, body, is_arg, visit_elem)
        })
    }

    /// Elaborate an `if` of either form: each condition, then each branch body
    /// with its conditional pattern, if any, through `visit_body`
    fn visit_if_with<B>(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut If<B>,
        mut visit_body: impl FnMut(
            &mut Self,
            &mut Scope<'_>,
            Option<&mut CondPattern>,
            &mut B,
        ) -> Result<()>,
    ) -> Result<()> {
        self.visit_expr(scope, &mut node.tbranch.expr, false)?;
        visit_body(
            self,
            scope,
            node.tbranch.bind.as_mut(),
            &mut node.tbranch.body,
        )?;
        for (elif_branch, _) in &mut node.elif_branches {
            self.visit_expr(scope, &mut elif_branch.expr, false)?;
            visit_body(
                self,
                scope,
                elif_branch.bind.as_mut(),
                &mut elif_branch.body,
            )?;
        }
        if let Some((else_body, _)) = &mut node.else_branch {
            visit_body(self, scope, None, else_body)?;
        }
        Ok(())
    }

    /// Elaborate a `for` in vertical-element layout, whose body is a list of
    /// arguments, array elements, or dict elements rather than a block
    fn visit_elem_for<T>(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut For<ExprBody<T>>,
        is_arg: bool,
        visit_elem: fn(&mut Self, &mut Scope<'_>, &mut T, bool) -> Result<()>,
    ) -> Result<()> {
        self.visit_for_head(scope, &mut node.expr, &mut node.iter)?;
        let mut scope = scope.nested_element();
        // Inject loop binds into inner scope
        self.bind_pattern(&mut scope, &mut node.bind)?;
        for elem in node.body.elems.iter_mut() {
            visit_elem(self, &mut scope, elem, is_arg)?;
        }
        scope.finish(self, &mut node.body.vars);
        Ok(())
    }

    /// Elaborate a `for`'s iteratee, and generate the synthetic, unnameable
    /// variable that holds its iterator
    fn visit_for_head(
        &mut self,
        scope: &mut Scope<'_>,
        expr: &mut Option<Expr>,
        iter: &mut Option<Res>,
    ) -> Result<()> {
        if let Some(expr) = expr {
            self.visit_expr(scope, expr, false)?;
        }
        let index = scope.insert_synthetic(self.epoch);
        *iter = Some(Res {
            index,
            depth: 0,
            node: None,
        });
        Ok(())
    }

    /// The vertical-element counterpart of [`Self::visit_branch_body`].
    fn visit_elem_branch_body<T>(
        &mut self,
        scope: &mut Scope<'_>,
        bind: Option<&mut CondPattern>,
        body: &mut ExprBody<T>,
        is_arg: bool,
        visit_elem: fn(&mut Self, &mut Scope<'_>, &mut T, bool) -> Result<()>,
    ) -> Result<()> {
        let mut inner = scope.nested_element();
        if let Some(bind) = bind {
            self.visit_pattern(&mut inner, &mut bind.pattern, PatternSite::Branch)?;
        }
        for elem in body.elems.iter_mut() {
            visit_elem(self, &mut inner, elem, is_arg)?;
        }
        inner.finish(self, &mut body.vars);
        Ok(())
    }

    fn visit_while(&mut self, scope: &mut Scope<'_>, node: &mut While) -> Result<()> {
        if node.bind.is_none() {
            let mut cond = &node.expr;
            while let Expr::Group {
                expr,
                delim: Some(GroupDelim::Paren(_)),
            } = cond
            {
                cond = expr;
            }
            if let Expr::Bool(true, _) = cond {
                self.diags.push(WhileTrue(Span {
                    start: node.while_span.start,
                    end: node.expr.span().end,
                }));
            }
        }
        self.visit_expr(scope, &mut node.expr, false)?;
        self.visit_branch_body(scope, node.bind.as_mut(), &mut node.body, true)
    }

    fn visit_loop(&mut self, scope: &mut Scope<'_>, node: &mut Loop) -> Result<()> {
        self.visit_branch_body(scope, None, &mut node.body, true)
    }

    fn visit_if(&mut self, scope: &mut Scope<'_>, node: &mut If<Block>) -> Result<()> {
        self.visit_if_with(scope, node, |this, scope, bind, body| {
            this.visit_branch_body(scope, bind, body, false)
        })
    }

    /// Elaborate a `match`, whose scrutinee is held in a synthetic variable so
    /// that each arm can test it.
    ///
    /// Each arm's body gets a scope of its own, into which its pattern binds, then
    /// its guard's pattern: the guard sees the arm's names, and the body both.
    fn visit_match(&mut self, scope: &mut Scope<'_>, node: &mut Match<Block>) -> Result<()> {
        self.visit_match_with(scope, node, false, |this, mut inner, body| {
            this.visit_block_inner(&mut inner, body)?;
            inner.finish(this, &mut body.vars);
            Ok(())
        })
    }

    /// Elaborate a `match` in vertical-element layout, as [`Self::visit_match`]
    /// does, where each body is a list of arguments, array elements, or dict
    /// elements. `visit_elem` and `is_arg` are as for [`Self::visit_elem_if`].
    fn visit_elem_match<T>(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut Match<ExprBody<T>>,
        is_arg: bool,
        visit_elem: fn(&mut Self, &mut Scope<'_>, &mut T, bool) -> Result<()>,
    ) -> Result<()> {
        self.visit_match_with(scope, node, true, |this, mut inner, body| {
            for elem in body.elems.iter_mut() {
                visit_elem(this, &mut inner, elem, is_arg)?;
            }
            inner.finish(this, &mut body.vars);
            Ok(())
        })
    }

    /// Elaborate a `match` of either form. Each body gets a scope nested in
    /// `scope`, an element scope if `element`, which `visit_body` visits the
    /// body in and finishes.
    fn visit_match_with<B>(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut Match<B>,
        element: bool,
        mut visit_body: impl FnMut(&mut Self, Scope<'_>, &mut B) -> Result<()>,
    ) -> Result<()> {
        self.visit_expr(scope, &mut node.scrutinee, false)?;
        node.var = Some(scope.insert_synthetic(self.epoch));

        for arm in &mut node.arms {
            let mut inner = if element {
                scope.nested_element()
            } else {
                scope.nested()
            };
            self.visit_pattern(&mut inner, &mut arm.pattern, PatternSite::Branch)?;
            if let Some(guard) = &mut arm.guard {
                self.visit_expr(&mut inner, &mut guard.expr, false)?;
                if let Some(bind) = &mut guard.bind {
                    self.bind_pattern(&mut inner, &mut bind.pattern)?;
                }
            }
            visit_body(self, inner, &mut arm.body)?;
        }

        Ok(())
    }

    /// Elaborate try, catch, and finally bodies as closures.
    fn visit_try(&mut self, scope: &mut Scope<'_>, node: &mut Try) -> Result<()> {
        // Visit body as a function scope (0-param closure)
        self.visit_lambda(scope, &mut node.body, None)?;

        // For each handler: visit class_expr in outer scope, then handler func as function scope
        for handler in &mut node.handlers {
            if let Some(class_expr) = &mut handler.class_expr {
                self.visit_expr(scope, class_expr, false)?;
            }
            self.visit_lambda(scope, &mut handler.func, None)?;
        }

        // Visit finally as function scope if present
        if let Some((finally_func, _)) = &mut node.finally {
            self.visit_lambda(scope, finally_func, None)?;
        }

        Ok(())
    }

    fn visit_import_pre(&mut self, scope: &mut Scope<'_>, import: &mut Import) -> Result<()> {
        let exported = import.pub_span.is_some();
        if let Some(span) = import.pub_span
            && !scope.is_top_level()
        {
            self.diags.push(InappropriatePub(span));
            self.fail = true;
        }
        for element in &mut import.elements {
            match element {
                ImportElement::ModuleAsIs {
                    module,
                    bind,
                    insert,
                    type_only,
                    ..
                } => {
                    if type_only.is_some() {
                        continue;
                    }
                    let id = self
                        .symtab
                        .id(&self.bintab.id_str(self.file.str(bind.span)));
                    let name = self.module_span_first(*module);
                    let node = Origin::Import(name);
                    if let Some(res) = scope.promote(id, node, self.epoch) {
                        // Reuse the binding and update its source provenance.
                        *insert = true;
                        bind.res = Some(res);
                        if exported {
                            scope.mark_local_exported(res.index, self.epoch);
                        }
                    } else {
                        let index = scope.insert(id, node, self.epoch, exported);
                        bind.res = Some(Res {
                            index,
                            depth: 0,
                            node: None,
                        });
                    }
                }
                ImportElement::ModuleRenamed {
                    bind, type_only, ..
                } => {
                    if type_only.is_some() {
                        continue;
                    }
                    let id = self
                        .symtab
                        .id(&self.bintab.id_str(self.file.str(bind.span)));
                    let node = Origin::Import(bind.span);
                    let index = scope.insert(id, node, self.epoch, exported);
                    bind.res = Some(Res {
                        index,
                        depth: 0,
                        node: None,
                    });
                }
                ImportElement::Items { items, .. } => {
                    for item in items.iter_mut() {
                        // Only types can name the item, so it binds no variable
                        if item.is_type_only() {
                            continue;
                        }
                        let bind = match item {
                            ImportItem::AsIs { bind, .. } | ImportItem::Renamed { bind, .. } => {
                                bind
                            }
                        };
                        let id = self
                            .symtab
                            .id(&self.bintab.id_str(self.file.str(bind.span)));
                        // An ordinary variable, which typing assigns the export at
                        // the import
                        let node = Origin::Source(bind.span);
                        let index = scope.insert(id, node, self.epoch, exported);
                        scope.mark(index, VarFlags::ITEM);
                        bind.res = Some(Res {
                            index,
                            depth: 0,
                            node: None,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn visit_import(&mut self, _scope: &mut Scope<'_>, _import: &mut Import) -> Result<()> {
        // Everything was actually done in _pre
        Ok(())
    }

    fn visit_for(&mut self, scope: &mut Scope<'_>, node: &mut For<Block>) -> Result<()> {
        self.visit_for_head(scope, &mut node.expr, &mut node.iter)?;
        {
            let mut scope = scope.nested_loop();
            // Inject loop binds into inner scope
            self.bind_pattern(&mut scope, &mut node.bind)?;
            self.visit_block_inner(&mut scope, &mut node.body)?;
            scope.finish(self, &mut node.body.vars);
        }
        Ok(())
    }

    fn visit_prim_stmt(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut PrimStmt,
        is_final: bool,
    ) -> Result<()> {
        match node {
            PrimStmt::Expr(cmd) => {
                // Check for side effects and emit warnings, but not in final position
                if !is_final {
                    match cmd.side_effect() {
                        SideEffect::None => {
                            self.diags.push(NoEffect { span: cmd.span() });
                        }
                        SideEffect::VarRef => {
                            self.diags.push(NoEffectVar {
                                span: cmd.span(),
                                expr_span: cmd.span(),
                            });
                        }
                        SideEffect::Unlikely => {
                            self.diags.push(NoApparentEffect {
                                span: cmd.span(),
                                expr_span: cmd.span(),
                            });
                        }
                        SideEffect::Likely => {}
                        SideEffect::Discarded => {
                            self.diags.push(DiscardedComputation {
                                span: cmd.span(),
                                expr_span: cmd.span(),
                            });
                        }
                    }
                }
                // Visit the expression first (this resolves variable references)
                self.visit_expr(scope, cmd, false)
            }
            PrimStmt::If(node) => self.visit_if(scope, node),
            PrimStmt::Match(node) => self.visit_match(scope, node),
            PrimStmt::Try(node) => self.visit_try(scope, node),
        }
    }

    fn visit_stmt(&mut self, scope: &mut Scope<'_>, node: &mut Stmt, is_final: bool) -> Result<()> {
        match node {
            Stmt::Assign(node) => self.visit_assign(scope, node),
            Stmt::Bind(node) => self.visit_bind(scope, node),
            Stmt::Break(span, nl) => self.visit_break(scope, *span, nl),
            Stmt::Class(class) => {
                let result = self.visit_class(scope, class);
                if result.is_ok()
                    && let Some(res) = class.ident.res
                {
                    scope.mark_initialized(res.index, self.epoch);
                }
                result
            }
            Stmt::Continue(span, nl) => self.visit_continue(scope, *span, nl),
            Stmt::Def(def) => {
                let result = self.visit_def(scope, def);
                if result.is_ok()
                    && let Some(res) = def.ident.res
                {
                    scope.mark_initialized(res.index, self.epoch);
                }
                result
            }
            Stmt::For(node) => self.visit_for(scope, node),
            Stmt::Import(import) => self.visit_import(scope, import),
            Stmt::Let(node) => self.visit_let(scope, node),
            Stmt::NlGuard(_) => unreachable!("NlGuard should not exist before resolve"),
            Stmt::Prim(prim) => self.visit_prim_stmt(scope, prim, is_final),
            Stmt::Return(ret) => self.visit_return(scope, ret),
            Stmt::Throw(node) => self.visit_expr(scope, &mut node.expr, false),
            Stmt::While(node) => self.visit_while(scope, node),
            Stmt::Loop(node) => self.visit_loop(scope, node),
            Stmt::TypeAlias(TypeAlias { pub_span, .. }) => {
                if let Some(span) = *pub_span
                    && !scope.is_top_level()
                {
                    self.diags.push(InappropriatePub(span));
                    self.fail = true;
                }
                Ok(())
            }
            Stmt::TypeFamily(family) => {
                if !scope.is_top_level() {
                    self.diags.push(NestedFamily(family.match_span));
                    self.fail = true;
                }
                Ok(())
            }
        }
    }

    fn visit_break(
        &mut self,
        scope: &mut Scope<'_>,
        span: Span,
        nl: &mut Option<NlInfo>,
    ) -> Result<()> {
        match scope.can_break() {
            CanBranch::No => {
                self.fail = true;
                self.diags.push(BadBreak(span));
            }
            CanBranch::BadNl(lambda) => {
                self.fail = true;
                self.diags.push(BadNl {
                    span,
                    lambda_span: lambda,
                });
            }
            CanBranch::Yes => {
                let depth = scope.nl_break_scope_depth();
                if depth > 0 {
                    *nl = Some(NlInfo {
                        scope_depth: depth,
                        indicator: 1,
                        ret_upvar: None,
                    });
                    scope.mark_nl_break(depth);
                }
            }
        }
        Ok(())
    }

    fn visit_continue(
        &mut self,
        scope: &mut Scope<'_>,
        span: Span,
        nl: &mut Option<NlInfo>,
    ) -> Result<()> {
        match scope.can_continue() {
            CanBranch::No => {
                self.fail = true;
                self.diags.push(BadContinue(span));
            }
            CanBranch::BadNl(lambda) => {
                self.fail = true;
                self.diags.push(BadNl {
                    span,
                    lambda_span: lambda,
                });
            }
            CanBranch::Yes => {
                let depth = scope.nl_break_scope_depth();
                if depth > 0 {
                    *nl = Some(NlInfo {
                        scope_depth: depth,
                        indicator: 2,
                        ret_upvar: None,
                    });
                    scope.mark_nl_continue(depth);
                }
            }
        }
        Ok(())
    }

    fn visit_return(
        &mut self,
        scope: &mut Scope<'_>,
        Return { expr, span, nl }: &mut Return,
    ) -> Result<()> {
        match scope.can_return() {
            CanBranch::No => {
                self.fail = true;
                self.diags.push(BadReturn {
                    span: *span,
                    repl: self.mode == Mode::Repl,
                });
            }
            CanBranch::BadNl(lambda) => {
                self.fail = true;
                self.diags.push(BadNl {
                    span: *span,
                    lambda_span: lambda,
                });
            }
            CanBranch::Yes => {
                let depth = scope.nl_return_scope_depth();
                if depth > 0 {
                    let index = scope.mark_nl_return(depth, self.epoch);
                    *nl = Some(NlInfo {
                        scope_depth: depth,
                        indicator: 3,
                        ret_upvar: Some(Res {
                            index,
                            depth,
                            node: None,
                        }),
                    });
                }
            }
        }
        if let Some(expr) = expr {
            self.visit_expr(scope, expr, false)?;
        }
        Ok(())
    }

    fn insert_class_method(&mut self, scope: &mut Scope<'_>, node: &mut Method) {
        node.private_sym = if node.pub_span.is_none() && node.special.is_none() {
            Some(
                scope
                    .lookup_private_field(self.file.str(node.name_span))
                    .expect("private sym should exist from pre-scan"),
            )
        } else {
            None
        };
    }

    fn visit_def(&mut self, scope: &mut Scope<'_>, def: &mut Def) -> Result<()> {
        // Check pub validity
        if let Some(span) = def.pub_span {
            if def.is_type_only() {
                self.diags.push(PubOverload(span));
                self.fail = true;
            } else if !scope.is_top_level() && !scope.is_class() {
                self.diags.push(InappropriatePub(span));
                self.fail = true;
            }
        }
        for decorator in &mut def.decorators {
            self.visit_expr(scope, &mut decorator.expr, false)?;
        }
        if def.is_type_only() {
            return self.visit_signature(scope, &mut def.func, false);
        }
        if !def.decorators.is_empty() {
            let res = def
                .ident
                .res
                .as_ref()
                .expect("decorated def should have an assigned binding");
            scope.mark_local_used(res.index, self.epoch);
        }
        if def.func.stub_span.is_some() {
            return self.visit_signature(scope, &mut def.func, false);
        }
        self.visit_function(scope, &mut def.func, None)
    }

    fn visit_method(&mut self, scope: &mut Scope<'_>, def: &mut Method) -> Result<()> {
        if def.at_span.is_some()
            && let Some(span) = def.pub_span
        {
            self.diags.push(PubOverload(span));
            self.fail = true;
        }
        for decorator in &mut def.decorators {
            self.visit_expr(scope, &mut decorator.expr, false)?;
        }
        // An overload has no decorators of its own, but its implementation's scope
        for decorator in def.decorators.iter().filter(|_| def.at_span.is_none()) {
            if let Some(member_scope) = self.member_scope(scope, decorator) {
                def.scope = member_scope;
            }
        }
        // A static method has no receiver, so it is elaborated as a plain function
        let is_static = def.scope == ast::MemberScope::Static;
        if def.type_only || def.func.stub_span.is_some() {
            return self.visit_signature(scope, &mut def.func, !is_static);
        }
        self.visit_function_context(
            scope,
            &mut def.func,
            None,
            (!is_static).then_some(matches!(def.special, Some(ast::SpecialMethod::Init))),
        )
    }

    /// Resolve a decorator to a member-scope annotation.
    ///
    /// Fields have no runtime decorator semantics, so `class` and `static` are
    /// consumed here instead. Requiring the canonical prelude binding — rather
    /// than any expression that happens to be spelled `class` — keeps the door
    /// open for giving field decorators real semantics later. A method keeps
    /// its decorators, but a static one is elaborated without a receiver.
    fn member_scope(
        &mut self,
        scope: &Scope<'_>,
        decorator: &ast::Decorator,
    ) -> Option<ast::MemberScope> {
        let ast::Expr::Ident(ident) = &decorator.expr else {
            return None;
        };
        let res = ident.res?;
        let Origin::PreludeItem { module, item } = scope.origin(res) else {
            return None;
        };
        if &self.bintab[module] != "std" {
            return None;
        }
        match &self.bintab[item] {
            "class" => Some(ast::MemberScope::Class),
            "static" => Some(ast::MemberScope::Static),
            _ => None,
        }
    }

    /// Whether a decorator is the canonical prelude `abstract`, `exhaustive`,
    /// `final`, `mixable` or `unsealed`, which return the class they are given, or is
    /// `unsealed` with module names, which makes a decorator that does.
    fn is_marking_decorator(&self, scope: &Scope<'_>, decorator: &ast::Decorator) -> bool {
        let (ident, args) = match &decorator.expr {
            ast::Expr::Ident(ident) => (ident, None),
            _ => match decorator.call() {
                Some((ident, args)) => (ident, Some(args)),
                None => return false,
            },
        };
        let Some(res) = ident.res else {
            return false;
        };
        let Origin::PreludeItem { module, item } = scope.origin(res) else {
            return false;
        };
        if &self.bintab[module] != "std" {
            return false;
        }
        match (&self.bintab[item], args) {
            ("abstract" | "exhaustive" | "final" | "mixable" | "unsealed", None) => true,
            ("unsealed", Some(args)) => {
                !args.is_empty() && args.iter().all(|arg| arg.literal_str(self.file).is_some())
            }
            _ => false,
        }
    }

    fn visit_field_decorators(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut ast::FieldDecl,
    ) -> Result<()> {
        let mut decorators = std::mem::take(&mut node.decorators);
        for decorator in &mut decorators {
            self.visit_expr(scope, &mut decorator.expr, false)?;
        }
        for decorator in &decorators {
            // Anchor on the field rather than the decorator: a comment may not sit
            // between a decorator and the declaration it applies to, and the field
            // is what the diagnostic is really about.
            let span = node.field_span;
            match self.member_scope(scope, decorator) {
                Some(scope) if node.scope == ast::MemberScope::Instance => node.scope = scope,
                Some(_) => self.diags.push(DuplicateMemberScope(span)),
                None => self.diags.push(UnsupportedFieldDecorator(span)),
            }
        }
        node.decorators = decorators;
        Ok(())
    }

    fn visit_field_decl(&mut self, scope: &mut Scope<'_>, node: &mut ast::FieldDecl) -> Result<()> {
        self.visit_field_decorators(scope, node)?;

        // A static field is evaluated once at class creation, so it needs no
        // thunk. Unwrap the one the parser built before resolving anything in it,
        // so the initializer resolves in the enclosing scope rather than a
        // function scope of its own.
        if node.scope == ast::MemberScope::Static
            && let ast::FieldInit::Thunk(func) = &mut node.init
            && let Some(ast::Stmt::Prim(ast::PrimStmt::Expr(expr))) = func.body.stmts.pop()
        {
            node.init = ast::FieldInit::Expr(expr);
        }

        match &mut node.init {
            ast::FieldInit::None => {}
            ast::FieldInit::Const(expr, _) | ast::FieldInit::Expr(expr) => {
                self.visit_expr(scope, expr, false)?
            }
            ast::FieldInit::Thunk(func) => self.visit_function(scope, func, None)?,
        }
        assert!(scope.is_class(), "class field outside class scope");
        for field in &mut node.fields {
            let name = self.file.str(field.ident.span);
            field.private_sym = if node.pub_span.is_none() {
                Some(
                    scope
                        .lookup_private_field(name)
                        .expect("private sym should exist from pre-scan"),
                )
            } else {
                None
            };
        }
        Ok(())
    }

    fn visit_body_pre(&mut self, scope: &mut Scope<'_>, block: &mut Block) -> Result<()> {
        for stmt in block.stmts.iter_mut() {
            match stmt {
                // Type-only declarations bind no variables
                Stmt::Def(node) if !node.is_type_only() => {
                    let ident_span = node.ident.span;
                    let sym = self
                        .symtab
                        .id(&self.bintab.id_str(self.file.str(ident_span)));
                    let exported = node.pub_span.is_some();
                    let origin = Origin::Source(ident_span);
                    let index = scope.insert_pending(sym, origin, self.epoch, exported);
                    scope.mark(index, VarFlags::ITEM);
                    node.ident.res = Some(Res {
                        index,
                        depth: 0,
                        node: None,
                    });
                }
                Stmt::Class(node) if !node.is_protocol() => {
                    let sym = self
                        .symtab
                        .id(&self.bintab.id_str(self.file.str(node.ident.span)));
                    let exported = node.pub_span.is_some();
                    let origin = Origin::Source(node.ident.span);
                    let index = scope.insert_pending(sym, origin, self.epoch, exported);
                    scope.mark(index, VarFlags::CLASS);
                    node.ident.res = Some(Res {
                        index,
                        depth: 0,
                        node: None,
                    });
                }
                Stmt::Import(import) => self.visit_import_pre(scope, import)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn visit_class_body_pre(
        &mut self,
        scope: &mut Scope<'_>,
        body: &mut ast::ClassBody,
    ) -> Result<()> {
        for member in body.members.iter_mut() {
            match member {
                ast::ClassMember::Field(node) if node.pub_span.is_none() => {
                    for field in &node.fields {
                        let name = self.file.str(field.ident.span).to_owned();
                        let private_sym = self.symtab.fresh(self.bintab.id_str(&name));
                        scope.insert_private_field(name, private_sym);
                    }
                }
                ast::ClassMember::Method(node)
                    if node.pub_span.is_none() && node.special.is_none() && !node.type_only =>
                {
                    let name = self.file.str(node.name_span).to_owned();
                    let private_sym = self.symtab.fresh(self.bintab.id_str(&name));
                    scope.insert_private_field(name, private_sym);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn visit_class_body(&mut self, scope: &mut Scope<'_>, body: &mut ast::ClassBody) -> Result<()> {
        self.visit_class_body_pre(scope, body)?;
        // An overload has its implementation's scope, which that implementation's
        // decorators give, so overloads are visited once they have
        let mut overloads = Vec::new();
        for (index, member) in body.members.iter_mut().enumerate() {
            self.bump_epoch();
            match member {
                ast::ClassMember::Field(field) => self.visit_field_decl(scope, field)?,
                ast::ClassMember::Method(def) if def.at_span.is_some() => overloads.push(index),
                ast::ClassMember::Method(def) => {
                    if !def.type_only {
                        self.insert_class_method(scope, def);
                    }
                    self.visit_method(scope, def)?;
                }
            }
        }
        for index in overloads {
            let ast::ClassMember::Method(overload) = &body.members[index] else {
                unreachable!("an overload is a method")
            };
            let key = (
                overload.special.is_some(),
                self.file.str(overload.name_span),
            );
            let matches_impl = |member: &ast::ClassMember| match member {
                ast::ClassMember::Method(def)
                    if def.at_span.is_none()
                        && (def.special.is_some(), self.file.str(def.name_span)) == key =>
                {
                    Some(def.scope)
                }
                _ => None,
            };
            let implementation = body.members[index + 1..]
                .iter()
                .find_map(matches_impl)
                .or_else(|| body.members[..index].iter().rev().find_map(matches_impl));
            let ast::ClassMember::Method(overload) = &mut body.members[index] else {
                unreachable!("an overload is a method")
            };
            // One without an implementation is diagnosed already
            overload.scope = implementation.unwrap_or(ast::MemberScope::Instance);
            self.bump_epoch();
            self.visit_method(scope, overload)?;
        }
        Ok(())
    }

    fn visit_class(&mut self, scope: &mut Scope<'_>, class: &mut Class) -> Result<()> {
        if !scope.is_top_level() {
            self.diags.push(NestedClass(class.class_span));
            self.fail = true;
            return Err(Error);
        }

        for decorator in &mut class.decorators {
            self.visit_expr(scope, &mut decorator.expr, false)?;
        }

        // Resolve superclass references BEFORE inserting the class name
        // (the class name should not be available in its own superclass references).
        // A type-only supertype is resolved only when documenting.
        for super_ref in class.super_refs.iter_mut().filter(|s| !s.type_only) {
            self.visit_ident(scope, &mut super_ref.ident)?;
        }

        if class.is_protocol() {
            // A protocol binds no variable; its members are only signatures
            let mut class_scope = scope.class(None);
            return self.visit_class_body(&mut class_scope, &mut class.body);
        }

        assert!(
            class.ident.res.is_some(),
            "class should already be registered during block pre-pass"
        );

        if !class.decorators.is_empty() {
            let res = class.ident.res.as_ref().unwrap();
            scope.mark_local_used(res.index, self.epoch);
        }

        // Visit the class body in a new class scope. A decorator's result
        // need not be the class, so a decorated class's binding grants no
        // private access, unless every decorator is `abstract`, `exhaustive`,
        // `final`, `mixable` or `unsealed`, which return their argument.
        {
            let binding = class
                .decorators
                .iter()
                .all(|decorator| self.is_marking_decorator(scope, decorator))
                .then_some(class.ident.span);
            let mut class_scope = scope.class(binding);

            self.visit_class_body(&mut class_scope, &mut class.body)?;
        }

        Ok(())
    }

    fn visit_block_inner(&mut self, scope: &mut Scope<'_>, node: &mut Block) -> Result<()> {
        self.visit_body_pre(scope, node)?;
        let mut unreach = false;
        let stmt_count = node.stmts.len();
        for (idx, stmt) in node.iter_mut().enumerate() {
            let epoch = self.bump_epoch();
            let is_final = idx == stmt_count - 1;
            self.visit_stmt(scope, stmt, is_final)?;
            // Check if any NL flags were set during the visit
            let (has_break, has_continue, has_return) = scope.take_nl_state();
            if has_break || has_continue || has_return.is_some() {
                scope.mark_captures_since(epoch);
                let span = stmt.span();
                let inner = std::mem::replace(stmt, Stmt::Break(span, None));
                *stmt = Stmt::NlGuard(NlGuard {
                    body: Box::new(inner),
                    span,
                    has_break,
                    has_continue,
                    has_return: has_return.map(|index| Res {
                        index,
                        depth: 0,
                        node: None,
                    }),
                });
            }
            if unreach {
                self.diags.push(Unreachable(stmt.span()));
                unreach = false;
            }
            if matches!(
                stmt,
                Stmt::Return(..) | Stmt::Throw(..) | Stmt::Continue(..) | Stmt::Break(..)
            ) {
                unreach = true;
            }
        }
        Ok(())
    }

    /// Elaborate a block that is a construct in its own right, such as an
    /// `else` body.
    fn visit_block(&mut self, scope: &mut Scope<'_>, node: &mut Block) -> Result<()> {
        let mut scope = scope.nested();
        self.visit_block_inner(&mut scope, node)?;
        scope.finish(self, &mut node.vars);
        Ok(())
    }

    /// Register parameters as variables of a function's scope. A non-constant default
    /// is visited before its parameter is inserted, so it can reference prior
    /// parameters but not the current or later ones.
    fn visit_params(
        &mut self,
        scope: &mut Scope<'_>,
        params: &mut [PatItem],
        is_class_method: bool,
    ) -> Result<()> {
        for (param_idx, param) in params.iter_mut().enumerate() {
            self.visit_param_non_const_default(scope, param)?;
            let ident = match param {
                PatItem::Pos { bind, .. }
                | PatItem::Key { bind, .. }
                | PatItem::ConstKey { bind, .. } => match bind {
                    PatBind::Ident(ident) => Some(ident),
                    PatBind::Nested { pattern, .. } => {
                        self.visit_pattern_inner(scope, pattern, PatternSite::Local)?;
                        None
                    }
                },
                PatItem::Rest { ident, .. } => ident.as_mut(),
            };
            let Some(ident) = ident else {
                continue;
            };
            let sym = self
                .symtab
                .id(&self.bintab.id_str(self.file.str(ident.span)));
            self.check_duplicate_binding(scope, sym, ident);
            let index = scope.insert(
                sym,
                if is_class_method && param_idx == 0 {
                    Origin::SelfParam(ident.span)
                } else {
                    Origin::Source(ident.span)
                },
                self.epoch,
                false,
            );
            scope.mark_pattern_binding(index);
            ident.res = Some(Res {
                index,
                depth: 0,
                node: None,
            });
        }
        scope.finish_pattern();
        Ok(())
    }

    /// Elaborate the signature of a type-only declaration, which has no body. Its
    /// parameters are bound as a function's would be, but nothing can read them.
    fn visit_signature(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut Function,
        is_class_method: bool,
    ) -> Result<()> {
        let mut scope = scope.function(true);
        self.visit_params(&mut scope, &mut node.params, is_class_method)?;
        scope.finish_quiet(&mut node.body.vars);
        Ok(())
    }

    fn visit_function(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut Function,
        prelude: Option<&mut [PreludeImport]>,
    ) -> Result<()> {
        self.visit_function_context(scope, node, prelude, None)
    }

    fn visit_function_context(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut Function,
        mut prelude: Option<&mut [PreludeImport]>,
        method: Option<bool>,
    ) -> Result<()> {
        let is_class_method = method.is_some();
        let mut scope = scope.function(matches!(self.mode, Mode::Script) || prelude.is_none());
        self.visit_params(&mut scope, &mut node.params, is_class_method)?;
        if let Scope::Nested {
            receiver,
            constructor,
            vars,
            ..
        } = &mut scope
        {
            if is_class_method {
                *receiver = vars.iter().find_map(|var| match var.get().0.origin {
                    Origin::SelfParam(span) => Some(span),
                    _ => None,
                });
            }
            *constructor = method == Some(true);
        }

        if let Some(prelude) = &mut prelude {
            for import in prelude.iter_mut() {
                match import {
                    PreludeImport::Items { module, items, .. } => {
                        for field in items.iter_mut().filter(|item| !item.type_only) {
                            let id = self.symtab.id(&self.bintab.id_str(&field.bind));
                            let origin = Origin::PreludeItem {
                                module: self.bintab.id_str(module),
                                item: self.bintab.id_str(&field.item),
                            };
                            let index = scope.insert(id, origin, self.epoch, false);
                            field.res = Some(Res {
                                index,
                                depth: 0,
                                node: None,
                            });
                        }
                    }
                    PreludeImport::ModuleAsIs {
                        module: _,
                        bind,
                        res,
                        insert,
                        ..
                    } => {
                        let id = self.symtab.id(&self.bintab.id_str(bind));
                        if let Ok(existing) = scope.resolve(id, self.epoch)
                            && existing.depth == 0
                        {
                            *insert = true;
                            *res = Some(existing);
                        } else {
                            let origin = Origin::PreludeModule;
                            let index = scope.insert(id, origin, self.epoch, false);
                            *res = Some(Res {
                                index,
                                depth: 0,
                                node: None,
                            });
                        }
                    }
                    PreludeImport::ModuleRenamed { bind, res, .. } => {
                        let id = self.symtab.id(&self.bintab.id_str(bind));
                        let origin = Origin::PreludeModule;
                        let index = scope.insert(id, origin, self.epoch, false);
                        *res = Some(Res {
                            index,
                            depth: 0,
                            node: None,
                        });
                    }
                }
            }
        }

        self.visit_block_inner(&mut scope, &mut node.body)?;

        if let Some(prelude) = &mut prelude {
            // Mark prelude imports that were never read, which lowering skips
            for import in prelude.iter_mut() {
                match import {
                    PreludeImport::Items { items, .. } => {
                        for item in items.iter_mut().filter(|item| !item.type_only) {
                            let res = item.res.as_ref().unwrap();
                            item.unused = !scope.is_read(res.index, res.depth);
                        }
                    }
                    PreludeImport::ModuleAsIs { res, unused, .. }
                    | PreludeImport::ModuleRenamed { res, unused, .. } => {
                        let res = res.as_ref().unwrap();
                        *unused = !scope.is_read(res.index, res.depth);
                    }
                }
            }
        }

        if prelude.is_some() && matches!(self.mode, Mode::Repl) {
            // Insert a binding for REPL variable (`_`)
            let id = self.symtab.id(&self.bintab.id_str("_"));
            let origin = Origin::Repl;
            let index = scope.insert(id, origin, self.epoch, false);
            node.body.repl = Some(Res {
                index,
                depth: 0,
                node: None,
            });
        }

        scope.finish(self, &mut node.body.vars);
        Ok(())
    }

    /// Elaborate a lambda body.
    fn visit_lambda(
        &mut self,
        scope: &mut Scope<'_>,
        node: &mut Function,
        badnl: Option<Span>,
    ) -> Result<()> {
        let mut scope = scope.lambda(badnl);
        for param in node.params.iter_mut() {
            self.visit_param_non_const_default(&mut scope, param)?;
            let ident = match param {
                PatItem::Pos { bind, .. }
                | PatItem::Key { bind, .. }
                | PatItem::ConstKey { bind, .. } => match bind {
                    PatBind::Ident(ident) => Some(ident),
                    PatBind::Nested { pattern, .. } => {
                        self.visit_pattern_inner(&mut scope, pattern, PatternSite::Local)?;
                        None
                    }
                },
                PatItem::Rest { ident, .. } => ident.as_mut(),
            };
            let Some(ident) = ident else {
                continue;
            };
            let sym = self
                .symtab
                .id(&self.bintab.id_str(self.file.str(ident.span)));
            let index = scope.insert(sym, Origin::Source(ident.span), self.epoch, false);
            scope.mark_pattern_binding(index);
            ident.res = Some(Res {
                index,
                depth: 0,
                node: None,
            });
        }
        scope.finish_pattern();
        self.visit_block_inner(&mut scope, &mut node.body)?;
        scope.finish(self, &mut node.body.vars);
        Ok(())
    }

    pub(crate) fn new(
        mode: Mode<'a>,
        file: &'a File<'a>,
        bintab: &'a BinTable,
        symtab: &'a sym::Table,
        diags: &'a Diags,
    ) -> Self {
        Elaborater {
            mode,
            file,
            bintab,
            symtab,
            diags,
            fail: false,
            epoch: 0,
            alts: Vec::new(),
        }
    }

    /// Elaborate the AST in place.
    ///
    /// Errors are recorded rather than returned; consult [`Elaborater::failed`].
    pub(crate) fn elaborate(&mut self, root: &mut Root, prelude: &mut [PreludeImport]) {
        if self
            .visit_function(&mut Scope::new(), &mut root.0, Some(prelude))
            .is_err()
        {
            self.fail = true;
        }
        if matches!(self.mode, Mode::Module { .. } | Mode::Repl) {
            // Mark all exports as captured if not already
            for var in root.0.body.vars.iter_mut() {
                // In REPL mode, export *all* top-level bindings that aren't prelude imports
                if self.mode == Mode::Repl && !var.is_prelude() && !var.is_synthetic() {
                    var.flags.insert(VarFlags::EXPORTED);
                }

                if var.flags.contains(VarFlags::EXPORTED) {
                    var.flags.insert(VarFlags::CAPTURED);
                }
            }
        }
    }

    /// Whether any error was recorded during elaboration
    pub(crate) fn failed(&self) -> bool {
        self.fail
    }
}

/// Whether a pattern has a default to evaluate after the whole pattern matches
fn has_non_const_default(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Constant { .. } => false,
        Pattern::Ident(PatIdent { default, .. }) => {
            default.as_ref().is_some_and(|default| default.fold.is_none())
        }
        Pattern::TypeTest(test) => has_non_const_default(&test.pattern),
        Pattern::Alt(alt) => alt.alts.iter().any(has_non_const_default),
        Pattern::Unpack(items) => items.iter().any(|item| match item {
            PatItem::Pos { bind, default, .. }
            | PatItem::Key { bind, default, .. }
            | PatItem::ConstKey { bind, default, .. } => {
                default.as_ref().is_some_and(|default| default.fold.is_none())
                    || matches!(bind, PatBind::Nested { pattern, .. } if has_non_const_default(pattern))
            }
            PatItem::Rest { .. } => false,
        }),
    }
}
