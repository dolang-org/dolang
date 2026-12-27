//! Statements, blocks, and control flow.

use std::{mem, rc::Rc};

use dolang_util::alias;

use super::{
    Ctx, End, Job, Scope, expr,
    jump::Loop,
    nil,
    scope::{Entry, Frame},
};
use crate::{
    ast::{
        self, Arm, Assign, Block, For, If, IfBranch, LValue, Match, PrimStmt, Return, Stmt, While,
        visit::Node,
    },
    diag,
    source::Span,
    typeck::cfg::{
        BlockId, ElseKind, EscapeKind, Expect, Expr, ExprKind, Item, Pattern, Step, Target,
        Terminal, VarFlags, VarId,
    },
};

impl<'u> Scope<'_, '_, 'u> {
    /// Lower statements in order, the last one's value going to `dest`. Returns
    /// whether control left the block.
    pub(super) fn stmts(&mut self, stmts: &'u [Stmt], dest: Option<VarId>) -> bool {
        for (index, stmt) in stmts.iter().enumerate() {
            let dest = if index + 1 == stmts.len() { dest } else { None };
            if self.stmt(stmt, dest) {
                return true;
            }
        }
        if stmts.is_empty() {
            self.value_nil(dest, diag::INVALID_SPAN);
        }
        false
    }

    fn stmt(&mut self, stmt: &'u Stmt, dest: Option<VarId>) -> bool {
        let span = stmt.span();
        match stmt {
            Stmt::NlGuard(guard) => {
                // Closures created in the statement may jump to targets here, which
                // are found once the closures are lowered
                let next = self.block();
                self.end(Terminal::Guard {
                    next,
                    targets: alias::Box::default(),
                });
                let guard_block = self.bb;
                self.lower
                    .guards
                    .borrow_mut()
                    .entry(guard_block)
                    .or_default();
                self.switch(next);
                let outer = self.ctx.guard.replace(guard_block);
                let left = self.stmt(&guard.body, dest);
                self.ctx.guard = outer;
                return left;
            }
            Stmt::Prim(prim) => self.prim(prim, dest),
            Stmt::Let(node) => {
                let mut expected = self.pattern_expectation(&node.bind);
                if node.else_branch.is_some() {
                    expected = expected.map(Expect::into_hint);
                }
                let value = self.prim_value(&node.rhs, expected);
                if let Some((body, span)) = &node.else_branch {
                    self.binding_else(&node.bind, value, body, *span, ElseKind::Let, dest);
                } else {
                    self.bind(&node.bind, value, expected, dest);
                }
            }
            Stmt::Bind(node) => {
                let mut expected = self.pattern_expectation(&node.bind);
                if node.else_branch.is_some() {
                    expected = expected.map(Expect::into_hint);
                }
                let value = self.expr(&node.expr);
                if let Some((body, span)) = &node.else_branch {
                    self.binding_else(&node.bind, value, body, *span, ElseKind::Bind, dest);
                } else {
                    self.bind(&node.bind, value, expected, dest);
                }
            }
            Stmt::Assign(node) => self.assignment(node, dest),
            Stmt::Break(..) => {
                self.loop_jump(false, span);
                return true;
            }
            Stmt::Continue(..) => {
                self.loop_jump(true, span);
                return true;
            }
            Stmt::Return(Return { expr: value, .. }) => {
                let value = match value {
                    Some(value) => self.expr(value),
                    None => nil(self.locate(span)),
                };
                self.return_(value, span);
                return true;
            }
            Stmt::Throw(node) => {
                let value = self.expr(&node.expr);
                self.end(Terminal::Throw(value));
                return true;
            }
            Stmt::While(node) => {
                self.while_(node);
                self.value_nil(dest, self.locate(span));
            }
            Stmt::Loop(node) => {
                self.loop_(node);
                self.value_nil(dest, self.locate(span));
            }
            Stmt::For(node) => {
                self.for_(node);
                self.value_nil(dest, self.locate(span));
            }
            Stmt::Def(def) if def.is_type_only() => self.value_nil(dest, self.locate(span)),
            Stmt::Def(def) => self.def(def, dest),
            Stmt::Class(class) if class.is_protocol() => self.value_nil(dest, self.locate(span)),
            Stmt::Class(class) => self.class(class, dest),
            Stmt::Import(import) => {
                self.import(import);
                self.value_nil(dest, self.locate(span));
            }
            Stmt::TypeAlias(_) | Stmt::TypeFamily(_) => self.value_nil(dest, self.locate(span)),
        }
        false
    }

