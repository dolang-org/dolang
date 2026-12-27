//! Patterns, sub-pattern tests, defaults, and condition matching.

use std::rc::Rc;

use super::{Scope, expr, scope::Frame, synthetic};
use crate::{
    RestKind,
    ast::{self, Arm, CondPattern, Guard, Ident, PatBind, PatIdent, PatItem, visit::Node},
    diag,
    lex::Op,
    typeck::{
        cfg::{
            Against, Assume, BlockId, Expect, Expr, ExprKind, Item, Pattern, PatternItem,
            PatternKey, Relation, Step, Terminal, VarId,
        },
        elab::{Designated, Referent},
        types::{
            Argument, DeclId, DeclKind, Element, Kind, Literal, Multiplicity, SchemaItem, Type,
            TypeId, UnionMember,
        },
    },
};

/// The sub-patterns a pattern leaves to match: for each, the synthetic variable its
/// item binds the value to, its items, and its span
pub(super) type Nested<'u> = Vec<(VarId, &'u ast::Pattern, diag::Span)>;

impl<'u> Scope<'_, '_, 'u> {
    /// Lower a pattern's top level in `frame`, where its names are bound, with the
    /// sub-patterns its items leave to match
    pub(super) fn pattern(
        &mut self,
        pattern: &'u ast::Pattern,
        frame: &Rc<Frame<'u>>,
    ) -> (Pattern, Nested<'u>) {
        let mut nested = Vec::new();
        let pattern = self.in_frame(frame, |scope| match pattern {
            ast::Pattern::Ident(PatIdent { ident, ty, .. }) => {
                Pattern::Bind(scope.binding(ident, ty.as_deref()))
            }
            ast::Pattern::Unpack(pat_items) => {
                let items = scope.pattern_items(pat_items, &mut nested).into();
                let group = scope.graph().alloc_group(scope.ctx.func);
                Pattern::Unpack { items, group }
            }
            ast::Pattern::TypeTest(_) | ast::Pattern::Constant { .. } | ast::Pattern::Alt(_) => {
                let var = scope.synthetic();
                nested.push((var, pattern, scope.locate(pattern.span())));
                Pattern::Bind(var)
            }
        });
        (pattern, nested)
    }

    /// Match sub-patterns, each against the variable its item bound, and theirs in
    /// turn. A mismatch raises.
    pub(super) fn nested_lets(&mut self, nested: Nested<'u>, frame: &Rc<Frame<'u>>) {
        for (var, pattern, span) in nested {
            if let ast::Pattern::Alt(alt) = pattern {
                let join = self.block();
                let entry = self.alternatives(var, alt, span, frame, None, join);
                self.goto(entry);
                self.switch(join);
                continue;
            }
            let pattern = if let ast::Pattern::TypeTest(test) = pattern {
                let class = self.pattern_class(test);
                self.emit(Step::Eval(synthetic(
                    ExprKind::TypeTest {
                        value: Box::new(expr(ExprKind::Copy(var), span)),
                        #[cfg(feature = "debug")]
                        class,
                    },
                    span,
                )));
                if let Some(class) = class {
                    self.emit(Step::Assume(Assume {
                        var,
                        relation: Relation::Upper,
                        negated: false,
                        against: Against::Decl(class),
                    }));
                }
                &*test.pattern
            } else {
                pattern
            };
            if let ast::Pattern::Constant {
                value: constant, ..
            } = pattern
            {
                let value = self.pattern_constant(constant, span);
                self.emit(Step::Assume(Assume {
                    var,
                    relation: Relation::Exact,
                    negated: false,
                    against: Against::Value(value),
                }));
                continue;
            }
            let (pattern, inner) = self.pattern(pattern, frame);
            self.emit(Step::Let {
                pattern,
                value: expr(ExprKind::Copy(var), span),
                expected: None,
            });
            self.nested_lets(inner, frame);
        }
    }

    /// Use the folded value, including strings with constant interpolations.
    fn pattern_constant(&mut self, value: &ast::Const, span: diag::Span) -> Expr {
        expr(self.pattern_constant_kind(value), span)
    }

