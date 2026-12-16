use std::{
    borrow::Cow,
    fmt::{self, Write},
};

use crate::{
    diag::{AnnotationKind, NoteKind, Severity},
    lex::Op,
    source::{Annotate, Diagnose, File, Note, Offset, Patch, Span},
};

pub(super) struct SyntaxDiag {
    pub(super) span: Span,
    pub(super) message: Cow<'static, str>,
}

impl SyntaxDiag {
    pub(super) fn new(span: Span, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}

impl Diagnose for SyntaxDiag {
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "{}", self.message)
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn span(&self) -> Span {
        self.span
    }
}

pub(super) struct InvalidLValue(pub(super) Span);

impl Diagnose for InvalidLValue {
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "expression isn't a valid assignment target")
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn span(&self) -> Span {
        self.0
    }
}

pub(super) struct InvalidCompactOp(pub(super) Op, pub(super) Span);

impl Diagnose for InvalidCompactOp {
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "operator not allowed in compact expressions: {}", self.0)
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn span(&self) -> Span {
        self.1
    }
}

#[derive(Copy, Clone)]
pub(super) struct ImplicitDelimitedConcat {
    pub(super) span: Span,
    pub(super) insert: Span,
}

impl Patch for ImplicitDelimitedConcat {
    fn span(&self) -> Span {
        Span {
            start: self.insert.start,
            end: self.insert.start,
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "insert `$` to concatenate text after the delimited expression"
        )
    }

    fn sub(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "$")
    }
}

impl Diagnose for ImplicitDelimitedConcat {
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "implicit concatenation not permitted after delimited expression"
        )
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn span(&self) -> Span {
        self.span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(*self) as Box<dyn Patch>].into_iter())
    }
}

/// A key, such as `other:` in `key: x other: y`, written later on the line of
/// a key item in a block that bin-packs. It is text in the key item's value,
/// though it reads like another key argument.
#[derive(Clone, Copy)]
pub(super) struct KeyInKeyItem(pub(super) Span);

impl Patch for KeyInKeyItem {
    fn span(&self) -> Span {
        self.0
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "quote it to keep it as text")
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "$\"{}\"", file.str(self.0))
    }
}

