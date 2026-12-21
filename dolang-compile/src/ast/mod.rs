#[cfg(feature = "debug")]
pub(crate) mod dot;

pub(crate) mod ty;
pub(crate) mod visit;

pub(crate) use self::ty::{
    Annot, Binder, BinderDefault, BinderKind, Binders, Implicit, Implicits, NameMut, NameRef,
    RetType, TypeEntry, TypeExpr, TypeKey, TypeParam, TypeParamKind, TypeQuant, TypeRes,
    implicit_tys_mut, implicits,
};

use std::{
    collections::VecDeque,
    fmt::Debug,
    ops::{ControlFlow, Deref},
};

use crate::{
    RestKind,
    ast::visit::{Node, NodeKind, Token, Visit},
    doc,
    source::File,
    typeck::settings::Override,
};

use super::{lex::Op, source::Span, sym};

/// Context in which a token appears
#[derive(Copy, Clone, Debug, Default)]
pub enum Context {
    #[default]
    None,
    Call,
}

bitflags::bitflags! {
    /// What elaboration has learned about a binding
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct VarFlags: u8 {
        /// Captured by a closure
        const CAPTURED = 1 << 0;
        /// Exported from its module
        const EXPORTED = 1 << 1;
        /// Read somewhere
        const USED = 1 << 2;
        /// The binding's initializing statement has run. Clear only for
        /// bindings pre-registered by a block's forward-reference pre-pass
        /// (`def`/`class`) before their statement is actually elaborated. A
        /// non-capturing use (one that does not cross a function/lambda scope
        /// boundary on its way to the binding) while this is clear observes an
        /// uninitialized local at runtime, so it is a hard error rather than
        /// silently emitted.
        const INITIALIZED = 1 << 3;
        /// Still being bound by a pattern; unavailable as a runtime class test
        const PATTERN_PENDING = 1 << 4;
        /// Named by a type. Set by type resolution, when documenting or
        /// checking, and never read by lowering.
        const TYPE_USED = 1 << 5;
        /// Bound by a `class` statement, so it cannot be reassigned
        const CLASS = 1 << 6;
        /// Bound by a `def` statement or an imported item
        const ITEM = 1 << 7;
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Var {
    // Symbol for identifier (and export key)
    pub(crate) sym: sym::Id,
    pub(crate) flags: VarFlags,
    // Compile-time provenance of the binding.
    pub(crate) origin: Origin,
    // Filled only by document indexing; references use (index, depth) to find it.
    pub(crate) node: Option<doc::Id>,
}

/// Metadata needed by elaboration and lowering, independent of document indexing.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Origin {
    Source(Span),
    SelfParam(Span),
    /// A module bound by an `import` element, which can't be reassigned
    Import(Span),
    PreludeModule,
    PreludeItem {
        module: dolang_util::intern::StrId,
        item: dolang_util::intern::StrId,
    },
    Synthetic,
    Repl,
}

impl Origin {
    pub(crate) fn name(self) -> Option<Span> {
        match self {
            Self::Source(span) | Self::SelfParam(span) | Self::Import(span) => Some(span),
            _ => None,
        }
    }
}

impl Var {
    pub(crate) fn is_emitted(&self) -> bool {
        !self.is_prelude() || self.flags.intersects(VarFlags::USED | VarFlags::EXPORTED)
    }
    pub(crate) fn is_prelude(&self) -> bool {
        matches!(
            self.origin,
            Origin::PreludeModule | Origin::PreludeItem { .. }
        )
    }
    pub(crate) fn is_synthetic(&self) -> bool {
        matches!(self.origin, Origin::Synthetic)
    }
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct Res {
    pub(crate) index: usize,
    pub(crate) depth: usize,
    pub(crate) node: Option<doc::Id>,
}

/// Information for a non-local jump (break/continue/return across closure boundary)
#[derive(Debug)]
pub(crate) struct NlInfo {
    /// Number of scope levels to traverse (converted to upvar depth during lowering)
    pub(crate) scope_depth: usize,
    /// Indicator: 1=break, 2=continue, 3=return
    pub(crate) indicator: u8,
    /// For non-local return: resolution of the synthetic upvar for the return value
    pub(crate) ret_upvar: Option<Res>,
}

pub(crate) struct Ident {
    pub(crate) span: Span,
    pub(crate) res: Option<Res>,
}

impl Ident {
    pub(crate) fn new(span: Span) -> Self {
        Self { span, res: None }
    }
}

impl Node for Ident {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(
            Token::Variable,
            self.span,
            self.res.as_ref().and_then(|r| r.node),
        )
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Ident
    }
}

#[derive(Debug)]
pub(crate) struct ExprBody<T> {
    pub(crate) elems: Vec<T>,
    pub(crate) vars: Vec<Var>,
}

impl<T> ExprBody<T> {
    pub(crate) fn map<R>(self, f: &mut impl FnMut(T) -> R) -> ExprBody<R> {
        ExprBody {
            elems: self.elems.into_iter().map(f).collect(),
            vars: self.vars,
        }
    }
}

/// A body of either form, with the variables its scope declares
pub(crate) trait Body: Node {
    fn vars(&self) -> &[Var];
}

impl<T: Node> Body for ExprBody<T> {
    fn vars(&self) -> &[Var] {
        &self.vars
    }
}

impl Body for Block {
    fn vars(&self) -> &[Var] {
        &self.vars
    }
}

impl<T: Node> Node for ExprBody<T> {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.elems.accept(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Body
    }
}

pub(crate) struct For<T> {
    pub(crate) bind: Pattern,
    pub(crate) expr: Option<Expr>,
    pub(crate) body: T,
    pub(crate) iter: Option<Res>,
    pub(crate) for_span: Span,
    pub(crate) equal_span: Option<Span>,
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
}

impl<T> For<T> {
    pub(crate) fn map<R>(self, f: &mut impl FnMut(T) -> R) -> For<R> {
        For {
            body: f(self.body),
            expr: self.expr,
            iter: self.iter,
            for_span: self.for_span,
            equal_span: self.equal_span,
            arrow_span: self.arrow_span,
            bind: self.bind,
        }
    }
}

impl<T: Node> Node for For<T> {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.for_span, None)?;
        visit.node(&self.bind)?;
        if let Some(expr) = &self.expr {
            if let Some(equal_span) = &self.equal_span {
                visit.token(Token::Operator, *equal_span, None)?;
            }
            visit.node(expr)?;
        }
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        self.body.trans(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::For
    }
}

/// Which surface form introduced a conditional pattern bind.
///
/// The two forms bind identically; they differ only in where the pattern sits
/// relative to the scrutinee, which matters for traversal order.
pub(crate) enum CondPatternKind {
    /// `if let PATTERN = SCRUTINEE`
    Let { equal_span: Span },
    /// `if bind SCRUTINEE`, with the pattern laid out vertically and the body
    /// introduced by `do`, or `if bind SCRUTINEE => PATTERN` with the pattern
    /// on the header line after `arrow_span`. A `=>` can take the place of
    /// `do`, and then the branch or arm records it.
    Bind {
        arrow_span: Option<Span>,
        do_span: Option<Span>,
    },
}

/// A pattern matched against the condition of an `if` or `while`, binding its
/// parts in the branch body on success and taking the failure edge otherwise.
pub(crate) struct CondPattern {
    /// Span of the `let` or `bind` keyword
    pub(crate) keyword_span: Span,
    pub(crate) kind: CondPatternKind,
    pub(crate) pattern: Pattern,
}

/// Visit the condition of an `if` or `while` together with its pattern bind, if
/// any, in source order.  The two bind forms put the pattern on opposite sides of
/// the scrutinee, so the order cannot be fixed by the caller.
fn accept_cond<'a, V: Visit>(
    bind: Option<&'a CondPattern>,
    cond: &'a Expr,
    visit: &'a mut V,
) -> ControlFlow<V::Break> {
    let Some(bind) = bind else {
        return visit.node(cond);
    };
    visit.token(Token::Keyword, bind.keyword_span, None)?;
    match bind.kind {
        CondPatternKind::Let { equal_span } => {
            visit.node(&bind.pattern)?;
            visit.token(Token::Operator, equal_span, None)?;
            visit.node(cond)
        }
        CondPatternKind::Bind {
            arrow_span,
            do_span,
        } => {
            visit.node(cond)?;
            if let Some(arrow_span) = arrow_span {
                visit.token(Token::Operator, arrow_span, None)?;
            }
            visit.node(&bind.pattern)?;
            match do_span {
                Some(do_span) => visit.token(Token::Keyword, do_span, None),
                None => ControlFlow::Continue(()),
            }
        }
    }
}

pub(crate) struct IfBranch<T> {
    pub(crate) span: Span,
    pub(crate) expr: Expr,
    /// Conditional pattern bind, for `if let` / `if bind`
    pub(crate) bind: Option<CondPattern>,
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
    pub(crate) body: T,
}

impl<T> IfBranch<T> {
    pub(crate) fn map<R>(self, f: &mut impl FnMut(T) -> R) -> IfBranch<R> {
        IfBranch {
            body: f(self.body),
            span: self.span,
            expr: self.expr,
            bind: self.bind,
            arrow_span: self.arrow_span,
        }
    }
}

pub(crate) struct If<T> {
    pub(crate) tbranch: IfBranch<T>,
    pub(crate) elif_branches: Vec<(IfBranch<T>, Span)>,
    pub(crate) else_branch: Option<(T, Span)>,
}

impl<T> If<T> {
    pub(crate) fn map<R>(self, f: &mut impl FnMut(T) -> R) -> If<R> {
        If {
            tbranch: self.tbranch.map(f),
            elif_branches: self
                .elif_branches
                .into_iter()
                .map(|(v, s)| (v.map(f), s))
                .collect(),
            else_branch: self.else_branch.map(|(v, s)| (f(v), s)),
        }
    }
}

impl<T: Node> Node for IfBranch<T> {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.span, None)?;
        accept_cond(self.bind.as_ref(), &self.expr, visit)?;
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        self.body.trans(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Branch
    }
}

impl<T: Node> Node for If<T> {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        // Visit first if branch
        visit.node(&self.tbranch)?;

        // Visit elif branches with their else spans
        for (elif_branch, else_span) in &self.elif_branches {
            visit.token(Token::Keyword, *else_span, None)?;
            visit.node(elif_branch)?;
        }

        // Visit final else branch if present
        if let Some((else_body, else_span)) = &self.else_branch {
            visit.token(Token::Keyword, *else_span, None)?;
            else_body.trans(visit)?
        }

        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::If
    }
}

/// The guard of a `match` arm: a condition, which may bind a pattern of its own
/// for the arm's body as `if let` and `if bind` do
pub(crate) struct Guard {
    pub(crate) if_span: Span,
    pub(crate) expr: Expr,
    pub(crate) bind: Option<CondPattern>,
}

/// An arm of a `match`: a pattern, an optional guard, and a body.
///
/// The body is an indented block, which follows a horizontal pattern or a guard
/// directly and a `|` group after `do`, or a statement on the same line after
/// `=>`. In vertical layout, the body holds the arm's items, and a same-line
/// body is a line of bin-packed items.
pub(crate) struct Arm<T> {
    pub(crate) pattern: Pattern,
    pub(crate) guard: Option<Guard>,
    /// Span of the `do` starting the block after a `|` group
    pub(crate) do_span: Option<Span>,
    /// Span of the `=>` introducing a same-line body
    pub(crate) arrow_span: Option<Span>,
    pub(crate) body: T,
}

impl<T> Arm<T> {
    pub(crate) fn map<R>(self, f: &mut impl FnMut(T) -> R) -> Arm<R> {
        Arm {
            body: f(self.body),
            pattern: self.pattern,
            guard: self.guard,
            do_span: self.do_span,
            arrow_span: self.arrow_span,
        }
    }
}

impl<T: Node> Node for Arm<T> {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.node(&self.pattern)?;
        if let Some(guard) = &self.guard {
            visit.token(Token::Keyword, guard.if_span, None)?;
            accept_cond(guard.bind.as_ref(), &guard.expr, visit)?;
        }
        if let Some(do_span) = self.do_span {
            visit.token(Token::Keyword, do_span, None)?;
        }
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        self.body.trans(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Arm
    }
}

/// A `match`: the first arm whose pattern and guard match the scrutinee runs.
pub(crate) struct Match<T> {
    pub(crate) match_span: Span,
    pub(crate) scrutinee: Expr,
    pub(crate) arms: Vec<Arm<T>>,
    /// The synthetic variable holding the scrutinee, filled in by elaboration
    pub(crate) var: Option<usize>,
}

impl<T> Match<T> {
    pub(crate) fn map<R>(self, f: &mut impl FnMut(T) -> R) -> Match<R> {
        Match {
            arms: self.arms.into_iter().map(|arm| arm.map(f)).collect(),
            match_span: self.match_span,
            scrutinee: self.scrutinee,
            var: self.var,
        }
    }