    fn pattern_constant_kind(&mut self, value: &ast::Const) -> ExprKind {
        match value {
            ast::Const::Nil => ExprKind::Literal(Literal::Nil),
            ast::Const::Bool(value) => ExprKind::Literal(Literal::Bool(*value)),
            ast::Const::Int(value) => ExprKind::Literal(Literal::Int(*value)),
            ast::Const::Str(value) => ExprKind::Literal(Literal::Str(value.as_str().into())),
            ast::Const::Sym(symbol) => ExprKind::Literal(Literal::Sym(self.symbol(*symbol))),
            ast::Const::F64(_) => ExprKind::Float,
            ast::Const::Bin(_) => ExprKind::Bin,
            ast::Const::Error => ExprKind::Error,
        }
    }

    fn pattern_class(&self, test: &ast::TypePattern) -> Option<DeclId> {
        match self
            .lower
            .tables
            .written(self.lower.unit, test.class.ident.span)
        {
            Some(Referent::Decl(decl)) if self.lower.tables.decl(*decl).kind == DeclKind::Class => {
                Some(*decl)
            }
            _ => None,
        }
    }

    /// Blocks matching sub-patterns in turn, as [`Self::nested_lets`] does, which
    /// continue to `then` once all match, or to `else_` at the first that doesn't.
    /// Returns the first, or `then` if there are none.
    fn nested_tests(
        &mut self,
        nested: Nested<'u>,
        frame: &Rc<Frame<'u>>,
        then: BlockId,
        else_: BlockId,
    ) -> BlockId {
        if nested.is_empty() {
            return then;
        }
        let from = self.bb;
        let entry = self.block();
        self.switch(entry);
        let mut pending: Nested<'u> = nested.into_iter().rev().collect();
        while let Some((var, pattern, span)) = pending.pop() {
            if let ast::Pattern::Alt(alt) = pattern {
                let join = if pending.is_empty() {
                    then
                } else {
                    self.block()
                };
                let entry = self.alternatives(var, alt, span, frame, Some(else_), join);
                self.goto(entry);
                if !pending.is_empty() {
                    self.switch(join);
                }
                continue;
            }
            if let ast::Pattern::Constant {
                value: constant, ..
            } = pattern
            {
                let kind = self.pattern_constant_kind(constant);
                let clone = || expr(clone_constant(&kind), span);
                let comparison = clone();
                let rejected = clone();
                let value = expr(kind, span);
                let after = if pending.is_empty() {
                    then
                } else {
                    self.block()
                };
                let failure = self.landing(
                    else_,
                    vec![Assume {
                        var,
                        relation: Relation::Exact,
                        negated: true,
                        against: Against::Value(rejected),
                    }],
                );
                let success = self.landing(
                    after,
                    vec![Assume {
                        var,
                        relation: Relation::Exact,
                        negated: false,
                        against: Against::Value(value),
                    }],
                );
                self.end(Terminal::If {
                    cond: synthetic(
                        ExprKind::Binary {
                            op: Op::EqEq,
                            operands: Box::new([
                                Item::Pos(expr(ExprKind::Copy(var), span)),
                                Item::Pos(comparison),
                            ]),
                        },
                        span,
                    ),
                    then: success,
                    else_: failure,
                });
                if !pending.is_empty() {
                    self.switch(after);
                }
                continue;
            }
            if let ast::Pattern::TypeTest(test) = pattern {
                let class = self.pattern_class(test);
                let after = self.block();
                let assume = |negated| {
                    class
                        .into_iter()
                        .map(|class| Assume {
                            var,
                            relation: Relation::Upper,
                            negated,
                            against: Against::Decl(class),
                        })
                        .collect()
                };
                let failure = self.landing(else_, assume(true));
                let success = self.landing(after, assume(false));
                self.end(Terminal::If {
                    cond: synthetic(
                        ExprKind::TypeTest {
                            value: Box::new(expr(ExprKind::Copy(var), span)),
                            #[cfg(feature = "debug")]
                            class,
                        },
                        span,
                    ),
                    then: success,
                    else_: failure,
                });
                self.switch(after);
                pending.push((var, &test.pattern, span));
                continue;
            }
            let (pattern, inner) = self.pattern(pattern, frame);
            pending.extend(inner.into_iter().rev());
            let next = if pending.is_empty() {
                then
            } else {
                self.block()
            };
            // A name inside a tested pattern captures even a falsy value.
            if matches!(pattern, Pattern::Bind(_)) {
                self.emit(Step::Let {
                    pattern,
                    value: expr(ExprKind::Copy(var), span),
                    expected: None,
                });
                self.goto(next);
            } else {
                let else_ = self.landing(else_, mismatch(var, &pattern).into_iter().collect());
                self.end(Terminal::Unpack {
                    pattern,
                    value: expr(ExprKind::Copy(var), span),
                    expected: None,
                    then: next,
                    else_,
                });
            }
            if !pending.is_empty() {
                self.switch(next);
            }
        }
        self.switch(from);
        entry
    }

