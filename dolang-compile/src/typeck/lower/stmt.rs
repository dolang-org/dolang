//! Statements, blocks and functions.

use std::{mem, rc::Rc};

use dolang_util::alias;
use rustc_hash::FxHashMap;

use super::{
    Capture, Ctx, End, Init, Job, Scope, expr,
    expr::is_path,
    jump::{Finally, Loop},
    nil,
    scope::{DeclKey, Entry, Frame},
    synthetic,
};
use crate::{
    ast::{
        self, Arm, Assign, Block, Class, ClassMember, CondPattern, Decorator, Def, FieldDecl,
        FieldInit, For, Function, Guard, Ident, If, IfBranch, LValue, Match, MemberScope, Method,
        PatBind, PatIdent, PatItem, PrimStmt, Return, SpecialMethod, Stmt, Try, TypeExpr, While,
        visit::Node,
    },
    diag,
    source::Span,
    typeck::{
        cfg::{
            Against, Assume, BlockId, Collection, ElseKind, EscapeKind, Expr, ExprKind, FuncId,
            FuncKind, GroupId, Item, Member, Origin, Owner, Pattern, PatternItem, PatternKey,
            Region, Relation, Signature, Step, Tag, Target, Terminal, VarFlags, VarId,
        },
        elab::{
            DeclNode, Designated, Referent,
            sig::{self, Form},
        },
        flow::{class_object, function_value},
        r#type::{DeclId, DeclKind, Literal, TypeId},
    },
};

/// The sub-patterns a pattern leaves to match: for each, the synthetic variable its
/// item binds the value to, its items, and its span
type Nested<'u> = Vec<(VarId, &'u ast::Pattern, diag::Span)>;

impl<'u> Scope<'_, '_, 'u> {
    /// A function's parameters and body, lowered from its entry block
    pub(super) fn function(&mut self, func: &'u Function) {
        let frame = self.ctx.frame.clone();
        let mut nested = Vec::new();
        let items = self.in_frame(&frame, |scope| {
            scope.pattern_items(&func.params, &mut nested)
        });
        // The runtime gives the receiver's fields their defaults before `(init)` runs,
        // so they're joined before any parameter default, which may use them
        if self.ctx.init.is_some() {
            let receiver = match func.params.first() {
                Some(PatItem::Pos {
                    bind: PatBind::Ident(_),
                    ..
                }) => items[0].var,
                _ => None,
            };
            self.prelude(receiver);
        }
        self.graph().func_mut(self.ctx.func).params = Pattern::Unpack {
            items: items.into(),
            group: GroupId::PARAMS,
        };
        self.nested_lets(nested, &frame);
        self.defaults(&func.params, &frame, false);
        let (result, exit) = {
            let func = self.graph().func(self.ctx.func);
            (func.result, func.exit)
        };
        if self.ctx.lambda {
            self.signature(func, result, exit);
        }
        if let Some(span) = func.stub_span {
            self.graph().func_mut(self.ctx.func).stub = true;
            self.assign(result, expr(ExprKind::Never, self.locate(span)));
            self.end(Terminal::Branch {
                target: exit,
                span: diag::INVALID_SPAN,
            });
            return;
        }
        // Returning publishes the receiver
        if let Some(init) = &self.ctx.init {
            let escape = Step::Escape {
                span: self.locate(init.span),
                kind: EscapeKind::Return,
                except: None,
                supers: true,
            };
            self.graph().block_mut(exit).steps.insert(0, escape);
        }
        if !self.stmts(&func.body.stmts, Some(result)) {
            self.end(Terminal::Branch {
                target: exit,
                span: diag::INVALID_SPAN,
            });
        }
    }

    /// A default `(init)`: the receiver's fields get their defaults, and it passes
    /// the receiver on to the next `(init)` in its class's MRO. That call isn't
    /// modeled, except that it initializes the first superclass with an `(init)`;
    /// any other is reported.
    ///
    /// The first superclass in declaration order stands for the next `(init)` in
    /// the MRO. Under C3 linearization they differ only when the first superclass
    /// inherits its `(init)` from an ancestor placed after another superclass.
    pub(super) fn default_init(&mut self) {
        self.prelude(None);
        let init = self.ctx.init.clone().expect("lowering an `(init)`");
        let span = init.span;
        if let Some(&(_, flag)) = init.supers.first() {
            self.assign(
                flag,
                synthetic(ExprKind::Literal(Literal::Bool(true)), self.locate(span)),
            );
        }
        self.emit(Step::Escape {
            span: self.locate(span),
            kind: EscapeKind::Default,
            except: None,
            supers: true,
        });
        let (result, exit) = {
            let func = self.graph().func(self.ctx.func);
            (func.result, func.exit)
        };
        self.value_nil(Some(result), self.locate(span));
        self.end(Terminal::Branch {
            target: exit,
            span: diag::INVALID_SPAN,
        });
    }

    /// A class's class-level field defaults, each checked against its field's
    /// annotation
    pub(super) fn class_defaults(&mut self, class: &'u Class) {
        for member in &class.body.members {
            if let ClassMember::Field(field) = member
                && field.scope == MemberScope::Class
            {
                self.field_default(field);
            }
        }
        let (result, exit) = {
            let func = self.graph().func(self.ctx.func);
            (func.result, func.exit)
        };
        self.value_nil(Some(result), self.locate(class.ident.span));
        self.end(Terminal::Branch {
            target: exit,
            span: diag::INVALID_SPAN,
        });
    }