    /// The arm bodies
    pub(crate) fn branches(&self) -> impl Iterator<Item = &T> {
        self.arms.iter().map(|arm| &arm.body)
    }

    /// Whether the last arm matches anything: a bare name, such as `_`, with
    /// no guard
    pub(crate) fn catch_all(&self) -> bool {
        self.arms
            .last()
            .is_some_and(|arm| arm.guard.is_none() && matches!(arm.pattern, Pattern::Ident(_)))
    }
}

impl<T: Node> Node for Match<T> {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.match_span, None)?;
        visit.node(&self.scrutinee)?;
        for arm in &self.arms {
            visit.node(arm)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Match
    }
}

pub(crate) struct Expand {
    pub(crate) expr: Expr,
    pub(crate) delim_span: Option<Span>,
    pub(crate) ellipsis_span: Span,
}

impl Node for Expand {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Sigil, self.ellipsis_span, None)?;
        visit.node(&self.expr)?;
        if let Some(span) = &self.delim_span {
            visit.token(Token::Delim, *span, None)?
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Expand
    }
}

pub(crate) struct Single {
    pub(crate) expr: Expr,
    pub(crate) delim_span: Option<Span>,
}

impl Node for Single {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.expr.accept(visit)?;
        if let Some(span) = self.delim_span {
            visit.token(Token::Delim, span, None)?
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        self.expr.kind()
    }
}

pub(crate) enum ArrayElem {
    Single(Single),
    Expand(Expand),
    For(For<ExprBody<Self>>),
    If(If<ExprBody<Self>>),
    Match(Match<ExprBody<Self>>),
}

impl Node for ArrayElem {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            ArrayElem::Single(node) => node.accept(visit),
            ArrayElem::Expand(node) => node.accept(visit),
            ArrayElem::For(node) => node.accept(visit),
            ArrayElem::If(node) => node.accept(visit),
            ArrayElem::Match(node) => node.accept(visit),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            ArrayElem::Single(single) => single.kind(),
            ArrayElem::Expand(expand) => expand.kind(),
            ArrayElem::For(node) => node.kind(),
            ArrayElem::If(node) => node.kind(),
            ArrayElem::Match(node) => node.kind(),
        }
    }
}

pub(crate) struct Pair {
    pub(crate) key: Expr,
    pub(crate) value: Expr,
    pub(crate) colon_span: Option<Span>,
    pub(crate) delim_span: Option<Span>,
}

impl Pair {
    /// The span of the key's symbol name, if the key is a symbol constant
    /// (`:name:: value`)
    pub(crate) fn sym_key(&self) -> Option<Span> {
        match self.key {
            Expr::Sym(span) => Some(span),
            _ => None,
        }
    }
}

impl Node for Pair {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.node(&self.key)?;
        if let Some(colon_span) = self.colon_span {
            visit.token(Token::Delim, colon_span, None)?;
        }
        visit.node(&self.value)?;
        if let Some(delim_span) = self.delim_span {
            visit.token(Token::Delim, delim_span, None)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Pair
    }
}

pub(crate) enum DictElem {
    Single(Single),
    Key(Key),
    Pair(Pair),
    Expand(Expand),
    For(For<ExprBody<Self>>),
    If(If<ExprBody<Self>>),
    Match(Match<ExprBody<Self>>),
}

impl DictElem {
    /// Calls `f` on each item of `elems` other than a comprehension, including
    /// the items of comprehension bodies
    pub(crate) fn each_item<'a>(elems: &'a [DictElem], f: &mut impl FnMut(&'a DictElem)) {
        for elem in elems {
            match elem {
                DictElem::For(node) => Self::each_item(&node.body.elems, f),
                DictElem::If(node) => {
                    Self::each_item(&node.tbranch.body.elems, f);
                    for (branch, _) in &node.elif_branches {
                        Self::each_item(&branch.body.elems, f);
                    }
                    if let Some((body, _)) = &node.else_branch {
                        Self::each_item(&body.elems, f);
                    }
                }
                DictElem::Match(node) => {
                    for body in node.branches() {
                        Self::each_item(&body.elems, f);
                    }
                }
                _ => f(elem),
            }
        }
    }

    /// Whether a data literal with `elems` has positional items, which makes it
    /// a record rather than a dict. A spread doesn't count: what it contributes
    /// isn't known from the syntax.
    pub(crate) fn has_positional(elems: &[DictElem]) -> bool {
        let mut found = false;
        Self::each_item(elems, &mut |elem| {
            found |= matches!(elem, DictElem::Single(_));
        });
        found
    }
}