    /// Blocks matching `var` against alternatives in turn, continuing to `join`
    /// on a match. If none matches, the last continues to `else_`, or raises
    /// without one. Defaults join after the whole pattern. Returns the first.
    fn alternatives(
        &mut self,
        var: VarId,
        alt: &'u ast::Alternation,
        span: diag::Span,
        frame: &Rc<Frame<'u>>,
        else_: Option<BlockId>,
        join: BlockId,
    ) -> BlockId {
        let from = self.bb;
        let mut next = else_;
        for (index, pattern) in alt.alts.iter().enumerate().rev() {
            let entry = match next {
                Some(else_) => self.nested_tests(vec![(var, pattern, span)], frame, join, else_),
                // The last alternative of a plain pattern has no mismatch edge
                None => {
                    debug_assert_eq!(index + 1, alt.alts.len());
                    let entry = self.block();
                    self.switch(entry);
                    self.nested_lets(vec![(var, pattern, span)], frame);
                    self.goto(join);
                    entry
                }
            };
            next = Some(entry);
        }
        self.switch(from);
        next.expect("an alternative")
    }

    /// Join the defaults of pattern items bound in `frame` into their variables, and
    /// those of their sub-patterns where they occur. A default may read the
    /// pattern's earlier bindings and captures, so it's a step after the binding.
    pub(super) fn defaults(
        &mut self,
        items: &'u [PatItem],
        frame: &Rc<Frame<'u>>,
        may_be_absent: bool,
    ) {
        self.in_frame(frame, |scope| {
            for item in items {
                let (PatItem::Pos { bind, default, .. }
                | PatItem::Key { bind, default, .. }
                | PatItem::ConstKey { bind, default, .. }) = item
                else {
                    continue;
                };
                let ident = match bind {
                    PatBind::Ident(ident) => ident,
                    PatBind::Nested { pattern, .. } => {
                        scope.pattern_defaults(
                            pattern,
                            frame,
                            may_be_absent || bind.optional().is_some(),
                        );
                        continue;
                    }
                };
                let (Some(default), Some(var)) = (default, scope.var(ident)) else {
                    continue;
                };
                let value = scope.expr(&default.expr);
                scope.emit(Step::Default { var, value });
            }
        });
    }

    /// Join the defaults of a pattern bound in `frame`. `may_be_absent` says
    /// whether an optional ancestor can leave its value absent, so a collapsed
    /// binding's default can apply. It is syntactic, not a flow presence fact.
    pub(super) fn pattern_defaults(
        &mut self,
        pattern: &'u ast::Pattern,
        frame: &Rc<Frame<'u>>,
        may_be_absent: bool,
    ) {
        match pattern {
            ast::Pattern::Unpack(items) => self.defaults(items, frame, may_be_absent),
            ast::Pattern::TypeTest(test) => {
                self.pattern_defaults(&test.pattern, frame, may_be_absent)
            }
            ast::Pattern::Ident(PatIdent {
                ident,
                default: Some(default),
                ..
            }) if may_be_absent => {
                self.in_frame(frame, |scope| {
                    if let Some(var) = scope.var(ident) {
                        let value = scope.expr(&default.expr);
                        scope.emit(Step::Default { var, value });
                    }
                });
            }
            // Matching has joined the bindings. Join every alternative's defaults
            // conservatively, after earlier items' defaults; only the first can
            // supply a collapsed default when an optional ancestor is absent.
            ast::Pattern::Alt(alt) => {
                for (index, pattern) in alt.alts.iter().enumerate() {
                    self.pattern_defaults(pattern, frame, may_be_absent && index == 0);
                }
            }
            ast::Pattern::Constant { .. } | ast::Pattern::Ident(_) => {}
        }
    }

