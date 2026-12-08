//! Expressions: their types in a state, and the class and import values they name.

use crate::diag::INVALID_SPAN;
use std::collections::VecDeque;

use crate::diag::Span;

use super::{
    At, Detail, Flow, Results, Role, Seen, State, instantiate_block, problem::Problem,
    rule::passed_signature,
};
use crate::typeck::{
    cfg::{Expr, ExprKind, FuncId, FuncKind, Origin},
    elab::{Designated, Referent, Tables, Target},
    solver::{NarrowTarget, Status},
    r#type::{
        Argument, Binding, Database, DeclId, DeclKind, Intrinsic, Kind, SymbolId, Type, TypeId,
        UnitId, UnitSpan,
    },
};

impl Flow<'_, '_> {
    /// An expression's type, popping an operand for each hole in evaluation order
    pub(super) fn eval(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
    ) -> TypeId {
        self.expect(at, state, operands, expr, None)
    }

    /// An expression's type, where a type is expected of it that the fixed point
    /// can't revise: a local's annotation, or the parameter of a callee known from
    /// its signature alone. The expression's rule may solve toward it. A source
    /// expression's type and expectation are logged, except a variable reference,
    /// which logs what it read, and an operand, whose span its push logged.
    pub(super) fn expect(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let unknown = self.db.unknown();
        let ty = match &expr.kind {
            ExprKind::Literal(literal) => self.literal(literal),
            ExprKind::Float => self.designated_type(Designated::Float),
            ExprKind::Bin => self.designated_type(Designated::Bin),
            ExprKind::Concat(parts) => {
                for part in parts {
                    self.eval(at, state, operands, part);
                }
                self.intrinsic(Intrinsic::Str)
            }
            ExprKind::BinConcat { parts, .. } => self.bin_concat(at, state, operands, parts),
            ExprKind::Fmt(parts) => self.fmt_seq(at, state, operands, parts, expected),
            ExprKind::FmtValue { .. } | ExprKind::FmtParam { .. } => {
                self.fmt(at, state, operands, expr)
            }
            &ExprKind::Var(var) => {
                let fact = self.read(at, state, var);
                self.record(expr.span, Role::Read, var, fact);
                if fact.unassigned && self.observing() && expr.span != INVALID_SPAN {
                    let name = match self.ir.var(var).origin {
                        Origin::Source(_, name) => self.db.symbol(name),
                        Origin::Field(key) => self.db.symbol(key.name),
                        _ => "?",
                    };
                    self.problem(Problem::Unassigned {
                        span: expr.span,
                        name: name.to_owned(),
                        definitely: fact.ty == self.db.bottom(),
                    });
                }
                fact.ty
            }
            &ExprKind::Copy(var) => self.read(at, state, var).ty,
            ExprKind::TypeTest { value, .. } => {
                self.eval(at, state, operands, value);
                self.intrinsic(Intrinsic::Bool)
            }
            ExprKind::Impl(class) => self.implementation(at, state, operands, class),
            &ExprKind::Cast {
                ref value,
                ty,
                checked,
                dynamic,
            } => {
                // An unchecked cast warns where the check would pass, unless
                // what it asserts is dynamic, which no check can show
                if !checked && !dynamic {
                    self.assertion(at, state, operands, value, ty);
                }
                self.cast(at, state, operands, value, ty, checked)
            }
            &ExprKind::Class(decl) => class_object(self.db, decl),
            &ExprKind::Settled(decl) => self.settled_decl(decl).unwrap_or(unknown),
            ExprKind::Import { module, item } => self.import(*module, *item, expr.span),
            &ExprKind::Lambda(func) => self.expected_lambda(at, func, expected, expr.span),
            ExprKind::Call { .. } => self.call(at, state, operands, expr, expected),
            ExprKind::Invoke { .. } => self.invoke(at, state, operands, expr, expected),
            ExprKind::Get { .. } => self.get(at, state, operands, expr, expected),
            ExprKind::Index { .. } => self.index(at, state, operands, expr, expected),
            ExprKind::Unary { .. } => self.unary(at, state, operands, expr),
            ExprKind::Binary { .. } => self.binary(at, state, operands, expr),
            ExprKind::Range { .. } => self.range(at, state, operands, expr, expected),
            ExprKind::Collection { .. } => self.collection(at, state, operands, expr, expected),
            ExprKind::Operand => operands.pop_front().expect("an operand for each hole"),
            ExprKind::Never => self.db.bottom(),
            ExprKind::Namespace | ExprKind::Error => unknown,
        };
        if !expr.synthetic
            && !matches!(
                expr.kind,
                ExprKind::Var(_)
                    | ExprKind::Copy(_)
                    | ExprKind::Operand
                    | ExprKind::Namespace
                    | ExprKind::Error
            )
        {
            self.log(expr.span, Role::Value, Seen::ty(ty));
            if let ExprKind::Import {
                module,
                item: Some(item),
            } = expr.kind
            {
                let seen = Seen {
                    detail: Detail::Item(module, item),
                    ..Seen::ty(ty)
                };
                self.log(expr.span, Role::Item, seen);
            }
            if let Some(expected) = expected {
                self.log(expr.span, Role::Expected, Seen::ty(expected));
            }
        }
        ty
    }