impl Node for DictElem {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            DictElem::Single(node) => node.accept(visit),
            DictElem::Key(node) => node.accept(visit),
            DictElem::Pair(node) => node.accept(visit),
            DictElem::Expand(node) => node.accept(visit),
            DictElem::For(node) => node.accept(visit),
            DictElem::If(node) => node.accept(visit),
            DictElem::Match(node) => node.accept(visit),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            DictElem::Single(single) => single.kind(),
            DictElem::Key(pair) => pair.kind(),
            DictElem::Pair(pair) => pair.kind(),
            DictElem::Expand(expand) => expand.kind(),
            DictElem::For(node) => node.kind(),
            DictElem::If(node) => node.kind(),
            DictElem::Match(node) => node.kind(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Const {
    Str(String),
    Bin(Vec<u8>),
    Int(i128),
    F64(f64),
    Bool(bool),
    Nil,
    Sym(Span),
    Error,
}

pub(crate) enum GroupDelim {
    Paren(Span),
    Dollar(Span),
    RawQuotes(Span, Span),
}

pub(crate) enum GetVariant {
    Normal(Span),
    SpecialMethod {
        method: SpecialMethod,
        span: Span,
        paren_span: Span,
    },
    Private {
        span: Span,
        res: Option<sym::Id>,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum FormatAlign {
    Left,
    Right,
    Center,
}

#[derive(Clone, Copy)]
pub(crate) enum FormatSign {
    Plus,
    Space,
}

#[derive(Clone, Copy)]
pub(crate) enum FormatKind {
    Str,
    Dbg,
    Verbatim,
    Hex,
    Oct,
    Bin,
    Dec,
    Exp,
    Fixed,
}

pub(crate) struct FormatValue<T> {
    pub(crate) value: T,
    pub(crate) span: Span,
}

pub(crate) struct FormatSpec {
    pub(crate) fill: Option<FormatValue<char>>,
    pub(crate) zero: Option<Span>,
    pub(crate) align: Option<FormatValue<FormatAlign>>,
    pub(crate) sign: Option<FormatValue<FormatSign>>,
    pub(crate) alt: Option<Span>,
    pub(crate) width: Option<Expr>,
    pub(crate) precision: Option<Expr>,
    pub(crate) kind: Option<FormatValue<FormatKind>>,
}

/// What a `${#...}` names.
///
/// Both are names; a positional one is simply a name that happens to be an
/// integer, so neither is ever renumbered against the sequence it sits in.
pub(crate) enum FmtParamName {
    /// `${#0}` — the span covers the digits.
    Pos(u32, Span),
    /// `${#foo}` — the span covers the identifier.
    Named(Span),
}

pub(crate) enum Expr {
    Literal(Span),
    Ident(Ident),
    Int(i128, Span),
    VerbatimInt(i128, Span),
    F64(f64, Span),
    VerbatimF64(f64, Span),
    Bool(bool, Span),
    Nil(Span),
    Sym(Span),
    Concat {
        exprs: Vec<Expr>,
        delim_span: Option<Span>,
        verbatim: bool,
    },
    Fmt {
        value: Box<Expr>,
        spec: Box<FormatSpec>,
        dollar_span: Span,
        brace_span: Span,
        /// Absent when the interpolation states no specification.
        colon_span: Option<Span>,
    },
    /// A `${#0}` or `${#foo}`: an unbound position in a `t"..."` sequence.
    ///
    /// The name is a key, not an offset — an explicit number is never
    /// renumbered — so it lowers to an `Int` or `Sym` constant rather than to
    /// anything positional.
    FmtParam {
        name: FmtParamName,
        spec: Box<FormatSpec>,
        dollar_span: Span,
        hash_span: Span,
        /// Absent for the `$#0` shorthand, which states no specification and
        /// so needs no braces to delimit one.
        brace_span: Option<Span>,
        /// Absent when the parameter states no specification.
        colon_span: Option<Span>,
    },
    Escape(char, Span),
    /// Text standing in for a folded line break, as in a dash item or a `>`
    /// here string. The span is the break it replaces, which holds none of
    /// the text.
    Fold(char, Span),
    /// A `t"..."` sequence: literal text and interpolations kept apart rather
    /// than concatenated. `close` is absent for the `t|` here-string form,
    /// which a dedent ends.
    FmtSeq {
        exprs: Vec<Expr>,
        open: Span,
        close: Option<Span>,
    },
    BinConcat {
        exprs: Vec<Expr>,
        open: Span,
        close: Span,
    },
    EscapeByte(u8, Span),
    /// A `...` standing for a value a stub doesn't write, as a `let`'s whole
    /// right-hand side. Evaluating it raises an error, as calling a stub does.
    Stub(Span),
    Group {
        expr: Box<Expr>,
        delim: Option<GroupDelim>,
    },
    /// A cast, `(expr @ T)`, or an unchecked one, `(expr !@ T)`. The annotation
    /// spans the `@` or `!@`.
    Cast {
        expr: Box<Expr>,
        annot: Box<Annot>,
        checked: bool,
        paren_span: Span,
    },
    Unary {
        op: Op,
        expr: Box<Expr>,
        op_span: Span,
    },
    Binary {
        op: Op,
        exprs: Box<[Expr; 2]>,
        op_span: Span,
    },
    /// `&&` or `||` over two or more operands, left to right. A chain of the same
    /// operator is one node; a parenthesized operand is its own.
    Logical {
        op: Op,
        exprs: Vec<Expr>,
        /// The operator after each operand but the last
        op_spans: Vec<Span>,
    },
    Range {
        exprs: Box<[Option<Expr>; 2]>,
        op_span: Span,
    },
    Call {
        arg0: Box<Expr>,
        args: Vec<Arg>,
        delim: Option<GroupDelim>,
    },
    Lambda {
        func: Box<Function>,
        /// The binders a `do` block declares, after the span of their `@`
        binders: Option<(Span, Box<Binders>)>,
        do_span: Option<Span>,
    },
    Get {
        object: Box<Expr>,
        field: GetVariant,
        dot_span: Span,
    },
    Index {
        bracket_span: Span,
        exprs: Box<[Expr; 2]>,
    },
    Array {
        bracket_span: Option<Span>,
        elems: Vec<ArrayElem>,
    },
    Dict {
        brace_span: Option<Span>,
        elems: Vec<DictElem>,
    },
    /// A parenthesized sequence that isn't a group and has no static key:
    /// `()`, `(x,)`, `(x, y)`, `(...xs)`. Elements are only `Single` or
    /// `Expand`.
    Tuple {
        paren_span: Span,
        elems: Vec<ArrayElem>,
    },
    /// A parenthesized sequence with at least one static key: `(a: 1)`,
    /// `(x, :y)`. Arguments are only `Pos`, `Key`, or `Expand`.
    Pack {
        paren_span: Span,
        args: Vec<Arg>,
    },
    Error,
}

/// Classification of side-effectfulness for expressions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SideEffect {
    /// Definitely has no side effects (pure constants)
    None,
    /// Definitely has no side effects, but references a variable
    VarRef,
    /// Usually has no side effects, but possible with overloading
    Unlikely,
    /// Likely has side effects and result is used directly
    Likely,
    /// Side effects occurred but result was processed pointlessly
    Discarded,
}
impl SideEffect {
    // Model effect of performing an operation unlikely to produce a side effect
    // on arbitrary values and certain not to on well-behaved (built-in) types
    pub(crate) fn unlikely(self) -> Self {
        match self {
            SideEffect::Discarded => SideEffect::Discarded,
            SideEffect::Likely => SideEffect::Discarded,
            SideEffect::VarRef => SideEffect::Unlikely,
            other => other,
        }
    }
}

impl Const {
    fn to_string(&self, file: &File<'_>) -> Option<String> {
        match self {
            Const::Str(v) => Some(v.clone()),
            Const::Bin(v) => Some(std::str::from_utf8(v).ok()?.to_owned()),
            Const::Int(v) => Some(v.to_string()),
            Const::F64(v) => Some(v.to_string()),
            Const::Bool(v) => Some(v.to_string()),
            Const::Nil => Some("nil".to_owned()),
            Const::Sym(span) => Some(file.str(*span).to_owned()),
            Const::Error => Some("<error>".to_owned()),
        }
    }

    fn to_bin(&self) -> Option<Vec<u8>> {
        match self {
            Const::Str(v) => Some(v.as_bytes().to_vec()),
            Const::Bin(v) => Some(v.clone()),
            _ => None,
        }
    }
}

impl Expr {
    pub(crate) fn fold(&self, file: &File<'_>) -> Option<Const> {
        match self {
            Expr::Literal(span) => Some(Const::Str(file.str(*span).to_owned())),
            Expr::Int(v, _) | Expr::VerbatimInt(v, _) => Some(Const::Int(*v)),
            Expr::F64(v, _) | Expr::VerbatimF64(v, _) => Some(Const::F64(*v)),
            Expr::Bool(v, _) => Some(Const::Bool(*v)),
            Expr::Nil(_) => Some(Const::Nil),
            Expr::Sym(span) => Some(Const::Sym(*span)),
            Expr::Concat { exprs, .. } => {
                let mut acc = String::new();
                for expr in exprs.iter() {
                    acc.push_str(&expr.fold(file)?.to_string(file)?);
                }
                Some(Const::Str(acc))
            }
            Expr::Fmt { .. } | Expr::FmtParam { .. } => None,
            Expr::Escape(v, _) | Expr::Fold(v, _) => Some(Const::Str(v.to_string())),
            Expr::BinConcat { exprs, .. } => {
                let mut acc = Vec::new();
                for expr in exprs.iter() {
                    match expr {
                        Expr::Literal(span) => acc.extend_from_slice(file.str(*span).as_bytes()),
                        Expr::EscapeByte(b, _) => acc.push(*b),
                        Expr::Escape(c, _) => {
                            let mut buf = [0; 4];
                            acc.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                        }
                        other => acc.extend_from_slice(&other.fold(file)?.to_bin()?),
                    }
                }
                Some(Const::Bin(acc))
            }
            Expr::EscapeByte(b, _) => Some(Const::Bin(vec![*b])),
            Expr::Group { expr, .. } | Expr::Cast { expr, .. } => expr.fold(file),
            _ => None,
        }
    }

    fn concat(acc: &mut Option<Span>, exprs: &mut Vec<Expr>, span: Span) {
        if let Some(existing) = acc {
            if existing.end == span.start {
                existing.end = span.end
            } else {
                exprs.push(Expr::Literal(*existing));
                *acc = Some(span)
            }
        } else {
            *acc = Some(span)
        }
    }

    pub(crate) fn optimize(self) -> Self {
        match self {
            Expr::Concat {
                exprs,
                delim_span,
                verbatim,
            } if !exprs.is_empty() => {
                let mut new_exprs = vec![];
                let mut exprs = VecDeque::from(exprs);
                let mut acc: Option<Span> = None;
                while let Some(next) = exprs.pop_front() {
                    match next {
                        Expr::Concat {
                            exprs: subexprs,
                            delim_span: None,
                            verbatim: subverbatim,
                        } if subverbatim == verbatim => {
                            for expr in subexprs.into_iter().rev() {
                                exprs.push_front(expr)
                            }
                        }
                        Expr::Literal(span) => Self::concat(&mut acc, &mut new_exprs, span),
                        Expr::VerbatimInt(_, span) | Expr::VerbatimF64(_, span) if verbatim => {
                            Self::concat(&mut acc, &mut new_exprs, span)
                        }
                        Expr::Sym(span) if verbatim => Self::concat(
                            &mut acc,
                            &mut new_exprs,
                            span.before_left_char() | span.after_right_char(),
                        ),
                        other => {
                            if let Some(existing) = acc {
                                new_exprs.push(Expr::Literal(existing));
                                acc = None
                            }
                            new_exprs.push(other);
                        }
                    }
                }
                if let Some(existing) = acc {
                    new_exprs.push(Expr::Literal(existing));
                }
                Expr::Concat {
                    exprs: new_exprs,
                    delim_span,
                    verbatim,
                }
            }
            Expr::Fmt { .. } | Expr::FmtParam { .. } => self,
            Expr::BinConcat { exprs, open, close } if !exprs.is_empty() => {
                let mut new_exprs = vec![];
                let mut exprs = VecDeque::from(exprs);
                let mut acc: Option<Span> = None;
                while let Some(next) = exprs.pop_front() {
                    match next {
                        Expr::BinConcat {
                            exprs: subexprs, ..
                        } => {
                            for expr in subexprs.into_iter().rev() {
                                exprs.push_front(expr)
                            }
                        }
                        Expr::Literal(span) => Self::concat(&mut acc, &mut new_exprs, span),
                        other => {
                            if let Some(existing) = acc {
                                new_exprs.push(Expr::Literal(existing));
                                acc = None;
                            }
                            new_exprs.push(other);
                        }
                    }
                }
                if let Some(existing) = acc {
                    new_exprs.push(Expr::Literal(existing));
                }
                Expr::BinConcat {
                    exprs: new_exprs,
                    open,
                    close,
                }
            }
            _ => self,
        }
    }

    /// Recursively analyze this expression for side effects.
    /// Returns a classification indicating the likelihood of side effects.
    pub(crate) fn side_effect(&self) -> SideEffect {
        match self {
            // Literals - definitely no side effects
            Expr::Literal(_)
            | Expr::Int(_, _)
            | Expr::VerbatimInt(_, _)
            | Expr::F64(_, _)
            | Expr::VerbatimF64(_, _)
            | Expr::Bool(_, _)
            | Expr::Nil(_)
            | Expr::Sym(_)
            | Expr::Escape(_, _)
            | Expr::Fold(_, _)
            | Expr::EscapeByte(_, _) => SideEffect::None,

            // Raises an error
            Expr::Stub(_) => SideEffect::Likely,

            // Variable lookup - no side effects but references a variable
            Expr::Ident(_) => SideEffect::VarRef,

            // Grouping - check inner expression
            Expr::Group { expr, .. } | Expr::Cast { expr, .. } => expr.side_effect(),

            // Unary operations - unlikely side effect
            Expr::Unary { expr, .. } => expr.side_effect().unlikely(),

            // Binary operations - combine classifications, unlikely side effect
            Expr::Binary { exprs, .. } => {
                Self::combine_effects(exprs[0].side_effect(), exprs[1].side_effect()).unlikely()
            }
            Expr::Logical { exprs, .. } => {
                Self::combine_iter(exprs.iter().map(|expr| expr.side_effect())).unlikely()
            }

            Expr::Range { exprs, .. } => Self::combine_iter(
                exprs
                    .iter()
                    .filter_map(Option::as_ref)
                    .map(|expr| expr.side_effect()),
            )
            .unlikely(),

            // Field access - check object, mark as Unlikely (could invoke complex attribute getter)
            // Note: Discarded remains Discarded (pointless processing of side-effectful result)
            Expr::Get { object, .. } => object.side_effect().unlikely(),

            // Index operation - check both parts, unlikely side effect
            Expr::Index { exprs, .. } => {
                Self::combine_effects(exprs[0].side_effect(), exprs[1].side_effect()).unlikely()
            }

            // Function calls - definitely have side effects
            Expr::Call { .. } => SideEffect::Likely,

            // Lambda creation - pure operation
            Expr::Lambda { .. } => SideEffect::None,

            // Array literals - check all elements
            Expr::Array { elems, .. } => Self::combine_iter(elems.iter().map(|e| match e {
                ArrayElem::Single(s) => s.expr.side_effect(),
                // Expansion upgrades VarRef to Unlikely (overloadable iteration/unpack)
                ArrayElem::Expand(e) => e.expr.side_effect().unlikely(),
                // For comprehension: analyze iteratee and pattern
                ArrayElem::For(f) => {
                    // Iteratee VarRef upgrades to Unlikely (overloadable iteration)
                    f.expr
                        .as_ref()
                        .map(|e| e.side_effect())
                        .unwrap_or(SideEffect::Likely)
                        .unlikely()
                }
                ArrayElem::If(i) => {
                    // Cond VarRef upgrades to Unlikely (overloadable bool conversion)
                    let cond = i.tbranch.expr.side_effect().unlikely();
                    // Branches are accumulated, use combine_iter
                    let branch_effect = Self::combine_iter(
                        i.tbranch
                            .body
                            .elems
                            .iter()
                            .map(|e| match e {
                                ArrayElem::Single(s) => s.expr.side_effect(),
                                ArrayElem::Expand(e) => e.expr.side_effect().unlikely(),
                                _ => SideEffect::Likely,
                            })
                            .chain(i.else_branch.iter().flat_map(|(body, _)| {
                                body.elems.iter().map(|e| match e {
                                    ArrayElem::Single(s) => s.expr.side_effect(),
                                    ArrayElem::Expand(e) => e.expr.side_effect().unlikely(),
                                    _ => SideEffect::Likely,
                                })
                            })),
                    );
                    Self::combine_effects(cond, branch_effect)
                }
                // Patterns test the scrutinee in ways that can be overloaded
                ArrayElem::Match(_) => SideEffect::Likely,
            })),

            // Dict literals - check all elements
            Expr::Dict { elems, .. } => Self::combine_iter(elems.iter().map(|e| match e {
                DictElem::Single(s) => s.expr.side_effect(),
                DictElem::Key(k) => k.expr.side_effect(),
                // Pair accumulates key and value effects, not binary combining
                DictElem::Pair(p) => {
                    Self::combine_effects(p.key.side_effect(), p.value.side_effect())
                }
                // Expansion upgrades VarRef to Unlikely (overloadable iteration/unpack)
                DictElem::Expand(e) => e.expr.side_effect().unlikely(),
                // For comprehension: analyze iteratee and pattern
                DictElem::For(f) => {
                    // Iteratee VarRef upgrades to Unlikely (overloadable iteration)
                    f.expr
                        .as_ref()
                        .map(|e| e.side_effect())
                        .unwrap_or(SideEffect::Likely)
                        .unlikely()
                }
                DictElem::If(i) => {
                    // Cond VarRef upgrades to Unlikely (overloadable bool conversion)
                    let cond = i.tbranch.expr.side_effect().unlikely();
                    // Branches are accumulated, use combine_iter
                    let branch_effect = Self::combine_iter(
                        i.tbranch
                            .body
                            .elems
                            .iter()
                            .map(|e| match e {
                                DictElem::Single(s) => s.expr.side_effect(),
                                DictElem::Key(k) => k.expr.side_effect(),
                                DictElem::Pair(p) => Self::combine_iter(
                                    [p.key.side_effect(), p.value.side_effect()].into_iter(),
                                ),
                                DictElem::Expand(e) => e.expr.side_effect().unlikely(),
                                _ => SideEffect::Likely,
                            })
                            .chain(i.else_branch.iter().flat_map(|(body, _)| {
                                body.elems.iter().map(|e| match e {
                                    DictElem::Single(s) => s.expr.side_effect(),
                                    DictElem::Key(k) => k.expr.side_effect(),
                                    DictElem::Pair(p) => Self::combine_iter(
                                        [p.key.side_effect(), p.value.side_effect()].into_iter(),
                                    ),
                                    DictElem::Expand(e) => e.expr.side_effect().unlikely(),
                                    _ => SideEffect::Likely,
                                })
                            })),
                    );
                    Self::combine_effects(cond, branch_effect)
                }
                // Patterns test the scrutinee in ways that can be overloaded
                DictElem::Match(_) => SideEffect::Likely,
            })),

            // Tuple literals - check all elements
            Expr::Tuple { elems, .. } => Self::combine_iter(elems.iter().map(|e| match e {
                ArrayElem::Single(s) => s.expr.side_effect(),
                // Expansion upgrades VarRef to Unlikely (overloadable iteration/unpack)
                ArrayElem::Expand(e) => e.expr.side_effect().unlikely(),
                _ => SideEffect::Likely,
            })),

            // Pack literals - check all elements
            Expr::Pack { args, .. } => Self::combine_iter(args.iter().map(|a| match a {
                Arg::Pos(s) => s.expr.side_effect(),
                Arg::Key(k) => k.expr.side_effect(),
                // Expansion upgrades VarRef to Unlikely (overloadable unpack)
                Arg::Expand(e) => e.expr.side_effect().unlikely(),
                _ => SideEffect::Likely,
            })),

            // String concatenation - upgrade VarRef to Unlikely (overloadable string conversion)
            Expr::Concat { exprs, .. } => {
                Self::combine_iter(exprs.iter().map(|e| e.side_effect().unlikely()))
            }

            Expr::Fmt { value, spec, .. } => Self::combine_iter(
                std::iter::once(value.side_effect()).chain(
                    [&spec.width, &spec.precision]
                        .into_iter()
                        .filter_map(|count| count.as_ref().map(|expr| expr.side_effect())),
                ),
            ),

            // A parameter names a hole, so only its dynamic counts can do
            // anything.
            Expr::FmtParam { spec, .. } => Self::combine_iter(
                [&spec.width, &spec.precision]
                    .into_iter()
                    .filter_map(|count| count.as_ref().map(|expr| expr.side_effect())),
            ),

            // A sequence formats each of its segments, as concatenation does
            Expr::FmtSeq { exprs, .. } => {
                Self::combine_iter(exprs.iter().map(|e| e.side_effect().unlikely()))
            }

            // Binary concatenation - similar to string concatenation
            Expr::BinConcat { exprs, .. } => {
                Self::combine_iter(exprs.iter().map(|e| e.side_effect().unlikely()))
            }

            // Error sentinel - treat as maybe
            Expr::Error => SideEffect::Unlikely,
        }
    }

    /// Combine two side effect classifications.
    fn combine_effects(lhs: SideEffect, rhs: SideEffect) -> SideEffect {
        match (lhs, rhs) {
            // Both are pure constants
            (SideEffect::None, SideEffect::None) => SideEffect::None,
            // Discarded propagates
            (SideEffect::Discarded, _) | (_, SideEffect::Discarded) => SideEffect::Discarded,
            // Likely gets downgraded to Discarded when combined with anything
            (SideEffect::Likely, _) | (_, SideEffect::Likely) => SideEffect::Discarded,
            // If either is Unlikely, result is Unlikely
            (SideEffect::Unlikely, _) | (_, SideEffect::Unlikely) => SideEffect::Unlikely,
            // If either references a variable, result references a variable
            (SideEffect::VarRef, _) | (_, SideEffect::VarRef) => SideEffect::VarRef,
        }
    }

    /// Combine multiple side effect classifications.
    fn combine_iter(iter: impl Iterator<Item = SideEffect>) -> SideEffect {
        iter.fold(SideEffect::None, Self::combine_effects)
    }
}

impl Node for Expr {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            Expr::Literal(span) => visit.token(Token::Literal, *span, None),
            Expr::Ident(ident) => ident.accept(visit),
            Expr::Int(_, span) => visit.token(Token::Number, *span, None),
            Expr::VerbatimInt(_, span) => visit.token(Token::Number, *span, None),
            Expr::F64(_, span) => visit.token(Token::Number, *span, None),
            Expr::VerbatimF64(_, span) => visit.token(Token::Number, *span, None),
            Expr::Bool(_, span) => visit.token(Token::Constant, *span, None),
            Expr::Nil(span) => visit.token(Token::Constant, *span, None),
            Expr::Sym(span) => visit.token(
                Token::Constant,
                span.before_left_char() | span.after_right_char(),
                None,
            ),
            Expr::Concat {
                exprs, delim_span, ..
            } => {
                if let Some(delim_span) = delim_span {
                    visit.token(Token::StringDelim, delim_span.left_char(), None)?;
                }
                exprs.accept(visit)?;
                if let Some(delim_span) = delim_span {
                    visit.token(Token::StringDelim, delim_span.right_char(), None)?
                }
                ControlFlow::Continue(())
            }
            Expr::Fmt {
                value,
                spec,
                dollar_span,
                brace_span,
                colon_span,
            } => {
                visit.token(Token::Sigil, *dollar_span, None)?;
                visit.token(Token::Delim, brace_span.left_char(), None)?;
                visit.node(&**value)?;
                if let Some(colon_span) = colon_span {
                    visit.token(Token::Delim, *colon_span, None)?;
                }
                for span in [
                    spec.fill.as_ref().map(|v| v.span),
                    spec.zero,
                    spec.align.as_ref().map(|v| v.span),
                    spec.sign.as_ref().map(|v| v.span),
                    spec.alt,
                    spec.kind.as_ref().map(|v| v.span),
                ]
                .into_iter()
                .flatten()
                {
                    visit.token(Token::Operator, span, None)?;
                }
                for count in [&spec.width, &spec.precision].into_iter().flatten() {
                    visit.node(count)?;
                }
                visit.token(Token::Delim, brace_span.right_char(), None)
            }
            Expr::FmtParam {
                name,
                spec,
                dollar_span,
                hash_span,
                brace_span,
                colon_span,
            } => {
                visit.token(Token::Sigil, *dollar_span, None)?;
                if let Some(brace_span) = brace_span {
                    visit.token(Token::Delim, brace_span.left_char(), None)?;
                }
                visit.token(Token::Sigil, *hash_span, None)?;
                // A positional name is a literal number; a bare one reads as a
                // name, so it highlights like one.
                match name {
                    FmtParamName::Pos(_, span) => visit.token(Token::Number, *span, None)?,
                    FmtParamName::Named(span) => visit.token(Token::Variable, *span, None)?,
                }
                if let Some(colon_span) = colon_span {
                    visit.token(Token::Delim, *colon_span, None)?;
                }
                for span in [
                    spec.fill.as_ref().map(|v| v.span),
                    spec.zero,
                    spec.align.as_ref().map(|v| v.span),
                    spec.sign.as_ref().map(|v| v.span),
                    spec.alt,
                    spec.kind.as_ref().map(|v| v.span),
                ]
                .into_iter()
                .flatten()
                {
                    visit.token(Token::Operator, span, None)?;
                }
                for count in [&spec.width, &spec.precision].into_iter().flatten() {
                    visit.node(count)?;
                }
                match brace_span {
                    Some(brace_span) => visit.token(Token::Delim, brace_span.right_char(), None),
                    // The shorthand has no closing delimiter: it ends at the
                    // name, which is already visited above.
                    None => ControlFlow::Continue(()),
                }
            }
            Expr::Escape(_, span) => visit.token(Token::Escape, *span, None),
            // No text of its own to report
            Expr::Fold(_, _) => ControlFlow::Continue(()),
            Expr::FmtSeq { exprs, open, close } => {
                visit.token(Token::StringDelim, *open, None)?;
                exprs.accept(visit)?;
                match close {
                    Some(close) => visit.token(Token::StringDelim, *close, None),
                    None => ControlFlow::Continue(()),
                }
            }
            Expr::BinConcat { exprs, open, close } => {
                visit.token(Token::StringDelim, *open, None)?;
                exprs.accept(visit)?;
                visit.token(Token::StringDelim, *close, None)
            }
            Expr::EscapeByte(_, span) => visit.token(Token::Escape, *span, None),
            Expr::Stub(span) => visit.token(Token::Sigil, *span, None),
            Expr::Group { expr, delim } => {
                match delim {
                    None => (),
                    Some(GroupDelim::Paren(span)) => {
                        visit.token(Token::Delim, span.left_char(), None)?;
                        visit.token(Token::Delim, span.right_char(), None)?;
                    }
                    Some(GroupDelim::RawQuotes(start, end)) => {
                        visit.token(Token::StringDelim, *start, None)?;
                        visit.token(Token::StringDelim, *end, None)?;
                    }
                    Some(GroupDelim::Dollar(span)) => visit.token(Token::Sigil, *span, None)?,
                }
                visit.node(&**expr)
            }
            Expr::Cast {
                expr,
                annot,
                paren_span,
                ..
            } => {
                visit.token(Token::Delim, paren_span.left_char(), None)?;
                visit.node(&**expr)?;
                visit.node(&**annot)?;
                visit.token(Token::Delim, paren_span.right_char(), None)
            }
            Expr::Unary { expr, op_span, .. } => {
                visit.token(Token::Operator, *op_span, None)?;
                visit.node(&**expr)
            }
            Expr::Binary { exprs, op_span, .. } => {
                visit.node(&exprs[0])?;
                visit.token(Token::Operator, *op_span, None)?;
                visit.node(&exprs[1])
            }
            Expr::Logical {
                exprs, op_spans, ..
            } => {
                for (expr, op_span) in exprs.iter().zip(op_spans) {
                    visit.node(expr)?;
                    visit.token(Token::Operator, *op_span, None)?;
                }
                visit.node(exprs.last().expect("a short circuit has operands"))
            }
            Expr::Range { exprs, op_span } => {
                if let Some(start) = &exprs[0] {
                    visit.node(start)?;
                }
                visit.token(Token::Operator, *op_span, None)?;
                if let Some(end) = &exprs[1] {
                    visit.node(end)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Call { arg0, args, delim } => {
                match delim {
                    None => (),
                    Some(GroupDelim::Paren(span)) => {
                        visit.token(Token::Delim, span.left_char(), None)?;
                        visit.token(Token::Delim, span.right_char(), None)?;
                    }
                    Some(GroupDelim::RawQuotes(start, end)) => {
                        visit.token(Token::StringDelim, *start, None)?;
                        visit.token(Token::StringDelim, *end, None)?;
                    }
                    Some(GroupDelim::Dollar(span)) => visit.token(Token::Delim, *span, None)?,
                }
                visit.node(&**arg0)?;
                args.accept(visit)
            }
            Expr::Lambda {
                func,
                binders,
                do_span,
            } => {
                if let Some(do_span) = do_span {
                    visit.token(Token::Keyword, *do_span, None)?;
                }
                if let Some((at_span, binders)) = binders {
                    visit.token(Token::Sigil, *at_span, None)?;
                    visit.node(&**binders)?;
                }
                func.accept(visit)
            }
            Expr::Get {
                object,
                field,
                dot_span,
            } => {
                visit.node(&**object)?;
                visit.token(Token::Operator, *dot_span, None)?;
                match field {
                    GetVariant::Normal(span) => visit.token(Token::Field, *span, None),
                    GetVariant::SpecialMethod {
                        span, paren_span, ..
                    } => {
                        visit.token(Token::Keyword, *span, None)?;
                        visit.token(Token::Delim, paren_span.left_char(), None)?;
                        visit.token(Token::Delim, paren_span.right_char(), None)
                    }
                    GetVariant::Private { span, .. } => visit.token(Token::Field, *span, None),
                }
            }
            Expr::Index {
                bracket_span,
                exprs,
            } => {
                visit.node(&exprs[0])?;
                visit.token(Token::Delim, bracket_span.left_char(), None)?;
                visit.node(&exprs[1])?;
                visit.token(Token::Delim, bracket_span.right_char(), None)
            }
            Expr::Array {
                bracket_span,
                elems,
            } => {
                if let Some(bracket_span) = bracket_span {
                    visit.token(Token::Delim, bracket_span.left_char(), None)?;
                }
                elems.accept(visit)?;
                if let Some(bracket_span) = bracket_span {
                    visit.token(Token::Delim, bracket_span.right_char(), None)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Dict { brace_span, elems } => {
                if let Some(brace_span) = brace_span {
                    visit.token(Token::Delim, brace_span.left_char(), None)?;
                }
                elems.accept(visit)?;
                if let Some(brace_span) = brace_span {
                    visit.token(Token::Delim, brace_span.right_char(), None)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Tuple { paren_span, elems } => {
                visit.token(Token::Delim, paren_span.left_char(), None)?;
                elems.accept(visit)?;
                visit.token(Token::Delim, paren_span.right_char(), None)
            }
            Expr::Pack { paren_span, args } => {
                visit.token(Token::Delim, paren_span.left_char(), None)?;
                args.accept(visit)?;
                visit.token(Token::Delim, paren_span.right_char(), None)
            }
            Expr::Error => ControlFlow::Continue(()),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            Expr::Literal(_) => NodeKind::Literal,
            Expr::Ident(_) => NodeKind::Ident,
            Expr::Int(_, _) => NodeKind::Int,
            Expr::VerbatimInt(_, _) => NodeKind::VerbatimInt,
            Expr::F64(_, _) => NodeKind::F64,
            Expr::VerbatimF64(_, _) => NodeKind::VerbatimF64,
            Expr::Bool(_, _) => NodeKind::Bool,
            Expr::Nil(_) => NodeKind::Nil,
            Expr::Sym(_) => NodeKind::Sym,
            Expr::Concat { .. } => NodeKind::Concat,
            Expr::Fmt { .. } => NodeKind::Fmt,
            Expr::FmtParam { .. } => NodeKind::FmtParam,
            Expr::Escape(_, _) => NodeKind::Escape,
            Expr::Fold(_, _) => NodeKind::Fold,
            Expr::FmtSeq { .. } => NodeKind::FmtSeq,
            Expr::BinConcat { .. } => NodeKind::BinConcat,
            Expr::EscapeByte(_, _) => NodeKind::EscapeByte,
            Expr::Stub(_) => NodeKind::Stub,
            Expr::Group { .. } => NodeKind::Group,
            Expr::Cast { .. } => NodeKind::Cast,
            Expr::Unary { .. } => NodeKind::Unary,
            Expr::Binary { .. } => NodeKind::Binary,
            Expr::Logical { .. } => NodeKind::Logical,
            Expr::Range { .. } => NodeKind::Range,
            Expr::Call { .. } => NodeKind::Call,
            Expr::Lambda { .. } => NodeKind::Lambda,
            Expr::Get { .. } => NodeKind::Field,
            Expr::Index { .. } => NodeKind::Index,
            Expr::Array { .. } => NodeKind::Array,
            Expr::Dict { .. } => NodeKind::Dict,
            Expr::Tuple { .. } => NodeKind::Tuple,
            Expr::Pack { .. } => NodeKind::Pack,
            Expr::Error => NodeKind::Error,
        }
    }
}

impl Expr {
    pub(crate) fn into_lvalue(self) -> Result<LValue, Expr> {
        Ok(match self {
            Expr::Ident(ident) => LValue::Ident(ident),
            Expr::Get {
                object,
                dot_span,
                field: GetVariant::Normal(field),
            } => LValue::Field {
                object,
                field,
                dot_span,
            },
            Expr::Get {
                object,
                dot_span,
                field: GetVariant::Private { span, res },
            } => LValue::PrivateField {
                object,
                field: span,
                dot_span,
                res,
            },
            Expr::Index {
                bracket_span,
                exprs,
            } => LValue::Index {
                bracket_span,
                exprs,
            },
            other => return Err(other),
        })
    }
}

pub(crate) enum LValue {
    Ident(Ident),
    Field {
        object: Box<Expr>,
        field: Span,
        dot_span: Span,
    },
    PrivateField {
        object: Box<Expr>,
        field: Span,
        dot_span: Span,
        res: Option<sym::Id>,
    },
    Index {
        bracket_span: Span,
        exprs: Box<[Expr; 2]>,
    },
}

impl Node for LValue {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            LValue::Ident(ident) => visit.node(ident),
            LValue::Field {
                object,
                field,
                dot_span,
            } => {
                visit.node(&**object)?;
                visit.token(Token::Operator, *dot_span, None)?;
                visit.token(Token::Field, *field, None)
            }
            LValue::PrivateField {
                object,
                field,
                dot_span,
                ..
            } => {
                visit.node(&**object)?;
                visit.token(Token::Operator, *dot_span, None)?;
                visit.token(Token::Field, *field, None)
            }
            LValue::Index {
                bracket_span,
                exprs,
            } => {
                visit.node(&exprs[0])?;
                visit.token(Token::Delim, bracket_span.left_char(), None)?;
                visit.node(&exprs[1])?;
                visit.token(Token::Delim, bracket_span.right_char(), None)
            }
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            LValue::Ident(_) => NodeKind::Ident,
            LValue::Field { .. } => NodeKind::Field,
            LValue::PrivateField { .. } => NodeKind::Field,
            LValue::Index { .. } => NodeKind::Index,
        }
    }
}

pub(crate) struct Key {
    pub(crate) key_span: Span,
    pub(crate) colon_span: Span,
    pub(crate) delim_span: Option<Span>,
    pub(crate) expr: Expr,
}

impl Node for Key {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Key, self.key_span, None)?;
        visit.token(Token::Delim, self.colon_span, None)?;
        visit.node(&self.expr)?;
        if let Some(delim_span) = &self.delim_span {
            visit.token(Token::Delim, *delim_span, None)?
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Key
    }
}

pub(crate) enum Arg {
    Pos(Single),
    Key(Key),
    DynamicKey(Pair),
    Expand(Expand),
    For(For<ExprBody<Arg>>),
    If(If<ExprBody<Arg>>),
    Match(Match<ExprBody<Arg>>),
}

impl Arg {
    /// The string a positional argument writes literally
    pub(crate) fn literal_str(&self, file: &File<'_>) -> Option<String> {
        match self {
            Arg::Pos(arg) => match arg.expr.fold(file)? {
                Const::Str(text) => Some(text),
                _ => None,
            },
            _ => None,
        }
    }
}

impl Node for Arg {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            Arg::Pos(expr) => expr.accept(visit),
            Arg::Expand(node) => node.accept(visit),
            Arg::Key(node) => node.accept(visit),
            Arg::DynamicKey(node) => node.accept(visit),
            Arg::For(node) => node.accept(visit),
            Arg::If(node) => node.accept(visit),
            Arg::Match(node) => node.accept(visit),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            Arg::Pos(expr) => expr.kind(),
            Arg::Key(key) => key.kind(),
            Arg::DynamicKey(pair) => pair.kind(),
            Arg::Expand(expand) => expand.kind(),
            Arg::For(node) => node.kind(),
            Arg::If(node) => node.kind(),
            Arg::Match(node) => node.kind(),
        }
    }
}

pub(crate) struct PatDefault {
    pub(crate) delim_span: Span,
    pub(crate) expr: Expr,
    pub(crate) fold: Option<Const>,
}

/// What a pattern item binds its value to
pub(crate) enum PatBind {
    Ident(Ident),
    /// A nested pattern, matched against the item's value
    Nested {
        pattern: Box<Pattern>,
        /// The `(` and `)` of a horizontal sub-pattern; a vertical one has none
        parens: Option<(Span, Span)>,
        /// The `?` before the item, which may then be absent
        optional: Option<Span>,
    },
}

impl PatBind {
    /// The `?` marking an optional sub-pattern
    pub(crate) fn optional(&self) -> Option<Span> {
        match self {
            PatBind::Nested { optional, .. } => *optional,
            PatBind::Ident(_) => None,
        }
    }
}

impl Node for PatBind {
    const TRANSPARENT: bool = true;

    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            PatBind::Ident(ident) => visit.token(
                Token::Variable,
                ident.span,
                ident.res.as_ref().and_then(|r| r.node),
            ),
            // The item visits any `?`, which precedes its key
            PatBind::Nested {
                pattern, parens, ..
            } => {
                if let Some((open, _)) = parens {
                    visit.token(Token::Delim, *open, None)?;
                }
                visit.node(&**pattern)?;
                if let Some((_, close)) = parens {
                    visit.token(Token::Delim, *close, None)?;
                }
                ControlFlow::Continue(())
            }
        }
    }

