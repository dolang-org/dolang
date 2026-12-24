//! Inference variables: creation, cycle detection (Tarjan SCC), variance
//! walking, forcing, defaulting, and settling.

use super::*;

/// Shared state for an occurs check on one variable component
struct Occurs<'a> {
    target: usize,
    components: &'a FxHashMap<InferVarId, usize>,
    visiting: FxHashSet<InferVarId>,
}

impl Solver<'_> {
    pub(crate) fn infer(&mut self) -> Term {
        self.fresh(Kind::Type, Rest::All, ScopeId::new(0))
    }

    /// A fresh variable for a call's result. What the signatures the call reaches
    /// give decides it once they're closed, whatever is expected of it: widening
    /// is for what consumes it (see [`Self::assign_results`]).
    pub(crate) fn infer_result(&mut self) -> Term {
        Term::Infer(self.push_variable(Variable {
            kind: Kind::Type,
            lanes: Rest::All,
            scope: ScopeId::new(0),
            role: VariableRole::Result,
        }))
    }

    /// A fresh variable of `kind`. A schema variable's items occupy `lanes`.
    pub(crate) fn infer_kind(&mut self, kind: Kind, lanes: Rest) -> Term {
        self.fresh(kind, lanes, ScopeId::new(0))
    }

    /// A fresh variable for an empty literal's open part: an empty array's
    /// element, or an empty dict's schema. It has no bounds of its own, so
    /// defaulting leaves it to what the literal is in, which takes the least
    /// choice above it (see [`Self::default_with`]).
    pub(crate) fn infer_fresh(&mut self, kind: Kind, lanes: Rest) -> Term {
        let scope = ScopeId::new(0);
        Term::Infer(self.push_variable(Variable {
            kind,
            lanes,
            scope,
            role: VariableRole::Fresh,
        }))
    }

    pub(super) fn fresh(&self, kind: Kind, lanes: Rest, scope: ScopeId) -> Term {
        Term::Infer(self.push_variable(Variable {
            kind,
            lanes,
            scope,
            role: VariableRole::Ordinary,
        }))
    }

    /// A fresh schema variable for what a split leaves (see [`Self::split`])
    pub(super) fn fresh_remainder(&self, lanes: Rest, scope: ScopeId) -> Term {
        Term::Infer(self.push_variable(Variable {
            kind: Kind::Schema,
            lanes,
            scope,
            role: VariableRole::Remainder,
        }))
    }

    /// A new scope inside `parent`
    pub(super) fn enter(&self, parent: ScopeId) -> ScopeId {
        let depth = self.extent(parent).depth + 1;
        self.push_scope(Scope { parent, depth })
    }

    /// The innermost scope of the variables and skolems in `terms`, where what
    /// relating them creates belongs. Scopes that meet are nested, since a
    /// variable never takes a skolem from outside its own.
    pub(super) fn scope(&self, terms: &[Term]) -> Result<ScopeId, Residual> {
        let mut leaves = FxHashSet::default();
        for &term in terms {
            self.leaves(term, 0, 0, &mut leaves)?;
        }
        let scope = |leaf: &Term| match *leaf {
            Term::Infer(id) => self.variable(id).scope,
            Term::Skolem(id) => self.skolem(id).scope,
            Term::View(_) => unreachable!("a view is not a leaf"),
        };
        Ok(leaves
            .iter()
            .map(scope)
            .max_by_key(|&scope| self.extent(scope).depth)
            .unwrap_or(ScopeId::new(0)))
    }

    /// A committed, fully resolved solution. Bounds remain available independently.
    pub(crate) fn solution(&self, id: InferVarId) -> Option<TypeId> {
        match self.assignment(id)? {
            Term::View(view) if view.environment == self.empty_environment() => Some(view.ty),
            _ => None,
        }
    }

    /// A variable's committed solution as a term, which may hold skolems
    pub(super) fn assignment(&self, id: InferVarId) -> Option<Term> {
        self.state(id).assignment.get()
    }

    /// Obligations that supported the commitment, retained for diagnostic inspection.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn solution_sources(&self, id: InferVarId) -> impl Iterator<Item = ObligationId> {
        self.support(id).into_iter()
    }

    pub(crate) fn unresolved(&self) -> impl Iterator<Item = InferVarId> + '_ {
        self.variable_ids()
            .filter(|&id| self.assignment(id).is_none())
    }

    /// Whether a variable's binder default is bottom, as a family's case gives
    /// a binder nothing constrains
    pub(crate) fn least_fallback(&self, id: InferVarId) -> bool {
        self.fallback(id)
            .is_some_and(|default| self.reify(default) == Ok(self.db.bottom()))
    }

    /// The obligation that stands for an assigned variable's assignment,
    /// linked from each that supported it. What the assignment wakes is linked
    /// from it, rather than from each of those, which would make their number
    /// the product of the two. It's judged as soon as it's made, as it judges
    /// nothing.
    pub(super) fn assignment_hub(&self, variable: InferVarId) -> ObligationId {
        let key = (
            Relation::Assigned(variable),
            Route {
                guarded: false,
                lenient: false,
            },
        );
        if let Some(hub) = self.interned(&key) {
            return hub;
        }
        let hub = self.push_obligation(key);
        self.progress_mut(hub).state.set(State::Reduced);
        for source in self.support(variable) {
            self.link(source, hub, Step::Assignment, None);
        }
        hub
    }

    /// The obligations that imposed a bound on a variable whose solution would
    /// refer to itself: a type that's both a lower and an upper bound of it
    /// holds the variable, or one that its bounds make the same, inside it.
    /// Solving doesn't need to know, since a candidate holds no unsolved
    /// variable, so this is found only for a report, once per state.
    ///
    /// Bounds between unsolved variables are kept as imposed (see
    /// [`Self::add_bound`]), so the variables that are the same as one are
    /// those on a cycle with it: its strongly connected component. Every other
    /// bound of one reaches the rest of its component.
    pub(super) fn cyclic(&self) -> Result<FxHashSet<ObligationId>, Residual> {
        let mut found = FxHashSet::default();
        let mut starts = Vec::new();
        for id in self.variable_ids() {
            if self.assignment(id).is_some() {
                continue;
            }
            let exact = self.exact_bounds(id)?;
            if !exact.is_empty() {
                starts.push((id, exact));
            }
        }
        if starts.is_empty() {
            return Ok(found);
        }
        let components = self.components()?;
        for (id, exact) in starts {
            let mut state = Occurs {
                target: components[&id],
                components: &components,
                visiting: FxHashSet::default(),
            };
            for term in exact {
                if !self.occurs(&mut state, term, 0, false, 0)? {
                    continue;
                }
                let bounds = self.bound_sources(id, true);
                let bounds = bounds.into_iter().chain(self.bound_sources(id, false));
                found.extend(bounds.flat_map(|(_, sources)| sources));
                break;
            }
        }
        Ok(found)
    }

    /// The types that are both a lower and an upper bound of an unsolved
    /// variable and hold an unsolved variable
    fn exact_bounds(&self, id: InferVarId) -> Result<Vec<Term>, Residual> {
        let bounds = self.bounds(id);
        // Only a view in an environment can hold a variable, and most
        // variables lack one on a side, which is found without any work
        let empty = self.empty_environment();
        let may = |terms: &[Term]| {
            let mut terms = terms.iter();
            terms.any(|term| matches!(term, Term::View(view) if view.environment != empty))
        };
        if !may(&bounds.lower) || !may(&bounds.upper) {
            return Ok(Vec::new());
        }
        let open = |terms: &[Term]| -> Result<Vec<Term>, Residual> {
            let mut open = Vec::new();
            for &term in terms {
                let term = self.resolve(term)?;
                let holds = |leaf| match leaf {
                    Term::Infer(_) => Break(()),
                    _ => Continue(()),
                };
                if matches!(term, Term::View(_))
                    && !open.contains(&term)
                    && self.solved_leaves(term, &mut { holds })?.is_break()
                {
                    open.push(term);
                }
            }
            Ok(open)
        };
        let lower = open(&bounds.lower)?;
        if lower.is_empty() {
            return Ok(lower);
        }
        let upper = open(&bounds.upper)?;
        let mut exact = Vec::new();
        for lower in lower {
            for &upper in &upper {
                if self.same(lower, upper)? {
                    exact.push(lower);
                    break;
                }
            }
        }
        Ok(exact)
    }

    /// The strongly connected component of each unsolved variable among the
    /// bounds between them, by Tarjan's algorithm: a number that the variables
    /// on a cycle with it share
    fn components(&self) -> Result<FxHashMap<InferVarId, usize>, Residual> {
        let above = |id: InferVarId| -> Result<std::vec::IntoIter<InferVarId>, Residual> {
            let mut above = Vec::new();
            for upper in self.bounds(id).upper() {
                if let Term::Infer(other) = self.resolve(upper)? {
                    above.push(other);
                }
            }
            Ok(above.into_iter())
        };
        // When each variable was first reached, and the earliest reached of
        // those still open that it leads to
        let mut order: FxHashMap<InferVarId, usize> = FxHashMap::default();
        let mut least: FxHashMap<InferVarId, usize> = FxHashMap::default();
        let mut components = FxHashMap::default();
        let mut open = Vec::new();
        let mut walk = Vec::new();
        for root in self.variable_ids() {
            if self.assignment(root).is_some() || order.contains_key(&root) {
                continue;
            }
            let at = order.len();
            order.insert(root, at);
            least.insert(root, at);
            open.push(root);
            walk.push((root, above(root)?));
            while let Some((id, rest)) = walk.last_mut() {
                let id = *id;
                let Some(next) = rest.next() else {
                    walk.pop();
                    let reached = least[&id];
                    if let Some(&(parent, _)) = walk.last() {
                        let least = least.get_mut(&parent).expect("it was reached");
                        *least = reached.min(*least);
                    }
                    if reached == order[&id] {
                        while let Some(member) = open.pop() {
                            components.insert(member, reached);
                            if member == id {
                                break;
                            }
                        }
                    }
                    continue;
                };
                match order.get(&next) {
                    // One whose component is found leads back to nothing open
                    Some(_) if components.contains_key(&next) => {}
                    Some(&seen) => {
                        let least = least.get_mut(&id).expect("it was reached");
                        *least = seen.min(*least);
                    }
                    None => {
                        let at = order.len();
                        order.insert(next, at);
                        least.insert(next, at);
                        open.push(next);
                        walk.push((next, above(next)?));
                    }
                }
            }
        }
        Ok(components)
    }

    /// Whether a term holds, inside a type, a variable of the component
    /// `state.target` (see [`Self::components`]), following each other unsolved
    /// variable to the types that are both bounds of it, without unfolding
    /// declaration bodies. A cycle of variables alone is not a recursive type.
    fn occurs(
        &self,
        state: &mut Occurs<'_>,
        term: Term,
        local: u32,
        nested: bool,
        depth: usize,
    ) -> Result<bool, Residual> {
        self.depth(depth)?;
        self.spend()?;
        match term {
            Term::Infer(id) => {
                if self.assignment(id).is_some() {
                    return Ok(false);
                }
                if state.components.get(&id) == Some(&state.target) {
                    return Ok(nested);
                }
                if !state.visiting.insert(id) {
                    return Ok(false);
                }
                for exact in self.exact_bounds(id)? {
                    if self.occurs(state, exact, 0, nested, depth + 1)? {
                        state.visiting.remove(&id);
                        return Ok(true);
                    }
                }
                state.visiting.remove(&id);
                Ok(false)
            }
            Term::Skolem(_) => Ok(false),
            Term::View(view) => {
                let ty = self.db.ty(view.ty);
                if matches!(ty, Type::Bound { .. }) {
                    return match self.resolve_bound(view, local) {
                        Some(value) => self.occurs(state, value, 0, nested, depth + 1),
                        None => Ok(false),
                    };
                }
                let mut children = Vec::new();
                ty.visit_children(|ty, groups| children.push((ty, groups)));
                for (ty, groups) in children {
                    let child = view.child(ty);
                    let local = local + groups;
                    if self.occurs(state, child, local, true, depth + 1)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// The unsolved variables that raising the given terms could raise: those at
    /// an output position of theirs, covariant or invariant, including through
    /// the upper bounds of a variable raised. A function's parameters and channels
    /// are inputs, which whatever supplies the function takes from its expected
    /// type and never raises. An item projection's key selects its items, and
    /// raising them doesn't choose another. A form the walk can't see into counts
    /// as an output.
    pub(crate) fn raised(&self, terms: &[Term]) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut raised = FxHashSet::default();
        let mut visit = |id: InferVarId, variance: Variance| {
            if variance == Variance::Contravariant || !raised.insert(id) {
                return Vec::new();
            }
            self.bounds(id).upper().collect()
        };
        let roots = terms.iter().map(|&term| (term, Variance::Covariant));
        self.variances(roots, Walk::Raised, &mut visit)?;
        Ok(raised)
    }

    /// The unsolved variables the given terms mention, at any position, and
    /// those that the bounds of each one mentioned do
    pub(crate) fn reached(&self, terms: &[Term]) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut reached = FxHashSet::default();
        let mut visit = |id: InferVarId, _| {
            if !reached.insert(id) {
                return Vec::new();
            }
            let bounds = self.bounds(id);
            bounds.lower().chain(bounds.upper()).collect()
        };
        let roots = terms.iter().map(|&term| (term, Variance::Covariant));
        self.variances(roots, Walk::Locked, &mut visit)?;
        Ok(reached)
    }

    /// The unsolved variables the given terms mention, at any position, without
    /// those their bounds do
    pub(crate) fn mentioned(&self, terms: &[Term]) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut mentioned = FxHashSet::default();
        let mut visit = |id: InferVarId, _| {
            mentioned.insert(id);
            Vec::new()
        };
        let roots = terms.iter().map(|&term| (term, Variance::Covariant));
        self.variances(roots, Walk::Locked, &mut visit)?;
        Ok(mentioned)
    }

    /// The unsolved variables a default would lock in by choosing a literal: those
    /// that the given terms, at the given variances, reach at a position that
    /// isn't covariant, where a later value can't widen them. A variable's bounds
    /// are walked at its own position, since its default is the join of its lower
    /// bounds; its upper bounds are walked too, which can only lock more. A form
    /// the walk can't see into counts as invariant. With `own`, the bounds of a
    /// variable that isn't this solver's own (see [`Self::owns`]) aren't walked:
    /// what locks it is for the solver it belongs to, which knows where it ends
    /// up, so a variable here that only it reaches isn't locked by it.
    ///
    /// The sides of the alternatives an ambiguous judgment leaves possible are
    /// walked too, as bounds are: a literal that one of them holds where it
    /// can't widen, as `A` in `Marked[Str] <: Marked[A]` with `Marked`
    /// invariant, would rule that alternative out.
    pub(crate) fn locked(
        &self,
        roots: &[(Term, Variance)],
        own: bool,
    ) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut locked = FxHashSet::default();
        let mut seen = FxHashSet::default();
        let mut visit = |id: InferVarId, variance: Variance| {
            if !seen.insert((id, variance)) {
                return Vec::new();
            }
            if own && !self.owns(id) {
                return Vec::new();
            }
            if variance != Variance::Covariant {
                locked.insert(id);
            }
            let bounds = self.bounds(id);
            bounds.lower().chain(bounds.upper()).collect()
        };
        let undecided = self.undecided_sides();
        let roots = roots.iter().copied().chain(
            undecided
                .into_iter()
                .map(|term| (term, Variance::Covariant)),
        );
        self.variances(roots, Walk::Locked, &mut visit)?;
        Ok(locked)
    }

    /// Walk the unsolved variables of terms, each given with a variance, with
    /// the variance of each position they occur at, composed from the term's.
    /// `visit` gives the terms to walk next, at the same variance. What
    /// `purpose` is decides whether a function's parameters and channels, and
    /// an item projection's key, are walked. Only a term's own nesting is
    /// limited in depth: variables may bound each other in a chain of any
    /// length.
    fn variances(
        &self,
        roots: impl IntoIterator<Item = (Term, Variance)>,
        purpose: Walk,
        visit: &mut impl FnMut(InferVarId, Variance) -> Vec<Term>,
    ) -> Result<(), Residual> {
        let mut pending: Vec<(Term, Variance)> = roots.into_iter().collect();
        while let Some((term, variance)) = pending.pop() {
            let mut next = |id, variance| {
                let terms = visit(id, variance);
                pending.extend(terms.into_iter().map(|term| (term, variance)));
            };
            self.variances_in(term, variance, purpose, &mut next, 0, 0)?;
        }
        Ok(())
    }

    /// [`Self::variances`] within one term, passing each unsolved variable it
    /// reaches to `visit`
    fn variances_in(
        &self,
        term: Term,
        variance: Variance,
        purpose: Walk,
        visit: &mut impl FnMut(InferVarId, Variance),
        local: u32,
        depth: usize,
    ) -> Result<(), Residual> {
        self.depth(depth)?;
        let view = match term {
            Term::Infer(id) => {
                if self.assignment(id).is_none() {
                    visit(id, variance);
                }
                return Ok(());
            }
            Term::Skolem(_) => return Ok(()),
            Term::View(view) => view,
        };
        let mut walk = |ty: TypeId, variance: Variance, groups: u32| {
            let child = view.child(ty);
            self.variances_in(child, variance, purpose, visit, local + groups, depth + 1)
        };
        match *self.db.ty(view.ty) {
            Type::Bound { .. } => match self.resolve_bound(view, local) {
                Some(value) => self.variances_in(value, variance, purpose, visit, 0, depth + 1),
                None => Ok(()),
            },
            Type::Top
            | Type::Unknown(_)
            | Type::Literal(_)
            | Type::Fresh(_)
            | Type::Decl(_)
            | Type::Meta(_)
            | Type::Impl(_)
            | Type::Star(_)
            | Type::Rigid { .. } => Ok(()),
            // A metatype's arguments are invariant, as any whose binders aren't
            // known. What raising a term could raise sees through an alias or
            // family by its binders' variances.
            Type::Apply { base, ref args, .. } => {
                let binders = match *self.db.ty(base) {
                    Type::Decl(id)
                        if purpose == Walk::Raised
                            || self.db.declaration(id).source.kind.nominal() =>
                    {
                        let binders = self.decl_binders(id);
                        (binders.len() == args.len()).then_some(binders)
                    }
                    _ => None,
                };
                for (index, arg) in args.iter().enumerate() {
                    let (Argument::Positional(ty)
                    | Argument::Keyword(_, ty)
                    | Argument::Expand(ty)) = *arg;
                    let binder = match (binders, arg) {
                        (Some(binders), Argument::Positional(_)) => binders[index].variance,
                        _ => Variance::Invariant,
                    };
                    walk(ty, variance.compose(binder), 0)?;
                }
                Ok(())
            }
            Type::Function(ref function) => {
                if purpose.inputs() {
                    let flipped = variance.compose(Function::PARAMS_VARIANCE);
                    walk(function.params, flipped, 0)?;
                    for channel in [function.input, function.output].into_iter().flatten() {
                        walk(channel, flipped, 0)?;
                    }
                }
                walk(
                    function.result,
                    variance.compose(Function::RESULT_VARIANCE),
                    0,
                )
            }
            Type::Schema(ref items) => {
                for item in items.iter() {
                    match item.element {
                        Element::Positional(ty) | Element::Include(ty) => walk(ty, variance, 0)?,
                        Element::Keyed { key, value } => {
                            walk(key, variance, 0)?;
                            walk(value, variance, 0)?;
                        }
                        // Each pack is where its pattern places its items, and
                        // its count only adds items
                        Element::Map(ref mapping) => {
                            for (index, &pack) in mapping.packs.iter().enumerate() {
                                let index =
                                    u16::try_from(index).expect("a mapping's packs fit a group");
                                let inner = self.db.pattern_variance(mapping, index);
                                walk(
                                    pack,
                                    variance.compose(inner.unwrap_or(Variance::Covariant)),
                                    0,
                                )?;
                            }
                            for &ty in mapping.key.iter().chain([&mapping.value]) {
                                walk(ty, variance, 1)?;
                            }
                        }
                    }
                }
                Ok(())
            }
            Type::Overloaded { ref overloads, .. } => {
                for &ty in overloads.iter() {
                    walk(ty, variance, 0)?;
                }
                Ok(())
            }
            Type::Union(ref members) => {
                for member in members.iter() {
                    match *member {
                        UnionMember::Type(ty) => walk(ty, variance, 0)?,
                        // `IndexItem` joins the values its key selects, which a
                        // wider key raises. `AssignItem` and `InsertItem` meet
                        // them, which a wider key lowers, and their schema is
                        // invariant: wider values raise the meet, but more items
                        // lower it.
                        UnionMember::IndexItem(schema, key)
                        | UnionMember::AssignItem(schema, key)
                        | UnionMember::InsertItem(schema, key) => {
                            let (inner, by_key) = match member {
                                UnionMember::IndexItem(..) => {
                                    (Variance::Covariant, Variance::Covariant)
                                }
                                _ => (Variance::Invariant, Variance::Contravariant),
                            };
                            walk(schema, variance.compose(inner), 0)?;
                            if purpose.keys() {
                                walk(key, variance.compose(by_key), 0)?;
                            }
                        }
                        _ => {
                            walk(member.id(), variance.compose(Variance::Invariant), 0)?;
                        }
                    }
                }
                Ok(())
            }
            // A restricted schema is its schema where every item its key
            // removes admits zero, which a wider key removes more of
            Type::Restricted {
                schema,
                restriction,
            } => {
                walk(schema, variance.compose(Variance::Invariant), 0)?;
                if let Some(key) = restriction.key()
                    && purpose.keys()
                {
                    walk(key, variance.compose(Variance::Contravariant), 0)?;
                }
                Ok(())
            }
            // A subclass reads more members, and sets the same ones
            Type::Fields { target, access } => {
                let used = match access {
                    FieldAccess::Read => Variance::Covariant,
                    FieldAccess::Write => Variance::Contravariant,
                };
                walk(target, variance.compose(used), 0)
            }
            // Repeated schemas relate only at the same count
            Type::Repeat { item, count } => {
                walk(item, variance, 0)?;
                walk(count, variance.compose(Variance::Invariant), 0)
            }
            Type::Quantified { .. } => {
                let mut children = Vec::new();
                self.db
                    .ty(view.ty)
                    .visit_children(|ty, groups| children.push((ty, groups)));
                for (ty, groups) in children {
                    walk(ty, variance.compose(Variance::Invariant), groups)?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn try_assign(&self, id: InferVarId) -> Result<bool, Residual> {
        let bounds = self.bounds(id);
        // A bound holding a skolem has no closed form. Only identity forces one.
        if bounds
            .lower()
            .chain(bounds.upper())
            .map(|term| self.skolemic(term))
            .collect::<Result<Vec<_>, _>>()?
            .contains(&true)
        {
            let Some(candidate) = self.open_candidate(id)? else {
                return Ok(false);
            };
            for upper in bounds.upper() {
                if self.same(candidate, upper)? {
                    self.assign(id, candidate);
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let mut lower = Vec::new();
        let mut upper = Vec::new();
        for (set, values) in [(&bounds.lower, &mut lower), (&bounds.upper, &mut upper)] {
            for &term in set {
                match self.reify_bound(term) {
                    Ok(ty) => values.push(ty),
                    Err(Residual::Inference) => {}
                    Err(issue) => return Err(issue),
                }
            }
        }
        // Consistency with the dynamic type is not antisymmetric, so a bound containing
        // it never builds a candidate or forces one. It must still admit the candidate.
        lower.retain(|&ty| !self.db.contains_unknown(ty));
        if lower.is_empty() || upper.is_empty() {
            return Ok(false);
        }
        // A lower bound that's also an upper bound, as an invariant expectation
        // gives, is joined first: whatever is below it is then compared only
        // with it, rather than pairwise, as many literals would be
        lower.sort_by_key(|ty| !upper.contains(ty));
        let Some(candidate) = self.join(self.variable(id).kind, &lower) else {
            return Ok(false);
        };
        let mut forced = false;
        for &ty in &upper {
            if self.probe(candidate, ty)? != Status::Proven {
                return Ok(false);
            }
            forced = forced
                || (!self.db.contains_unknown(ty) && self.probe(ty, candidate)? == Status::Proven);
        }
        if !forced {
            return Ok(false);
        }
        self.assign(id, self.closed(candidate));
        Ok(true)
    }

    /// [`Self::reify`], for a bound in the assignment pass, which reifies each
    /// bound of a variable every time it tries the variable. What a bound gives
    /// follows from the assignments of the variables it holds, so it's the
    /// same until one more of them is solved: an assignment holds no unsolved
    /// variable, so their number then drops. Reifying also follows the
    /// declarations assumed, so [`Self::assume`] forgets what's remembered, and
    /// the projection being evaluated, so only that pass uses it, outside any.
    fn reify_bound(&self, term: Term) -> Result<TypeId, Residual> {
        let mut unsolved = 0;
        let _ = self.solved_leaves(term, &mut |leaf| {
            unsolved += usize::from(matches!(leaf, Term::Infer(_)));
            Continue(())
        })?;
        if let Some(&(held, result)) = self.scratch.reified.borrow().get(&term)
            && held == unsolved
        {
            return result;
        }
        let result = self.reify(term);
        if result != Err(Residual::Exhausted) {
            self.scratch
                .reified
                .borrow_mut()
                .insert(term, (unsolved, result));
        }
        result
    }

    /// The candidate of a variable with a lower bound holding a skolem: the one
    /// term every lower bound is, if it holds no unsolved variable. Skolems
    /// aren't joined, since a join would need their canonical forms.
    fn open_candidate(&self, id: InferVarId) -> Result<Option<Term>, Residual> {
        let lower = self.seen_lower(id)?;
        let mut lower = lower.into_iter();
        let Some(candidate) = lower.next() else {
            return Ok(None);
        };
        for other in lower {
            if !self.same(candidate, other)? {
                return Ok(None);
            }
        }
        let open = self.solved_leaves(candidate, &mut |leaf| match leaf {
            Term::Infer(_) => Break(()),
            _ => Continue(()),
        })?;
        Ok(open.is_continue().then_some(candidate))
    }

    /// A variable's lower bounds, apart from those holding a skolem it can't
    /// see. Such a bound was recorded before a variable in it was solved to the
    /// skolem, and its judgment relates it to the variable's solution instead.
    fn seen_lower(&self, id: InferVarId) -> Result<Vec<Term>, Residual> {
        let mut seen = Vec::new();
        for term in self.bounds(id).lower() {
            if !self.escapes(id, term)? {
                seen.push(term);
            }
        }
        Ok(seen)
    }

    /// Whether a term holds a skolem, through assignments, that a variable's
    /// scope can't see
    pub(super) fn escapes(&self, id: InferVarId, term: Term) -> Result<bool, Residual> {
        let scope = self.variable(id).scope;
        let escapes = self.solved_leaves(term, &mut |leaf| match leaf {
            Term::Skolem(skolem) if !self.visible(scope, self.skolem(skolem).scope) => Break(()),
            _ => Continue(()),
        })?;
        Ok(escapes.is_break())
    }

    /// Whether a term holds a skolem, through assignments
    pub(super) fn skolemic(&self, term: Term) -> Result<bool, Residual> {
        let skolemic = self.solved_leaves(term, &mut |leaf| match leaf {
            Term::Skolem(_) => Break(()),
            _ => Continue(()),
        })?;
        Ok(skolemic.is_break())
    }

    /// Visit the skolems and unsolved variables a term holds, through
    /// assignments, until `visit` breaks. One that's reached more than one way
    /// is visited each time.
    pub(super) fn solved_leaves(
        &self,
        term: Term,
        visit: &mut dyn FnMut(Term) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Residual> {
        self.spend()?;
        let leaves = match term {
            Term::Infer(id) => {
                return match self.assignment(id) {
                    Some(assigned) => self.solved_leaves(assigned, visit),
                    None => Ok(visit(term)),
                };
            }
            Term::Skolem(_) => return Ok(visit(term)),
            Term::View(view) => self.own_leaves(view)?,
        };
        for &leaf in leaves.iter() {
            if self.solved_leaves(leaf, visit)?.is_break() {
                return Ok(Break(()));
            }
        }
        Ok(Continue(()))
    }

    /// The variables and skolems a view contains (see [`Self::leaves`]),
    /// walked once: they follow from the view and its environments, which
    /// never change, so no assignment makes what's remembered stale. A view in
    /// the empty environment reaches none. A solver remembers what it walks
    /// itself, and reads what the solvers it's nested in remember of a view in
    /// one of their environments.
    pub(super) fn own_leaves(&self, view: TypeView) -> Result<Rc<[Term]>, Residual> {
        thread_local! {
            static NONE: Rc<[Term]> = Rc::from([]);
        }
        if view.environment == self.empty_environment() {
            return Ok(NONE.with(Rc::clone));
        }
        let term = Term::View(view);
        let mut solver = Some(self);
        while let Some(known) = solver {
            if let Some(leaves) = known.scratch.leaves.borrow().get(&term) {
                return Ok(leaves.clone());
            }
            solver = known
                .parent()
                .filter(|_| view.environment.index() < known.tables.bases.environments);
        }
        let mut found = FxHashSet::default();
        self.leaves(term, 0, 0, &mut found)?;
        let leaves: Rc<[Term]> = found.into_iter().collect();
        self.scratch
            .leaves
            .borrow_mut()
            .insert(term, leaves.clone());
        Ok(leaves)
    }

    /// Assign a candidate and wake what depends on it. A candidate holds no
    /// unsolved variable, so substitution cycles cannot be introduced.
    pub(super) fn assign(&self, id: InferVarId, candidate: Term) {
        debug_assert!(!self.escapes(id, candidate).unwrap_or(false));
        for (_, sources) in self
            .bound_sources(id, true)
            .into_iter()
            .chain(self.bound_sources(id, false))
        {
            for source in sources {
                self.add_support(id, source);
            }
        }
        let state = self.state_mut(id);
        state.assignment.set(Some(candidate));
        let defaulted = usize::from(state.has(VariableFlags::DEFAULTED));
        self.gas.count(|counts| {
            counts.assigned += 1;
            counts.defaulted += defaulted;
        });
        trace!(
            self,
            "?{} := {}{}",
            id.0,
            self.render(candidate),
            if state.has(VariableFlags::DEFAULTED) {
                " (default)"
            } else {
                ""
            }
        );
        self.tables.generation.set(self.tables.generation.get() + 1);
        for obligation in self.subscribers(id) {
            self.schedule(obligation);
        }
        // Whether a variable can be assigned follows what its bounds reify to,
        // and so the variables they hold. Not those variables' bounds in turn:
        // a bound holding one that's still unsolved doesn't reify. A skolem
        // may hide a bound from a watcher (see [`Self::seen_lower`]), and with
        // it the variable its default waits on.
        let mut released = None;
        for other in self.watchers(id) {
            if self.assignment(other).is_none() {
                self.dirty(other, Some(id), || {
                    *released.get_or_insert_with(|| self.skolemic(candidate).unwrap_or(true))
                });
            }
        }
    }

    /// Default an unsolved variable to the join of its lower bounds: the least
    /// choice, not one its constraints force. The caller decides which variables
    /// to default and in what order, defaulting a variable's lower bounds first,
    /// then solves again. `Unknown` among the lower bounds makes the default
    /// `Unknown`.
    ///
    /// The join's literals decay to their classes, so `1` and `2` give `Int`,
    /// unless the decayed join can't be shown to lie above every lower bound and
    /// below every solved upper bound. Then the join stays precise: an upper
    /// bound may require the literal, and a lower bound such as `Array[1 | 2]`
    /// can't widen, since its argument is invariant. A forced assignment keeps
    /// its literals, since its bounds require them.
    ///
    /// A lower bound that isn't yet solved leaves the variable unsolved. So does
    /// a type variable without lower bounds, rather than inventing a type. A
    /// schema variable may take a closed shape from its upper bounds, with its
    /// item types constrained by the other bounds. An upper
    /// bound that isn't yet solved is checked once the default is, through the
    /// obligations that pair it with the lower bounds. Any other upper bound the
    /// default can't be shown to satisfy leaves the variable unsolved; if the
    /// bounds contradict each other, those obligations report it.
    pub(crate) fn default(&mut self, id: InferVarId) -> Result<TypeId, Residual> {
        self.default_with(id, true)
    }

    /// [`Self::default`], keeping the precise join unless `decay`: a caller
    /// decays only the variables whose choice a literal would lock in (see
    /// [`Self::locked`]). A variable standing for the key of an item projection
    /// never decays (see [`Database::item_keys`]).
    pub(crate) fn default_with(&mut self, id: InferVarId, decay: bool) -> Result<TypeId, Residual> {
        self.default_reified(id, DefaultOptions { decay, open: false })
    }

    /// [`Self::default_with`], leaving out each lower bound that's an unsolved
    /// variable: that variable is then below the default in turn. It breaks a
    /// cycle of variables that bound each other, as an invariant argument's do,
    /// which [`Self::default_with`] leaves unsolved, waiting on each other.
    pub(crate) fn default_open(&mut self, id: InferVarId, decay: bool) -> Result<TypeId, Residual> {
        self.default_reified(id, DefaultOptions { decay, open: true })
    }

    fn default_reified(
        &mut self,
        id: InferVarId,
        options: DefaultOptions,
    ) -> Result<TypeId, Residual> {
        let defaulted = self
            .default_term(id, options)
            .and_then(|term| self.reify(term));
        let defaulted = match defaulted {
            Err(Residual::Inference) => self.default_least(id).ok_or(Residual::Inference),
            defaulted => defaulted,
        };
        #[cfg(feature = "debug")]
        if let Err(residual) = defaulted {
            trace!(self, "?{} not defaulted: {residual:?}", id.0);
        }
        defaulted
    }

    /// [`Self::default_with`], committing a term, and with `options.open`, as
    /// [`Self::default_open`] does. A variable with a lower bound holding a
    /// skolem takes it if it's the only one, and its upper bounds are left to
    /// the obligations pairing them with it; a skolem can't be probed.
    pub(super) fn default_term(
        &self,
        id: InferVarId,
        options: DefaultOptions,
    ) -> Result<Term, Residual> {
        let DefaultOptions { decay, open } = options;
        if let Some(term) = self.assignment(id) {
            return Ok(term);
        }
        let bounds = self.bounds(id);
        let seen = self.seen_lower(id)?;
        if seen
            .iter()
            .map(|&term| self.skolemic(term))
            .collect::<Result<Vec<_>, _>>()?
            .contains(&true)
        {
            let candidate = self
                .open_candidate(id)?
                .ok_or(Residual::Unsupported("joining a variable's lower bounds"))?;
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, candidate);
            return Ok(candidate);
        }
        // A split's remainder is the least its solved bounds allow, which is
        // nothing where it has none
        let remainder = self.variable(id).role == VariableRole::Remainder;
        let open = open || remainder;
        let unsolved = |term: Term| open && matches!(self.resolve(term), Ok(Term::Infer(_)));
        let lower = seen
            .into_iter()
            .filter(|&term| !unsolved(term))
            .map(|term| self.reify(term))
            .collect::<Result<Vec<_>, _>>()?;
        let kind = self.variable(id).kind;
        if lower.is_empty() && remainder {
            let empty = self.db.intern(Type::Schema(Vec::new().into()));
            if !self.below_upper(id, empty)? {
                return Err(Residual::Inference);
            }
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, self.closed(empty));
            return Ok(self.closed(empty));
        }
        if lower.is_empty() {
            // An empty dict's schema is left to what the dict is in
            if kind != Kind::Schema || self.variable(id).role == VariableRole::Fresh {
                return Err(Residual::Inference);
            }
            let upper = bounds
                .upper()
                .map(|term| self.reify(term))
                .collect::<Result<Vec<_>, _>>()?;
            // A refuted candidate is what any solution would be: its bounds'
            // obligations fail against it, each where it comes from
            let (UpperSchema::Solved(candidate) | UpperSchema::Refuted(candidate)) =
                self.upper_schema(&upper)?;
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, self.closed(candidate));
            return Ok(self.closed(candidate));
        }
        let unknown = self.db.unknown_of(kind);
        let candidate = if lower.contains(&unknown) {
            unknown
        } else {
            let precise = self
                .join(kind, &lower)
                .ok_or(Residual::Unsupported("joining a variable's lower bounds"))?;
            let decayed = self.db.decay(precise);
            let admitted = || -> Result<bool, Residual> {
                for &ty in &lower {
                    if self.probe(ty, decayed)? != Status::Proven {
                        return Ok(false);
                    }
                }
                self.below_upper(id, decayed)
            };
            let decay = decay && !self.state(id).has(VariableFlags::EXACT);
            if decay && decayed != precise && admitted().unwrap_or(false) {
                decayed
            } else {
                precise
            }
        };
        // A schema included whole is its items, as a solved remainder is
        let candidate = match kind {
            Kind::Schema => self.splice(candidate),
            Kind::Type => candidate,
        };
        if !self.below_upper(id, candidate)? {
            return Err(Residual::Unsupported(
                "a default above a variable's upper bounds",
            ));
        }
        self.state_mut(id).mark(VariableFlags::DEFAULTED);
        self.assign(id, self.closed(candidate));
        Ok(self.closed(candidate))
    }

    /// Default a variable whose unsolved lower bounds wait only on fresh
    /// variables (see [`Self::infer_fresh`]) to the join of its other lower
    /// bounds, if the fresh variables are then solved below it without
    /// contradicting anything more: the least choice, which an empty literal
    /// takes from what it's in. A fresh variable is constrained only against
    /// the choice and by its literal's own check, so this unifies it with the
    /// choice rather than searching. The fresh variables may be below others
    /// that only they and solved types are below, as a held literal's are,
    /// which are solved once they are.
    fn default_least(&mut self, id: InferVarId) -> Option<TypeId> {
        if self.assignment(id).is_some() {
            return None;
        }
        let (mut closed, mut open) = (Vec::new(), Vec::new());
        for term in self.bounds(id).lower() {
            match self.reify(term) {
                Ok(ty) => closed.push(ty),
                Err(_) => open.push(term),
            }
        }
        let kind = self.variable(id).kind;
        if closed.is_empty() || open.is_empty() || closed.contains(&self.db.unknown_of(kind)) {
            return None;
        }
        // The fresh leaves, and the variables between them and `id`
        let mut below = Vec::new();
        let mut seen = FxHashSet::default();
        let mut pending = open.clone();
        while let Some(term) = pending.pop() {
            let mut leaves = FxHashSet::default();
            let _ = self
                .solved_leaves(term, &mut |leaf| {
                    leaves.insert(leaf);
                    Continue(())
                })
                .ok()?;
            for leaf in leaves {
                let Term::Infer(leaf) = leaf else {
                    return None;
                };
                if leaf == id || !seen.insert(leaf) {
                    continue;
                }
                // One between waits on fresh variables too, or it isn't left
                // to this choice
                if self.variable(leaf).role != VariableRole::Fresh {
                    let lower: Vec<_> = self
                        .bounds(leaf)
                        .lower()
                        .filter(|&term| self.reify(term).is_err())
                        .collect();
                    if lower.is_empty() {
                        return None;
                    }
                    pending.extend(lower);
                }
                below.push(leaf);
            }
        }
        let candidate = self.join(kind, &closed)?;
        if !self.below_upper(id, candidate).unwrap_or(false) {
            return None;
        }
        let contradicted = |outcomes: Vec<Outcome>| -> Vec<ConstraintId> {
            outcomes
                .into_iter()
                .filter(|outcome| outcome.status == Status::Contradicted)
                .map(|outcome| outcome.constraint)
                .collect()
        };
        let before = contradicted(self.solve());
        let gas = self.gas;
        self.nest(gas, |fork| {
            fork.state_mut(id).mark(VariableFlags::DEFAULTED);
            fork.assign(id, fork.closed(candidate));
            let mut outcomes = fork.solve();
            // Each round solves at least one
            for _ in 0..below.len() {
                let mut progress = false;
                for &leaf in &below {
                    if fork.assignment(leaf).is_none() {
                        progress |= fork.default_with(leaf, true).is_ok();
                    }
                }
                if !progress {
                    break;
                }
                outcomes = fork.solve();
            }
            let kept = open.iter().all(|&term| fork.reify(term).is_ok())
                && contradicted(outcomes)
                    .iter()
                    .all(|constraint| before.contains(constraint));
            trace!(
                fork,
                "?{} least above fresh lower bounds := {}: {}",
                id.0,
                fork.render(fork.closed(candidate)),
                if kept { "kept" } else { "dropped" }
            );
            (kept.then_some(candidate), kept)
        })
    }

    /// Whether a term holds an empty literal's open part (see
    /// [`Self::infer_fresh`]), through assignments and lower bounds: a type
    /// that's found from it rests on what the literal is in
    pub(crate) fn holds_fresh(&self, term: Term) -> bool {
        let mut seen = FxHashSet::default();
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            let mut leaves = FxHashSet::default();
            if self.leaves(term, 0, 0, &mut leaves).is_err() {
                continue;
            }
            for leaf in leaves {
                let Term::Infer(id) = leaf else {
                    continue;
                };
                if !seen.insert(id) {
                    continue;
                }
                if self.variable(id).role == VariableRole::Fresh {
                    return true;
                }
                pending.extend(self.bounds(id).lower);
                pending.extend(self.state(id).assignment.get());
            }
        }
        false
    }

    /// Whether nothing gives a variable a lower bound: below it are only
    /// unsolved variables, through any number of them. Only its own default
    /// could bound those in turn. A variable below itself isn't one.
    pub(crate) fn ungrounded(&self, id: InferVarId) -> bool {
        let mut seen = FxHashSet::default();
        let mut pending = vec![id];
        while let Some(variable) = pending.pop() {
            for term in self.bounds(variable).lower() {
                match self.resolve(term) {
                    Ok(Term::Infer(other)) if other != id => {
                        if seen.insert(other) {
                            pending.push(other);
                        }
                    }
                    _ => return false,
                }
            }
        }
        true
    }

    /// Whether a variable is inside a structure that was related to the dynamic
    /// type, which is consistent with it whatever it is
    pub(crate) fn dynamic(&self, id: InferVarId) -> bool {
        self.state(id).has(VariableFlags::DYNAMIC)
    }

    /// Whether a variable instantiates a binder that nothing bounds either way,
    /// so that no choice for it can matter where it's solved. An empty literal's
    /// open part is left to what the literal is in.
    pub(crate) fn unconstrained(&self, id: InferVarId) -> bool {
        let bounds = self.bounds(id);
        self.state(id).has(VariableFlags::BINDER)
            && self.variable(id).role != VariableRole::Fresh
            && bounds.lower().next().is_none()
            && bounds.upper().next().is_none()
    }

    /// Default an [ungrounded](Self::ungrounded) variable to the meet of its upper bounds,
    /// as the greatest type they show to fit them: for an instantiated binder
    /// nothing else bounds, its bound. A variable with other lower bounds, without
    /// upper bounds, or with an upper bound that isn't yet solved is left
    /// unsolved, for its caller to default otherwise. A schema variable's upper
    /// bounds must be ordered, since schemas have no general meet. Only a caller
    /// that has given up waiting for lower bounds uses this: [`Self::default`]
    /// never invents a type from no lower bounds.
    pub(crate) fn default_upper(&mut self, id: InferVarId) -> Result<TypeId, Residual> {
        if self.assignment(id).is_some() || !self.ungrounded(id) {
            return Err(Residual::Inference);
        }
        let bounds = self.bounds(id);
        let upper = bounds
            .upper()
            .map(|term| self.reify(term))
            .collect::<Result<Vec<_>, _>>()?;
        let mut upper = upper.into_iter();
        let first = upper.next().ok_or(Residual::Inference)?;
        let candidate = upper.try_fold(first, |met, ty| match self.variable(id).kind {
            Kind::Type => self.meet(met, ty).map_err(|issue| match issue {
                Issue::Residual(residual) => residual,
                Issue::Contradiction(_) => Residual::Unsupported("meeting upper bounds"),
            }),
            Kind::Schema => {
                if met == ty || self.probe(met, ty)? == Status::Proven {
                    Ok(met)
                } else if self.probe(ty, met)? == Status::Proven {
                    Ok(ty)
                } else {
                    Err(Residual::Unsupported("meeting unordered schema bounds"))
                }
            }
        })?;
        self.state_mut(id).mark(VariableFlags::DEFAULTED);
        self.assign(id, self.closed(candidate));
        #[cfg(feature = "debug")]
        trace!(self, "?{} defaulted from its upper bounds", id.0);
        Ok(candidate)
    }

    /// Bound a variable below by its binder default, if it has one that may be its
    /// default: one that can be shown to satisfy each of its solved upper bounds
    /// (see [`Self::below_upper`]). A default stands in for what nothing else
    /// gives, so it mustn't override a bound, as `Value` would any upper bound. A
    /// default that isn't solved yet is admitted; the obligations pairing it with
    /// the bounds check it. Only an [ungrounded](Self::ungrounded) variable
    /// takes it. Returns whether it was taken.
    pub(crate) fn fall_back(&mut self, id: InferVarId) -> bool {
        if self.assignment(id).is_some() || !self.ungrounded(id) {
            return false;
        }
        let Some(default) = self.fallback(id) else {
            return false;
        };
        let admitted = self
            .reify(default)
            .and_then(|default| self.below_upper(id, default))
            .unwrap_or(true);
        if admitted {
            self.state_mut(id).mark(VariableFlags::FELL_BACK);
            self.constrain(default, Term::Infer(id), Provenance::infallible());
        }
        admitted
    }

    /// Whether a term's solution rests on a choice that defaulting made without
    /// a lower bound to make it from: a binder's default, or a variable without
    /// lower bounds defaulted to the meet of its upper bounds or to bottom. A
    /// bottom that's chosen only picks the least type, rather than saying that
    /// nothing has it.
    pub(crate) fn chosen(&self, term: Term) -> Result<bool, Residual> {
        let mut seen = FxHashSet::default();
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            let mut leaves = FxHashSet::default();
            self.leaves(term, 0, 0, &mut leaves)?;
            for leaf in leaves {
                let Term::Infer(id) = leaf else {
                    continue;
                };
                if !seen.insert(id) {
                    continue;
                }
                let state = self.state(id);
                let lower = self.bounds(id).lower;
                if state.has(VariableFlags::FELL_BACK)
                    || state.has(VariableFlags::DEFAULTED) && lower.is_empty()
                {
                    return Ok(true);
                }
                pending.extend(lower);
                pending.extend(state.assignment.get());
            }
        }
        Ok(false)
    }

    /// Whether a candidate can be shown to satisfy each of a variable's solved
    /// upper bounds
    fn below_upper(&self, id: InferVarId, candidate: TypeId) -> Result<bool, Residual> {
        for upper in self.bounds(id).upper() {
            // An upper bound holding a skolem is checked by the obligations
            // pairing it with the lower bounds
            let upper = match self.reify(upper) {
                Ok(upper) => upper,
                Err(Residual::Inference | Residual::Escape) => continue,
                Err(issue) => return Err(issue),
            };
            if self.probe(candidate, upper)? != Status::Proven {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a variable's solution was chosen by [`Self::default`], not forced
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn defaulted(&self, id: InferVarId) -> bool {
        self.state(id).has(VariableFlags::DEFAULTED)
    }

    /// A variable's kind
    pub(crate) fn variable_kind(&self, id: InferVarId) -> Kind {
        self.variable(id).kind
    }

    /// The default of the binder a variable instantiates, if it has one
    pub(super) fn fallback(&self, id: InferVarId) -> Option<Term> {
        self.state(id).fallback.get()
    }

    /// The least candidate above nonempty lower bounds: their join, or for a
    /// schema the one the others lie below, since there are no schema unions
    pub(super) fn join(&self, kind: Kind, lower: &[TypeId]) -> Option<TypeId> {
        match kind {
            Kind::Type => self.join_all(lower.iter().copied()),
            Kind::Schema => lower.iter().copied().find(|&top| {
                lower
                    .iter()
                    .all(|&ty| ty == top || self.probe(ty, top) == Ok(Status::Proven))
            }),
        }
    }

    /// Whether a skolem of `skolem`'s scope is visible in `scope`: `skolem` is it
    /// or a scope it's inside
    pub(super) fn visible(&self, mut scope: ScopeId, skolem: ScopeId) -> bool {
        loop {
            if scope == skolem {
                return true;
            }
            if scope == ScopeId::new(0) {
                return false;
            }
            scope = self.extent(scope).parent;
        }
    }

    /// Assign each call result what the signatures its call reached give, once
    /// trials have chosen among them and they're closed. Whether one was assigned.
    pub(super) fn assign_results(&self) -> bool {
        let mut assigned = false;
        for id in self.variable_ids() {
            if self.variable(id).role != VariableRole::Result || self.assignment(id).is_some() {
                continue;
            }
            let lower: Result<Vec<TypeId>, _> = self
                .bounds(id)
                .lower()
                .map(|term| self.reify(term))
                .collect();
            let Ok(lower) = lower else {
                continue;
            };
            if lower.is_empty() {
                continue;
            }
            if let Some(ty) = self.join(Kind::Type, &lower) {
                self.assign(id, self.closed(ty));
                assigned = true;
            }
        }
        assigned
    }

    /// Commit a choice for a variable of a skolem scope, which nothing outside
    /// its judgment sees, or of the root scope in a closed solver: a default
    /// for one, innermost scope first and in creation order, so each follows
    /// what an earlier one forces. A default that fails for an unsolved
    /// variable in the lower bounds isn't tried again until that one is solved
    /// (see [`Self::blocker`]). Without a default, every variable of the
    /// innermost scope that nothing is below takes bottom, the least choice:
    /// each would whichever went first. Whether any was committed.
    pub(super) fn settle(&self) -> bool {
        let mut pending: Vec<InferVarId> = self
            .variable_ids()
            .filter(|&id| {
                (self.ctx.closed
                    || self.variable(id).scope != ScopeId::new(0)
                    || self.ctx.owned.is_some_and(|owned| id.index() >= owned))
                    && self.assignment(id).is_none()
            })
            .collect();
        pending.sort_by_key_dyn(&mut |&id| {
            std::cmp::Reverse(self.extent(self.variable(id).scope).depth)
        });
        for &id in &pending {
            // A default follows the variable's bounds and what they hold, so
            // one that failed fails again until those change
            if !self.unsettled(id) {
                continue;
            }
            self.gas.count(|counts| counts.tried += 1);
            match self.default_term(
                id,
                DefaultOptions {
                    decay: false,
                    open: false,
                },
            ) {
                Ok(_) => {
                    self.gas.count(|counts| counts.settles += 1);
                    return true;
                }
                Err(Residual::Exhausted) => break,
                Err(Residual::Inference) => match self.blocker(id) {
                    Ok(blocker) => self.settled(id, blocker),
                    Err(_) => break,
                },
                Err(_) => self.settled(id, None),
            }
        }
        // Assigning one only schedules what waits on it, so none gains a bound
        // from another before all of them are committed
        let mut depth = None;
        for &id in &pending {
            if self.variable(id).kind != Kind::Type || self.bounds(id).lower().next().is_some() {
                continue;
            }
            let own = self.extent(self.variable(id).scope).depth;
            if *depth.get_or_insert(own) != own {
                break;
            }
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, self.closed(self.db.bottom()));
        }
        if depth.is_some() {
            self.gas.count(|counts| counts.settles += 1);
        }
        depth.is_some()
    }

    /// The first unsolved variable in the lower bounds a variable's default
    /// reads (see [`Self::default_term`]), which fails until that one is solved
    fn blocker(&self, id: InferVarId) -> Result<Option<InferVarId>, Residual> {
        let remainder = self.variable(id).role == VariableRole::Remainder;
        for term in self.seen_lower(id)? {
            // A remainder's default leaves these out
            if remainder && matches!(self.resolve(term)?, Term::Infer(_)) {
                continue;
            }
            let mut blocker = None;
            let _ = self.solved_leaves(term, &mut |leaf| match leaf {
                Term::Infer(leaf) => {
                    blocker = Some(leaf);
                    Break(())
                }
                _ => Continue(()),
            })?;
            if blocker.is_some() {
                return Ok(blocker);
            }
        }
        Ok(None)
    }
}