    /// The target of an edge that binds a pattern: a new block matching the
    /// sub-patterns `nested` and joining its defaults, on the way to `target`, if
    /// there are any
    pub(super) fn defaulted(
        &mut self,
        pattern: &'u ast::Pattern,
        nested: Nested<'u>,
        frame: &Rc<Frame<'u>>,
        target: BlockId,
    ) -> BlockId {
        if nested.is_empty() && !pattern_has_default(pattern) {
            return target;
        }
        let from = self.bb;
        let block = self.block();
        self.switch(block);
        self.nested_lets(nested, frame);
        self.pattern_defaults(pattern, frame, false);
        self.goto(target);
        self.switch(from);
        block
    }

    /// The variable a pattern binds a name to, or a stand-in if it's unresolved
    pub(super) fn binding(&mut self, ident: &Ident, annot: Option<&ast::Annot>) -> VarId {
        let var = self.var(ident).unwrap_or_else(|| self.synthetic());
        self.annotate(var, annot);
        var
    }

    /// A pattern's items, adding the sub-patterns they leave to match to `nested`
    pub(super) fn pattern_items(
        &mut self,
        items: &'u [PatItem],
        nested: &mut Nested<'u>,
    ) -> Vec<PatternItem> {
        items
            .iter()
            .map(|item| self.pattern_item(item, nested))
            .collect()
    }

    /// The variable a pattern item binds: its name's, or for a sub-pattern, a
    /// synthetic one that the sub-pattern, added to `nested`, matches later
    fn item_binding(
        &mut self,
        bind: &'u PatBind,
        annot: Option<&ast::Annot>,
        nested: &mut Nested<'u>,
    ) -> VarId {
        match bind {
            PatBind::Ident(ident) => self.binding(ident, annot),
            PatBind::Nested { pattern, .. } => {
                let var = self.synthetic();
                nested.push((var, pattern, self.locate(bind.span())));
                var
            }
        }
    }

    /// A pattern item, without its default, which [`Self::defaults`] joins after the
    /// pattern binds
    fn pattern_item(&mut self, item: &'u PatItem, nested: &mut Nested<'u>) -> PatternItem {
        let (key, var) = match item {
            PatItem::Pos { bind, ty, .. } => (
                PatternKey::Pos,
                self.item_binding(bind, ty.as_deref(), nested),
            ),
            PatItem::Key {
                key_span, bind, ty, ..
            } => (
                PatternKey::Key(self.symbol(*key_span)),
                self.item_binding(bind, ty.as_deref(), nested),
            ),
            PatItem::ConstKey {
                key_expr,
                key_const,
                bind,
                ty,
                ..
            } => {
                let key = PatternKey::ConstKey(
                    self.pattern_constant(key_const, self.locate(key_expr.span())),
                );
                (key, self.item_binding(bind, ty.as_deref(), nested))
            }
            PatItem::Rest { kind, ident, .. } => {
                return PatternItem {
                    key: PatternKey::Rest(*kind),
                    var: ident.as_ref().and_then(|ident| self.var(ident)),
                    default: false,
                };
            }
        };
        PatternItem {
            key,
            var: Some(var),
            default: has_default(item),
        }
    }

    /// Branch on an `if` or `while` condition, binding its pattern, if it has one,
    /// in `frame` on the success edge
    pub(super) fn test(
        &mut self,
        cond: &'u ast::Expr,
        bind: Option<&'u CondPattern>,
        frame: &Rc<Frame<'u>>,
        then: BlockId,
        else_: BlockId,
    ) {
        let Some(bind) = bind else {
            self.cond(cond, then, else_);
            return;
        };
        let value = self.expr(cond);
        self.test_pattern(value, &bind.pattern, true, frame, then, else_);
    }