    fn kind(&self) -> NodeKind {
        unreachable!()
    }
}

pub(crate) enum PatItem {
    Pos {
        bind: PatBind,
        ty: Option<Box<Annot>>,
        default: Option<PatDefault>,
    },
    Key {
        key_span: Span,
        /// The `:`, which precedes the key in `:name` and follows it in `name:`
        colon_span: Span,
        bind: PatBind,
        ty: Option<Box<Annot>>,
        default: Option<PatDefault>,
    },
    ConstKey {
        key_expr: Expr,
        key_const: Const,
        bind: PatBind,
        ty: Option<Box<Annot>>,
        default: Option<PatDefault>,
        colon_span: Span,
    },
    Rest {
        kind: RestKind,
        /// The `...`, `*` or `**`
        sigil_span: Span,
        ident: Option<Ident>,
        ty: Option<Box<Annot>>,
        type_ellipsis_span: Option<Span>,
    },
}

impl PatItem {
    /// Whether the item ends with the indented block of a `C $` type test
    pub(crate) fn ends_in_block(&self) -> bool {
        match self {
            PatItem::Pos { bind, .. }
            | PatItem::Key { bind, .. }
            | PatItem::ConstKey { bind, .. } => match bind {
                PatBind::Nested {
                    pattern,
                    parens: None,
                    ..
                } => pattern.ends_in_block(),
                _ => false,
            },
            PatItem::Rest { .. } => false,
        }
    }
}

