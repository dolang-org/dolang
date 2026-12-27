//! Declarations, functions, decorators, and `(init)` lowering.

use std::{mem, rc::Rc};

use rustc_hash::FxHashMap;

use super::{
    Capture, Ctx, Init, Job, Scope, expr,
    expr::strip,
    nil,
    scope::{DeclKey, Frame},
    synthetic,
};
use crate::{
    ast::{
        self, Arg, Class, ClassMember, Decorator, Def, FieldDecl, FieldInit, Function, GetVariant,
        Ident, MemberScope, Method, PatBind, PatItem, PrimStmt, SpecialMethod, Stmt, visit::Node,
    },
    diag,
    source::Span,
    typeck::{
        cfg::{
            BlockId, EscapeKind, Expr, ExprKind, FuncId, FuncKind, GroupId, Item, Member, Origin,
            Owner, Pattern, Region, Signature, Step, Target, VarFlags, VarId,
        },
        elab::{
            DeclNode, Referent,
            sig::{self, Form},
        },
        flow::{class_object, function_value},
        types::{DeclId, Literal, TypeId},
    },
};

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
            self.goto(exit);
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
            self.goto(exit);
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
        self.return_nil(span);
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
        self.return_nil(class.ident.span);
    }

    /// Return `nil` from the current function
    fn return_nil(&self, span: Span) {
        let (result, exit) = {
            let func = self.graph().func(self.ctx.func);
            (func.result, func.exit)
        };
        self.value_nil(Some(result), self.locate(span));
        self.goto(exit);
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
        let Some(annot) = annot else {
            return false;
        };
        let lower = self.lower;
        lower
            .sites
            .get(&lower.locate(annot.ty.span()))
            .is_some_and(|&site| {
                let site = lower.tables.site(site);
                lower.tables.is_phantom(&site.ty)
            })
    }

    /// An `(init)`'s receiver, once its parameters are bound
    pub(super) fn receiver(&self) -> Option<VarId> {
        self.ctx.init.as_ref()?.receiver
    }

    /// The flag of the superclass whose `(init)` is called on `object`, when it's
    /// `impl(C)` naming the superclass directly in an `(init)`
    pub(super) fn super_flag(&self, object: &ast::Expr) -> Option<VarId> {
        let init = self.ctx.init.as_ref()?;
        let ast::Expr::Call { arg0, args, .. } = strip(object) else {
            return None;
        };
        let [Arg::Pos(class)] = &args[..] else {
            return None;
        };
        if !self.is_std(arg0, "impl") {
            return None;
        }
        let mut head = strip(&class.expr);
        while let ast::Expr::Get {
            object,
            field: GetVariant::Normal(_),
            ..
        } = head
        {
            head = strip(object);
        }
        let ast::Expr::Ident(ident) = head else {
            return None;
        };
        let class = self.super_decl(ident.span)?;
        init.supers
            .iter()
            .find_map(|&(decl, var)| (decl == class).then_some(var))
    }

    /// A call of a superclass's `(init)`, which initializes it once it returns. It
    /// takes the receiver partly initialized.
    pub(super) fn super_init(
        &mut self,
        object: &'u ast::Expr,
        field: &GetVariant,
        span: Span,
        args: &'u [Arg],
        flag: VarId,
    ) -> ExprKind {
        let receiver = self.expr(object);
        let partial = match args.first() {
            Some(Arg::Pos(single)) => match strip(&single.expr) {
                ast::Expr::Ident(ident) if self.var(ident) == self.receiver() => Some(ident.span),
                _ => None,
            },
            _ => None,
        };
        let outer = mem::replace(&mut self.ctx.partial, partial);
        let args = self.args(args).into();
        self.ctx.partial = outer;
        let call = ExprKind::Invoke {
            receiver: Box::new(receiver),
            member: self.member(field),
            args,
        };
        let result = self.temporary(expr(call, self.locate(span)));
        self.assign(
            flag,
            synthetic(ExprKind::Literal(Literal::Bool(true)), self.locate(span)),
        );
        ExprKind::Copy(result)
    }

    /// The variable standing for a field of the receiver, when `object` is an
    /// `(init)`'s receiver and `field` an instance field its class declares, and
    /// whether accessing the field may dispatch to a property overriding it
    pub(super) fn own_field(
        &self,
        object: &ast::Expr,
        field: Span,
        private: bool,
    ) -> Option<(VarId, bool)> {
        let init = self.ctx.init.as_ref()?;
        let ast::Expr::Ident(ident) = strip(object) else {
            return None;
        };
        if self.var(ident)? != init.receiver? {
            return None;
        }
        let var = *init
            .fields
            .get(&self.member_key(field, false, private).key)?;
        Some((var, !private && !init.final_))
    }

    /// The variable standing for a field of the receiver whose accesses never
    /// dispatch, so they read and write it directly
    pub(super) fn tracked(&self, object: &ast::Expr, field: &GetVariant) -> Option<VarId> {
        let (span, private) = match field {
            GetVariant::Normal(span) => (*span, false),
            GetVariant::Private { span, .. } => (*span, true),
            GetVariant::SpecialMethod { .. } => return None,
        };
        match self.own_field(object, span, private)? {
            (var, false) => Some(var),
            (_, true) => None,
        }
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

    pub(super) fn def(&mut self, def: &'u Def, dest: Option<VarId>) {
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
    ) -> Option<VarId> {
        let span = ident.span;
        let Some(var) = self.var(ident) else {
            self.emit(Step::Eval(value));
            self.value_nil(dest, self.locate(span));
            return None;
        };
        let mut data = self.graph().var_mut(var);
        data.flags.insert(VarFlags::HOISTED);
        if declared.is_some() {
            data.annotation = declared;
        }
        drop(data);
        self.emit(Step::Let {
            pattern: Pattern::Bind(var),
            value,
            expected: None,
        });
        if let Some(dest) = dest {
            self.assign(dest, expr(ExprKind::Copy(var), self.locate(span)));
        }
        Some(var)
    }

    /// A class statement. Its methods and field initializers are functions nested
    /// here, and its static fields are assigned once the class exists.
    pub(super) fn class(&mut self, class: &'u Class, dest: Option<VarId>) {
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
        let declared = (class.decorators.is_empty() || marked)
            .then(|| self.declared(decl, || class_object(self.lower.db, decl)))
            .flatten();
        let Some(var) = self.bind_name(&class.ident, value, declared, None) else {
            self.value_nil(dest, self.locate(span));
            return;
        };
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
            expected: None,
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
        self.goto(entry);
        self.switch(entry);
        let result = body(self);
        let exit = self.block();
        self.goto(exit);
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

/// Whether a method is its class's `(init)` implementation
fn is_init(method: &Method) -> bool {
    !method.type_only
        && method.scope == MemberScope::Instance
        && matches!(method.special, Some(SpecialMethod::Init))
}