impl Diagnose for KeyInKeyItem {
    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` in a key item's value is text, not another key; put each key on its own line",
            file.str(self.0)
        )
    }

    fn severity(&self) -> Severity {
        Severity::Lint
    }

    fn span(&self) -> Span {
        self.0
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(*self) as Box<dyn Patch>].into_iter())
    }
}

pub(super) struct AmbigIndex(pub(super) Span, pub(super) Span);

enum AmbigIndexPatchKind {
    NoSpace,
    Parens,
}

struct AmbigIndexPatch(AmbigIndexPatchKind, Span, Span);

impl Patch for AmbigIndexPatch {
    fn span(&self) -> Span {
        match self.0 {
            AmbigIndexPatchKind::NoSpace => self.1 | self.2,
            AmbigIndexPatchKind::Parens => self.2,
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        match self.0 {
            AmbigIndexPatchKind::NoSpace => write!(w, "remove space"),
            AmbigIndexPatchKind::Parens => {
                write!(w, "wrap with parentheses to call with a singleton list")
            }
        }
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let index = file.str(self.2);
        match self.0 {
            AmbigIndexPatchKind::NoSpace => {
                let lhs = file.str(self.1);
                write!(w, "{lhs}{index}")
            }
            AmbigIndexPatchKind::Parens => write!(w, "({index})"),
        }
    }
}

impl Diagnose for AmbigIndex {
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "index separated by whitespace is misleading")
    }

    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn span(&self) -> Span {
        self.0 | self.1
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new(
            [
                Box::new(AmbigIndexPatch(
                    AmbigIndexPatchKind::NoSpace,
                    self.0,
                    self.1,
                )) as Box<dyn Patch>,
                Box::new(AmbigIndexPatch(AmbigIndexPatchKind::Parens, self.0, self.1)),
            ]
            .into_iter(),
        )
    }
}

/// A C-style call whose arguments are separated from the callee by whitespace,
/// such as `f (1, 2)`, which looks like a call with a tuple or `Pack`.
#[derive(Clone, Copy)]
pub(super) struct MisleadingCall {
    pub(super) callee_span: Span,
    pub(super) paren_span: Span,
    /// Whether the parentheses would make a `Pack` rather than a tuple
    pub(super) args: bool,
}

enum MisleadingCallPatchKind {
    NoSpace,
    Parens,
}

struct MisleadingCallPatch(MisleadingCallPatchKind, MisleadingCall);

impl Patch for MisleadingCallPatch {
    fn span(&self) -> Span {
        self.1.callee_span | self.1.paren_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        match self.0 {
            MisleadingCallPatchKind::NoSpace => write!(w, "remove space"),
            MisleadingCallPatchKind::Parens => {
                let kind = if self.1.args { "a `Pack`" } else { "a tuple" };
                write!(w, "wrap with parentheses to call with {kind}")
            }
        }
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let callee = file.str(self.1.callee_span);
        let args = file.str(self.1.paren_span);
        match self.0 {
            MisleadingCallPatchKind::NoSpace => write!(w, "{callee}{args}"),
            MisleadingCallPatchKind::Parens => write!(w, "{callee}({args})"),
        }
    }
}

impl Diagnose for MisleadingCall {
    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "call arguments separated by whitespace are misleading")
    }

    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn span(&self) -> Span {
        self.callee_span | self.paren_span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new(
            [
                Box::new(MisleadingCallPatch(MisleadingCallPatchKind::NoSpace, *self))
                    as Box<dyn Patch>,
                Box::new(MisleadingCallPatch(MisleadingCallPatchKind::Parens, *self)),
            ]
            .into_iter(),
        )
    }
}

pub(super) struct BadFloat(pub(super) Span);

impl Diagnose for BadFloat {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "invalid floating point constant: {}", file.str(self.0))
    }

    fn span(&self) -> Span {
        self.0
    }
}

pub(super) struct BadFmtParamName(pub(super) Span);

impl Diagnose for BadFmtParamName {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "parameter position must be a non-negative integer")
    }

    fn span(&self) -> Span {
        self.0
    }
}

pub(super) struct FmtParamOutsideSeq(pub(super) Span);

impl Diagnose for FmtParamOutsideSeq {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a parameter is only valid in a `t\"...\"` sequence, which keeps \
             its segments apart to fill in later"
        )
    }

    fn span(&self) -> Span {
        self.0
    }
}

#[derive(Copy, Clone)]
pub(super) struct MisleadingArg {
    pub(super) arg0_span: Span,
    pub(super) arg_span: Span,
    pub(super) patch_span: Span,
}

impl Patch for MisleadingArg {
    fn span(&self) -> Span {
        Span {
            start: self.patch_span.start,
            end: self.patch_span.start,
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "insert a space")
    }

    fn sub(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, " ")
    }
}

impl Annotate for MisleadingArg {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }

    fn span(&self) -> Span {
        self.arg0_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "expression is actually an argument to this function")
    }
}

impl Diagnose for MisleadingArg {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "juxtaposed argument is misleading")
    }

    fn span(&self) -> Span {
        self.arg_span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new([Box::new(*self) as Box<dyn Patch>].into_iter())
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new([Box::new(*self) as Box<dyn Annotate>].into_iter())
    }
}

/// A binary operator after a juxtaposed call, spaced so that its left operand
/// looks like the call's last argument rather than the call, as in `(f a..b)`
#[derive(Copy, Clone)]
pub(super) struct MisleadingOp {
    pub(super) call_span: Span,
    /// Where the last argument's expression starts, if wrapping it in
    /// parentheses keeps the argument valid
    pub(super) wrap_start: Option<Offset>,
    pub(super) op_span: Span,
    pub(super) rhs_span: Option<Span>,
    /// The end of the tightly spaced operator chain
    pub(super) end: Offset,
}

#[derive(Copy, Clone)]
enum MisleadingOpPatchKind {
    Parens,
    Space,
}