impl Node for PatItem {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let PatItem::Pos { bind, .. }
        | PatItem::Key { bind, .. }
        | PatItem::ConstKey { bind, .. } = self
            && let Some(question) = bind.optional()
        {
            visit.token(Token::Operator, question, None)?;
        }
        match self {
            PatItem::Pos { bind, ty, default } => {
                bind.trans(visit)?;
                if let Some(ty) = ty {
                    visit.node(&**ty)?;
                }
                if let Some(default) = default {
                    visit.token(Token::Delim, default.delim_span, None)?;
                    visit.node(&default.expr)?;
                }
                ControlFlow::Continue(())
            }
            PatItem::Key {
                key_span,
                colon_span,
                bind,
                ty,
                default,
            } => {
                visit.token(Token::Key, *key_span, None)?;
                visit.token(Token::Delim, *colon_span, None)?;
                bind.trans(visit)?;
                if let Some(ty) = ty {
                    visit.node(&**ty)?;
                }
                if let Some(default) = default {
                    visit.token(Token::Delim, default.delim_span, None)?;
                    visit.node(&default.expr)?;
                }
                ControlFlow::Continue(())
            }
            PatItem::ConstKey {
                key_expr,
                bind,
                ty,
                default,
                colon_span,
                ..
            } => {
                visit.node(key_expr)?;
                visit.token(Token::Delim, *colon_span, None)?;
                bind.trans(visit)?;
                if let Some(ty) = ty {
                    visit.node(&**ty)?;
                }
                if let Some(default) = default {
                    visit.token(Token::Delim, default.delim_span, None)?;
                    visit.node(&default.expr)?;
                }
                ControlFlow::Continue(())
            }
            PatItem::Rest {
                sigil_span,
                ident,
                ty,
                type_ellipsis_span,
                ..
            } => {
                visit.token(Token::Sigil, *sigil_span, None)?;
                if let Some(ident) = ident {
                    visit.token(
                        Token::Variable,
                        ident.span,
                        ident.res.as_ref().and_then(|r| r.node),
                    )?;
                }
                if let Some(ty) = ty {
                    visit.node(&ty.with_ellipsis(*type_ellipsis_span))?;
                }
                ControlFlow::Continue(())
            }
        }
    }

    fn kind(&self) -> NodeKind {
        NodeKind::PatItem
    }
}

impl<T: Node, U> Node for U
where
    U: Deref<Target = [T]>,
{
    const TRANSPARENT: bool = true;

    fn span(&self) -> Span {
        if self.deref().is_empty() {
            return Span::INVALID;
        }
        self.deref().first().unwrap().span() | self.deref().last().unwrap().span()
    }

    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        for node in self.as_ref().iter() {
            node.trans(visit)?
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        unreachable!()
    }
}

/// A pattern that binds a single name
pub(crate) struct PatIdent {
    pub(crate) ident: Ident,
    pub(crate) ty: Option<Box<Annot>>,
    /// The default of a lone item that collapsed to its name, which applies when
    /// the value is absent under `?`
    pub(crate) default: Option<PatDefault>,
}

pub(crate) struct TypePattern {
    pub(crate) class: ClassSuper,
    pub(crate) pattern: Box<Pattern>,
    /// Opening parenthesis or vertical application marker.
    pub(crate) open: Span,
    pub(crate) close: Option<Span>,
}

/// Alternative patterns, tried in order against the same value
pub(crate) struct Alternation {
    pub(crate) alts: Vec<Pattern>,
    /// Each `|`, before its alternative
    pub(crate) bars: Vec<Span>,
    /// The synthetic variable recording which alternative matched, when one
    /// of them has a default to evaluate after the whole pattern
    pub(crate) indicator: Option<usize>,
}

pub(crate) enum Pattern {
    Constant { expr: Expr, value: Const },
    TypeTest(Box<TypePattern>),
    Ident(PatIdent),
    Unpack(Vec<PatItem>),
    Alt(Box<Alternation>),
}

impl Pattern {
    /// Whether a horizontal pattern ends with the indented block of a `C $`
    /// type test
    pub(crate) fn ends_in_block(&self) -> bool {
        match self {
            Pattern::TypeTest(test) => test.close.is_none(),
            Pattern::Unpack(items) => items.last().is_some_and(PatItem::ends_in_block),
            Pattern::Alt(alt) => alt.alts.last().is_some_and(Pattern::ends_in_block),
            Pattern::Constant { .. } | Pattern::Ident(_) => false,
        }
    }
}

impl Node for Pattern {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            Pattern::Constant { expr, .. } => expr.accept(visit),
            Pattern::Ident(PatIdent { ident, ty, default }) => {
                ident.accept(visit)?;
                if let Some(ty) = ty {
                    visit.node(&**ty)?;
                }
                if let Some(default) = default {
                    visit.token(Token::Delim, default.delim_span, None)?;
                    visit.node(&default.expr)?;
                }
                ControlFlow::Continue(())
            }
            Pattern::TypeTest(test) => {
                visit.node(&test.class)?;
                visit.token(Token::Delim, test.open, None)?;
                visit.node(&*test.pattern)?;
                if let Some(close) = test.close {
                    visit.token(Token::Delim, close, None)?;
                }
                ControlFlow::Continue(())
            }
            Pattern::Unpack(items) => items.accept(visit),
            Pattern::Alt(alt) => {
                // A vertical alternative follows its `|`; a horizontal one may
                // precede the first
                let mut bars = alt.bars.iter().peekable();
                for pattern in &alt.alts {
                    let start = pattern.span().start;
                    while let Some(bar) = bars.next_if(|bar| bar.start < start) {
                        visit.token(Token::Delim, *bar, None)?;
                    }
                    visit.node(pattern)?;
                }
                for bar in bars {
                    visit.token(Token::Delim, *bar, None)?;
                }
                ControlFlow::Continue(())
            }
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            Pattern::Ident(PatIdent { ident, .. }) => ident.kind(),
            Pattern::Constant { .. }
            | Pattern::Unpack(_)
            | Pattern::TypeTest(_)
            | Pattern::Alt(_) => NodeKind::Pattern,
        }
    }
}