    /// Branch on whether `pattern` matches `value`, binding it in `frame` on the
    /// success edge. With `truthy`, a lone name also tests the value's
    /// truthiness, as `if let` does; otherwise it always matches.
    pub(super) fn test_pattern(
        &mut self,
        value: Expr,
        pattern: &'u ast::Pattern,
        truthy: bool,
        frame: &Rc<Frame<'u>>,
        then: BlockId,
        else_: BlockId,
    ) {
        let span = value.span;
        match pattern {
            ast::Pattern::Ident(PatIdent { ident, ty, .. }) if !truthy => {
                let var = self.in_frame(frame, |scope| scope.binding(ident, ty.as_deref()));
                self.emit(Step::Let {
                    pattern: Pattern::Bind(var),
                    value,
                    expected: None,
                });
                self.goto(then);
            }
            // A name binds the value itself, on its truthiness
            ast::Pattern::Ident(PatIdent { ident, ty, .. }) => {
                self.push(value);
                self.emit(Step::Dup);
                let bound = self.block();
                let failed = self.block();
                self.end(Terminal::If {
                    cond: expr(ExprKind::Operand, span),
                    then: bound,
                    else_: failed,
                });
                let var = self.in_frame(frame, |scope| scope.binding(ident, ty.as_deref()));
                self.switch(bound);
                self.emit(Step::Let {
                    pattern: Pattern::Bind(var),
                    value: expr(ExprKind::Operand, span),
                    expected: None,
                });
                self.goto(then);
                self.switch(failed);
                self.emit(Step::Pop);
                self.goto(else_);
            }
            ast::Pattern::TypeTest(_) | ast::Pattern::Constant { .. } | ast::Pattern::Alt(_) => {
                let expected = self.pattern_expectation(pattern).map(Expect::into_hint);
                let var = self.materialize_expected(value, expected);
                let then = self.defaulted(pattern, Vec::new(), frame, then);
                let entry = self.nested_tests(vec![(var, pattern, span)], frame, then, else_);
                self.goto(entry);
            }
            pattern @ ast::Pattern::Unpack(_) => {
                let expected = self.pattern_expectation(pattern).map(Expect::into_hint);
                let (bound, nested) = self.pattern(pattern, frame);
                let then = self.defaulted(pattern, Vec::new(), frame, then);
                let then = self.nested_tests(nested, frame, then, else_);
                let assume = match value.kind {
                    ExprKind::Var(var) | ExprKind::Copy(var) => mismatch(var, &bound),
                    _ => None,
                };
                let else_ = self.landing(else_, assume.into_iter().collect());
                self.end(Terminal::Unpack {
                    pattern: bound,
                    value,
                    expected,
                    then,
                    else_,
                });
            }
        }
    }

    /// Branch on whether a `match` arm's pattern matches `value`, then on its
    /// guard, if it has one, binding both in `frame` on the way to `body`
    pub(super) fn test_arm(
        &mut self,
        value: Expr,
        pattern: &'u ast::Pattern,
        guard: Option<&'u Guard>,
        frame: &Rc<Frame<'u>>,
        body: BlockId,
        fallback: BlockId,
    ) {
        let entry = if guard.is_some() { self.block() } else { body };
        self.test_pattern(value, pattern, false, frame, entry, fallback);
        if let Some(guard) = guard {
            self.switch(entry);
            self.in_frame(frame, |scope| {
                scope.test(&guard.expr, guard.bind.as_ref(), frame, body, fallback)
            });
        }
    }

    /// Synthesize a fixed expectation from a pattern's annotations and shape.
    /// A lone annotated name gives an exact expectation; unpack patterns,
    /// constants, type tests, and alternations give soft hints (`Expect::Hint`)
    /// so refutable patterns never report misfits or widen unannotated items.
    /// A bare unannotated name gives `None`.
    pub(super) fn pattern_expectation(&self, pattern: &ast::Pattern) -> Option<Expect> {
        match pattern {
            ast::Pattern::Ident(PatIdent { ty, .. }) => ty
                .as_deref()
                .and_then(|annot| self.annotation(annot))
                .map(Expect::Exact),
            ast::Pattern::Constant { value, .. } => self.const_type(value).map(Expect::Hint),
            ast::Pattern::TypeTest(test) => {
                let class = self.pattern_class(test);
                if let Some(class) = class
                    && !matches!(
                        self.lower.db.ty(self.lower.db.declaration(class).ty),
                        Type::Quantified { .. }
                    )
                {
                    return Some(Expect::Hint(self.lower.db.intern(Type::Decl(class))));
                }
                self.pattern_expectation(&test.pattern)
                    .map(Expect::into_hint)
            }
            ast::Pattern::Alt(alt) => {
                let members: Vec<UnionMember> = alt
                    .alts
                    .iter()
                    .map(|pat| Some(UnionMember::Type(self.pattern_expectation(pat)?.ty())))
                    .collect::<Option<_>>()?;
                if members.is_empty() {
                    return None;
                }
                Some(Expect::Hint(
                    self.lower.db.intern(Type::Union(members.into())),
                ))
            }
            ast::Pattern::Unpack(items) => self.unpack_expectation(items),
        }
    }