    /// When reporting, warn of an unchecked cast whose check would pass
    fn assertion(
        &mut self,
        at: At,
        state: &State,
        operands: &VecDeque<TypeId>,
        value: &Expr,
        ty: TypeId,
    ) {
        let span = value.span;
        if self.observing() && span != INVALID_SPAN && self.trial(at, state, operands, value, ty) {
            self.problem(Problem::Assertion {
                span,
                ty: self.subject(ty),
            });
        }
    }

    /// A cast's type, unless its value never arrives. A checked cast gives its value
    /// the type as an expectation, and reports a value that doesn't fit it.
    fn cast(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        value: &Expr,
        ty: TypeId,
        checked: bool,
    ) -> TypeId {
        let span = value.span;
        let found = match checked {
            true => self.expect(at, state, operands, value, Some(ty)),
            false => self.eval(at, state, operands, value),
        };
        if found == self.db.bottom() {
            return found;
        }
        if checked
            && self.observing()
            && span != INVALID_SPAN
            && self.conform(found, ty, false, span) == Status::Contradicted
        {
            let (found, ty) = self.pair(found, ty);
            self.problem(Problem::Cast { span, found, ty });
        }
        ty
    }

    /// Whether a value can be shown to fit a type it's expected of, on copies of
    /// its operands and state, leaving nothing the trial reports or records. An
    /// unknown value fits any type, which says nothing of whether better
    /// information would show it to fit.
    fn trial(
        &mut self,
        at: At,
        state: &State,
        operands: &VecDeque<TypeId>,
        value: &Expr,
        ty: TypeId,
    ) -> bool {
        let (mark, diverged) = (self.results.as_ref().map(Results::mark), self.diverged);
        let mut operands = operands.iter().take(super::holes(value)).copied().collect();
        let found = self.expect(at, &mut state.clone(), &mut operands, value, Some(ty));
        let fits = found != self.db.bottom() && found != self.db.unknown() && self.below(found, ty);
        if let (Some(results), Some(mark)) = (&mut self.results, mark) {
            results.rewind(mark);
        }
        self.diverged = diverged;
        fits
    }