    /// Assign each item an import binds the module's export, spanned as the item's
    /// name there. Module imports bind names that lowering resolves itself.
    fn import(&self, import: &'u ast::Import) {
        for element in &import.elements {
            let ast::ImportElement::Items { items, .. } = element else {
                continue;
            };
            for node in items {
                if let Some(Entry::Item {
                    module,
                    item,
                    var: Some(var),
                }) = self.entry(node.bind().res)
                {
                    let value = self.lower.import(module, Some(self.lower.symbol(item)));
                    self.assign(var, expr(value, self.locate(node.item())));
                }
            }
        }
    }

    pub(super) fn value_nil(&self, dest: Option<VarId>, span: diag::Span) {
        if let Some(dest) = dest {
            self.assign(dest, nil(span));
        }
    }

    fn prim(&mut self, prim: &'u PrimStmt, dest: Option<VarId>) {
        match prim {
            PrimStmt::Expr(node) => {
                let value = self.expr(node);
                match dest {
                    Some(dest) => self.assign(dest, value),
                    None => self.emit(Step::Eval(value)),
                }
            }
            PrimStmt::If(node) => self.if_(node, dest),
            PrimStmt::Match(node) => self.match_(node, dest),
            PrimStmt::Try(node) => self.try_(node, dest),
        }
    }

    /// The value of a statement's right-hand side. An `if`, `match` or `try` leaves it in a
    /// synthetic variable, carrying `expected` to its leaves when present.
    fn prim_value(&mut self, prim: &'u PrimStmt, expected: Option<Expect>) -> Expr {
        match prim {
            PrimStmt::Expr(node) => self.expr(node),
            PrimStmt::If(_) | PrimStmt::Match(_) | PrimStmt::Try(_) => {
                let var = self.synthetic_expected(expected);
                self.prim(prim, Some(var));
                expr(ExprKind::Copy(var), self.locate(prim.span()))
            }
        }
    }

    /// Bind a synthetic variable to a value
    pub(super) fn temporary(&self, value: Expr) -> VarId {
        let var = self.synthetic();
        self.emit(Step::Let {
            pattern: Pattern::Bind(var),
            value,
            expected: None,
        });
        var
    }

    /// Match a binding, continuing in this frame or leaving through its failure body.
    fn binding_else(
        &mut self,
        pattern: &'u ast::Pattern,
        value: Expr,
        body: &'u Block,
        span: Span,
        kind: ElseKind,
        dest: Option<VarId>,
    ) {
        let success = self.block();
        let failed = self.block();
        let fallthrough = self.block();
        let frame = self.ctx.frame.clone();
        self.test_pattern(value, pattern, true, &frame, success, failed);
        let ctx = Ctx {
            frame: self.block_frame(body),
            ..self.ctx.clone()
        };
        self.queue_block(failed, ctx, body, None, fallthrough);
        self.switch(fallthrough);
        self.end(Terminal::ElseFallthrough {
            span: self.locate(span),
            kind,
        });
        self.switch(success);
        self.value_nil(dest, self.locate(pattern.span()));
    }

