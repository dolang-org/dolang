//! Head exposure, schema exposure, rigid/abstract bounds, metatype widening,
//! and nominal ancestry / MRO traversal.

use super::*;

pub(super) type MroFlaggedVisit<'a, T> =
    dyn FnMut(Visited<'_>, bool) -> Result<Option<T>, Issue> + 'a;

impl Solver<'_> {
    /// A declaration's outer type binders, empty if it is not generic
    pub(super) fn decl_binders(&self, decl: DeclId) -> &[Binder] {
        match self.db.ty(self.db.declaration(decl).ty) {
            Type::Quantified { binders, .. } => binders,
            _ => &[],
        }
    }

    /// A rigid in scope, and the binder it stands for
    pub(super) fn rigid(&self, ty: TypeId) -> Result<Option<&Binder>, Residual> {
        let Type::Rigid { decl, slot, .. } = *self.db.ty(ty) else {
            return Ok(None);
        };
        if !self.ctx.scope.contains(&decl) {
            return Err(Residual::Escape);
        }
        let binders = self.decl_binders(decl);
        assert!(
            !binders.is_empty(),
            "a rigid of a declaration without binders"
        );
        Ok(Some(&binders[usize::from(slot)]))
    }

    /// A rigid's bounds, with the rigids its declaration's group is checked
    /// under for its group (see [`Self::assume_group`]), each with the step
    /// that reduces it to the bound: its binder's bound, then those the item
    /// projections in its declaration's type imply. A rest binder without a
    /// bound is bounded by its rest mode's shape, and an omitted channel by
    /// `Unknown` when checking a gradual unit.
    pub(super) fn rigid_bounds(&self, ty: TypeId) -> Vec<(TypeId, Step)> {
        if let Some(bounds) = self.cached(|caches| &caches.rigid_bounds, &ty) {
            return bounds;
        }
        let Type::Rigid { decl, slot, .. } = *self.db.ty(ty) else {
            unreachable!()
        };
        let quantified = self.db.declaration(decl).ty;
        let Type::Quantified { binders, .. } = self.db.ty(quantified) else {
            unreachable!("a rigid of a declaration without binders")
        };
        let binder = &binders[usize::from(slot)];
        let owned_rigids;
        let rigids: &[TypeId] = match self.ctx.groups.get(&decl) {
            Some(rigids) => rigids,
            None => {
                owned_rigids = self.db.rigids(decl);
                &owned_rigids
            }
        };
        let (declared, step) = match binder.binding {
            Binding::Implicit if !self.ctx.settings.sound_bodies() && binder.bound.is_none() => {
                (Some(self.db.unknown()), Step::ImplicitBound)
            }
            Binding::Implicit => (self.db.binder_bound(binder, rigids), Step::ImplicitBound),
            _ => (self.db.binder_bound(binder, rigids), Step::RigidBound),
        };
        let implied = self
            .db
            .implied_bounds(quantified)
            .into_iter()
            .filter(|&(implied, _)| implied == slot)
            .map(|(_, bound)| (self.db.substitute(bound, rigids), Step::ImpliedBound));
        let bounds: Vec<_> = declared
            .map(|bound| (bound, step))
            .into_iter()
            .chain(implied)
            .collect();
        self.caches
            .rigid_bounds
            .borrow_mut()
            .insert(ty, bounds.clone());
        bounds
    }

    /// A rigid's or skolem's bounds, each with the step that reduces it to the
    /// bound: its binder's bound, then those its item projections imply
    pub(super) fn abstract_bounds(&self, of: Abstract) -> Vec<(Term, Step)> {
        match of {
            Abstract::Rigid(ty) => self
                .rigid_bounds(ty)
                .into_iter()
                .map(|(bound, step)| (self.closed(bound), step))
                .collect(),
            Abstract::Skolem(id) => {
                let skolem = self.skolem(id);
                let step = match skolem.binding {
                    Binding::Implicit => Step::ImplicitBound,
                    _ => Step::SkolemBound,
                };
                let declared = skolem.bound.get().map(|bound| (bound, step));
                let implied = skolem
                    .implied
                    .iter()
                    .map(|&bound| (bound, Step::ImpliedBound));
                declared.into_iter().chain(implied).collect()
            }
        }
    }

    /// The first of a rigid's or skolem's bounds, for a rule that reduces it to
    /// just one
    pub(super) fn abstract_bound(&self, of: Abstract) -> Option<(Term, Step)> {
        self.abstract_bounds(of).into_iter().next()
    }

    /// A rigid's or skolem's bound over what stands for it there, if it is a
    /// schema whose bound maps over it (see [`Database::standin`]). It is below
    /// this, which doesn't refer to it.
    pub(super) fn standin_bound(&self, of: Abstract) -> Option<Term> {
        match of {
            Abstract::Rigid(ty) => {
                let Type::Rigid { decl, slot, .. } = *self.db.ty(ty) else {
                    unreachable!()
                };
                let binders = self.decl_binders(decl);
                assert!(
                    !binders.is_empty(),
                    "a rigid of a declaration without binders"
                );
                let binder = &binders[usize::from(slot)];
                let standin = self.db.standin(binder, slot)?;
                let mut rigids = self
                    .ctx
                    .groups
                    .get(&decl)
                    .map(|rigids| rigids.to_vec())
                    .unwrap_or_else(|| self.db.rigids(decl));
                rigids[usize::from(slot)] = standin;
                Some(self.closed(self.db.substitute(binder.bound?, &rigids)))
            }
            Abstract::Skolem(id) => self.skolem(id).standin.get(),
        }
    }

    /// The bound a rigid or skolem schema is read through where the bound takes
    /// its place: [`Self::standin_bound`]'s if its bound maps over it, and
    /// otherwise its first bound
    pub(super) fn standing_bound(&self, of: Abstract) -> Option<Term> {
        self.standin_bound(of)
            .or_else(|| self.abstract_bound(of).map(|(bound, _)| bound))
    }

    /// The first bound of a term that is a rigid in scope or a skolem, closed,
    /// with the step that reduces it, or `None` if it's neither or unbounded
    pub(super) fn closed_abstract_bound(
        &self,
        term: Term,
    ) -> Result<Option<(TypeId, Step)>, Issue> {
        match self.head(term) {
            Ok(Head::Skolem(id)) => Ok(self
                .abstract_bound(Abstract::Skolem(id))
                .and_then(|(bound, step)| Some((self.reify(bound).ok()?, step)))),
            Ok(Head::Structural(view)) if matches!(self.rigid(view.ty), Ok(Some(_))) => {
                Ok(self.rigid_bounds(view.ty).first().cloned())
            }
            Ok(_) | Err(Issue::Residual(_)) => Ok(None),
            Err(issue) => Err(issue),
        }
    }

    /// Walk a term to the target declaration, carrying substitutions. A rigid in
    /// scope continues through its bound. A protocol reached as several
    /// instances is unreached (see [`Self::repeated`]).
    pub(crate) fn reach(&self, term: Term, target: DeclId) -> Result<Reach, Issue> {
        self.reach_in(term, target, Supertypes::All)
    }

    /// Walk a term to the target declaration as [`Self::reach`] does, but only
    /// through the supertypes the runtime inherits from, so a class claiming a
    /// protocol reaches only what it inherits
    pub(crate) fn inherits(&self, term: Term, target: DeclId) -> Result<Reach, Issue> {
        self.reach_in(term, target, Supertypes::Runtime)
    }

    /// The distinct instances of `class` in `current`'s ancestry, `current`
    /// included, in MRO order. Instances with the same arguments are one.
    pub(super) fn instances(&self, current: Nominal, class: DeclId) -> Result<Vec<Nominal>, Issue> {
        let mut instances: Vec<(TypeId, Nominal)> = Vec::new();
        self.preorder(current, &mut FxHashSet::default(), 0, &mut |visited| {
            if let Visited::Nominal(found) = visited
                && found.declaration == class
            {
                let ty = self.applied(class, &found.arguments)?;
                if !instances.iter().any(|&(other, _)| other == ty) {
                    instances.push((ty, found.clone()));
                }
            }
            Ok(None::<()>)
        })?;
        Ok(instances.into_iter().map(|(_, found)| found).collect())
    }

    /// Whether `decl`'s ancestry reaches the generic protocol `class` as
    /// several instances, as `Seq[T]` reaches `Index[{*T}]` and
    /// `Index[{(Range[Int]): Seq[T]}]`. Each instance only adds to what its
    /// members require, so such a protocol isn't an ancestor to reach: a
    /// member is found as each instance's merged, and `decl` is judged below
    /// the protocol by its members. Instances that `decl`'s own arguments make
    /// the same are one. A walk that can't decide leaves it reached.
    pub(super) fn repeated(&self, decl: DeclId, class: DeclId) -> bool {
        let db = self.db;
        if decl == class || !self.is_protocol(class) || self.decl_binders(class).is_empty() {
            return false;
        }
        let mut root = self;
        while let Some(parent) = root.parent() {
            root = parent;
        }
        if let Some(&repeated) = root.scratch.repeated.borrow().get(&(decl, class)) {
            return repeated;
        }
        let types: Option<Vec<TypeId>> = {
            let solver = self.side_query(decl);
            let group = db
                .rigids(decl)
                .into_iter()
                .map(|ty| solver.closed(ty))
                .collect();
            let environment = solver.intern_environment(solver.empty_environment(), group);
            let instance = solver.view(solver.instance(decl), environment);
            let Ok(Head::Nominal(nominal)) = solver.head(instance) else {
                return false;
            };
            let Ok(instances) = solver.instances(nominal, class) else {
                return false;
            };
            if instances.len() <= 1 {
                None
            } else {
                instances
                    .iter()
                    .map(|inst| solver.applied(class, &inst.arguments).ok())
                    .collect()
            }
        };
        let several = match types {
            None => false,
            Some(types) => {
                // If the first instance is a subtype of every later one (e.g.
                // `Tuple[*Ts]`'s `Unpack[Ts]` subsuming `Seq[Union[...Ts]]`'s
                // `Unpack[Union[...Ts]]`), it is strictly more specific and
                // stands for all of them.
                let first = types[0];
                let subsumed = types[1..].iter().all(|&other| {
                    let mut check = self.side_query(decl);
                    check.constrain(
                        check.closed(first),
                        check.closed(other),
                        Provenance::probe(),
                    );
                    check
                        .solve()
                        .iter()
                        .all(|outcome| outcome.status == Status::Proven)
                });
                !subsumed
            }
        };
        root.scratch
            .repeated
            .borrow_mut()
            .insert((decl, class), several);
        several
    }

    fn reach_in(
        &self,
        mut term: Term,
        target: DeclId,
        supertypes: Supertypes,
    ) -> Result<Reach, Issue> {
        for depth in 0.. {
            self.depth(depth)?;
            self.spend()?;
            match self.widened_head(term)? {
                Head::Meta(_) | Head::Impl(_) => unreachable!("a metatype is widened"),
                Head::Infer(_) => return Err(Residual::Inference.into()),
                Head::Skolem(id) => match self.abstract_bound(Abstract::Skolem(id)) {
                    Some((bound, _)) => term = bound,
                    None => return Ok(Reach::Unreached),
                },
                Head::Nominal(nominal) => {
                    return Ok(
                        match self.ancestor_in(
                            nominal,
                            target,
                            supertypes,
                            &mut FxHashSet::default(),
                            0,
                        )? {
                            Some(found) => Reach::Reached(found.arguments),
                            None => Reach::Unreached,
                        },
                    );
                }
                Head::Structural(view) => match self.db.ty(view.ty) {
                    Type::Unknown(_) => return Ok(Reach::Dynamic),
                    Type::Rigid { .. } => {
                        self.rigid(view.ty)?;
                        match self.abstract_bound(Abstract::Rigid(view.ty)) {
                            Some((bound, _)) => term = bound,
                            None => return Ok(Reach::Unreached),
                        }
                    }
                    _ => return Ok(Reach::Unreached),
                },
            }
        }
        unreachable!()
    }

    /// Expose the head form of a solver term. Well-formedness rejects cycles of
    /// transparent declarations, but this doesn't rely on it: exposing the same
    /// declaration or application twice is recursive.
    pub(super) fn head(&self, mut term: Term) -> Result<Head, Issue> {
        let mut exposed = FxHashSet::default();
        for depth in 0.. {
            self.depth(depth)?;
            term = self.resolve(term)?;
            let view = match term {
                Term::View(view) => view,
                Term::Infer(id) => return Ok(Head::Infer(id)),
                Term::Skolem(id) => return Ok(Head::Skolem(id)),
            };
            match *self.db.ty(view.ty) {
                Type::Decl(id) => {
                    let decl = self.db.declaration(id);
                    if decl.source.kind.nominal() {
                        if matches!(self.db.ty(decl.ty), Type::Quantified { .. }) {
                            return Err(Residual::Malformed.into());
                        }
                        return Ok(Head::Nominal(Nominal {
                            declaration: id,
                            arguments: vec![],
                            environment: EnvironmentId::new(0),
                        }));
                    }
                    // An overloaded function is its overloads, which its
                    // implementation doesn't describe
                    if decl.source.kind == DeclKind::Function && !self.db.overloads(id).is_empty() {
                        let signature = |id: DeclId| self.db.declaration(id).ty;
                        let overloaded = self.db.intern(Type::Overloaded {
                            overloads: self
                                .db
                                .overloads(id)
                                .iter()
                                .map(|&id| signature(id))
                                .collect(),
                            function: Some(id),
                        });
                        return Ok(Head::Structural(TypeView {
                            ty: overloaded,
                            environment: EnvironmentId::new(0),
                        }));
                    }
                    // Declarations are closed, so their environment is irrelevant.
                    if !exposed.insert(self.closed(view.ty)) {
                        return Err(Residual::Recursive.into());
                    }
                    term = self.closed(decl.ty);
                }
                Type::Meta(id) | Type::Impl(id) => {
                    if matches!(
                        self.db.ty(self.db.declaration(id).ty),
                        Type::Quantified { .. }
                    ) {
                        return Err(Residual::Malformed.into());
                    }
                    let nominal = Nominal {
                        declaration: id,
                        arguments: vec![],
                        environment: EnvironmentId::new(0),
                    };
                    return Ok(match self.db.ty(view.ty) {
                        Type::Meta(_) => Head::Meta(nominal),
                        _ => Head::Impl(nominal),
                    });
                }
                Type::Apply { base, ref args, .. } => {
                    if !exposed.insert(term) {
                        return Err(Residual::Recursive.into());
                    }
                    // Scoped to this application: applications with different
                    // arguments can legitimately expose the same constructor.
                    let mut constructors = FxHashSet::default();
                    let mut base = view.child(base);
                    let (nominal, form, constructor) = loop {
                        self.spend()?;
                        base = self.resolve(base)?;
                        let Term::View(base_view) = base else {
                            return Err(Residual::Malformed.into());
                        };
                        // A metatype or implementation is applied as its class is
                        let (id, form) = match *self.db.ty(base_view.ty) {
                            Type::Decl(id) => (id, None),
                            Type::Meta(id) => (id, Some(MetaForm::Meta)),
                            Type::Impl(id) => (id, Some(MetaForm::Impl)),
                            _ => break (None, None, base_view),
                        };
                        let decl = self.db.declaration(id);
                        let constructor = TypeView {
                            ty: decl.ty,
                            environment: EnvironmentId::new(0),
                        };
                        if form.is_some() || decl.source.kind.nominal() {
                            break (Some(id), form, constructor);
                        }
                        if !constructors.insert(id) {
                            return Err(Residual::Recursive.into());
                        }
                        base = Term::View(constructor);
                    };
                    let Type::Quantified { binders, body } = self.db.ty(constructor.ty) else {
                        panic!("generic argument arity mismatch");
                    };
                    let (arguments, environment) =
                        self.instantiate(binders, args, view, constructor.environment)?;
                    if let Some(declaration) = nominal {
                        // A written `Meta[C[A]]` or `Impl[C[A]]` of a class known
                        // only here, such as a binder's, is the class's metatype or
                        // implementation. Of anything else, it's as written.
                        if let Some(meta) = self.written_metatype(declaration)
                            && let [argument] = arguments[..]
                            && let Head::Nominal(class) = self.head(argument)?
                            && self.db.declaration(class.declaration).source.kind == DeclKind::Class
                        {
                            return Ok(match meta {
                                MetaForm::Meta => Head::Meta(class),
                                MetaForm::Impl => Head::Impl(class),
                            });
                        }
                        let nominal = Nominal {
                            declaration,
                            arguments,
                            environment,
                        };
                        return Ok(match form {
                            Some(MetaForm::Meta) => Head::Meta(nominal),
                            Some(MetaForm::Impl) => Head::Impl(nominal),
                            None => Head::Nominal(nominal),
                        });
                    }
                    term = self.view(*body, environment);
                }
                // A fresh literal relates as its regular twin
                Type::Fresh(_) => term = self.closed(self.db.regular(view.ty)),
                // A projection, restriction or member schema is evaluated as
                // far as it can be; one that can't relates only as itself
                _ if self.projective(view.ty) => match self.evaluate(view, Approximation::Exact)? {
                    Evaluation::Exact(evaluated) => term = evaluated,
                    Evaluation::Stuck { waiting: true } => return Err(Residual::Inference.into()),
                    Evaluation::Stuck { waiting: false }
                    | Evaluation::Upper(..)
                    | Evaluation::Lower(..)
                    | Evaluation::Sufficient(_) => return Ok(Head::Structural(view)),
                },
                _ => return Ok(Head::Structural(view)),
            }
        }
        unreachable!()
    }

    /// A closed schema with each transparent declaration and restriction it is
    /// or includes replaced by what it stands for, or `None` if it has none. A
    /// restriction that doesn't hold is its issue. A schema
    /// included along its own path of inclusions is recursive, which
    /// well-formedness rejects, but this doesn't rely on it.
    ///
    /// `variance` is how the schema is used, which permits approximating it:
    /// where it's covariant, a repeated schema interning hasn't reduced is
    /// widened to any count of its positions, `{*T}`, which every count's is
    /// below. Elsewhere it stays as itself.
    pub(super) fn exposed_schema(
        &self,
        schema: TypeId,
        variance: Variance,
    ) -> Result<Option<TypeId>, Issue> {
        self.expose_schema(schema, variance, &mut Vec::new())
    }

    fn expose_schema(
        &self,
        schema: TypeId,
        variance: Variance,
        path: &mut Vec<TypeId>,
    ) -> Result<Option<TypeId>, Issue> {
        self.spend()?;
        self.depth(path.len())?;
        if path.contains(&schema) {
            return Err(Residual::Recursive.into());
        }
        // A restriction that holds is its schema; a member schema is the schema it lists
        if let Some(evaluated) = self.evaluate_closed(schema)? {
            if matches!(self.db.ty(schema), Type::Restricted { .. }) {
                path.push(schema);
                let exposed = self.expose_schema(evaluated, variance, path);
                path.pop();
                return Ok(Some(exposed?.unwrap_or(evaluated)));
            }
            return Ok(Some(evaluated));
        }
        if let Type::Repeat { item, .. } = *self.db.ty(schema) {
            return Ok((variance == Variance::Covariant).then(|| self.any_count(item)));
        }
        let mut exposed = None;
        let mut current = schema;
        let transparent = match *self.db.ty(schema) {
            Type::Decl(id) => !self.db.declaration(id).source.kind.nominal(),
            Type::Apply { .. } => true,
            _ => false,
        };
        if transparent {
            let Head::Structural(view) = self.head(self.closed(schema))? else {
                return Ok(None);
            };
            current = self.reify(Term::View(view))?;
            exposed = Some(current);
        }
        let Type::Schema(items) = self.db.ty(current) else {
            return Ok(exposed);
        };
        path.push(schema);
        let mut changed = false;
        let mut rebuilt = Vec::with_capacity(items.len());
        for item in items.iter() {
            let element = match item.element {
                Element::Include(inner) => match self.expose_schema(inner, variance, path) {
                    Ok(Some(inner)) => {
                        changed = true;
                        Element::Include(inner)
                    }
                    Ok(None) => item.element.clone(),
                    Err(issue) => {
                        path.pop();
                        return Err(issue);
                    }
                },
                ref element => element.clone(),
            };
            rebuilt.push(SchemaItem {
                multiplicity: item.multiplicity,
                element,
            });
        }
        path.pop();
        Ok(match changed {
            true => Some(self.db.intern(Type::Schema(rebuilt.into()))),
            false => exposed,
        })
    }

    /// `{*item}`, which a repeated schema of any count is below
    pub(super) fn any_count(&self, item: TypeId) -> TypeId {
        let position = SchemaItem {
            multiplicity: Multiplicity::Repeated,
            element: Element::Positional(item),
        };
        self.db.intern(Type::Schema(vec![position].into()))
    }

    /// The variance a projecting intrinsic's declaration gives the schema it
    /// takes first, which bounds how far evaluating it may approximate the
    /// schema (see [`Self::exposed_schema`]). Invariant if `std` doesn't
    /// declare it.
    pub(super) fn schema_variance(&self, intrinsic: Intrinsic) -> Variance {
        let binders = self
            .db
            .intrinsic(intrinsic)
            .and_then(|ty| match *self.db.ty(ty) {
                Type::Decl(decl) => Some(self.db.declaration(decl).ty),
                _ => None,
            })
            .and_then(|ty| match self.db.ty(ty) {
                Type::Quantified { binders, .. } => binders.first().map(|binder| binder.variance),
                _ => None,
            });
        binders.unwrap_or(Variance::Invariant)
    }

    /// A term's head, with a metatype's widened to `Type[C[A]]`'s, as it
    /// relates to anything but a metatype
    pub(super) fn widened_head(&self, term: Term) -> Result<Head, Issue> {
        let head = self.head(term)?;
        self.widened(head)
    }

    /// What a metatype's head reaches: `Type[C[A]]`'s, `Meta[X]`'s of what isn't
    /// a class: `Type[X]`'s, and an implementation's: `Value`'s. Any other is
    /// itself.
    pub(super) fn widened(&self, head: Head) -> Result<Head, Issue> {
        match head {
            Head::Meta(nominal) => self.head(self.metatype_reach(&nominal)?),
            Head::Impl(_) => self.head(self.implementation_reach()?),
            Head::Nominal(nominal)
                if self.written_metatype(nominal.declaration) == Some(MetaForm::Meta) =>
            {
                self.head(self.written_meta_reach(&nominal)?)
            }
            head => Ok(head),
        }
    }

    /// What an implementation reaches besides its class's methods: `std.Impl`'s
    /// superclass, `Value`, since `std.Impl` itself is applied to the class
    pub(super) fn implementation_reach(&self) -> Result<Term, Issue> {
        let class = self
            .db
            .intrinsic(Intrinsic::Value)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Value))?;
        Ok(self.closed(class))
    }

    /// What `Meta[X]` reaches when `X` isn't a class: `Type[X]`
    pub(super) fn written_meta_reach(&self, nominal: &Nominal) -> Result<Term, Issue> {
        let class_type = self
            .db
            .intrinsic(Intrinsic::Type)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Type))?;
        let [argument] = nominal.arguments[..] else {
            return Err(Residual::Malformed.into());
        };
        let bound = self.db.intern(Type::Bound {
            reference: BoundRef::new(0, 0),
            kind: self.kind(argument),
        });
        let widened = self.db.intern(Type::Apply {
            base: class_type,
            args: vec![Argument::Positional(bound)].into(),
            kind: Kind::Type,
        });
        Ok(self.view(widened, nominal.environment))
    }

    /// Whether a declaration is the intrinsic `Meta` or `Impl`, whose
    /// application to a class is its metatype or implementation
    pub(super) fn written_metatype(&self, declaration: DeclId) -> Option<MetaForm> {
        let decl = self.db.intern(Type::Decl(declaration));
        match Some(decl) {
            ty if ty == self.db.intrinsic(Intrinsic::Meta) => Some(MetaForm::Meta),
            ty if ty == self.db.intrinsic(Intrinsic::Impl) => Some(MetaForm::Impl),
            _ => None,
        }
    }

    /// The instance a metatype's or implementation's nominal is of, `C[A]`
    pub(super) fn instance_of(&self, nominal: &Nominal) -> Term {
        // The class's arguments are the environment's, in order
        let args: Vec<_> = nominal
            .arguments
            .iter()
            .enumerate()
            .map(|(slot, &argument)| {
                Argument::Positional(self.db.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: self.kind(argument),
                }))
            })
            .collect();
        let base = self.db.intern(Type::Decl(nominal.declaration));
        let instance = match args.is_empty() {
            true => base,
            false => self.db.intern(Type::Apply {
                base,
                args: args.into(),
                kind: Kind::Type,
            }),
        };
        self.view(instance, nominal.environment)
    }

    /// What a metatype reaches, `Type[C[A]]`, given its class applied to its
    /// arguments
    pub(super) fn metatype_reach(&self, nominal: &Nominal) -> Result<Term, Issue> {
        // The class's arguments are the environment's, in order
        let args = nominal
            .arguments
            .iter()
            .enumerate()
            .map(|(slot, &argument)| {
                Argument::Positional(self.db.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: self.kind(argument),
                }))
            })
            .collect();
        let meta = self.db.meta(nominal.declaration, args);
        let widened = self
            .db
            .widen_meta(meta)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Type))?;
        Ok(self.view(widened, nominal.environment))
    }

    /// Walk supertypes in MRO order, carrying substitutions through each edge.
    /// A failed first match is final. Earlier incomplete branches also stop the
    /// search: skipping one could choose an ancestor out of MRO order. A
    /// protocol reached as several instances isn't found (see
    /// [`Self::repeated`]).
    pub(super) fn ancestor(
        &self,
        current: Nominal,
        target: DeclId,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
    ) -> Result<Option<Nominal>, Issue> {
        self.ancestor_in(current, target, Supertypes::All, path, depth)
    }

    /// [`Self::ancestor`], following only the supertypes selected by `supertypes`
    pub(super) fn ancestor_in(
        &self,
        current: Nominal,
        target: DeclId,
        supertypes: Supertypes,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
    ) -> Result<Option<Nominal>, Issue> {
        if self.repeated(current.declaration, target) {
            return Ok(None);
        }
        self.mro(
            current,
            supertypes,
            path,
            depth,
            &mut |visited| match visited {
                Visited::Nominal(nominal) if nominal.declaration == target => {
                    Ok(Some(nominal.clone()))
                }
                Visited::Nominal(_) => Ok(None),
                Visited::Structural => Err(Residual::Unsupported(
                    "an ancestor search through a structural supertype",
                )
                .into()),
            },
        )
    }

    /// Visit `current` and its ancestors in MRO order, left to right and depth
    /// first, until `visit` finds something. A supertype that isn't nominal is
    /// visited as structural, and its ancestors are unknown.
    pub(super) fn preorder<T>(
        &self,
        current: Nominal,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut dyn FnMut(Visited<'_>) -> Result<Option<T>, Issue>,
    ) -> Result<Option<T>, Issue> {
        self.mro(current, Supertypes::All, path, depth, visit)
    }

    /// [`Self::preorder`], following only the supertypes selected by `supertypes`
    pub(super) fn mro<T>(
        &self,
        current: Nominal,
        supertypes: Supertypes,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut dyn FnMut(Visited<'_>) -> Result<Option<T>, Issue>,
    ) -> Result<Option<T>, Issue> {
        self.mro_flagged(
            current,
            MroWalk {
                supertypes,
                inherited: true,
            },
            path,
            depth,
            &mut |visited, _| visit(visited),
        )
    }

    /// [`Self::mro`], also telling `visit` whether every edge on the path to what
    /// it visits is one the runtime inherits, starting from `walk.inherited`
    pub(super) fn mro_flagged<T>(
        &self,
        current: Nominal,
        walk: MroWalk,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut MroFlaggedVisit<'_, T>,
    ) -> Result<Option<T>, Issue> {
        let mut found = None;
        self.mro_each(current, walk, path, depth, &mut |visited, inherited| {
            found = visit(visited, inherited)?;
            Ok(found.is_some())
        })?;
        Ok(found)
    }

    /// [`Self::mro_flagged`], not monomorphized for each visitor: `visit` says
    /// whether it found what it looks for, which stops the walk
    pub(super) fn mro_each(
        &self,
        current: Nominal,
        walk: MroWalk,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut dyn FnMut(Visited<'_>, bool) -> Result<bool, Issue>,
    ) -> Result<bool, Issue> {
        self.depth(depth)?;
        self.spend()?;
        if visit(Visited::Nominal(&current), walk.inherited)? {
            return Ok(true);
        }
        if !path.insert(current.declaration) {
            return Err(Residual::Recursive.into());
        }
        let runtime_only = walk.supertypes.runtime_only();
        let supers = &self.db.declaration(current.declaration).supertypes;
        for supertype in supers
            .iter()
            .filter(|supertype| supertype.runtime || !runtime_only)
        {
            let head = self.head(self.view(supertype.ty, current.environment))?;
            let inherited = walk.inherited && supertype.runtime;
            let found = match head {
                Head::Nominal(next) => self.mro_each(
                    next,
                    MroWalk {
                        supertypes: walk.supertypes,
                        inherited,
                    },
                    path,
                    depth + 1,
                    visit,
                )?,
                _ => visit(Visited::Structural, inherited)?,
            };
            if found {
                return Ok(true);
            }
        }
        path.remove(&current.declaration);
        Ok(false)
    }
}
