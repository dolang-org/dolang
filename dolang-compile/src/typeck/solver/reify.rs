//! Term reification, leaf collection, resolution, structural equality,
//! instantiation, sink templates, and union alternative extraction.

use super::*;

/// How [`Solver::reify_scoped`] takes an unsolved variable: as the join of its
/// lower bounds, leaving out those that only the obligations in `apart` imposed,
/// and if `open`, as the dynamic type when none is left. A solved variable that
/// one of them bounds from below is found the same way: what it's solved as took
/// that bound in.
#[derive(Clone, Copy)]
struct Reified<'a> {
    apart: &'a FxHashSet<ObligationId>,
    open: bool,
}

impl Solver<'_> {
    /// The alternatives of a union term, flattened, with any transparent
    /// declaration exposed, as a union alias is to its union, and any projection
    /// of one evaluated. `None` if it isn't a union. A projection is no
    /// alternative.
    pub(crate) fn alternatives(&self, term: Term) -> Option<Vec<Term>> {
        let mut alternatives = Vec::new();
        self.collect_alternatives(term, &mut alternatives, false, 0)
            .then(|| alternatives.into_iter().flatten().collect())
    }

    /// [`Self::alternatives`] of a closed type, with `None` among them for a
    /// projection or an alternative that can't be reified
    pub(crate) fn closed_alternatives(&self, ty: TypeId) -> Option<Vec<Option<TypeId>>> {
        self.reified_alternatives(ty, false)
    }

    /// [`Self::closed_alternatives`] of a receiver, a member use of which is made
    /// of each alternative. A projection's use is made of what it evaluates or
    /// widens to (see
    /// [`Self::actual_member`]), as a rigid's is of its bound, so only one
    /// that can't be widened is `None`.
    pub(crate) fn member_alternatives(&self, ty: TypeId) -> Option<Vec<Option<TypeId>>> {
        self.reified_alternatives(ty, true)
    }

    fn reified_alternatives(&self, ty: TypeId, widen: bool) -> Option<Vec<Option<TypeId>>> {
        let mut alternatives = Vec::new();
        if !self.collect_alternatives(self.closed(ty), &mut alternatives, widen, 0) {
            return None;
        }
        let mut closed = Vec::with_capacity(alternatives.len());
        for alternative in alternatives {
            let alternative = alternative.and_then(|term| self.reify(term).ok());
            if !closed.contains(&alternative) {
                closed.push(alternative);
            }
        }
        Some(closed)
    }

    /// Collect a union's alternatives, `None` standing for its projections, or
    /// for those that can't be widened if it `widen`s them. Whether `term` is a
    /// union.
    fn collect_alternatives(
        &self,
        term: Term,
        alternatives: &mut Vec<Option<Term>>,
        widen: bool,
        depth: usize,
    ) -> bool {
        if self.depth(depth).is_err() {
            return false;
        }
        let Ok(Head::Structural(view)) = self.head(term) else {
            return false;
        };
        let Type::Union(members) = self.db.ty(view.ty) else {
            return false;
        };
        if members.is_empty() {
            return false;
        }
        for (index, member) in members.iter().enumerate() {
            let alternative = match *member {
                UnionMember::Type(ty) => Some(view.child(ty)),
                _ if widen => match self.actual_member(view, *member, index) {
                    Ok(Some((taken, _))) => Some(taken),
                    Ok(None) | Err(_) => None,
                },
                _ => None,
            };
            if let Some(term) = alternative
                && self.collect_alternatives(term, alternatives, widen, depth + 1)
            {
                continue;
            }
            if !alternatives.contains(&alternative) {
                alternatives.push(alternative);
            }
        }
        true
    }

    /// The nominal declaration a closed type is, or is an application of, with any
    /// transparent declaration exposed, and its
    /// arguments. `None` if it isn't nominal.
    pub(crate) fn exposed_nominal(&self, ty: TypeId) -> Option<(DeclId, Vec<TypeId>)> {
        let Ok(Head::Nominal(nominal)) = self.head(self.closed(ty)) else {
            return None;
        };
        let arguments = nominal
            .arguments
            .into_iter()
            .map(|argument| self.reify(argument).ok())
            .collect::<Option<_>>()?;
        Some((nominal.declaration, arguments))
    }

    /// What a term is with its unsolved variables left open, when it's an
    /// application whose arguments are closed or unsolved variables, each of
    /// those in a contravariant parameter, as a sink's item is, and, unless
    /// `bounded`, bounded above by nothing but its binder's bound: the
    /// application with a reference at depth 0 to slot `i` for the `i`th
    /// distinct variable, each slot's kind, and the variables. `None` if it
    /// isn't, or no variable is open.
    pub(crate) fn sink_template(
        &self,
        term: Term,
        bounded: bool,
    ) -> Option<(TypeId, Vec<Kind>, Vec<InferVarId>)> {
        let Ok(Term::View(view)) = self.resolve(term) else {
            return None;
        };
        let Type::Apply {
            base,
            ref args,
            kind,
        } = *self.db.ty(view.ty)
        else {
            return None;
        };
        let Type::Decl(decl) = *self.db.ty(base) else {
            return None;
        };
        let binders = self.decl_binders(decl);
        if binders.is_empty() || binders.len() != args.len() {
            return None;
        }
        let mut open: Vec<InferVarId> = Vec::new();
        let mut kinds = Vec::new();
        let mut templated = Vec::with_capacity(args.len());
        for (binder, arg) in binders.iter().zip(args.iter()) {
            let ty = match *arg {
                Argument::Positional(ty) => {
                    let child = view.child(ty);
                    match self.resolve(child) {
                        Ok(Term::Infer(id)) => {
                            if binder.variance != Variance::Contravariant {
                                return None;
                            }
                            // What's expected of it says what it is, so
                            // nothing is left for writes to infer
                            if !bounded
                                && (self.bounds(id).upper())
                                    .any(|upper| !self.bound_only(id, upper))
                            {
                                return None;
                            }
                            let slot = match open.iter().position(|&other| other == id) {
                                Some(slot) => slot,
                                None => {
                                    open.push(id);
                                    kinds.push(binder.kind);
                                    open.len() - 1
                                }
                            };
                            self.db.intern(Type::Bound {
                                reference: BoundRef::new(0, slot),
                                kind: binder.kind,
                            })
                        }
                        _ => self.reify(child).ok()?,
                    }
                }
                Argument::Keyword(_, ty) | Argument::Expand(ty) => {
                    self.reify(view.child(ty)).ok()?
                }
            };
            templated.push(match *arg {
                Argument::Positional(_) => Argument::Positional(ty),
                Argument::Keyword(name, _) => Argument::Keyword(name, ty),
                Argument::Expand(_) => Argument::Expand(ty),
            });
        }
        if open.is_empty() {
            return None;
        }
        let body = self.db.intern(Type::Apply {
            base,
            args: templated.into(),
            kind,
        });
        Some((body, kinds, open))
    }

    /// Rebuild a closed canonical type, retaining references owned by local binders.
    pub(crate) fn reify(&self, term: Term) -> Result<TypeId, Residual> {
        self.reify_scoped(term, 0, 0, None)
    }

    /// [`Self::reify`], taking each unsolved variable as the join of its lower
    /// bounds: what's found of it so far, as a diagnostic shows it
    pub(crate) fn reify_found(&self, term: Term) -> Result<TypeId, Residual> {
        let apart = FxHashSet::default();
        self.reify_scoped(
            term,
            0,
            0,
            Some(Reified {
                apart: &apart,
                open: false,
            }),
        )
    }

    /// [`Self::reify_found`], leaving out each lower bound that only the
    /// obligations in `apart` imposed
    pub(crate) fn reify_apart(
        &self,
        term: Term,
        apart: &FxHashSet<ObligationId>,
    ) -> Result<TypeId, Residual> {
        self.reify_scoped(term, 0, 0, Some(Reified { apart, open: false }))
    }

    /// [`Self::reify_apart`], taking an unsolved variable that nothing else bounds
    /// from below as the dynamic type, which says nothing of it
    pub(crate) fn reify_open(
        &self,
        term: Term,
        apart: &FxHashSet<ObligationId>,
    ) -> Result<TypeId, Residual> {
        self.reify_scoped(term, 0, 0, Some(Reified { apart, open: true }))
    }

    fn reify_scoped(
        &self,
        term: Term,
        local: u32,
        depth: usize,
        // Whether an unsolved variable is the join of its lower bounds (see
        // [`Reified`])
        found: Option<Reified<'_>>,
    ) -> Result<TypeId, Residual> {
        self.depth(depth)?;
        self.spend()?;
        match term {
            Term::Infer(id) => {
                let assignment = self.assignment(id);
                let Some(Reified { apart, open }) = found else {
                    let term = assignment.ok_or(Residual::Inference)?;
                    return self.reify_scoped(term, 0, depth + 1, found);
                };
                let sources = self.bound_sources(id, true);
                let (lower, imposed): (Vec<_>, Vec<_>) = sources
                    .into_iter()
                    .partition(|(_, sources)| sources.iter().any(|source| !apart.contains(source)));
                match assignment {
                    Some(term) if imposed.is_empty() || lower.is_empty() => {
                        self.reify_scoped(term, 0, depth + 1, found)
                    }
                    _ if open && lower.is_empty() => Ok(self.db.unknown_of(self.variable(id).kind)),
                    _ => {
                        let lower = lower
                            .into_iter()
                            .map(|(term, _)| self.reify_scoped(term, 0, depth + 1, found))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.join(self.variable(id).kind, &lower)
                            .ok_or(Residual::Inference)
                    }
                }
            }
            // A skolem has no canonical form; nothing leaves its judgment with one
            Term::Skolem(_) => Err(Residual::Escape),
            Term::View(view) => {
                let ty = self.db.ty(view.ty);
                if matches!(ty, Type::Bound { .. }) {
                    return match self.resolve_bound(view, local) {
                        // Replacements carry their own context, not the caller's local scope.
                        Some(replacement) => self.reify_scoped(replacement, 0, depth + 1, found),
                        None => Ok(view.ty),
                    };
                }
                self.rigid(view.ty)?;
                let mapped = ty.map_children(|child, groups| {
                    self.reify_scoped(view.child(child), local + groups, depth + 1, found)
                })?;
                let reified = self.db.intern(mapped);
                // Item projections, restrictions and member schemas are
                // evaluated where they're closed
                if local == 0
                    && let Ok(Some(evaluated)) = self.evaluate_closed(reified)
                {
                    return Ok(evaluated);
                }
                Ok(reified)
            }
        }
    }

    /// Collect the variables and skolems a term contains, through its environments
    pub(super) fn leaves(
        &self,
        term: Term,
        local: u32,
        depth: usize,
        found: &mut FxHashSet<Term>,
    ) -> Result<(), Residual> {
        self.depth(depth)?;
        self.spend()?;
        match term {
            Term::Infer(_) | Term::Skolem(_) => {
                found.insert(term);
            }
            Term::View(view) => {
                let ty = self.db.ty(view.ty);
                if matches!(ty, Type::Bound { .. }) {
                    if let Some(value) = self.resolve_bound(view, local) {
                        self.leaves(value, 0, depth + 1, found)?;
                    }
                } else {
                    let mut children = Vec::new();
                    ty.visit_children(|child, groups| children.push((child, groups)));
                    for (child, groups) in children {
                        self.leaves(view.child(child), local + groups, depth + 1, found)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Interpret a binder coordinate in its environment, checking the replacement kind.
    pub(super) fn lookup(
        &self,
        mut environment: EnvironmentId,
        depth: u16,
        slot: u16,
        kind: Kind,
    ) -> Term {
        for _ in 0..depth {
            assert_ne!(environment.0, 0, "unbound reference");
            environment = self.frame(environment).parent;
        }
        assert_ne!(environment.0, 0, "unbound reference");
        let value = self.frame(environment).group[usize::from(slot)];
        assert_eq!(self.kind(value), kind, "substitution kind mismatch");
        value
    }

    /// If `view` is a `Type::Bound` referring past `local` enclosing binder
    /// groups, look up its replacement in `view.environment`.
    pub(super) fn resolve_bound(&self, view: TypeView, local: u32) -> Option<Term> {
        let Type::Bound { reference, kind } = *self.db.ty(view.ty) else {
            return None;
        };
        let depth = u32::from(reference.depth).checked_sub(local)?;
        Some(self.lookup(
            view.environment,
            u16::try_from(depth).expect("binder depth fits u16"),
            reference.slot,
            kind,
        ))
    }

    /// Follow root environment substitutions and committed assignments without exposing declarations.
    pub(crate) fn resolve(&self, mut term: Term) -> Result<Term, Residual> {
        for depth in 0.. {
            self.depth(depth)?;
            self.spend()?;
            if let Term::Infer(id) = term {
                if let Some(assigned) = self.assignment(id) {
                    term = assigned;
                    continue;
                }
                return Ok(term);
            }
            let Term::View(view) = term else {
                return Ok(term);
            };
            let Type::Bound { reference, kind } = *self.db.ty(view.ty) else {
                return Ok(term);
            };
            term = self.lookup(view.environment, reference.depth, reference.slot, kind);
        }
        unreachable!()
    }

    /// Whether a term is an erased argument, `*`
    pub(super) fn is_star(&self, term: Term) -> Result<bool, Issue> {
        Ok(matches!(self.resolve(term)?, Term::View(view) if self.db.is_star(view.ty)))
    }

    /// The generic class's object a metatype is, `Meta(C)[*, …]` with every
    /// argument erased, as its class's instantiable object `[T…] Meta(C)[T…]`
    pub(super) fn erased_object(&self, nominal: &Nominal) -> Result<Option<Term>, Issue> {
        if nominal.arguments.is_empty() {
            return Ok(None);
        }
        for &argument in &nominal.arguments {
            if !self.is_star(argument)? {
                return Ok(None);
            }
        }
        Ok(self
            .db
            .generic_object(nominal.declaration)
            .map(|object| self.closed(object)))
    }

    /// Whether any of a class's arguments is erased
    pub(super) fn partly_erased(&self, nominal: &Nominal) -> Result<bool, Issue> {
        for &argument in &nominal.arguments {
            if self.is_star(argument)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether an exposed head is the dynamic type or schema
    pub(super) fn is_unknown(&self, head: &Head) -> bool {
        matches!(head, Head::Structural(view) if matches!(self.db.ty(view.ty), Type::Unknown(_)))
    }

    /// Compare structure without substituting into the canonical database. Local
    /// quantifier references stay local; only free references consult a telescope.
    pub(super) fn same(&self, a: Term, b: Term) -> Result<bool, Residual> {
        self.same_scoped(a, 0, b, 0, 0)
    }

    /// Compare contextual structure while tracking locally bound groups on each side.
    pub(super) fn same_scoped(
        &self,
        a: Term,
        ad: u32,
        b: Term,
        bd: u32,
        depth: usize,
    ) -> Result<bool, Residual> {
        self.depth(depth)?;
        self.spend()?;
        // An assignment carries its own context, not the caller's local scope
        if let Term::Infer(id) = a
            && let Some(assigned) = self.assignment(id)
        {
            return self.same_scoped(assigned, 0, b, bd, depth + 1);
        }
        if let Term::Infer(id) = b
            && let Some(assigned) = self.assignment(id)
        {
            return self.same_scoped(a, ad, assigned, 0, depth + 1);
        }
        // A fresh literal is the same as its regular twin
        let regular = |term: Term| match term {
            Term::View(view) if matches!(self.db.ty(view.ty), Type::Fresh(_)) => {
                self.closed(self.db.regular(view.ty))
            }
            _ => term,
        };
        let (a, b) = (regular(a), regular(b));
        for (term, local, other, other_local, left) in [(a, ad, b, bd, true), (b, bd, a, ad, false)]
        {
            if let Term::View(view) = term
                && let Some(value) = self.resolve_bound(view, local)
            {
                return if left {
                    self.same_scoped(value, 0, other, other_local, depth + 1)
                } else {
                    self.same_scoped(other, other_local, value, 0, depth + 1)
                };
            }
        }
        if let (Term::Skolem(_), _) | (_, Term::Skolem(_)) = (a, b) {
            return Ok(a == b);
        }
        if a == b && ad == bd {
            return Ok(true);
        }
        let (Term::View(a), Term::View(b)) = (a, b) else {
            return Ok(false);
        };
        let at = self.db.ty(a.ty);
        let bt = self.db.ty(b.ty);
        if !at.same_shape(bt) {
            return Ok(false);
        }
        let mut ac = vec![];
        let mut bc = vec![];
        at.visit_children(|ty, groups| ac.push((ty, groups)));
        bt.visit_children(|ty, groups| bc.push((ty, groups)));
        for ((at, ag), (bt, bg)) in ac.into_iter().zip(bc) {
            if !self.same_scoped(a.child(at), ad + ag, b.child(bt), bd + bg, depth + 1)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Substitute fixed arguments whose binder bounds the caller has established.
    /// Population places every argument in its binder's slot, whatever the
    /// binder's kind or binding; only arguments after an expansion of unknown
    /// reach stay as written.
    pub(super) fn instantiate(
        &self,
        binders: &[Binder],
        arguments: &[Argument],
        view: TypeView,
        parent: EnvironmentId,
    ) -> Result<(Vec<Term>, EnvironmentId), Issue> {
        assert!(
            binders.iter().all(|b| b.binding != Binding::Implicit),
            "implicit binder applied"
        );
        if arguments
            .iter()
            .any(|a| !matches!(a, Argument::Positional(_)))
        {
            return Err(Residual::GenericArguments.into());
        }
        // Every application has been checked by its producer, whether source
        // elaboration or a solver operation, so its arity must already match.
        if arguments.len() < binders.len()
            && binders[arguments.len()..]
                .iter()
                .any(|b| b.default.is_some())
        {
            return Err(Residual::Malformed.into());
        }
        assert_eq!(
            binders.len(),
            arguments.len(),
            "generic argument arity mismatch"
        );
        let args: Vec<_> = arguments
            .iter()
            .zip(binders)
            .map(|(arg, binder)| {
                let Argument::Positional(ty) = *arg else {
                    unreachable!()
                };
                // Resolving keeps environments from nesting through forwarded
                // binders, and a closed argument means the same in any, so a
                // recursive application unfolds to the same terms each time
                let term = match self.resolve(view.child(ty))? {
                    Term::View(view) if self.db.open_groups(view.ty) == 0 => self.closed(view.ty),
                    term => term,
                };
                assert_eq!(self.kind(term), binder.kind, "argument kind mismatch");
                Ok(term)
            })
            .collect::<Result<_, Residual>>()?;
        let environment = self.intern_environment(parent, args.clone());
        Ok((args, environment))
    }
}

/// Whether `ty` mentions any binder of its own enclosing quantifier (at depth 0).
pub(super) fn mentions_own_binder(db: &Database, ty: TypeId) -> bool {
    db.walk(ty, |node, depth| match *db.ty(node) {
        Type::Bound { reference, .. } if u32::from(reference.depth) == depth => {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}