pub(crate) struct Let {
    pub(crate) else_branch: Option<(Box<Block>, Span)>,
    pub(crate) bind: Pattern,
    pub(crate) rhs: PrimStmt,
    pub(crate) let_span: Span,
    pub(crate) equal_span: Span,
    pub(crate) pub_span: Option<Span>,
}

/// What a type alias stands for.
pub(crate) enum AliasBody {
    Type(TypeExpr),
    /// `...`: a type with no definition in source, such as a primitive or one a type
    /// checker handles specially.
    Opaque(Span),
}

pub(crate) struct TypeAlias {
    pub(crate) ident: Ident,
    pub(crate) binders: Option<Box<Binders>>,
    pub(crate) body: AliasBody,
    pub(crate) let_span: Span,
    pub(crate) at_span: Span,
    pub(crate) equal_span: Span,
    pub(crate) pub_span: Option<Span>,
    pub(crate) node: Option<doc::Id>,
}

impl Node for TypeAlias {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        visit.token(Token::Annotation, self.at_span, None)?;
        visit.token(Token::Keyword, self.let_span, None)?;
        visit.token(Token::Type, self.ident.span, self.node)?;
        if let Some(binders) = &self.binders {
            visit.node(&**binders)?;
        }
        visit.token(Token::Operator, self.equal_span, None)?;
        match &self.body {
            AliasBody::Type(ty) => visit.node(ty),
            AliasBody::Opaque(span) => visit.token(Token::Sigil, *span, None),
        }
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Let
    }
}

/// A case of a schema family: one or more alternatives sharing the application of the
/// family it builds. A run of `|` alternatives is shorthand for one case per
/// alternative.
pub(crate) struct FamilyCase {
    /// One per `|`, or a single one without a bar for a case written on one line
    pub(crate) alts: Vec<FamilyAlt>,
    /// `=> F[...]`, with the span of its `=>`. Without one, the case builds the family
    /// applied to its own binders. A run of `|` alternatives always has one.
    pub(crate) result: Option<(Span, TypeExpr)>,
}

impl FamilyCase {
    pub(crate) fn span(&self) -> Span {
        let first = self.alts.first().expect("a case has an alternative").span();
        match &self.result {
            Some((_, result)) => first | result.span(),
            None => self.alts.last().map_or(first, |alt| first | alt.span()),
        }
    }
}

/// An alternative of a family case: the binders it introduces and the schema it
/// matches
pub(crate) struct FamilyAlt {
    /// The `|` that starts it, unless the case is written on one line
    pub(crate) bar_span: Option<Span>,
    /// `@[...]`, with the span of its `@`
    pub(crate) binders: Option<(Span, Box<Binders>)>,
    /// The alternative's items, a [`TypeExpr::Schema`]: with no delimiters, or `{}`
    /// for none
    pub(crate) body: TypeExpr,
    /// What each name in the case's result resolves to under this alternative, by
    /// its head, when that isn't the first alternative, whose resolutions the
    /// result's names hold
    pub(crate) result_res: Vec<(Span, Option<TypeRes>)>,
}

impl FamilyAlt {
    /// From its `|`, or its `@` or first item, through its items
    pub(crate) fn span(&self) -> Span {
        let start = self
            .bar_span
            .or(self.binders.as_ref().map(|(at_span, _)| *at_span));
        start.map_or(self.body.span(), |start| start | self.body.span())
    }
}

/// `@match Name[binders]`: a schema family, which a schema is matched against by its
/// cases.
pub(crate) struct TypeFamily {
    pub(crate) ident: Ident,
    pub(crate) binders: Option<Box<Binders>>,
    pub(crate) cases: Vec<FamilyCase>,
    pub(crate) match_span: Span,
    pub(crate) at_span: Span,
    pub(crate) pub_span: Option<Span>,
    pub(crate) node: Option<doc::Id>,
}

impl Node for TypeFamily {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        visit.token(Token::Annotation, self.at_span, None)?;
        visit.token(Token::Keyword, self.match_span, None)?;
        visit.token(Token::Type, self.ident.span, self.node)?;
        if let Some(binders) = &self.binders {
            visit.node(&**binders)?;
        }
        for case in &self.cases {
            for alt in &case.alts {
                if let Some(bar_span) = alt.bar_span {
                    visit.token(Token::Operator, bar_span, None)?;
                }
                if let Some((at_span, binders)) = &alt.binders {
                    visit.token(Token::Sigil, *at_span, None)?;
                    visit.node(&**binders)?;
                }
                visit.node(&alt.body)?;
            }
            if let Some((arrow_span, result)) = &case.result {
                visit.token(Token::Operator, *arrow_span, None)?;
                visit.node(result)?;
            }
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Let
    }
}

impl Node for Let {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        visit.token(Token::Keyword, self.let_span, None)?;
        visit.node(&self.bind)?;
        visit.token(Token::Operator, self.equal_span, None)?;
        visit.node(&self.rhs)?;
        if let Some((body, span)) = &self.else_branch {
            visit.token(Token::Keyword, *span, None)?;
            visit.node(&**body)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Let
    }
}

pub(crate) struct Bind {
    pub(crate) else_branch: Option<(Box<Block>, Span)>,
    pub(crate) bind: Pattern,
    pub(crate) expr: Expr,
    pub(crate) bind_span: Span,
    /// The `=>` before a pattern on the header line
    pub(crate) arrow_span: Option<Span>,
}

impl Node for Bind {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.bind_span, None)?;
        visit.node(&self.expr)?;
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        visit.node(&self.bind)?;
        if let Some((body, span)) = &self.else_branch {
            visit.token(Token::Keyword, *span, None)?;
            visit.node(&**body)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Bind
    }
}

pub(crate) struct Assign {
    pub(crate) lhs: LValue,
    pub(crate) rhs: PrimStmt,
    pub(crate) equal_span: Span,
}

impl Node for Assign {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.node(&self.lhs)?;
        visit.token(Token::Operator, self.equal_span, None)?;
        visit.node(&self.rhs)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Assign
    }
}

pub(crate) struct While {
    pub(crate) expr: Expr,
    /// Conditional pattern bind, for `while let` / `while bind`
    pub(crate) bind: Option<CondPattern>,
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
    pub(crate) body: Block,
    pub(crate) while_span: Span,
}

impl Node for While {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.while_span, None)?;
        accept_cond(self.bind.as_ref(), &self.expr, visit)?;
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        visit.node(&self.body)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::While
    }
}

/// A `loop`, which repeats its body until a `break`, `return` or `throw` leaves it
pub(crate) struct Loop {
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
    pub(crate) body: Block,
    pub(crate) loop_span: Span,
}

impl Node for Loop {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.loop_span, None)?;
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        visit.node(&self.body)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Loop
    }
}

pub(crate) enum ImportItem {
    AsIs {
        bind: Ident,
        delim_span: Option<Span>,
        type_only: Option<TypeOnly>,
    },
    Renamed {
        item: Span,
        bind: Ident,
        delim_span: Span,
        type_only: Option<TypeOnly>,
    },
}

/// What marks an import item as named only in types
pub(crate) struct TypeOnly {
    /// Absent when inherited from `@import`.
    pub(crate) at_span: Option<Span>,
    /// The item's document node, which its name has no variable to carry
    pub(crate) node: Option<doc::Id>,
}

/// Visit the name an import item binds.
fn accept_import_bind<'a, V: Visit>(
    bind: &'a Ident,
    type_only: &Option<TypeOnly>,
    visit: &'a mut V,
) -> ControlFlow<V::Break> {
    match type_only {
        Some(type_only) => visit.token(Token::Type, bind.span, type_only.node),
        None => visit.node(bind),
    }
}

impl ImportItem {
    pub(crate) fn bind(&self) -> &Ident {
        match self {
            ImportItem::AsIs { bind, .. } | ImportItem::Renamed { bind, .. } => bind,
        }
    }

    /// The item's name in the module it comes from
    pub(crate) fn item(&self) -> Span {
        match self {
            ImportItem::AsIs { bind, .. } => bind.span,
            ImportItem::Renamed { item, .. } => *item,
        }
    }

    /// Whether the item binds a name for types alone, and so is never imported
    pub(crate) fn is_type_only(&self) -> bool {
        match self {
            ImportItem::AsIs { type_only, .. } | ImportItem::Renamed { type_only, .. } => {
                type_only.is_some()
            }
        }
    }
}

impl Node for ImportItem {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            ImportItem::Renamed {
                item,
                bind,
                delim_span,
                type_only,
            } => {
                if let Some(span) = type_only.as_ref().and_then(|ty| ty.at_span) {
                    visit.token(Token::Annotation, span, None)?;
                }
                visit.token(
                    if type_only.is_some() {
                        Token::Type
                    } else {
                        Token::ModuleItem
                    },
                    *item,
                    None,
                )?;
                visit.token(Token::Delim, *delim_span, None)?;
                accept_import_bind(bind, type_only, visit)
            }
            ImportItem::AsIs {
                bind,
                delim_span,
                type_only,
            } => {
                if let Some(span) = delim_span {
                    visit.token(Token::Delim, *span, None)?;
                }
                if let Some(span) = type_only.as_ref().and_then(|ty| ty.at_span) {
                    visit.token(Token::Annotation, span, None)?;
                }
                accept_import_bind(bind, type_only, visit)
            }
        }
    }

    fn kind(&self) -> NodeKind {
        NodeKind::ImportItem
    }
}

pub(crate) enum ImportElement {
    ModuleAsIs {
        module: Span,
        bind: Ident,
        insert: bool,
        type_only: Option<TypeOnly>,
        /// The `.` naming the module in a braced item list, whose
        /// [`ImportElement::Items`] gives the module name its token
        dot_span: Option<Span>,
    },
    ModuleRenamed {
        module: Span,
        bind: Ident,
        delim_span: Span,
        type_only: Option<TypeOnly>,
        /// As for [`ImportElement::ModuleAsIs`]
        dot_span: Option<Span>,
    },
    Items {
        module: Span,
        items: Vec<ImportItem>,
        /// The braces and commas of a braced item list
        delims: Vec<Span>,
    },
}

impl Node for ImportElement {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            ImportElement::ModuleAsIs {
                module,
                bind,
                type_only,
                dot_span,
                ..
            } => {
                if let Some(span) = type_only.as_ref().and_then(|ty| ty.at_span) {
                    visit.token(Token::Annotation, span, None)?;
                }
                match dot_span {
                    Some(span) => visit.token(Token::ModuleItem, *span, None)?,
                    None => visit.token(Token::ModuleName, *module, None)?,
                }
                accept_import_bind(bind, type_only, visit)
            }
            ImportElement::ModuleRenamed {
                module,
                bind,
                delim_span,
                type_only,
                dot_span,
            } => {
                if let Some(span) = type_only.as_ref().and_then(|ty| ty.at_span) {
                    visit.token(Token::Annotation, span, None)?;
                }
                match dot_span {
                    Some(span) => visit.token(Token::ModuleItem, *span, None)?,
                    None => visit.token(Token::ModuleName, *module, None)?,
                }
                visit.token(Token::Delim, *delim_span, None)?;
                accept_import_bind(bind, type_only, visit)
            }
            ImportElement::Items {
                module,
                items,
                delims,
            } => {
                visit.token(Token::ModuleName, *module, None)?;
                for span in delims {
                    visit.token(Token::Delim, *span, None)?;
                }
                items.accept(visit)
            }
        }
    }

    fn kind(&self) -> NodeKind {
        NodeKind::ImportItem
    }
}

pub(crate) struct Import {
    pub(crate) at_span: Option<Span>,
    pub(crate) elements: Vec<ImportElement>,
    pub(crate) import_span: Span,
    pub(crate) pub_span: Option<Span>,
}

impl Node for Import {
    fn span(&self) -> Span {
        self.pub_span.or(self.at_span).unwrap_or(self.import_span)
            | self.elements.last().as_ref().unwrap().span()
    }

    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        if let Some(span) = self.at_span {
            visit.token(Token::Annotation, span, None)?;
        }
        visit.token(Token::Keyword, self.import_span, None)?;
        self.elements.accept(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::ImportItem
    }
}