    /// Bind a pattern to a value, whose operands are the only ones on the stack
    fn bind(
        &mut self,
        pattern: &'u ast::Pattern,
        value: Expr,
        expected: Option<Expect>,
        dest: Option<VarId>,
    ) {
        let span = value.span;
        if matches!(
            pattern,
            ast::Pattern::TypeTest(_) | ast::Pattern::Constant { .. } | ast::Pattern::Alt(_)
        ) {
            let var = self.materialize_expected(value, expected);
            let frame = self.ctx.frame.clone();
            self.nested_lets(vec![(var, pattern, self.locate(pattern.span()))], &frame);
            self.pattern_defaults(pattern, &frame, false);
            self.value_nil(dest, span);
            return;
        }
        let frame = self.ctx.frame.clone();
        let (bound, nested) = self.pattern(pattern, &frame);
        let expected = match bound {
            Pattern::Bind(_) => None,
            Pattern::Unpack { .. } => expected,
        };
        self.emit(Step::Let {
            pattern: bound,
            value,
            expected,
        });
        self.nested_lets(nested, &frame);
        self.pattern_defaults(pattern, &frame, false);
        self.value_nil(dest, span);
    }

    fn assignment(&mut self, node: &'u Assign, dest: Option<VarId>) {
        let span = node.equal_span;
        if let LValue::Ident(ident) = &node.lhs {
            let var = self.var(ident);
            let expected = var
                .and_then(|var| self.graph().var(var).annotation)
                .map(Expect::Exact);
            let value = self.prim_value(&node.rhs, expected);
            let Some(var) = var else {
                self.emit(Step::Eval(value));
                self.value_nil(dest, self.locate(span));
                return;
            };
            self.assigned(var);
            self.assign(var, value);
            self.value_nil(dest, self.locate(span));
            return;
        }
        if let LValue::Field { object, field, .. } | LValue::PrivateField { object, field, .. } =
            &node.lhs
            && let private = matches!(node.lhs, LValue::PrivateField { .. })
            && let Some((var, dispatches)) = self.own_field(object, *field, private)
        {
            let expected = self.graph().var(var).annotation.map(Expect::Exact);
            let value = self.prim_value(&node.rhs, expected);
            // A setter overriding the field may observe the others
            if dispatches {
                self.emit(Step::Escape {
                    span: self.locate(object.span()),
                    kind: EscapeKind::Use,
                    except: Some(var),
                    supers: true,
                });
            }
            self.assign(var, value);
            self.value_nil(dest, self.locate(span));
            return;
        }
        // The target's operands would lie below the value's, so a value that is
        // lowered to blocks is bound first
        let early = (!matches!(node.rhs, PrimStmt::Expr(_))).then(|| {
            let value = self.prim_value(&node.rhs, None);
            self.temporary(value)
        });
        let value = |scope: &mut Self| match early {
            Some(var) => expr(ExprKind::Copy(var), scope.locate(node.rhs.span())),
            None => scope.prim_value(&node.rhs, None),
        };
        let target = match &node.lhs {
            LValue::Ident(_) => unreachable!("assigned above"),
            LValue::Field { object, field, .. } => match self.import_path(object) {
                // A module's member is the module's export
                Some(ExprKind::Import { module, item: None }) => Target::Import {
                    module,
                    item: self.lower.symbol(self.text(*field)),
                    span: self.locate(object.span() | *field),
                    value: value(self),
                },
                _ => Target::Field {
                    object: self.expr(object),
                    member: self.member_key(*field, false, false),
                    value: Box::new(Item::Pos(value(self))),
                    span: self.locate(object.span() | node.rhs.span()),
                },
            },
            LValue::PrivateField { object, field, .. } => Target::Field {
                object: self.expr(object),
                member: self.member_key(*field, false, true),
                value: Box::new(Item::Pos(value(self))),
                span: self.locate(object.span() | node.rhs.span()),
            },
            LValue::Index { exprs, .. } => {
                let object = self.expr(&exprs[0]);
                let index = Item::Pos(self.expr(&exprs[1]));
                Target::Index {
                    object,
                    args: Box::new([index, Item::Pos(value(self))]),
                    span: self.locate(exprs[0].span() | node.rhs.span()),
                }
            }
        };
        self.emit(Step::Assign(target));
        self.value_nil(dest, self.locate(span));
    }

    /// Run `f` in `frame`
    pub(super) fn in_frame<R>(
        &mut self,
        frame: &Rc<Frame<'u>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let outer = mem::replace(&mut self.ctx.frame, frame.clone());
        let result = f(self);
        self.ctx.frame = outer;
        result
    }