    /// Instantiate a closure outside a rule that types it. Nothing here gives a
    /// `do` block's parameters and channels anything; once the analysis is stuck,
    /// those still bottom are dynamic (see [`Flow::analyze`]). Its value is
    /// its declared type under its rigids, with the result its variable joins, if
    /// that's left to it, and in a strict unit, so are its parameters and
    /// channels, which it waits on while any is still bottom. A nested def's
    /// value is its declared type, unless it's nested in a generic declaration,
    /// whose binders it would need applied, or it's overloaded. What it can't
    /// type is a gap at `span`.
    pub(super) fn lambda(&mut self, at: At, func: FuncId, span: Span) -> TypeId {
        let unknown = self.db.unknown();
        let data = self.ir.func(func);
        if let Some(signature) = &data.signature {
            let Some(open) = self.declared[func.index()].clone() else {
                return self.gap(span, "a `do` block without a declared type");
            };
            // Outside a rule, its omitted channels are dynamic, as are the
            // channels its signature's function types share with it
            let own = [signature.input, signature.output].iter().flatten().count();
            let mut declared = instantiate_block(self.db, &open, &vec![unknown; own]);
            // In a sound body, what it's passed is what its body was checked
            // with. Until each is passed something, its type would only shrink,
            // so it's not known yet.
            if self.settings().sound_bodies() {
                let bottom = self.db.bottom();
                let mut pending = false;
                let passed = passed_signature(self.db, data, &open, |var| {
                    let ty = self.joined(var, at);
                    pending |= ty == bottom;
                    ty
                });
                if pending {
                    self.awaited.insert(func);
                    return bottom;
                }
                if let Some(passed) = passed {
                    declared = passed;
                }
            }
            if let Some(var) = signature.result {
                declared.result = self.joined(var, at);
            }
            return self.db.intern(Type::Function(declared));
        }
        let FuncKind::Decl(decl) = data.kind else {
            return unknown;
        };
        if let Some(value) = self.settled_method(func, decl) {
            return value;
        }
        let lifted = self.tables.lifted(decl).map_or(0, <[_]>::len);
        if lifted == 0 {
            return function_value(self.db, self.tables, decl);
        }
        // An overloaded def's value is the def itself, whose signatures are each
        // lifted
        if self.tables.sig_count(decl) != 1 {
            return self.gap(
                span,
                "an overloaded nested def's value in a generic declaration",
            );
        }
        // A def lifted over the binders of those it is nested in is their rigids
        // there, as their bodies are checked, and generic over its own binders
        let key = (decl, self.tables.primary_sig(decl));
        let rigids = self.tables.group_rigids(self.db, key);
        let split = self.db.split(self.db.declaration(decl).ty, lifted);
        self.db.substitute(split, &rigids[..lifted])
    }

    /// Whether a value is an overloaded function: an overloaded def, or a
    /// method's overloads
    pub(super) fn overloaded(&self, ty: TypeId) -> bool {
        match *self.db.ty(ty) {
            Type::Overloaded { .. } => true,
            Type::Decl(decl) => {
                self.db.declaration(decl).source.kind == DeclKind::Function
                    && !self.db.overloads(decl).is_empty()
            }
            _ => false,
        }
    }

    /// The class `C` a class object's type gives, `Type[C]` or `C`'s metatype,
    /// and whether it's exactly `C`'s object: whether it's the metatype
    pub(super) fn class_of(&self, ty: TypeId) -> Option<(DeclId, bool)> {
        if let Some((class, _)) = self.db.meta_of(ty) {
            return Some((class, true));
        }
        let class_type = self.db.intrinsic(Intrinsic::Type)?;
        match self.db.ty(ty) {
            Type::Apply { base, args, .. } if *base == class_type => match &args[..] {
                [Argument::Positional(instance)] => self
                    .class_of_instance(*instance)
                    .map(|class| (class, false)),
                _ => None,
            },
            _ => None,
        }
    }