/// A declaration that names a type alone, which a lexical scope holds apart from its
/// variables
pub(crate) enum TypeDecl<'a> {
    /// `import @a.b`, which binds only the path's head. Modules are not nested, so
    /// `security.unix` and `security.nfs4` are separate imports sharing the head.
    ModuleAsIs {
        module: Span,
        bind: &'a Ident,
        type_only: &'a TypeOnly,
        is_pub: bool,
    },
    /// `import @a.b: m`
    ModuleRenamed {
        module: Span,
        bind: &'a Ident,
        type_only: &'a TypeOnly,
        is_pub: bool,
    },
    /// `@X` or `- @X` under `import m:`
    ItemAsIs {
        module: Span,
        bind: &'a Ident,
        type_only: &'a TypeOnly,
        is_pub: bool,
    },
    /// `@X: Y` under `import m:`
    ItemRenamed {
        module: Span,
        item: Span,
        bind: &'a Ident,
        type_only: &'a TypeOnly,
        is_pub: bool,
    },
    Alias(&'a TypeAlias),
    Family(&'a TypeFamily),
    Protocol(&'a Class),
}

impl TypeDecl<'_> {
    /// The name the declaration binds, which for a dotted module import is only its head
    pub(crate) fn name(&self) -> Span {
        match self {
            TypeDecl::ModuleAsIs { bind, .. }
            | TypeDecl::ModuleRenamed { bind, .. }
            | TypeDecl::ItemAsIs { bind, .. }
            | TypeDecl::ItemRenamed { bind, .. } => bind.span,
            TypeDecl::Alias(alias) => alias.ident.span,
            TypeDecl::Family(family) => family.ident.span,
            TypeDecl::Protocol(class) => class.ident.span,
        }
    }

    /// The declaration's document node
    pub(crate) fn node(&self) -> Option<doc::Id> {
        match self {
            TypeDecl::ModuleAsIs { type_only, .. }
            | TypeDecl::ModuleRenamed { type_only, .. }
            | TypeDecl::ItemAsIs { type_only, .. }
            | TypeDecl::ItemRenamed { type_only, .. } => type_only.node,
            TypeDecl::Alias(alias) => alias.node,
            TypeDecl::Family(family) => family.node,
            TypeDecl::Protocol(class) => class.node,
        }
    }
}

pub(crate) struct Return {
    pub(crate) expr: Option<Expr>,
    pub(crate) span: Span,
    pub(crate) nl: Option<NlInfo>,
}

impl Node for Return {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.span, None)?;
        if let Some(expr) = &self.expr {
            visit.node(expr)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Return
    }
}

pub(crate) struct Throw {
    pub(crate) expr: Expr,
    pub(crate) span: Span,
}

impl Node for Throw {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.span, None)?;
        visit.node(&self.expr)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Throw
    }
}

/// Guard node wrapping a statement that may contain non-local jumps from inner closures
pub(crate) struct NlGuard {
    pub(crate) body: Box<Stmt>,
    pub(crate) span: Span,
    pub(crate) has_break: bool,
    pub(crate) has_continue: bool,
    pub(crate) has_return: Option<Res>,
}

pub(crate) struct CatchHandler {
    pub(crate) class_expr: Option<Expr>,
    pub(crate) func: Function,
    pub(crate) catch_span: Span,
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
}

pub(crate) struct Try {
    pub(crate) body: Function,
    pub(crate) handlers: Vec<CatchHandler>,
    pub(crate) finally: Option<(Function, Span)>,
    pub(crate) try_span: Span,
}

impl Node for CatchHandler {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.catch_span, None)?;
        if let Some(class_expr) = &self.class_expr {
            visit.node(class_expr)?;
        }
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        visit.node(&self.func)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Catch
    }
}

impl Node for Try {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Keyword, self.try_span, None)?;
        visit.node(&self.body)?;
        for handler in &self.handlers {
            visit.node(handler)?;
        }
        if let Some((finally_func, finally_span)) = &self.finally {
            visit.token(Token::Keyword, *finally_span, None)?;
            visit.node(finally_func)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Try
    }
}

pub(crate) enum PrimStmt {
    Expr(Expr),
    If(If<Block>),
    Match(Match<Block>),
    Try(Try),
}

impl Node for NlGuard {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.node(&*self.body)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::NlGuard
    }
}

impl Node for PrimStmt {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            PrimStmt::Expr(expr) => expr.accept(visit),
            PrimStmt::If(node) => node.accept(visit),
            PrimStmt::Match(node) => node.accept(visit),
            PrimStmt::Try(node) => node.accept(visit),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            PrimStmt::Expr(expr) => expr.kind(),
            PrimStmt::If(node) => node.kind(),
            PrimStmt::Match(node) => node.kind(),
            PrimStmt::Try(node) => node.kind(),
        }
    }
}

/// One decorator of a `#[...]`, which may hold several separated by commas. Each
/// owns the punctuation around it.
pub(crate) struct Decorator {
    /// `#[`, on the first decorator of its brackets
    pub(crate) open_span: Option<Span>,
    pub(crate) expr: Expr,
    /// The `,` after it
    pub(crate) comma_span: Option<Span>,
    /// `]`, on the last decorator of its brackets
    pub(crate) close_span: Option<Span>,
}

impl Decorator {
    /// Where the decorator is: its brackets when it is alone in them, or else its
    /// expression
    pub(crate) fn site(&self) -> Span {
        match (self.open_span, self.close_span) {
            (Some(open), Some(close)) => open | close,
            _ => self.expr.span(),
        }
    }

    /// The name the decorator calls with arguments, as `#[unsealed "a" "b"]` does, and
    /// the arguments
    pub(crate) fn call(&self) -> Option<(&Ident, &[Arg])> {
        match &self.expr {
            Expr::Call { arg0, args, .. } => match &**arg0 {
                Expr::Ident(ident) => Some((ident, args)),
                _ => None,
            },
            _ => None,
        }
    }
}

impl Node for Decorator {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(span) = self.open_span {
            visit.token(Token::Delim, span, None)?;
        }
        visit.node(&self.expr)?;
        if let Some(span) = self.comma_span {
            visit.token(Token::Delim, span, None)?;
        }
        if let Some(span) = self.close_span {
            visit.token(Token::Delim, span, None)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Decorator
    }
}

pub(crate) struct Def {
    // Span of the `def` keyword
    pub(crate) def_span: Span,
    pub(crate) decorators: Vec<Decorator>,
    /// The `@` of a type-only overload signature, which has no body
    pub(crate) at_span: Option<Span>,
    pub(crate) ident: Ident,
    pub(crate) binders: Option<Box<Binders>>,
    // Function
    pub(crate) func: Function,
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
    /// The `do` ending vertical parameters
    pub(crate) do_span: Option<Span>,
    pub(crate) pub_span: Option<Span>,
    /// The document node of a type-only def, which has no variable to carry it
    pub(crate) node: Option<doc::Id>,
}

impl Def {
    pub(crate) fn is_type_only(&self) -> bool {
        self.at_span.is_some()
    }
}

impl Node for Def {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.decorators.accept(visit)?;
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        if let Some(span) = self.at_span {
            visit.token(Token::Annotation, span, None)?;
        }
        visit.token(Token::Keyword, self.def_span, None)?;
        visit.token(
            Token::Variable,
            self.ident.span,
            self.ident.res.as_ref().and_then(|r| r.node).or(self.node),
        )?;
        if let Some(binders) = &self.binders {
            visit.node(&**binders)?;
        }
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        if let Some(do_span) = self.do_span {
            visit.token(Token::Keyword, do_span, None)?;
        }
        visit.node(&self.func)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Def
    }
}

pub(crate) struct Method {
    pub(crate) def_span: Span,
    pub(crate) decorators: Vec<Decorator>,
    /// The `@` of a type-only overload signature
    pub(crate) at_span: Option<Span>,
    /// Whether the method has no body: an overload signature, or a protocol member
    pub(crate) type_only: bool,
    pub(crate) name_span: Span,
    pub(crate) special: Option<SpecialMethod>,
    /// Set by elaboration from the `class` and `static` decorators
    pub(crate) scope: MemberScope,
    pub(crate) node: Option<doc::Id>,
    pub(crate) private_sym: Option<sym::Id>,
    pub(crate) binders: Option<Box<Binders>>,
    pub(crate) func: Function,
    /// The `=>` before a same-line body
    pub(crate) arrow_span: Option<Span>,
    /// The `do` ending vertical parameters
    pub(crate) do_span: Option<Span>,
    pub(crate) pub_span: Option<Span>,
}

impl Node for Method {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.decorators.accept(visit)?;
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        if let Some(span) = self.at_span {
            visit.token(Token::Annotation, span, None)?;
        }
        visit.token(Token::Keyword, self.def_span, None)?;
        visit.token(Token::Method, self.name_span, self.node)?;
        if let Some(binders) = &self.binders {
            visit.node(&**binders)?;
        }
        if let Some(arrow_span) = self.arrow_span {
            visit.token(Token::Operator, arrow_span, None)?;
        }
        if let Some(do_span) = self.do_span {
            visit.token(Token::Keyword, do_span, None)?;
        }
        visit.node(&self.func)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Def
    }
}

#[derive(Copy, Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum SpecialMethod {
    Init,
    Call,
    Unpack,
    Spread,
    Iter,
    Sink,
    Next,
    Put,
    Str,
    Dbg,
    Verbatim,
    Fmt,
    Add,
    Radd,
    Sub,
    Rsub,
    Mul,
    Rmul,
    Div,
    Rdiv,
    Ediv,
    Rediv,
    Mod,
    Rmod,
    Band,
    Rband,
    Bor,
    Rbor,
    Bxor,
    Rbxor,
    Shl,
    Rshl,
    Shr,
    Rshr,
    Neg,
    Bnot,
    Eq,
    Req,
    Ne,
    Rne,
    Lt,
    Bool,
    Index,
    Assign,
    Get,
    Set,
    Hash,
}

impl SpecialMethod {
    pub(crate) fn sym(&self) -> &'static str {
        match self {
            SpecialMethod::Init => "(init)",
            SpecialMethod::Call => "(call)",
            SpecialMethod::Unpack => "(unpack)",
            SpecialMethod::Spread => "(spread)",
            SpecialMethod::Iter => "(iter)",
            SpecialMethod::Sink => "(sink)",
            SpecialMethod::Next => "(next)",
            SpecialMethod::Put => "(put)",
            SpecialMethod::Str => "(str)",
            SpecialMethod::Dbg => "(dbg)",
            SpecialMethod::Verbatim => "(verbatim)",
            SpecialMethod::Fmt => "(fmt)",
            SpecialMethod::Add => "(add)",
            SpecialMethod::Radd => "(radd)",
            SpecialMethod::Sub => "(sub)",
            SpecialMethod::Rsub => "(rsub)",
            SpecialMethod::Mul => "(mul)",
            SpecialMethod::Rmul => "(rmul)",
            SpecialMethod::Div => "(div)",
            SpecialMethod::Rdiv => "(rdiv)",
            SpecialMethod::Ediv => "(ediv)",
            SpecialMethod::Rediv => "(rediv)",
            SpecialMethod::Mod => "(mod)",
            SpecialMethod::Rmod => "(rmod)",
            SpecialMethod::Band => "(band)",
            SpecialMethod::Rband => "(rband)",
            SpecialMethod::Bor => "(bor)",
            SpecialMethod::Rbor => "(rbor)",
            SpecialMethod::Bxor => "(bxor)",
            SpecialMethod::Rbxor => "(rbxor)",
            SpecialMethod::Shl => "(shl)",
            SpecialMethod::Rshl => "(rshl)",
            SpecialMethod::Shr => "(shr)",
            SpecialMethod::Rshr => "(rshr)",
            SpecialMethod::Neg => "(neg)",
            SpecialMethod::Bnot => "(bnot)",
            SpecialMethod::Eq => "(eq)",
            SpecialMethod::Req => "(req)",
            SpecialMethod::Ne => "(ne)",
            SpecialMethod::Rne => "(rne)",
            SpecialMethod::Lt => "(lt)",
            SpecialMethod::Bool => "(bool)",
            SpecialMethod::Index => "(index)",
            SpecialMethod::Assign => "(assign)",
            SpecialMethod::Get => "(get)",
            SpecialMethod::Set => "(set)",
            SpecialMethod::Hash => "(hash)",
        }
    }
}

pub(crate) struct Class {
    // Span of the `class` keyword
    pub(crate) class_span: Span,
    pub(crate) decorators: Vec<Decorator>,
    /// The `@` of a protocol, which exists only in types
    pub(crate) at_span: Option<Span>,
    // Class name identifier
    pub(crate) ident: Ident,
    pub(crate) binders: Option<Box<Binders>>,
    // Span of the `:` delimiter (if superclasses are present)
    pub(crate) colon_span: Option<Span>,
    // Superclass references (empty = no superclasses)
    pub(crate) super_refs: Vec<ClassSuper>,
    /// The `do` ending a vertical supertype list.
    pub(crate) do_span: Option<Span>,
    pub(crate) body: ClassBody,
    pub(crate) pub_span: Option<Span>,
    /// The document node of a protocol, which has no variable to carry it
    pub(crate) node: Option<doc::Id>,
}

impl Class {
    pub(crate) fn is_protocol(&self) -> bool {
        self.at_span.is_some()
    }
}