    /// A new scope for a statement block
    pub(super) fn block_frame(&self, block: &'u Block) -> Rc<Frame<'u>> {
        self.lower.frame(
            self.ctx.func,
            Some(self.ctx.frame.clone()),
            &block.vars,
            &block.stmts,
            None,
        )
    }

    /// Queue a block's statements to start at `bb`, continuing at `next` in the
    /// current `finally` context
    pub(super) fn queue_block(
        &self,
        bb: BlockId,
        ctx: Ctx<'u>,
        block: &'u Block,
        dest: Option<VarId>,
        next: BlockId,
    ) {
        let end = End::Goto {
            target: next,
            finally: self.ctx.finally.clone(),
        };
        self.queue(
            bb,
            ctx,
            Job::Block {
                stmts: &block.stmts,
                dest,
                end,
            },
        );
    }

    fn if_(&mut self, node: &'u If<Block>, dest: Option<VarId>) {
        let complete = node.else_branch.is_some();
        let join = self.block();
        self.if_chain(
            node,
            join,
            complete || dest.is_some(),
            Self::block_frame,
            |scope, branch, frame, body| {
                let ctx = Ctx {
                    frame,
                    ..scope.ctx.clone()
                };
                scope.queue_block(body, ctx, &branch.body, dest, join);
            },
        );
        if let Some((block, _)) = &node.else_branch {
            let ctx = Ctx {
                frame: self.block_frame(block),
                ..self.ctx.clone()
            };
            self.queue_block(self.bb, ctx, block, dest, join);
        }
        if !complete && dest.is_some() {
            self.value_nil(dest, self.locate(node.tbranch.span));
            self.goto(join);
        }
        self.switch(join);
    }

    /// Lower the branches of an `if` of either form: test each condition in turn,
    /// running `on_branch` with the branch's frame in the block where its body
    /// starts, and finish in the block after the last test fails.  That block is
    /// `join` only when the last branch can fall straight through to it, so
    /// `need_fallback` says whether something, such as an `else`, follows.
    pub(super) fn if_chain<B>(
        &mut self,
        node: &'u If<B>,
        join: BlockId,
        need_fallback: bool,
        frame: impl Fn(&Self, &'u B) -> Rc<Frame<'u>>,
        mut on_branch: impl FnMut(&mut Self, &'u IfBranch<B>, Rc<Frame<'u>>, BlockId),
    ) {
        let branches: Vec<&IfBranch<B>> = std::iter::once(&node.tbranch)
            .chain(node.elif_branches.iter().map(|(branch, _)| branch))
            .collect();
        for (index, branch) in branches.iter().enumerate() {
            let fallback = if index + 1 < branches.len() || need_fallback {
                self.block()
            } else {
                join
            };
            let frame = frame(self, &branch.body);
            let body = self.block();
            self.test(&branch.expr, branch.bind.as_ref(), &frame, body, fallback);
            on_branch(self, branch, frame, body);
            self.switch(fallback);
        }
    }

    fn match_(&mut self, node: &'u Match<Block>, dest: Option<VarId>) {
        // With no arm matching anything, the result may be `nil`
        let nil_fallback = dest.is_some() && !node.catch_all();
        let join = self.block();
        self.match_arms(
            node,
            join,
            nil_fallback,
            Self::block_frame,
            |scope, arm, frame, body| {
                let ctx = Ctx {
                    frame,
                    ..scope.ctx.clone()
                };
                scope.queue_block(body, ctx, &arm.body, dest, join);
            },
        );
        if nil_fallback {
            self.value_nil(dest, self.locate(node.match_span));
            self.goto(join);
        }
        self.switch(join);
    }

    /// Lower the arms of a `match` of either form, as [`Self::if_chain`] lowers
    /// an `if`'s branches: evaluate the scrutinee, then test each arm in turn,
    /// running `on_arm` with the arm's frame in the block where its body starts.
    pub(super) fn match_arms<B>(
        &mut self,
        node: &'u Match<B>,
        join: BlockId,
        need_fallback: bool,
        frame: impl Fn(&Self, &'u B) -> Rc<Frame<'u>>,
        mut on_arm: impl FnMut(&mut Self, &'u Arm<B>, Rc<Frame<'u>>, BlockId),
    ) {
        let span = node.scrutinee.span();
        // Later arms test the same variable, which earlier arms' failed tests narrow
        let expected = self.match_expectation(&node.arms);
        let value = self.expr(&node.scrutinee);
        let var = self.materialize_expected(value, expected);
        for (index, arm) in node.arms.iter().enumerate() {
            let fallback = if index + 1 < node.arms.len() || need_fallback {
                self.block()
            } else {
                join
            };
            let frame = frame(self, &arm.body);
            let body = self.block();
            let value = expr(ExprKind::Var(var), self.locate(span));
            self.test_arm(
                value,
                &arm.pattern,
                arm.guard.as_ref(),
                &frame,
                body,
                fallback,
            );
            on_arm(self, arm, frame, body);
            self.switch(fallback);
        }
    }

    fn loop_ctx(&self, frame: Rc<Frame<'u>>, exit: BlockId, next: BlockId) -> Ctx<'u> {
        Ctx {
            frame,
            loop_: Some(Loop {
                exit,
                next,
                finally: self.ctx.finally.clone(),
            }),
            ..self.ctx.clone()
        }
    }

    fn while_(&mut self, node: &'u While) {
        let header = self.block();
        let exit = self.block();
        let body = self.block();
        self.goto(header);
        self.switch(header);
        let frame = self.block_frame(&node.body);
        self.test(&node.expr, node.bind.as_ref(), &frame, body, exit);
        let ctx = self.loop_ctx(frame, exit, header);
        self.queue_block(body, ctx, &node.body, None, header);
        self.switch(exit);
    }

    /// A `loop`, whose exit only a `break` reaches
    fn loop_(&mut self, node: &'u ast::Loop) {
        let header = self.block();
        let exit = self.block();
        let body = self.block();
        self.goto(header);
        self.switch(header);
        self.goto(body);
        let frame = self.block_frame(&node.body);
        let ctx = self.loop_ctx(frame, exit, header);
        self.queue_block(body, ctx, &node.body, None, header);
        self.switch(exit);
    }

    fn for_(&mut self, node: &'u For<Block>) {
        let frame = self.block_frame(&node.body);
        let (header, body, exit) = self.next_head(node, &frame);
        let ctx = self.loop_ctx(frame, exit, header);
        self.queue_block(body, ctx, &node.body, None, header);
        self.switch(exit);
    }

    /// The head of a `for` whose body binds in `frame`: the iteratee, if any, is
    /// bound to the iterator, and the header takes its next item, or without one,
    /// the ambient input's. Returns the header, body and exit blocks, with the
    /// header ended.
    pub(super) fn next_head<B>(
        &mut self,
        node: &'u For<B>,
        frame: &Rc<Frame<'u>>,
    ) -> (BlockId, BlockId, BlockId) {
        let (iter, span) = match &node.expr {
            Some(value) => {
                let iter = match self.entry(node.iter) {
                    Some(Entry::Var(var)) => var,
                    _ => self.synthetic(),
                };
                self.graph().var_mut(iter).flags.insert(VarFlags::ITERATEE);
                let value = self.expr(value);
                let span = value.span;
                self.emit(Step::Let {
                    pattern: Pattern::Bind(iter),
                    value,
                    expected: None,
                });
                (Some(iter), span)
            }
            None => (None, self.locate(node.for_span)),
        };
        let header = self.block();
        let exit = self.block();
        let body = self.block();
        self.goto(header);
        self.switch(header);
        let (pattern, nested) = self.pattern(&node.bind, frame);
        let entry = self.defaulted(&node.bind, nested, frame, body);
        self.end(Terminal::Next {
            iter,
            pattern,
            body: entry,
            exit,
            span,
        });
        (header, body, exit)
    }
}