    /// Synthesize a soft expectation for a `match` scrutinee as the union of
    /// its arms' pattern expectations. If any arm gives `None` (such as a bare
    /// catch-all name), the whole `match` gives `None`.
    pub(super) fn match_expectation<B>(&self, arms: &[Arm<B>]) -> Option<Expect> {
        if arms.is_empty() {
            return None;
        }
        let members: Vec<UnionMember> = arms
            .iter()
            .map(|arm| {
                Some(UnionMember::Type(
                    self.pattern_expectation(&arm.pattern)?.ty(),
                ))
            })
            .collect::<Option<_>>()?;
        Some(Expect::Hint(
            self.lower.db.intern(Type::Union(members.into())),
        ))
    }

    /// Synthesize `Unpack[{...}]` from an unpack pattern's items
    fn unpack_expectation(&self, items: &[PatItem]) -> Option<Expect> {
        let db = self.lower.db;
        let top = db.top();
        let mut schema_items = Vec::with_capacity(items.len());
        for item in items {
            let multiplicity = match has_default(item) {
                true => Multiplicity::Optional,
                false => Multiplicity::Required,
            };
            let item_ty = |bind: &PatBind, ty: Option<&ast::Annot>| match bind {
                PatBind::Ident(_) => ty.and_then(|annot| self.annotation(annot)).unwrap_or(top),
                PatBind::Nested { pattern, .. } => self
                    .pattern_expectation(pattern)
                    .map(Expect::ty)
                    .unwrap_or(top),
            };
            match item {
                PatItem::Pos { bind, ty, .. } => {
                    let value = item_ty(bind, ty.as_deref());
                    schema_items.push(SchemaItem {
                        multiplicity,
                        element: Element::Positional(value),
                    });
                }
                PatItem::Key {
                    key_span, bind, ty, ..
                } => {
                    let key = db.intern(Type::Literal(Literal::Sym(self.symbol(*key_span))));
                    let value = item_ty(bind, ty.as_deref());
                    schema_items.push(SchemaItem {
                        multiplicity,
                        element: Element::Keyed { key, value },
                    });
                }
                PatItem::ConstKey {
                    key_const,
                    bind,
                    ty,
                    ..
                } => {
                    let key = self.const_type(key_const)?;
                    let value = item_ty(bind, ty.as_deref());
                    schema_items.push(SchemaItem {
                        multiplicity,
                        element: Element::Keyed { key, value },
                    });
                }
                PatItem::Rest { kind, ty, .. } => {
                    let annot = ty.as_deref().and_then(|annot| self.annotation(annot));
                    match annot {
                        Some(schema) if db.kind(schema) == Kind::Schema => {
                            schema_items.push(SchemaItem {
                                multiplicity: Multiplicity::Required,
                                element: Element::Include(schema),
                            });
                        }
                        other => {
                            let elem = other.unwrap_or(top);
                            if *kind != RestKind::Key {
                                schema_items.push(SchemaItem {
                                    multiplicity: Multiplicity::Repeated,
                                    element: Element::Positional(elem),
                                });
                            }
                            if *kind != RestKind::Pos {
                                schema_items.push(SchemaItem {
                                    multiplicity: Multiplicity::Repeated,
                                    element: Element::Keyed {
                                        key: top,
                                        value: elem,
                                    },
                                });
                            }
                        }
                    }
                }
            }
        }
        let schema = db.intern(Type::Schema(schema_items.into()));
        self.unpack_type(schema).map(Expect::Hint)
    }