impl Node for Class {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.decorators.accept(visit)?;
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        if let Some(span) = self.at_span {
            visit.token(Token::Annotation, span, None)?;
        }
        visit.token(Token::Keyword, self.class_span, None)?;
        if self.at_span.is_some() {
            visit.token(Token::Type, self.ident.span, self.node)?;
        } else {
            visit.token(
                Token::Variable,
                self.ident.span,
                self.ident.res.as_ref().and_then(|r| r.node),
            )?;
        }
        if let Some(binders) = &self.binders {
            visit.node(&**binders)?;
        }
        if let Some(colon_span) = self.colon_span {
            visit.token(Token::Delim, colon_span, None)?;
        }
        for super_ref in &self.super_refs {
            visit.node(super_ref)?;
        }
        if let Some(span) = self.do_span {
            visit.token(Token::Keyword, span, None)?;
        }
        visit.node(&self.body)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Class
    }
}

pub(crate) struct ClassSuper {
    /// The dash introducing a vertical supertype item.
    pub(crate) minus_span: Option<Span>,
    /// The `@` of a supertype that exists only in types
    pub(crate) at_span: Option<Span>,
    /// Whether the supertype exists only in types, marked with `@` or in a protocol
    pub(crate) type_only: bool,
    pub(crate) ident: Ident,
    pub(crate) fields: Vec<Span>,
    /// Type arguments, which only annotate the superclass
    pub(crate) args: Vec<TypeParam>,
    pub(crate) bracket_span: Option<Span>,
    /// What a type-only head names. A supertype that exists at runtime is a value, which
    /// elaboration resolves through `ident` instead. Set only when documenting.
    pub(crate) res: Option<TypeRes>,
}

impl Node for ClassSuper {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(span) = self.minus_span {
            visit.token(Token::Operator, span, None)?;
        }
        if let Some(span) = self.at_span {
            visit.token(Token::Annotation, span, None)?;
        }
        let node = self
            .ident
            .res
            .as_ref()
            .and_then(|res| res.node)
            .or_else(|| self.res.and_then(|res| res.node));
        ty::accept_type_path(self.ident.span, &self.fields, node, visit)?;
        if let Some(bracket_span) = self.bracket_span {
            visit.token(Token::Delim, bracket_span.left_char(), None)?;
            self.args.accept(visit)?;
            visit.token(Token::Delim, bracket_span.right_char(), None)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::ClassSuper
    }
}

pub(crate) struct ClassBody {
    pub(crate) members: Vec<ClassMember>,
}

impl Node for ClassBody {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.members.accept(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::ClassBody
    }
}

pub(crate) enum ClassMember {
    Field(FieldDecl),
    Method(Method),
}

impl Node for ClassMember {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            ClassMember::Field(field) => field.accept(visit),
            ClassMember::Method(method) => method.accept(visit),
        }
    }

    fn kind(&self) -> NodeKind {
        NodeKind::ClassMember
    }
}

pub(crate) struct FieldName {
    pub(crate) ident: Ident,
    pub(crate) node: Option<doc::Id>,
    pub(crate) private_sym: Option<sym::Id>,
}

pub(crate) struct FieldDecl {
    pub(crate) decorators: Vec<Decorator>,
    pub(crate) fields: Vec<FieldName>,
    /// Annotation shared by every field the declaration names
    pub(crate) ty: Option<Box<Annot>>,
    pub(crate) init: FieldInit,
    pub(crate) field_span: Span,
    pub(crate) equal_span: Option<Span>,
    pub(crate) pub_span: Option<Span>,
    /// Which namespace the field belongs to. Set by elab from the decorators,
    /// which are pure scope annotations here — fields have no runtime decorator
    /// semantics.
    pub(crate) scope: MemberScope,
}

/// Which namespace a class member belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MemberScope {
    /// The instance namespace.
    Instance,
    /// The type-object namespace, inherited by subclasses.
    Class,
    /// The type-object namespace, not inherited.
    Static,
}

pub(crate) enum FieldInit {
    None,
    Const(Expr, Const),
    /// A non-constant initializer evaluated once, where the field's storage is
    /// created once: static fields. Elab rewrites a [`FieldInit::Thunk`] into
    /// this once it knows the field's scope.
    Expr(Expr),
    Thunk(Function),
}

impl Node for FieldDecl {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        for decorator in &self.decorators {
            visit.node(decorator)?;
        }
        if let Some(span) = self.pub_span {
            visit.token(Token::Keyword, span, None)?;
        }
        visit.token(Token::Keyword, self.field_span, None)?;
        for field in &self.fields {
            visit.token(Token::Field, field.ident.span, field.node)?;
        }
        if let Some(ty) = &self.ty {
            visit.node(&**ty)?;
        }
        if let Some(span) = self.equal_span {
            visit.token(Token::Operator, span, None)?;
        }
        match &self.init {
            FieldInit::None => (),
            FieldInit::Const(expr, _) | FieldInit::Expr(expr) => visit.node(expr)?,
            FieldInit::Thunk(function) => visit.node(function)?,
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::FieldDecl
    }
}

pub(crate) enum Stmt {
    Assign(Assign),
    Bind(Bind),
    Break(Span, Option<NlInfo>),
    Class(Class),
    Continue(Span, Option<NlInfo>),
    Def(Def),
    For(For<Block>),
    Import(Import),
    Let(Let),
    Loop(Loop),
    NlGuard(NlGuard),
    Prim(PrimStmt),
    Return(Return),
    Throw(Throw),
    TypeAlias(TypeAlias),
    TypeFamily(TypeFamily),
    While(While),
}

impl Stmt {
    /// Visit the type-only declarations the statement makes in its block, in the order
    /// that numbers [`TypeEntry::Type`].
    pub(crate) fn type_decls<'a>(&'a self, f: &mut impl FnMut(TypeDecl<'a>)) {
        match self {
            Stmt::NlGuard(guard) => guard.body.type_decls(f),
            Stmt::Import(import) => {
                let is_pub = import.pub_span.is_some();
                for element in &import.elements {
                    match element {
                        ImportElement::ModuleAsIs {
                            module,
                            bind,
                            type_only: Some(type_only),
                            ..
                        } => f(TypeDecl::ModuleAsIs {
                            module: *module,
                            bind,
                            type_only,
                            is_pub,
                        }),
                        ImportElement::ModuleRenamed {
                            module,
                            bind,
                            type_only: Some(type_only),
                            ..
                        } => f(TypeDecl::ModuleRenamed {
                            module: *module,
                            bind,
                            type_only,
                            is_pub,
                        }),
                        ImportElement::Items { module, items, .. } => {
                            let module = *module;
                            for item in items {
                                match item {
                                    ImportItem::AsIs {
                                        bind,
                                        type_only: Some(type_only),
                                        ..
                                    } => f(TypeDecl::ItemAsIs {
                                        module,
                                        bind,
                                        type_only,
                                        is_pub,
                                    }),
                                    ImportItem::Renamed {
                                        item,
                                        bind,
                                        type_only: Some(type_only),
                                        ..
                                    } => f(TypeDecl::ItemRenamed {
                                        module,
                                        item: *item,
                                        bind,
                                        type_only,
                                        is_pub,
                                    }),
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Stmt::TypeAlias(alias) => f(TypeDecl::Alias(alias)),
            Stmt::TypeFamily(family) => f(TypeDecl::Family(family)),
            // A protocol, like a class, is visible throughout its block
            Stmt::Class(class) if class.is_protocol() => f(TypeDecl::Protocol(class)),
            _ => {}
        }
    }
}

impl Node for Stmt {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        match self {
            Stmt::Assign(node) => node.accept(visit),
            Stmt::Bind(node) => node.accept(visit),
            Stmt::Break(span, _) => visit.token(Token::Keyword, *span, None),
            Stmt::Class(node) => node.accept(visit),
            Stmt::Continue(span, _) => visit.token(Token::Keyword, *span, None),
            Stmt::Def(node) => node.accept(visit),
            Stmt::For(node) => node.accept(visit),
            Stmt::Import(import) => import.accept(visit),
            Stmt::Let(node) => node.accept(visit),
            Stmt::Loop(node) => node.accept(visit),
            Stmt::NlGuard(guard) => guard.accept(visit),
            Stmt::Prim(prim) => prim.accept(visit),
            Stmt::Return(node) => node.accept(visit),
            Stmt::Throw(node) => node.accept(visit),
            Stmt::TypeAlias(node) => node.accept(visit),
            Stmt::TypeFamily(node) => node.accept(visit),
            Stmt::While(node) => node.accept(visit),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            Stmt::Assign(_) => NodeKind::Assign,
            Stmt::Bind(_) => NodeKind::Bind,
            Stmt::Break(..) => NodeKind::Break,
            Stmt::Class(_) => NodeKind::Class,
            Stmt::Continue(..) => NodeKind::Continue,
            Stmt::Def(_) => NodeKind::Def,
            Stmt::For(_) => NodeKind::For,
            Stmt::Import(_) => NodeKind::Import,
            Stmt::Let(_) => NodeKind::Let,
            Stmt::Loop(_) => NodeKind::Loop,
            Stmt::NlGuard(guard) => guard.kind(),
            Stmt::Prim(prim) => prim.kind(),
            Stmt::Return(_) => NodeKind::Return,
            Stmt::Throw(_) => NodeKind::Throw,
            Stmt::TypeAlias(_) | Stmt::TypeFamily(_) => NodeKind::Let,
            Stmt::While(_) => NodeKind::While,
        }
    }
}

/// A coarse set of checker settings that `@check` names
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preset {
    Strict,
    Gradual,
}

/// A `@check` directive, which sets how the type checker treats its block.
/// It precedes the block's other statements.
pub(crate) struct Check {
    pub(crate) preset: Preset,
    pub(crate) at_span: Span,
    pub(crate) check_span: Span,
    pub(crate) preset_span: Span,
    /// The settings it gives after its preset, in order
    pub(crate) overrides: Vec<CheckOverride>,
}

/// A setting a `@check` gives after its preset, as `name: value`
pub(crate) struct CheckOverride {
    pub(crate) setting: Override,
    pub(crate) name_span: Span,
    pub(crate) value_span: Span,
}

impl Check {
    /// The whole directive
    pub(crate) fn span(&self) -> Span {
        let end = self
            .overrides
            .last()
            .map_or(self.preset_span, |setting| setting.value_span);
        self.at_span | end
    }
}

impl Node for Check {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        visit.token(Token::Annotation, self.at_span, None)?;
        visit.token(Token::Keyword, self.check_span, None)?;
        visit.token(Token::Constant, self.preset_span, None)?;
        for setting in &self.overrides {
            visit.token(Token::Key, setting.name_span, None)?;
            let colon_span = setting.name_span.after_right_char();
            visit.token(Token::Delim, colon_span, None)?;
            visit.token(Token::Constant, setting.value_span, None)?;
        }
        ControlFlow::Continue(())
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Check
    }
}

pub(crate) struct Block {
    /// The block's `@check`, if any
    pub(crate) check: Option<Check>,
    pub(crate) stmts: Vec<Stmt>,
    pub(crate) vars: Vec<Var>,
    pub(crate) repl: Option<Res>,
}

impl Node for Block {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        if let Some(check) = &self.check {
            visit.node(check)?;
        }
        self.stmts.accept(visit)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Block
    }
}

impl Block {
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Stmt> {
        self.stmts.iter_mut()
    }
}

pub(crate) struct Function {
    pub(crate) params: Vec<PatItem>,
    /// The `<` implicit parameter, giving the ambient input
    pub(crate) input: Option<Box<Implicit>>,
    /// The `>` implicit parameter, giving the ambient output
    pub(crate) output: Option<Box<Implicit>>,
    pub(crate) ret: Option<Box<RetType>>,
    /// A `do` block's parameter list, from its opening `|` through its closing one, if written
    pub(crate) bars: Option<Span>,
    /// The `...` of a stub body, in place of the otherwise empty block.
    pub(crate) stub_span: Option<Span>,
    pub(crate) body: Block,
}

impl Function {
    /// The header of a `do` block whose keyword is at `do_span`: through its
    /// parameters and return type, leaving out the body
    pub(crate) fn do_head_span(&self, do_span: Span) -> Span {
        let mut span = do_span;
        if let Some(bars) = self.bars {
            span = span | bars;
        }
        if let Some(ret) = &self.ret {
            span = span | ret.span();
        }
        span
    }
}

impl Node for Function {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.params.accept(visit)?;
        // The implicits are written among the parameters, but the list holds at
        // most one of each, so they are visited after them
        for implicit in implicits(&self.input, &self.output) {
            visit.node(implicit)?;
        }
        if let Some(ret) = &self.ret {
            visit.node(&**ret)?;
        }
        if let Some(span) = self.stub_span {
            visit.token(Token::Sigil, span, None)?;
        }
        visit.node(&self.body)
    }

    fn kind(&self) -> NodeKind {
        NodeKind::Function
    }
}

pub struct Root(pub(crate) Function);

impl Node for Root {
    fn accept<'a, V: Visit>(&'a self, visit: &'a mut V) -> ControlFlow<V::Break> {
        self.0.accept(visit)
    }

    fn kind(&self) -> NodeKind {
        self.0.kind()
    }
}