struct MisleadingOpPatch(MisleadingOpPatchKind, MisleadingOp);

impl Patch for MisleadingOpPatch {
    fn span(&self) -> Span {
        let diag = &self.1;
        match self.0 {
            MisleadingOpPatchKind::Parens => Span {
                start: diag.wrap_start.unwrap(),
                end: diag.end,
            },
            MisleadingOpPatchKind::Space => Span {
                start: diag.call_span.end,
                end: diag.rhs_span.map_or(diag.op_span.end, |rhs| rhs.start),
            },
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        match self.0 {
            MisleadingOpPatchKind::Parens => write!(w, "wrap the argument in parentheses"),
            MisleadingOpPatchKind::Space => write!(w, "space the operator"),
        }
    }

    fn sub(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let diag = &self.1;
        match self.0 {
            MisleadingOpPatchKind::Parens => write!(w, "({})", file.str(self.span())),
            MisleadingOpPatchKind::Space => {
                let op = file.str(diag.op_span);
                if diag.rhs_span.is_some() {
                    write!(w, " {op} ")
                } else {
                    write!(w, " {op}")
                }
            }
        }
    }
}

impl Annotate for MisleadingOp {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }

    fn span(&self) -> Span {
        self.call_span
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "the operator applies to the result of this call")
    }
}

impl Diagnose for MisleadingOp {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "operator spacing is misleading")
    }

    fn span(&self) -> Span {
        self.op_span
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        let parens = self
            .wrap_start
            .map(|_| Box::new(MisleadingOpPatch(MisleadingOpPatchKind::Parens, *self)) as _);
        let space = Box::new(MisleadingOpPatch(MisleadingOpPatchKind::Space, *self)) as _;
        Box::new(parens.into_iter().chain([space]))
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new([Box::new(*self) as Box<dyn Annotate>].into_iter())
    }
}

pub(super) struct NonConstExpr(pub(super) Span);

impl Diagnose for NonConstExpr {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "expression is not a constant")
    }
}

pub(super) struct InvalidConstType(pub(super) Span);

impl Diagnose for InvalidConstType {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a constant type must be a symbol, string, integer, boolean, or `nil`"
        )
    }
}

pub(super) struct QuantifiedNonFunction(pub(super) Span);

impl Diagnose for QuantifiedNonFunction {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "binders must be followed by a function signature")
    }
}

pub(super) struct OptionalQuant(pub(super) Span);

impl Diagnose for OptionalQuant {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "an item cannot be both optional and repeated")
    }
}

pub(super) struct ExtraQuant(pub(super) Span);

impl Diagnose for ExtraQuant {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "an item takes at most one quantifier")
    }
}

pub(super) struct QuantifiedInclusion(pub(super) Span);

impl Diagnose for QuantifiedInclusion {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`...` cannot be quantified")
    }
}

pub(super) struct KeyedStarStar(pub(super) Span);

impl Diagnose for KeyedStarStar {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a repeated keyed item is written with `*`, not `**`")
    }
}

pub(super) struct KeyedInclusion(pub(super) Span);

impl Diagnose for KeyedInclusion {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a keyed item cannot be included")
    }
}

pub(super) struct ImplicitWithoutArrow(pub(super) Span);

impl Diagnose for ImplicitWithoutArrow {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a parameter list with an implicit parameter must be followed by `->`"
        )
    }
}

/// Brackets where a type is expected, as in `[Int]`
#[derive(Clone)]
pub(super) struct BracketType {
    pub(super) span: Span,
    /// The lone element type written within, if any
    pub(super) elem: Option<Span>,
}

impl Diagnose for BracketType {
    fn span(&self) -> Span {
        self.span
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "expected a type, found `[`")
    }

    fn notes(&self) -> Box<dyn Iterator<Item = Box<dyn Note>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Note>].into_iter())
    }
}

impl Note for BracketType {
    fn kind(&self) -> NoteKind {
        NoteKind::Help
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let elem = self.elem.map_or("T", |elem| file.str(elem));
        write!(w, "for an array type, write `Array[{elem}]`")
    }
}