    /// What `impl` gives for a class's object: its implementation, applied to
    /// the object's arguments. Only a class's own object has one, since a
    /// `Type[C]` may hold a subclass's, whose methods needn't take every `C`.
    fn implementation(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        class: &Expr,
    ) -> TypeId {
        let ty = self.eval(at, state, operands, class);
        if ty == self.db.bottom() || matches!(self.db.ty(ty), Type::Unknown(_)) {
            return ty;
        }
        let (binders, body) = match self.db.ty(ty) {
            Type::Quantified { binders, body } => (Some(binders.clone()), *body),
            _ => (None, ty),
        };
        if let Some((decl, args)) = self.db.meta_of(body) {
            let implemented = self.db.implemented(decl, args.to_vec());
            return match binders {
                Some(binders) => self.db.intern(Type::Quantified {
                    binders,
                    body: implemented,
                }),
                None => implemented,
            };
        }
        if self.observing() {
            let inexact = self.class_of(ty).is_some() || self.object_target(ty).is_some();
            let found = self.subject(ty);
            self.problem(Problem::InexactImpl {
                span: class.span,
                found,
                inexact,
            });
        }
        self.db.unknown()
    }

    /// The instance type `C[A]` whose methods `impl` gives, if `ty` is
    /// `<impl C[A]>`
    pub(super) fn implementation_of(&self, ty: TypeId) -> Option<TypeId> {
        let (class, args) = self.db.implemented_of(ty)?;
        let base = self.db.intern(Type::Decl(class));
        Some(match args.is_empty() {
            true => base,
            false => self.db.intern(Type::Apply {
                base,
                args: args.to_vec().into(),
                kind: Kind::Type,
            }),
        })
    }