    /// `Unpack[schema, Unknown, Unknown, Unknown]`, leaving the rest proxies
    /// unchecked so nested `Unpack` expectations don't multiply through
    /// `UnpackRest` at every level
    fn unpack_type(&self, schema: TypeId) -> Option<TypeId> {
        let unpack = self.lower.tables.designated_decl(Designated::Unpack)?;
        let db = self.lower.db;
        let Type::Quantified { binders, .. } = db.ty(db.declaration(unpack).ty) else {
            return None;
        };
        let mut args = vec![db.unknown(); binders.len()];
        args[0] = schema;
        Some(db.intern(Type::Apply {
            base: db.intern(Type::Decl(unpack)),
            args: args.into_iter().map(Argument::Positional).collect(),
            kind: Kind::Type,
        }))
    }

    /// The regular type of a folded constant pattern or constant key
    fn const_type(&self, value: &ast::Const) -> Option<TypeId> {
        let db = self.lower.db;
        match value {
            ast::Const::Nil => Some(db.intern(Type::Literal(Literal::Nil))),
            ast::Const::Bool(b) => Some(db.intern(Type::Literal(Literal::Bool(*b)))),
            ast::Const::Int(n) => Some(db.intern(Type::Literal(Literal::Int(*n)))),
            ast::Const::Str(s) => Some(db.intern(Type::Literal(Literal::Str(s.as_str().into())))),
            ast::Const::Sym(sym) => Some(db.intern(Type::Literal(Literal::Sym(self.symbol(*sym))))),
            ast::Const::F64(_) => self
                .lower
                .tables
                .designated_decl(Designated::Float)
                .map(|decl| db.intern(Type::Decl(decl))),
            ast::Const::Bin(_) => self
                .lower
                .tables
                .designated_decl(Designated::Bin)
                .map(|decl| db.intern(Type::Decl(decl))),
            ast::Const::Error => None,
        }
    }
}

/// Clone a constant [`ExprKind`] produced by [`Scope::pattern_constant_kind`]
fn clone_constant(kind: &ExprKind) -> ExprKind {
    match kind {
        ExprKind::Literal(lit) => ExprKind::Literal(lit.clone()),
        ExprKind::Float => ExprKind::Float,
        ExprKind::Bin => ExprKind::Bin,
        ExprKind::Error => ExprKind::Error,
        _ => unreachable!("only constant pattern kinds are cloned"),
    }
}

/// The narrowing of `var` on the mismatch edge of `pattern`, which drops the
/// members the pattern always matches. A pattern with a constant key has none.
fn mismatch(var: VarId, pattern: &Pattern) -> Option<Assume> {
    let Pattern::Unpack { items, .. } = pattern else {
        return None;
    };
    let items = items
        .iter()
        .map(|item| {
            let key = match item.key {
                PatternKey::Pos => PatternKey::Pos,
                PatternKey::Key(key) => PatternKey::Key(key),
                PatternKey::Rest(kind) => PatternKey::Rest(kind),
                PatternKey::ConstKey(_) => return None,
            };
            Some(PatternItem {
                key,
                var: None,
                default: item.default,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Assume {
        var,
        relation: Relation::Upper,
        negated: true,
        against: Against::Shape(items.into()),
    })
}

/// Whether any item has a default, at any level
fn pattern_has_default(pattern: &ast::Pattern) -> bool {
    match pattern {
        ast::Pattern::Constant { .. } => false,
        ast::Pattern::Ident(ident) => ident.default.is_some(),
        ast::Pattern::Unpack(items) => any_default(items),
        ast::Pattern::TypeTest(test) => pattern_has_default(&test.pattern),
        ast::Pattern::Alt(alt) => alt.alts.iter().any(pattern_has_default),
    }
}

fn any_default(items: &[PatItem]) -> bool {
    items.iter().any(|item| match item {
        PatItem::Pos { bind, default, .. }
        | PatItem::Key { bind, default, .. }
        | PatItem::ConstKey { bind, default, .. } => {
            default.is_some()
                || matches!(bind, PatBind::Nested { pattern, .. }
                    if pattern_has_default(pattern))
        }
        PatItem::Rest { .. } => false,
    })
}

fn has_default(item: &PatItem) -> bool {
    match item {
        PatItem::Pos { bind, default, .. }
        | PatItem::Key { bind, default, .. }
        | PatItem::ConstKey { bind, default, .. } => default.is_some() || bind.optional().is_some(),
        PatItem::Rest { .. } => false,
    }
}