pub(super) struct RequiredAfterOptional(pub(super) Span);

impl Diagnose for RequiredAfterOptional {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "required positional items must precede any optional positional items"
        )
    }
}

/// A binding under `?` without a default, which an absent item leaves nothing
/// to bind
pub(super) struct OptionalNeedsDefault(pub(super) Span);

impl Diagnose for OptionalNeedsDefault {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "binding `{}` under `?` needs a default",
            file.str(self.0)
        )
    }
}

/// `?` before an item that binds a name, which a default already makes optional
pub(super) struct OptionalName(pub(super) Span);

impl Diagnose for OptionalName {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`?` only precedes a sub-pattern; give `{}` a default instead",
            file.str(self.0)
        )
    }
}

pub(super) struct OptionalNamedRest(pub(super) Span);

impl Diagnose for OptionalNamedRest {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a rest under `?` cannot bind a name")
    }
}

pub(super) struct ImplicitInPattern(pub(super) Span);

impl Diagnose for ImplicitInPattern {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a pattern cannot have an implicit parameter")
    }
}

pub(super) struct ImplicitInSchema(pub(super) Span);

impl Diagnose for ImplicitInSchema {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a schema cannot have an implicit parameter")
    }
}

pub(super) struct DuplicateImplicit(pub(super) Span);

impl Diagnose for DuplicateImplicit {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "duplicate implicit parameter")
    }
}

pub(super) struct QuantifiedImplicit(pub(super) Span);

impl Diagnose for QuantifiedImplicit {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "an implicit parameter cannot be quantified")
    }
}

pub(super) struct RestMustBeTrailing(pub(super) Span);

impl Diagnose for RestMustBeTrailing {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "rest item must be trailing")
    }
}

#[derive(Clone)]
pub(super) struct MisleadingDollar(pub(super) Span);

impl Diagnose for MisleadingDollar {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "misleading `$`")
    }

    fn notes(&self) -> Box<dyn Iterator<Item = Box<dyn Note>>> {
        Box::new([Box::new(self.clone()) as Box<dyn Note>].into_iter())
    }

    fn patches(&self) -> Box<dyn Iterator<Item = Box<dyn Patch>>> {
        Box::new(
            [
                Box::new(MisleadingDollarPatch::Remove(self.0)) as Box<dyn Patch>,
                Box::new(MisleadingDollarPatch::Insert(Span {
                    start: self.0.end,
                    end: self.0.end,
                })),
            ]
            .into_iter(),
        )
    }
}

impl Note for MisleadingDollar {
    fn kind(&self) -> NoteKind {
        NoteKind::Info
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`$` is always a low-precedence call in full expression contexts"
        )
    }
}

enum MisleadingDollarPatch {
    Remove(Span),
    Insert(Span),
}

impl Patch for MisleadingDollarPatch {
    fn span(&self) -> Span {
        match self {
            MisleadingDollarPatch::Remove(span) | MisleadingDollarPatch::Insert(span) => *span,
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        match self {
            MisleadingDollarPatch::Remove(_) => write!(w, "remove the `$`"),
            MisleadingDollarPatch::Insert(_) => write!(w, "insert a space"),
        }
    }

    fn sub(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        match self {
            MisleadingDollarPatch::Remove(_) => Ok(()),
            MisleadingDollarPatch::Insert(_) => write!(w, " "),
        }
    }
}

pub(super) struct SpecialMethodOutsideClass(pub(super) Span);

impl Diagnose for SpecialMethodOutsideClass {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "special methods are only valid in a class body")
    }
}

/// `@` on a protocol's supertype, which is type-only already
pub(super) struct RedundantTypeOnly(pub(super) Span);

impl Diagnose for RedundantTypeOnly {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a protocol's supertypes are already checker-only")
    }
}

pub(super) struct ProtocolFieldDefault(pub(super) Span);

impl Diagnose for ProtocolFieldDefault {
    fn span(&self) -> Span {
        self.0
    }

    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a protocol field has no default")
    }
}