    /// What a class object of type `ty` narrows a tested value against, and
    /// whether a failed test narrows it too. A `Type[X]` may hold a subclass's
    /// object, so failing its test subtracts nothing unless `X` is a final
    /// class. With no class for `X`, as for a rigid, it's the instance type `X`.
    pub(super) fn object_target(&self, ty: TypeId) -> Option<(NarrowTarget<'static>, bool)> {
        if let Some((class, exact)) = self.class_of(ty) {
            let exact = exact || self.db.declaration(class).source.is_final;
            return Some((NarrowTarget::Class(class), exact));
        }
        let ty = match self.db.ty(ty) {
            Type::Quantified { body, .. } => *body,
            _ => ty,
        };
        let class_type = self.db.intrinsic(Intrinsic::Type)?;
        match self.db.ty(ty) {
            Type::Apply { base, args, .. } if *base == class_type => match &args[..] {
                [Argument::Positional(instance)] if !self.db.contains_unknown(*instance) => {
                    Some((NarrowTarget::Instance(*instance), false))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The class of an instance type `C` or `C[...]`
    pub(super) fn class_of_instance(&self, ty: TypeId) -> Option<DeclId> {
        let head = match self.db.ty(ty) {
            Type::Apply { base, .. } => *base,
            _ => ty,
        };
        match *self.db.ty(head) {
            Type::Decl(decl) if self.db.declaration(decl).source.kind.nominal() => Some(decl),
            _ => None,
        }
    }

    /// The value of an imported item: a def's type, a class object, or a variable's
    /// annotation. A module, an unannotated variable, and any other item are
    /// dynamic. An item the module doesn't export is reported at `span`.
    fn import(&mut self, module: UnitId, item: Option<SymbolId>, span: Span) -> TypeId {
        let Some(item) = item else {
            return self.db.unknown();
        };
        self.check_export(module, item, span);
        match self.export(module, item) {
            Some(Target::Local(Referent::Decl(decl))) => self.decl_value(*decl),
            Some(Target::Local(Referent::Value(value))) => self.variable(value),
            _ => self.db.unknown(),
        }
    }

    /// What writing a module's member must give: what reading it gives. A module
    /// it re-exports can't be written, since typing names it by import.
    pub(super) fn written_import(
        &mut self,
        module: UnitId,
        item: SymbolId,
        span: Span,
    ) -> Option<TypeId> {
        match self.export(module, item) {
            Some(Target::Module(_)) => None,
            _ => Some(self.import(module, Some(item), span)),
        }
    }

    /// Report an item a module doesn't export. One that a re-export names is
    /// reported where the re-exporting module imports it.
    fn check_export(&mut self, unit: UnitId, item: SymbolId, span: Span) {
        if !self.observing() || span == INVALID_SPAN {
            return;
        }
        let name = self.db.symbol(item);
        if self.tables.export(unit, name).is_none() {
            self.problem(Problem::MissingExport {
                span,
                module: (self.tables.info(unit).module)
                    .expect("only modules export")
                    .to_owned(),
                item: name.to_owned(),
            });
        }
    }

    /// The export a module's item names, following re-exports of items
    fn export(&self, mut unit: UnitId, item: SymbolId) -> Option<&Target> {
        let mut name: &str = self.db.symbol(item);
        // Re-exports are followed, up to a limit that only a cycle reaches
        for _ in 0..64 {
            let target = &self.tables.export(unit, name)?.target;
            match *target {
                Target::Import { module, item } => {
                    name = self.tables.str(unit, item);
                    unit = self.tables.shard(unit).providers[module.index()]?;
                }
                _ => return Some(target),
            }
        }
        None
    }

    /// An exported variable's annotation, written at the top level, so with no
    /// binders to stand rigids in for, or the type a typelib gives it
    fn variable(&self, value: &UnitSpan) -> TypeId {
        let shard = self.tables.shard(value.unit);
        let Some(value) = shard.value(value.span) else {
            return self.db.unknown();
        };
        match value.annot {
            Some(site) => {
                let site = self.tables.site(site);
                site.interned.get().expect("population interns each site")
            }
            None => value.ty.get().unwrap_or_else(|| self.db.unknown()),
        }
    }

    /// A declaration's value. A def's or class's whose decorators replace it is
    /// what they settled to, or what its typelib records they did, unknown until
    /// then
    fn decl_value(&self, decl: DeclId) -> TypeId {
        let declaration = self.db.declaration(decl);
        if let DeclKind::Class | DeclKind::Function = declaration.source.kind
            && declaration.source.decorated
        {
            self.placeholder(decl);
            return self.settled_decl(decl).unwrap_or(self.db.unknown());
        }
        match declaration.source.kind {
            DeclKind::Class | DeclKind::Protocol => class_object(self.db, decl),
            DeclKind::Function => function_value(self.db, self.tables, decl),
            DeclKind::OpaqueAlias
            | DeclKind::Alias
            | DeclKind::Closure
            | DeclKind::Quantifier
            | DeclKind::Annotation => self.db.unknown(),
        }
    }
}

/// A def's value: its type. An overloaded def's is the def itself, which the
/// solver relates as its overloads (see [`Type::Overloaded`]). Without an
/// implementation, it's dynamic.
pub(crate) fn function_value(db: &Database, tables: &Tables<'_>, decl: DeclId) -> TypeId {
    match tables.sig_count(decl) {
        1 => db.declaration(decl).ty,
        _ => match db.implementation(decl) {
            Some(_) => db.intern(Type::Decl(decl)),
            None => db.unknown(),
        },
    }
}

/// The value of a class object: its metatype, which reaches `Type[C]`. A
/// generic class's is applied to erased arguments, since its one object is
/// every application's: `Array` is `<type Array[*]>`. Without `Type`, it's
/// dynamic.
pub(crate) fn class_object(db: &Database, decl: DeclId) -> TypeId {
    if db.intrinsic(Intrinsic::Type).is_none() {
        return db.unknown();
    }
    let ty = db.declaration(decl).ty;
    let Type::Quantified { binders, .. } = db.ty(ty) else {
        return db.meta(decl, Vec::new());
    };
    // An application gives a keyword or rest binder's argument in its slot, as
    // a positional binder's, but nothing fills an implicit one
    if binders
        .iter()
        .any(|binder| binder.binding == Binding::Implicit)
    {
        return db.unknown();
    }
    let args = binders
        .iter()
        .map(|binder| Argument::Positional(db.star(binder.kind)))
        .collect();
    db.meta(decl, args)
}