    /// The defaults an `(init)`'s receiver's instance fields start with, each joined
    /// into a variable standing for its field. An initializer is lowered in place,
    /// in a frame of its own for its comprehensions' variables: it resolves in the
    /// class's enclosing frame, as `(init)`'s parameters do. Accesses of the
    /// receiver's fields use the variables from here on.
    fn prelude(&mut self, receiver: Option<VarId>) {
        let init = self.ctx.init.clone().expect("lowering an `(init)`");
        let mut fields = FxHashMap::default();
        let final_ = self
            .ctx
            .class
            .is_some_and(|class| self.lower.db.declaration(class).source.is_final);
        for member in &init.ast.body.members {
            let ClassMember::Field(field) = member else {
                continue;
            };
            if field.scope != MemberScope::Instance || self.phantom_field(field.ty.as_deref()) {
                continue;
            }
            let private = field.pub_span.is_none();
            let annotation = field.ty.as_deref().and_then(|annot| self.annotation(annot));
            for name in &field.fields {
                let span = name.ident.span;
                let key = self.member_key(span, false, private).key;
                let var = self
                    .graph()
                    .alloc_var(self.ctx.func, Origin::Field(key), annotation);
                self.graph().var_mut(var).flags.insert(VarFlags::BOTTOM);
                let value = match &field.init {
                    FieldInit::None => nil(self.locate(span)),
                    _ => self.field_value(field, &init.outer),
                };
                self.emit(Step::Default { var, value });
                fields.insert(key, var);
                self.graph().func_mut(self.ctx.func).fields.push(var);
            }
        }
        // Each superclass with an `(init)` is initialized only by calling it
        let mut supers = Vec::new();
        for class in self.checked_supers(init.ast) {
            let var = self
                .graph()
                .alloc_var(self.ctx.func, Origin::Super(class), None);
            self.graph().var_mut(var).flags.insert(VarFlags::BOTTOM);
            self.assign(
                var,
                synthetic(
                    ExprKind::Literal(Literal::Bool(false)),
                    self.locate(init.span),
                ),
            );
            supers.push((class, var));
            self.graph().func_mut(self.ctx.func).supers.push(var);
        }
        self.ctx.init = Some(Rc::new(Init {
            ast: init.ast,
            outer: init.outer.clone(),
            span: init.span,
            receiver,
            fields,
            supers,
            final_,
        }));
    }

    /// A class's superclasses its `(init)` must initialize, in declaration order:
    /// those that have an `(init)`, own or inherited. Others are exempt, as is a
    /// superclass that can't be resolved to a declaration.
    fn checked_supers(&self, class: &Class) -> Vec<DeclId> {
        let mut supers = Vec::new();
        for super_ref in class.super_refs.iter().filter(|s| !s.type_only) {
            let Some(decl) = self.super_decl(super_ref.ident.span) else {
                continue;
            };
            if !supers.contains(&decl) && self.lower.db.has_init(decl) {
                supers.push(decl);
            }
        }
        supers
    }

    /// The class a name refers to, as elaboration resolved it: a superclass, or
    /// what a superclass's `(init)` is called on
    pub(super) fn super_decl(&self, head: Span) -> Option<DeclId> {
        match self.lower.tables.written(self.lower.unit, head) {
            Some(&Referent::Decl(decl)) => Some(decl),
            _ => None,
        }
    }

    /// Whether a field's annotation applies `std.Phantom`, which only marks
    /// variance: the field holds no value
    fn phantom_field(&self, annot: Option<&ast::Annot>) -> bool {
        let Some(mut ty) = annot.map(|annot| &annot.ty) else {
            return false;
        };
        while let TypeExpr::Group { ty: inner, .. } = ty {
            ty = inner;
        }
        let TypeExpr::App { base, .. } = ty else {
            return false;
        };
        let mut base = &**base;
        while let TypeExpr::Group { ty: inner, .. } = base {
            base = inner;
        }
        let TypeExpr::Name { head, .. } = base else {
            return false;
        };
        let tables = self.lower.tables;
        matches!(tables.written(self.lower.unit, *head), Some(Referent::Decl(decl))
            if tables.designated.get(decl) == Some(&Designated::Phantom))
    }

    /// A `do` block's signature: a variable of its parent's, which it captures, for
    /// each item written without an annotation other than a rest, whose type its
    /// declared schema gives. Its exit joins its result into the result's variable.
    fn signature(&self, func: &Function, result: VarId, exit: BlockId) {
        let graph = self.graph();
        let parent = graph
            .func(self.ctx.func)
            .parent
            .expect("a `do` block is nested");
        let slot = |annotated: bool| {
            (!annotated).then(|| {
                let var = graph.alloc_var(parent, Origin::Signature, None);
                graph.var_mut(var).flags.insert(VarFlags::BOTTOM);
                self.capture(var);
                var
            })
        };
        let params = func
            .params
            .iter()
            .map(|param| {
                slot(matches!(
                    param,
                    PatItem::Pos { ty: Some(_), .. }
                        | PatItem::Key { ty: Some(_), .. }
                        | PatItem::ConstKey { ty: Some(_), .. }
                        | PatItem::Rest { .. }
                ))
            })
            .collect();
        let signature = Signature {
            params,
            input: slot(func.input.is_some()),
            output: slot(func.output.is_some()),
            result: slot(func.ret.is_some()),
        };
        if let Some(var) = signature.result {
            self.assigned(var);
            graph.block_mut(exit).steps.push(Step::Assign(Target::Var {
                var,
                value: expr(ExprKind::Copy(result), diag::INVALID_SPAN),
            }));
        }
        graph.func_mut(self.ctx.func).signature = Some(signature);
    }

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
                let value = self.prim_value(&node.rhs);
                if let Some((body, span)) = &node.else_branch {
                    self.binding_else(&node.bind, value, body, *span, ElseKind::Let, dest);
                } else {
                    self.bind(&node.bind, value, dest);
                }
            }
            Stmt::Bind(node) => {
                let value = self.expr(&node.expr);
                if let Some((body, span)) = &node.else_branch {
                    self.binding_else(&node.bind, value, body, *span, ElseKind::Bind, dest);
                } else {
                    self.bind(&node.bind, value, dest);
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

    fn value_nil(&self, dest: Option<VarId>, span: diag::Span) {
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
    /// synthetic variable.
    fn prim_value(&mut self, prim: &'u PrimStmt) -> Expr {
        match prim {
            PrimStmt::Expr(node) => self.expr(node),
            PrimStmt::If(_) | PrimStmt::Match(_) | PrimStmt::Try(_) => {
                let var = self.synthetic();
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
    fn bind(&mut self, pattern: &'u ast::Pattern, value: Expr, dest: Option<VarId>) {
        let span = value.span;
        if matches!(
            pattern,
            ast::Pattern::TypeTest(_) | ast::Pattern::Constant { .. } | ast::Pattern::Alt(_)
        ) {
            let var = match value.kind {
                ExprKind::Var(var) | ExprKind::Copy(var) => {
                    self.emit(Step::Eval(value));
                    var
                }
                _ => self.temporary(value),
            };
            let frame = self.ctx.frame.clone();
            self.nested_lets(vec![(var, pattern, self.locate(pattern.span()))], &frame);
            self.pattern_defaults(pattern, &frame, false);
            self.value_nil(dest, span);
            return;
        }
        let frame = self.ctx.frame.clone();
        let (bound, nested) = self.pattern(pattern, &frame);
        self.emit(Step::Let {
            pattern: bound,
            value,
        });
        self.nested_lets(nested, &frame);
        self.pattern_defaults(pattern, &frame, false);
        self.value_nil(dest, span);
    }

    fn assignment(&mut self, node: &'u Assign, dest: Option<VarId>) {
        let span = node.equal_span;
        if let LValue::Ident(ident) = &node.lhs {
            let value = self.prim_value(&node.rhs);
            let Some(var) = self.var(ident) else {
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
            let value = self.prim_value(&node.rhs);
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
            let value = self.prim_value(&node.rhs);
            self.temporary(value)
        });
        let value = |scope: &mut Self| match early {
            Some(var) => expr(ExprKind::Copy(var), scope.locate(node.rhs.span())),
            None => scope.prim_value(&node.rhs),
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

    /// Lower a pattern's top level in `frame`, where its names are bound, with the
    /// sub-patterns its items leave to match
    fn pattern(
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
    fn nested_lets(&mut self, nested: Nested<'u>, frame: &Rc<Frame<'u>>) {
        for (var, pattern, span) in nested {
            if let ast::Pattern::Alt(alt) = pattern {
                let join = self.block();
                let entry = self.alternatives(var, alt, span, frame, None, join);
                self.end(Terminal::Branch {
                    target: entry,
                    span: diag::INVALID_SPAN,
                });
                self.switch(join);
                continue;
            }
            let pattern = if let ast::Pattern::TypeTest(test) = pattern {
                let class = self.pattern_class(test);
                self.emit(Step::Eval(synthetic(
                    ExprKind::TypeTest {
                        value: Box::new(expr(ExprKind::Copy(var), span)),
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
            });
            self.nested_lets(inner, frame);
        }
    }

    /// Use the folded value, including strings with constant interpolations.
    fn pattern_constant(&mut self, value: &ast::Const, span: diag::Span) -> Expr {
        let kind = match value {
            ast::Const::Nil => ExprKind::Literal(Literal::Nil),
            ast::Const::Bool(value) => ExprKind::Literal(Literal::Bool(*value)),
            ast::Const::Int(value) => ExprKind::Literal(Literal::Int(*value)),
            ast::Const::Str(value) => ExprKind::Literal(Literal::Str(value.as_str().into())),
            ast::Const::Sym(symbol) => ExprKind::Literal(Literal::Sym(self.symbol(*symbol))),
            ast::Const::F64(_) => ExprKind::Float,
            ast::Const::Bin(_) => ExprKind::Bin,
            ast::Const::Error => ExprKind::Error,
        };
        expr(kind, span)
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
                self.end(Terminal::Branch {
                    target: entry,
                    span: diag::INVALID_SPAN,
                });
                if !pending.is_empty() {
                    self.switch(join);
                }
                continue;
            }
            if let ast::Pattern::Constant {
                value: constant, ..
            } = pattern
            {
                let value = self.pattern_constant(constant, span);
                let comparison = self.pattern_constant(constant, span);
                let rejected = self.pattern_constant(constant, span);
                let success = self.block();
                let failure = self.block();
                self.end(Terminal::If {
                    cond: synthetic(
                        ExprKind::Binary {
                            op: crate::lex::Op::EqEq,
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
                self.switch(failure);
                self.emit(Step::Assume(Assume {
                    var,
                    relation: Relation::Exact,
                    negated: true,
                    against: Against::Value(rejected),
                }));
                self.end(Terminal::Branch {
                    target: else_,
                    span: diag::INVALID_SPAN,
                });
                self.switch(success);
                self.emit(Step::Assume(Assume {
                    var,
                    relation: Relation::Exact,
                    negated: false,
                    against: Against::Value(value),
                }));
                if pending.is_empty() {
                    self.end(Terminal::Branch {
                        target: then,
                        span: diag::INVALID_SPAN,
                    });
                }
                continue;
            }
            if let ast::Pattern::TypeTest(test) = pattern {
                let class = self.pattern_class(test);
                let success = self.block();
                let failure = self.block();
                self.end(Terminal::If {
                    cond: synthetic(
                        ExprKind::TypeTest {
                            value: Box::new(expr(ExprKind::Copy(var), span)),
                            class,
                        },
                        span,
                    ),
                    then: success,
                    else_: failure,
                });
                self.switch(failure);
                if let Some(class) = class {
                    self.emit(Step::Assume(Assume {
                        var,
                        relation: Relation::Upper,
                        negated: true,
                        against: Against::Decl(class),
                    }));
                }
                self.end(Terminal::Branch {
                    target: else_,
                    span: diag::INVALID_SPAN,
                });
                self.switch(success);
                if let Some(class) = class {
                    self.emit(Step::Assume(Assume {
                        var,
                        relation: Relation::Upper,
                        negated: false,
                        against: Against::Decl(class),
                    }));
                }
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
                });
                self.end(Terminal::Branch {
                    target: next,
                    span: diag::INVALID_SPAN,
                });
            } else {
                let else_ = self.landing(else_, mismatch(var, &pattern).into_iter().collect());
                self.end(Terminal::Unpack {
                    pattern,
                    value: expr(ExprKind::Copy(var), span),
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
                    self.end(Terminal::Branch {
                        target: join,
                        span: diag::INVALID_SPAN,
                    });
                    entry
                }
            };
            next = Some(entry);
        }
        self.switch(from);
        next.expect("an alternative")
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

    /// Join the defaults of pattern items bound in `frame` into their variables, and
    /// those of their sub-patterns where they occur. A default may read the
    /// pattern's earlier bindings and captures, so it's a step after the binding.
    fn defaults(&mut self, items: &'u [PatItem], frame: &Rc<Frame<'u>>, may_be_absent: bool) {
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
    fn pattern_defaults(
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
    fn defaulted(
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
        self.end(Terminal::Branch {
            target,
            span: diag::INVALID_SPAN,
        });
        self.switch(from);
        block
    }

    /// The variable a pattern binds a name to, or a stand-in if it's unresolved
    fn binding(&mut self, ident: &Ident, annot: Option<&ast::Annot>) -> VarId {
        let var = self.var(ident).unwrap_or_else(|| self.synthetic());
        self.annotate(var, annot);
        var
    }

    /// A pattern's items, adding the sub-patterns they leave to match to `nested`
    fn pattern_items(&mut self, items: &'u [PatItem], nested: &mut Nested<'u>) -> Vec<PatternItem> {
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

    /// A new scope for a statement block
    fn block_frame(&self, block: &'u Block) -> Rc<Frame<'u>> {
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
    fn queue_block(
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
    fn test_pattern(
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
                });
                self.end(Terminal::Branch {
                    target: then,
                    span: diag::INVALID_SPAN,
                });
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
                });
                self.end(Terminal::Branch {
                    target: then,
                    span: diag::INVALID_SPAN,
                });
                self.switch(failed);
                self.emit(Step::Pop);
                self.end(Terminal::Branch {
                    target: else_,
                    span: diag::INVALID_SPAN,
                });
            }
            ast::Pattern::TypeTest(_) | ast::Pattern::Constant { .. } | ast::Pattern::Alt(_) => {
                let var = match value.kind {
                    ExprKind::Var(var) | ExprKind::Copy(var) => {
                        self.emit(Step::Eval(value));
                        var
                    }
                    _ => self.temporary(value),
                };
                let then = self.defaulted(pattern, Vec::new(), frame, then);
                let entry = self.nested_tests(vec![(var, pattern, span)], frame, then, else_);
                self.end(Terminal::Branch {
                    target: entry,
                    span: diag::INVALID_SPAN,
                });
            }
            pattern @ ast::Pattern::Unpack(_) => {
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
                    then,
                    else_,
                });
            }
        }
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
            self.end(Terminal::Branch {
                target: join,
                span: diag::INVALID_SPAN,
            });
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
            self.end(Terminal::Branch {
                target: join,
                span: diag::INVALID_SPAN,
            });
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
        let value = self.expr(&node.scrutinee);
        let var = match value.kind {
            ExprKind::Var(var) | ExprKind::Copy(var) => {
                self.emit(Step::Eval(value));
                var
            }
            _ => self.temporary(value),
        };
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
        self.end(Terminal::Branch {
            target: header,
            span: diag::INVALID_SPAN,
        });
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
        self.end(Terminal::Branch {
            target: header,
            span: diag::INVALID_SPAN,
        });
        self.switch(header);
        self.end(Terminal::Branch {
            target: body,
            span: diag::INVALID_SPAN,
        });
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
                });
                (Some(iter), span)
            }
            None => (None, self.locate(node.for_span)),
        };
        let header = self.block();
        let exit = self.block();
        let body = self.block();
        self.end(Terminal::Branch {
            target: header,
            span: diag::INVALID_SPAN,
        });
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

    /// A `try`, inlined: its parts are lowered in the enclosing function. The body's
    /// handler dispatches to the catch clauses, and every way out of the body or a
    /// clause enters the `finally`.
    fn try_(&mut self, node: &'u Try, dest: Option<VarId>) {
        let lower = self.lower;
        let graph = &lower.graph;
        let outer = self.ctx.clone();
        let (func, handler, depth) = (outer.func, outer.handler, outer.depth);
        let join = self.block();
        let finally = node.finally.as_ref().map(|(part, _)| {
            let entry = graph.alloc_block(func, handler, depth + 1);
            let ctx = Ctx {
                frame: self.block_frame(&part.body),
                depth: depth + 1,
                ..outer.clone()
            };
            self.queue(
                entry,
                ctx,
                Job::Block {
                    stmts: &part.body.stmts,
                    dest: None,
                    end: End::EndFinally,
                },
            );
            Rc::new(Finally::new(
                entry,
                outer.finally.clone(),
                func,
                depth,
                handler,
            ))
        });
        // Raise the exception on the stack again, running the `finally` first
        let try_span = self.locate(node.try_span);
        let rethrow = || {
            let block = graph.alloc_block(func, handler, depth);
            let mut rethrow = graph.block_mut(block);
            match &finally {
                Some(finally) => {
                    rethrow.steps.push(Step::Pop);
                    rethrow.terminal = Terminal::Leave {
                        entry: finally.entry,
                        tag: Tag::Rethrow,
                    };
                }
                None => rethrow.terminal = Terminal::Throw(expr(ExprKind::Operand, try_span)),
            }
            block
        };
        let part_handler = finally.as_ref().map(|_| rethrow()).or(handler);
        let dispatch =
            (!node.handlers.is_empty()).then(|| graph.alloc_block(func, part_handler, depth));
        let part_ctx = |frame, handler| Ctx {
            frame,
            handler,
            finally: finally.clone().or_else(|| outer.finally.clone()),
            ..outer.clone()
        };

        let body = graph.alloc_block(func, dispatch.or(part_handler), depth);
        let ctx = part_ctx(self.block_frame(&node.body.body), dispatch.or(part_handler));
        self.queue_block(body, ctx, &node.body.body, dest, join);
        self.end(Terminal::Branch {
            target: body,
            span: diag::INVALID_SPAN,
        });

        let Some(mut dispatch) = dispatch else {
            self.switch(join);
            return;
        };
        let mut clauses = Vec::new();
        let mut otherwise = None;
        for clause in &node.handlers {
            let block = graph.alloc_block(func, part_handler, depth);
            let ctx = part_ctx(self.block_frame(&clause.func.body), part_handler);
            let body = self.catch_binding(block, &clause.func, ctx.clone());
            self.queue_block(body, ctx, &clause.func.body, dest, join);
            match &clause.class_expr {
                Some(class) => {
                    // A dispatch evaluates its classes as it tries them, so a class
                    // that may need blocks ends it and starts the next one
                    if !is_path(class) && !clauses.is_empty() {
                        let next = graph.alloc_block(func, part_handler, depth);
                        graph.block_mut(dispatch).terminal = Terminal::Catch {
                            clauses: mem::take(&mut clauses).into(),
                            otherwise: next,
                        };
                        dispatch = next;
                    }
                    let from = self.bb;
                    let caller =
                        mem::replace(&mut self.ctx, part_ctx(outer.frame.clone(), part_handler));
                    self.switch(dispatch);
                    let class = self.expr(class);
                    dispatch = self.bb;
                    self.ctx = caller;
                    self.switch(from);
                    clauses.push((class, block));
                }
                // A catch-all clause is tried last, wherever it's written
                None => otherwise = Some(block),
            }
        }
        let otherwise = otherwise.unwrap_or_else(rethrow);
        graph.block_mut(dispatch).terminal = Terminal::Catch {
            clauses: clauses.into(),
            otherwise,
        };
        self.switch(join);
    }

    /// Bind a catch clause's parameters in `block`, taking the exception on the
    /// stack. Returns the block the clause's body continues in, after any defaults.
    fn catch_binding(&mut self, block: BlockId, clause: &'u Function, ctx: Ctx<'u>) -> BlockId {
        let caller = mem::replace(&mut self.ctx, ctx);
        let from = self.bb;
        self.switch(block);
        let frame = self.ctx.frame.clone();
        let span = clause.span();
        let operand = expr(ExprKind::Operand, self.locate(span));
        match &clause.params[..] {
            [] => self.emit(Step::Pop),
            [
                PatItem::Pos {
                    bind: PatBind::Ident(ident),
                    ty,
                    default: None,
                },
            ] => {
                let var = self.in_frame(&frame, |scope| scope.binding(ident, ty.as_deref()));
                self.emit(Step::Let {
                    pattern: Pattern::Bind(var),
                    value: operand,
                });
            }
            // The clause is called with the exception as its one argument
            params => {
                let mut nested = Vec::new();
                let items = self.in_frame(&frame, |scope| scope.pattern_items(params, &mut nested));
                let args = ExprKind::Collection {
                    kind: Collection::Tuple,
                    items: [Item::Pos(operand)].into_iter().collect(),
                };
                let group = self.graph().alloc_group(self.ctx.func);
                self.emit(Step::Let {
                    pattern: Pattern::Unpack {
                        items: items.into(),
                        group,
                    },
                    value: synthetic(args, self.locate(span)),
                });
                self.nested_lets(nested, &frame);
                self.defaults(params, &frame, false);
            }
        }
        let body = self.bb;
        self.switch(from);
        self.ctx = caller;
        body
    }

    /// Create a nested function, named by `span`, and queue its body. For a class's
    /// `(init)`, `init` is the class.
    pub(super) fn function_value(
        &self,
        decl: DeclId,
        func: &'u Function,
        lambda: bool,
        class: Option<DeclId>,
        init: Option<&'u Class>,
        span: Span,
    ) -> FuncId {
        let graph = self.graph();
        let id = self.created(FuncKind::Decl(decl));
        if let Some(receiver) = self.ctx.init.as_ref().and_then(|init| init.receiver) {
            self.lower.captures.borrow_mut().push(Capture {
                block: self.bb,
                func: id,
                receiver,
                span,
            });
        }
        let frame = self.lower.frame(
            id,
            Some(self.ctx.frame.clone()),
            &func.body.vars,
            &func.body.stmts,
            Some(self.ctx.clone()),
        );
        let entry = graph.func(id).entry;
        let mut ctx = Ctx::function(id, lambda, frame, class);
        ctx.init = init.map(|ast| {
            Rc::new(Init {
                ast,
                outer: self.ctx.frame.clone(),
                span,
                receiver: None,
                fields: FxHashMap::default(),
                supers: Vec::new(),
                final_: false,
            })
        });
        self.queue(entry, ctx, Job::Function(func));
        id
    }

    /// Allocate a function nested in this one, created here
    fn created(&self, kind: FuncKind) -> FuncId {
        let graph = self.graph();
        let id = graph.alloc_func(kind, Some(self.ctx.func));
        let mut block = graph.block_mut(self.bb);
        match block.steps.last_mut() {
            Some(Step::Capture(funcs)) => funcs.push(id),
            _ => block.steps.push(Step::Capture(vec![id])),
        }
        id
    }

    /// A class's default `(init)`, which it runs without one of its own, created
    /// with the class
    fn default_init_value(&self, class: &'u Class, decl: DeclId) {
        let id = self.created(FuncKind::DefaultInit(decl));
        let frame = self.lower.frame(
            id,
            Some(self.ctx.frame.clone()),
            &[],
            &[],
            Some(self.ctx.clone()),
        );
        let mut ctx = Ctx::function(id, false, frame, Some(decl));
        ctx.init = Some(Rc::new(Init {
            ast: class,
            outer: self.ctx.frame.clone(),
            span: class.ident.span,
            receiver: None,
            fields: FxHashMap::default(),
            supers: Vec::new(),
            final_: false,
        }));
        let entry = self.graph().func(id).entry;
        self.queue(entry, ctx, Job::DefaultInit);
    }

    /// The function evaluating a class's class-level field defaults, which the
    /// runtime runs as it creates the class, created with the class. Nested in the
    /// class, it sees the class's binders and private members.
    fn class_defaults_value(&self, class: &'u Class, decl: DeclId) {
        let id = self.created(FuncKind::ClassDefaults(decl));
        let frame = self.lower.frame(
            id,
            Some(self.ctx.frame.clone()),
            &[],
            &[],
            Some(self.ctx.clone()),
        );
        let ctx = Ctx::function(id, false, frame, Some(decl));
        let entry = self.graph().func(id).entry;
        self.queue(entry, ctx, Job::ClassDefaults(class));
    }

    /// Apply decorators to a value, the last one written first. The decorators are
    /// evaluated first, in order, as the tree has it.
    fn decorate(
        &mut self,
        decorators: impl IntoIterator<Item = &'u Decorator>,
        value: Expr,
    ) -> Expr {
        let decorators: Vec<_> = decorators
            .into_iter()
            .map(|decorator| (self.expr(&decorator.expr), decorator.site()))
            .collect();
        decorators
            .into_iter()
            .rev()
            .fold(value, |value, (decorator, span)| {
                let call = ExprKind::Call {
                    callee: Box::new(decorator),
                    args: [Item::Pos(value)].into_iter().collect(),
                };
                expr(call, self.locate(span))
            })
    }

    fn def(&mut self, def: &'u Def, dest: Option<VarId>) {
        let decl = self.lower.decl(DeclKey::def(def));
        let id = self.function_value(decl, &def.func, false, self.ctx.class, None, def.ident.span);
        let value = expr(ExprKind::Lambda(id), self.locate(def.ident.span));
        if let Some(var) = self.export_var(decl, &def.decorators, &def.ident) {
            self.export_region(decl, var, &def.ident, &def.decorators, value, dest);
            return;
        }
        let value = self.decorate(&def.decorators, value);
        let declared = def
            .decorators
            .is_empty()
            .then(|| {
                self.declared(decl, || {
                    function_value(self.lower.db, self.lower.tables, decl)
                })
            })
            .flatten();
        self.bind_name(&def.ident, value, declared, dest);
    }

    /// The type a def's or class's variable is declared with: its value's, unless
    /// it's lifted over an enclosing declaration's binders, which its value would
    /// need applied. Decorators replace the value, so their caller leaves it out.
    fn declared(&self, decl: DeclId, value: impl FnOnce() -> TypeId) -> Option<TypeId> {
        let lifted = self.lower.tables.lifted(decl);
        lifted.is_none_or(|lifted| lifted.is_empty()).then(value)
    }

    fn bind_name(
        &mut self,
        ident: &Ident,
        value: Expr,
        declared: Option<TypeId>,
        dest: Option<VarId>,
    ) {
        let span = ident.span;
        let Some(var) = self.var(ident) else {
            self.emit(Step::Eval(value));
            self.value_nil(dest, self.locate(span));
            return;
        };
        let mut data = self.graph().var_mut(var);
        data.flags.insert(VarFlags::HOISTED);
        if declared.is_some() {
            data.annotation = declared;
        }
        self.emit(Step::Let {
            pattern: Pattern::Bind(var),
            value,
        });
        if let Some(dest) = dest {
            self.assign(dest, expr(ExprKind::Copy(var), self.locate(span)));
        }
    }

    /// A class statement. Its methods and field initializers are functions nested
    /// here, and its static fields are assigned once the class exists.
    fn class(&mut self, class: &'u Class, dest: Option<VarId>) {
        let decl = self.lower.decl(DeclKey::class(class));
        let span = class.ident.span;
        let has_init = class
            .body
            .members
            .iter()
            .any(|member| matches!(member, ClassMember::Method(method) if is_init(method)));
        let has_fields = class.body.members.iter().any(|member| {
            matches!(member, ClassMember::Field(field)
                if field.scope == MemberScope::Instance
                    && !self.phantom_field(field.ty.as_deref()))
        });
        // The default `(init)` initializes only the first superclass with one
        if !has_init && (has_fields || self.checked_supers(class).len() > 1) {
            self.default_init_value(class, decl);
        }
        let mut statics = Vec::new();
        for member in &class.body.members {
            match member {
                ClassMember::Method(method) if method.type_only => {
                    self.decorator_evals(&method.decorators);
                }
                ClassMember::Method(method) => {
                    let id = self.lower.decl(DeclKey::method(method));
                    let init = is_init(method).then_some(class);
                    let span = method.name_span;
                    let func = self.function_value(id, &method.func, false, Some(decl), init, span);
                    self.method_region(method, id, decl, func);
                }
                ClassMember::Field(field) => {
                    self.decorator_evals(&field.decorators);
                    // An `(init)` lowers its instance fields' defaults, and the
                    // class's defaults function its class-level fields'
                    if field.scope != MemberScope::Static {
                        continue;
                    }
                    let Some(var) = self.field_default(field) else {
                        continue;
                    };
                    // An annotated field's default is checked against it already
                    if field.ty.is_none() {
                        let private = field.pub_span.is_none();
                        for name in &field.fields {
                            let mut member = self.member_key(name.ident.span, false, private);
                            member.class = private.then_some(decl);
                            statics.push((member, var));
                        }
                    }
                }
            }
        }
        let has_class_defaults = class.body.members.iter().any(|member| {
            matches!(member, ClassMember::Field(field)
                if field.scope == MemberScope::Class && !matches!(field.init, FieldInit::None))
        });
        if has_class_defaults {
            self.class_defaults_value(class, decl);
        }
        let value = expr(ExprKind::Class(decl), self.locate(span));
        // `abstract`, `exhaustive`, `final`, `mixable` and `unsealed` return the class
        // they are given, so the binding keeps the class object's type; the applications are still
        // checked
        let source = &self.lower.db.declaration(decl).source;
        let marked = !class.decorators.is_empty() && !source.decorated;
        if let Some(var) = self.export_var(decl, &class.decorators, &class.ident) {
            self.export_region(decl, var, &class.ident, &class.decorators, value, None);
            self.static_fields(var, span, statics);
            if let Some(dest) = dest {
                self.assign(dest, expr(ExprKind::Copy(var), self.locate(span)));
            }
            return;
        }
        let value = if marked {
            let decorated = self.decorate(
                &class.decorators,
                expr(ExprKind::Class(decl), self.locate(span)),
            );
            self.emit(Step::Eval(decorated));
            value
        } else {
            self.decorate(&class.decorators, value)
        };
        let Some(var) = self.var(&class.ident) else {
            self.emit(Step::Eval(value));
            self.value_nil(dest, self.locate(span));
            return;
        };
        self.graph().var_mut(var).flags.insert(VarFlags::HOISTED);
        if (class.decorators.is_empty() || marked)
            && let Some(ty) = self.declared(decl, || class_object(self.lower.db, decl))
        {
            self.graph().var_mut(var).annotation = Some(ty);
        }
        self.emit(Step::Let {
            pattern: Pattern::Bind(var),
            value,
        });
        self.static_fields(var, span, statics);
        if let Some(dest) = dest {
            self.assign(dest, expr(ExprKind::Copy(var), self.locate(span)));
        }
    }

    /// A field's default value. A thunk is lowered in place, in a frame of its own
    /// for its comprehensions' variables, which resolves in `outer`. An unannotated
    /// field's default and its parts are recorded, as a strict unit reports the
    /// field instead of an empty collection they leave undetermined.
    fn field_value(&mut self, field: &'u FieldDecl, outer: &Rc<Frame<'u>>) -> Expr {
        let (value, frame) = match &field.init {
            FieldInit::None => unreachable!("a field without a default has no value"),
            FieldInit::Const(value, _) | FieldInit::Expr(value) => (value, None),
            FieldInit::Thunk(thunk) => {
                let [Stmt::Prim(PrimStmt::Expr(value))] = &thunk.body.stmts[..] else {
                    unreachable!("an initializer is one expression")
                };
                let frame = self.lower.frame(
                    self.ctx.func,
                    Some(outer.clone()),
                    &thunk.body.vars,
                    &[],
                    None,
                );
                (value, Some(frame))
            }
        };
        let unannotated = mem::replace(&mut self.ctx.unannotated, field.ty.is_none());
        let value = match frame {
            Some(frame) => self.in_frame(&frame, |scope| scope.expr(value)),
            None => self.expr(value),
        };
        self.ctx.unannotated = unannotated;
        value
    }

    /// A class-level or static field's default, bound to a variable annotated as the
    /// field is
    fn field_default(&mut self, field: &'u FieldDecl) -> Option<VarId> {
        if matches!(field.init, FieldInit::None) {
            return None;
        }
        let outer = self.ctx.frame.clone();
        let value = self.field_value(field, &outer);
        let annotation = match field.ty.as_deref() {
            Some(annot) if !self.phantom_field(Some(annot)) => self.annotation(annot),
            _ => None,
        };
        let var = self.synthetic();
        self.graph().var_mut(var).annotation = annotation;
        self.emit(Step::Let {
            pattern: Pattern::Bind(var),
            value,
        });
        Some(var)
    }

    /// Assign a class's static fields once its variable holds it
    fn static_fields(&mut self, var: VarId, span: Span, statics: Vec<(Member, VarId)>) {
        for (member, value) in statics {
            self.emit(Step::Assign(Target::Field {
                object: expr(ExprKind::Copy(var), self.locate(span)),
                member,
                value: Box::new(Item::Pos(expr(ExprKind::Copy(value), self.locate(span)))),
                span: self.locate(span),
            }));
        }
    }

    /// The variable of an exported def or class whose decorators settling finds
    /// ([`sig::settles`]), if it has one
    fn export_var(&self, decl: DeclId, decorators: &[Decorator], ident: &Ident) -> Option<VarId> {
        if decorators.is_empty() || !sig::settles(self.lower.tables, decl) {
            return None;
        }
        self.var(ident)
    }

    /// Apply an exported def's or class's decorators to its value and bind its
    /// variable, `var`, to what they give, in a region that settling may splice
    /// out. The variable is hoisted, without an annotation until then.
    fn export_region(
        &mut self,
        decl: DeclId,
        var: VarId,
        ident: &Ident,
        decorators: &'u [Decorator],
        value: Expr,
        dest: Option<VarId>,
    ) {
        let span = self.locate(ident.span);
        let decorator = self.locate(decorators[0].site());
        self.region(decl, Owner::Export { span }, decorator, |scope| {
            let value = scope.decorate(decorators, value);
            scope.bind_name(ident, value, None, None);
            var
        });
        if let Some(dest) = dest {
            self.assign(dest, expr(ExprKind::Copy(var), span));
        }
    }

    /// Lower what `body` does, which binds what a declaration's decorators give to
    /// the variable it returns, in a region of blocks of its own
    fn region(
        &mut self,
        decl: DeclId,
        owner: Owner,
        decorator: diag::Span,
        body: impl FnOnce(&mut Self) -> VarId,
    ) {
        let entry = self.block();
        self.end(Terminal::Branch {
            target: entry,
            span: diag::INVALID_SPAN,
        });
        self.switch(entry);
        let result = body(self);
        let exit = self.block();
        self.end(Terminal::Branch {
            target: exit,
            span: diag::INVALID_SPAN,
        });
        self.switch(exit);
        self.graph().add_region(Region {
            decl,
            owner,
            decorator,
            entry,
            exit,
            result,
        });
    }

    /// Apply a method's decorators, but a leading designated `getter` or `setter`,
    /// to its function value, in a region of blocks of their own that settling
    /// may splice out. The function is created before, so its capture stays.
    fn method_region(&mut self, method: &'u Method, decl: DeclId, class: DeclId, func: FuncId) {
        let Some(DeclNode::Methods(methods)) = self.lower.tables.decl(decl).surface() else {
            unreachable!("a method is declared as one")
        };
        let surface = methods
            .iter()
            .find(|found| found.name.span == self.locate(method.name_span))
            .expect("a method's signature is collected");
        let form = sig::method_form(self.lower.tables, surface);
        // `class` and `static` say the method's namespace, by syntax, and std's
        // `abstract` keeps the method's type. The rest line up with the surface's.
        let mut applied: Vec<_> = method
            .decorators
            .iter()
            .filter(|decorator| {
                !matches!(&decorator.expr, ast::Expr::Ident(ident)
                    if matches!(self.text(ident.span), "class" | "static"))
            })
            .zip(&surface.decorators)
            .filter(|(_, decorator)| !sig::is_abstract(self.lower.tables, decorator))
            .map(|(decorator, _)| decorator)
            .collect();
        match form {
            Form::Plain => return,
            Form::Getter { .. } | Form::Setter { .. } => {
                applied.remove(0);
            }
            Form::Decorated => {}
        }
        if applied.is_empty() {
            return;
        }
        let value = synthetic(ExprKind::Lambda(func), self.locate(method.name_span));
        let decorator = self.locate(applied[0].site());
        self.region(decl, Owner::Method { class, func }, decorator, |scope| {
            let value = scope.decorate(applied, value);
            scope.temporary(value)
        });
    }

    /// Evaluate member decorators, which only annotate their member
    fn decorator_evals(&mut self, decorators: &'u [Decorator]) {
        for decorator in decorators {
            let value = self.expr(&decorator.expr);
            self.emit(Step::Eval(value));
        }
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

/// Whether a method is its class's `(init)` implementation
fn is_init(method: &Method) -> bool {
    !method.type_only
        && method.scope == MemberScope::Instance
        && matches!(method.special, Some(SpecialMethod::Init))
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
