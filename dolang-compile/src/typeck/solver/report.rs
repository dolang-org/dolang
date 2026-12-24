//! Outcome reporting, contradiction explanation, path tracing, and origin
//! propagation.

use super::*;

impl Solver<'_> {
    /// The obligations that derive from `root`, itself among them, apart from
    /// assignments it makes
    pub(crate) fn derived(&self, root: ObligationId) -> FxHashSet<ObligationId> {
        let mut derived = FxHashSet::default();
        let mut queue = vec![root];
        while let Some(obligation) = queue.pop() {
            if derived.insert(obligation) {
                // A variable's assignment is judged again by what it reaches,
                // which doesn't derive from what assigned it
                let children = self.dependencies(obligation).into_iter();
                let children = children.filter(|dependency| dependency.step != Step::Assignment);
                queue.extend(children.map(|dependency| dependency.obligation));
            }
        }
        derived
    }

    /// A contradicted outcome's contradictions, each with its path from the root
    /// resolved as diagnostics read it. Members of a union that don't fit are the
    /// union's misfit when there are several, which is all the union's relation
    /// says.
    pub(crate) fn explain(&self, outcome: &Outcome) -> alias::Box<[Contradicted]> {
        // The path to the union a member's path steps into its member from
        let member = |path: &[ObligationId], edges: &[Dependency]| match edges.last() {
            Some(Dependency {
                step: Step::UnionMember(_),
                ..
            }) => Some((
                path[..path.len() - 1].to_vec(),
                edges[..edges.len() - 1].to_vec(),
            )),
            _ => None,
        };
        let contradictions: Vec<_> = outcome
            .diagnostics
            .iter()
            .filter_map(|diagnostic| match diagnostic.issue {
                Issue::Contradiction(contradiction) => Some((
                    (diagnostic.path.clone(), diagnostic.edges.clone()),
                    contradiction,
                )),
                Issue::Residual(_) => None,
            })
            .collect();
        let mut members: FxHashMap<(Vec<ObligationId>, Vec<Dependency>), usize> =
            FxHashMap::default();
        for ((path, edges), _) in &contradictions {
            if let Some(union) = member(path, edges) {
                *members.entry(union).or_default() += 1;
            }
        }
        let mut causes = Vec::new();
        for ((path, edges), contradiction) in contradictions {
            let cause = match member(&path, &edges) {
                Some(union) if members[&union] > 1 => (union, Contradiction::Outside),
                _ => ((path, edges), contradiction),
            };
            if !causes.contains(&cause) {
                causes.push(cause);
            }
        }
        let mut found = FxHashMap::default();
        causes
            .into_iter()
            .map(|((path, edges), contradiction)| Contradicted {
                contradiction,
                path: self.trace(outcome, &path, &edges, &mut found),
            })
            .collect()
    }

    /// A path of an outcome's diagnostic from its root, by the edges it takes
    /// into each node after the root, resolved as diagnostics read it,
    /// carrying what's found of each node's sides in `found`. An assignment's
    /// hub is left out: the node after it is reached by the assignment.
    pub(crate) fn trace(
        &self,
        outcome: &Outcome,
        path: &[ObligationId],
        edges: &[Dependency],
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> alias::Box<[Node]> {
        // The edge into the node after `index`
        let edge = |index: usize| edges.get(index);
        // A value is shown apart from the bounds an argument held back takes
        // from what's expected of it
        let seeded = self.seeded();
        let actual = |term| {
            let solved = self.reify(term).ok()?;
            Some(self.reify_apart(term, &seeded).unwrap_or(solved))
        };
        // What's found of a term that doesn't reify itself
        let found_of = |term| {
            self.reify_apart(term, &seeded)
                .or_else(|_| self.reify_found(term))
                .ok()
        };
        // The bound an unsolved side is paired with on the way to the next
        // node: an upper bound gives the next node's expected side, and a
        // lower bound, as what's found of it, its actual side. A write's
        // expected side is the meet of the items its key selects, and the next
        // node's is the one it goes on to.
        let bounds = |index: usize| {
            let bound = || {
                let (actual_side, expected_side) = self.relation(path[index]).sides()?;
                let next = *path.get(index + 1)?;
                let dependency = edge(index)?;
                if let Step::Selected(_) = dependency.step {
                    let (_, item) = self.relation(next).sides()?;
                    return Some((self.reify(item).ok()?, true));
                }
                if dependency.step != Step::BoundPropagation {
                    return None;
                }
                let partner = dependency.partner?;
                let (lower, upper) = self.relation(partner.obligation).sides()?;
                match partner.upper {
                    false if self.reify(actual_side).is_err() => {
                        Some((actual(lower).or_else(|| found_of(lower))?, false))
                    }
                    true if self.reify(expected_side).is_err() => {
                        Some((self.reify(upper).ok()?, true))
                    }
                    _ => None,
                }
            };
            match bound() {
                Some((lower, false)) => (Some(lower), None),
                Some((upper, true)) => (None, Some(upper)),
                None => (None, None),
            }
        };
        path.iter()
            .zip(self.carry(outcome.provenance.clone(), edges, found))
            .enumerate()
            .filter(|&(_, (&obligation, _))| {
                !matches!(self.relation(obligation), Relation::Assigned(_))
            })
            .map(|(index, (&obligation, origins))| Node {
                obligation,
                step: index
                    .checked_sub(1)
                    .and_then(edge)
                    .map(|dependency| dependency.step.clone()),
                sides: self
                    .relation(obligation)
                    .sides()
                    .map(|(term, expected)| (actual(term), self.reify(expected).ok())),
                found: self
                    .relation(obligation)
                    .sides()
                    .filter(|&(actual, _)| self.reify(actual).is_err())
                    .and_then(|(actual, _)| found_of(actual)),
                bounds: bounds(index),
                origins,
            })
            .collect()
    }

    /// The obligations that derive from the bounds arguments held back take
    /// from what's expected of them (see [`Self::seed`])
    pub(crate) fn seeded(&self) -> FxHashSet<ObligationId> {
        let mut derived = FxHashSet::default();
        for root in self.every_root() {
            if root.seed {
                derived.extend(self.derived(root.obligation));
            }
        }
        derived
    }

    /// The obligations that derive from what's expected of a rule's result, of
    /// this solver or one it's nested in (see [`Self::expect`])
    pub(super) fn expected(&self) -> FxHashSet<ObligationId> {
        let mut derived = FxHashSet::default();
        for root in self.every_root() {
            if root.expectation {
                derived.extend(self.derived(root.obligation));
            }
        }
        derived
    }

    /// Whether any of `sources` has an expected side that can come from
    /// something other than an instantiated binder's bound (see
    /// [`Step::InstantiationBound`]), as the roots of this solver or one it's
    /// nested in reach it. A bound propagation takes each side from the bound
    /// that gives it, and a step that reverses swaps its parent's sides. An
    /// obligation with several parents can take a side from elsewhere if any
    /// of them gives it one. What decides it are the sources' ancestors, and
    /// the ancestors of the partners of propagations among them.
    pub(super) fn caller_expects(&self, sources: &[ObligationId]) -> bool {
        // The ancestors, with the edges into each
        let mut incoming: FxHashMap<ObligationId, Vec<Link>> = FxHashMap::default();
        let mut pending = sources.to_vec();
        while let Some(id) = pending.pop() {
            if incoming.contains_key(&id) {
                continue;
            }
            let links = self.parents(id);
            for link in &links {
                pending.push(link.parent);
                if let Carry::Partner(partner) = link.carry {
                    pending.push(partner.obligation);
                }
            }
            incoming.insert(id, links);
        }
        // Those a root reaches, as only their edges carry sides. Each
        // obligation on a path from a root to an ancestor is one too.
        let mut children: FxHashMap<ObligationId, Vec<ObligationId>> = FxHashMap::default();
        for (&child, links) in &incoming {
            for link in links {
                children.entry(link.parent).or_default().push(child);
            }
        }
        // Whether each side, actual then expected, can come from elsewhere
        let mut sides: FxHashMap<ObligationId, (bool, bool)> = FxHashMap::default();
        let mut pending: Vec<ObligationId> = self
            .every_root()
            .into_iter()
            .map(|root| root.obligation)
            .filter(|id| incoming.contains_key(id))
            .collect();
        for &root in &pending {
            sides.insert(root, (true, true));
        }
        let mut reached: FxHashSet<ObligationId> = pending.iter().copied().collect();
        while let Some(id) = pending.pop() {
            for &child in children.get(&id).into_iter().flatten() {
                if reached.insert(child) {
                    pending.push(child);
                }
            }
        }
        // A propagation's partner may gain a side after its child is judged,
        // so the edges are judged again until nothing changes
        let mut changed = true;
        while changed {
            changed = false;
            for (&child, links) in &incoming {
                for link in links.iter().filter(|link| reached.contains(&link.parent)) {
                    let side = |id| sides.get(&id).copied().unwrap_or_default();
                    let (actual, expected) = side(link.parent);
                    let carried = match link.carry {
                        Carry::Bound => (true, false),
                        Carry::Partner(partner) if partner.upper => {
                            (actual, side(partner.obligation).1)
                        }
                        Carry::Partner(partner) => (side(partner.obligation).0, expected),
                        Carry::Reversed => (expected, actual),
                        Carry::Same => (actual, expected),
                    };
                    let entry = sides.entry(child).or_default();
                    let merged = (entry.0 || carried.0, entry.1 || carried.1);
                    if merged != *entry {
                        *entry = merged;
                        changed = true;
                    }
                }
            }
        }
        sources
            .iter()
            .any(|source| sides.get(source).is_some_and(|&(_, expected)| expected))
    }

    /// Whether `upper` bounds a variable only as a binder's bound gives it:
    /// no obligation that imposed it has an expected side from elsewhere (see
    /// [`Self::caller_expects`])
    pub(crate) fn bound_only(&self, id: InferVarId, upper: Term) -> bool {
        let sources = self.term_sources(id, false, upper);
        !sources.is_empty() && !self.caller_expects(&sources)
    }

    /// Report each submitted root, once solving is quiescent
    pub(crate) fn report(&self) -> Vec<Outcome> {
        let culprits = Culprits::default();
        let outcomes: Vec<Outcome> = (0..self.tables.roots.len())
            .map(|index| self.outcome_among(ConstraintId::new(index), &culprits))
            .collect();
        #[cfg(feature = "debug")]
        for (index, outcome) in outcomes.iter().enumerate() {
            // The first diagnostic that explains the status
            let issue = outcome.diagnostics.iter().find_map(|diagnostic| {
                match (outcome.status, diagnostic.issue) {
                    (Status::Contradicted, Issue::Contradiction(contradiction)) => {
                        Some(format!(" ({contradiction:?})"))
                    }
                    (Status::Unresolved, Issue::Residual(residual)) => {
                        Some(format!(" ({residual:?})"))
                    }
                    _ => None,
                }
            });
            let issue = issue.unwrap_or_default();
            trace!(self, "#{index}: {:?}{issue}", outcome.status);
        }
        outcomes
    }

    /// Whether a cycle of premises proves its judgments coinductively: the
    /// obligations on it in order, each reached by the step before it from the
    /// one before, and the last back to the first by `back`. A subtype judgment
    /// is assumed while it's proven, so one revisited past a guarded step (see
    /// [`Self::guards`]) holds. It needn't be closed: an obligation is interned
    /// by its terms, so the one revisited constrains the same variables and
    /// rigids, as a protocol's quantified method does between unfoldings.
    /// Recursion through variables runs along bound propagation, which is no
    /// premise, and is the occurs check's (see [`Self::cyclic`]).
    fn coinductive(
        &self,
        cycle: &[ObligationId],
        steps: &[Option<Step>],
        back: Option<&Step>,
    ) -> bool {
        let edges = cycle
            .iter()
            .zip(cycle.iter().skip(1).chain(cycle.first()))
            .zip(steps.iter().map(Option::as_ref).chain([back]));
        cycle
            .iter()
            .all(|&id| matches!(self.relation(id), Relation::Subtype { .. }))
            && edges.into_iter().any(|((&from, &to), step)| {
                step.is_some_and(|step| self.guards(step, self.relation(from), self.relation(to)))
            })
    }

    /// Whether an obligation relates closed types, so that a cycle through it
    /// without a guard is ill-formed rather than awaiting inference
    fn closed_relation(&self, id: ObligationId) -> bool {
        match self.relation(id) {
            Relation::Subtype {
                actual, expected, ..
            }
            | Relation::Case {
                actual, expected, ..
            } => self.reify(actual).is_ok() && self.reify(expected).is_ok(),
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => false,
        }
    }

    /// Trace a root through its dependencies to collect issues and determine its status.
    pub(super) fn outcome(&self, constraint: ConstraintId) -> Outcome {
        self.outcome_among(constraint, &Culprits::default())
    }

    /// [`Self::outcome`], sharing what reaches a contradiction with other roots
    /// judged in the same state
    fn outcome_among(&self, constraint: ConstraintId, culprits: &Culprits) -> Outcome {
        let root = &self.tables.roots[constraint.index()];
        let (status, diagnostics) = self.trace_root(root, culprits);
        Outcome {
            constraint,
            status,
            diagnostics,
            provenance: root.provenance.clone(),
        }
    }

    /// The status of a root obligation, and the issues that decide it
    fn trace_root(&self, root: &Root, culprits: &Culprits) -> (Status, Vec<Diagnostic>) {
        let Root {
            obligation: root,
            ref provenance,
            ..
        } = *root;
        let mut diagnostics = vec![];
        // Iterative DFS keeps reporting safe even when the obligation graph is
        // deep. Each entry carries the edge that reached it, and the origins
        // carried along it. An obligation is interned by its terms, so one may
        // be a premise for several places in source, as arguments that don't
        // fit alike are: it's visited once for each place its actual side
        // comes from.
        let mut found = FxHashMap::default();
        let site = |origins: &Provenance| origins.actual.as_ref().map(|origin| origin.site);
        let mut stack: Vec<(ObligationId, bool, Option<Dependency>, Provenance)> =
            vec![(root, false, None, provenance.clone())];
        let mut active = FxHashSet::default();
        let mut visited = FxHashSet::default();
        let mut path = vec![];
        // The step into each obligation on the path, and the edge into each
        // after the root
        let mut steps = vec![];
        let mut edges = vec![];
        while let Some((id, exit, edge, origins)) = stack.pop() {
            if exit {
                active.remove(&id);
                path.pop();
                steps.pop();
                edges.truncate(path.len().saturating_sub(1));
                continue;
            }
            let step = edge.as_ref().map(|edge| edge.step.clone());
            if active.contains(&id) {
                let start = path.iter().rposition(|&on| on == id).unwrap();
                if !self.coinductive(&path[start..], &steps[start + 1..], step.as_ref()) {
                    // A rigid or skolem is below only what its bound is. Its
                    // bound's being so can't rest on that again without a
                    // guard, as it would where the bound maps over it.
                    let bound = |step: &Option<Step>| {
                        matches!(step, Some(Step::RigidBound | Step::SkolemBound))
                    };
                    let after = steps[start + 1..].iter().chain([&step]);
                    if let Some(from) = after.into_iter().position(bound) {
                        diagnostics.push(Diagnostic {
                            issue: Issue::Contradiction(Contradiction::Rigid),
                            path: path[..=start + from].to_vec(),
                            edges: edges[..start + from].to_vec(),
                        });
                        continue;
                    }
                    // A closed cycle needs a guard that well-formedness
                    // ensures; one through an open judgment rests on inference
                    let residual = match path[start..].iter().all(|&on| self.closed_relation(on)) {
                        true => Residual::Recursive,
                        false => Residual::Cycle,
                    };
                    let mut cycle = path.clone();
                    cycle.push(id);
                    let mut back = edges.clone();
                    back.extend(edge);
                    diagnostics.push(Diagnostic {
                        issue: residual.into(),
                        path: cycle,
                        edges: back,
                    });
                }
                continue;
            }
            if !visited.insert((id, site(&origins))) {
                continue;
            }
            active.insert(id);
            path.push(id);
            steps.push(step);
            edges.extend(edge);
            match self.progress(id).state.get() {
                State::Pending => diagnostics.push(Diagnostic {
                    issue: Residual::Exhausted.into(),
                    path: path.clone(),
                    edges: edges.clone(),
                }),
                State::Issue(issue) => diagnostics.push(Diagnostic {
                    issue,
                    path: path.clone(),
                    edges: edges.clone(),
                }),
                State::Reduced => {}
            }
            stack.push((id, true, None, Provenance::NONE));
            let premises = self.progress(id).active.borrow();
            for dependency in self
                .dependencies(id)
                .into_iter()
                .filter(|d| premises.contains(&(d.obligation, d.step.clone())))
            {
                let carried = self.carry_edge(origins.clone(), &dependency, &mut found);
                stack.push((dependency.obligation, false, Some(dependency), carried));
            }
        }
        // A judgment that waits on a variable whose solution would refer to
        // itself says so
        let inference = Issue::Residual(Residual::Inference);
        if diagnostics.iter().any(|d| d.issue == inference) {
            let cyclic = culprits
                .cyclic
                .get_or_init(|| self.cyclic().unwrap_or_default());
            for diagnostic in &mut diagnostics {
                if diagnostic.issue == inference
                    && diagnostic.path.last().is_some_and(|id| cyclic.contains(id))
                {
                    diagnostic.issue = Residual::Cycle.into();
                }
            }
        }
        // Historical edges explain contradictions, but are not current proof
        // premises. A path through an assignment explains a contradiction only by
        // what the assignment was drawn from, so one is taken only where no other
        // reaches it.
        for assignments in [false, true] {
            let within = culprits.contradicted[usize::from(assignments)].get_or_init(|| {
                self.reaching(assignments, |id| {
                    matches!(
                        self.progress(id).state.get(),
                        State::Issue(Issue::Contradiction(_))
                    )
                })
            });
            let _ = self.history(root, assignments, Some(within), |id, path| {
                if let State::Issue(issue @ Issue::Contradiction(_)) = self.progress(id).state.get()
                    && !diagnostics
                        .iter()
                        .any(|d| d.path.last() == Some(&id) && d.issue == issue)
                {
                    diagnostics.push(Diagnostic {
                        issue,
                        path: path.to_vec(),
                        edges: path.edges(),
                    });
                }
                Continue(())
            });
        }
        // A variable that can't settle leaves its judgments waiting on
        // inference, though what keeps it unsettled may be a trial its bounds
        // reached, left ambiguous. Propagated bounds aren't premises, so that
        // reason is found the way contradictions are, and replaces the wait.
        if !diagnostics.is_empty() && diagnostics.iter().all(|d| d.issue == inference) {
            let ambiguous = Issue::Residual(Residual::Ambiguous);
            let mut found = Vec::new();
            let within = culprits.ambiguous.get_or_init(|| {
                self.reaching(false, |id| {
                    matches!(self.progress(id).state.get(), State::Issue(issue) if issue == ambiguous)
                })
            });
            let _ = self.history(root, false, Some(within), |id, path| {
                if let State::Issue(issue) = self.progress(id).state.get()
                    && issue == ambiguous
                {
                    found.push(Diagnostic {
                        issue: ambiguous,
                        path: path.to_vec(),
                        edges: path.edges(),
                    });
                }
                Continue(())
            });
            if !found.is_empty() {
                diagnostics = found;
            }
        }
        // What the budget left undone explains the rest, so it's reported first
        if self.gas.is_exhausted() {
            diagnostics.insert(
                0,
                Diagnostic {
                    issue: Residual::Exhausted.into(),
                    path: vec![root],
                    edges: vec![],
                },
            );
        }
        let status = if diagnostics
            .iter()
            .any(|d| matches!(d.issue, Issue::Contradiction(_)))
        {
            Status::Contradicted
        } else if diagnostics.is_empty() {
            Status::Proven
        } else {
            Status::Unresolved
        };
        (status, diagnostics)
    }
}

/// What's found once for the roots judged in one state: the obligations that
/// reach a contradiction, with and without assignments, and those that reach
/// an ambiguous trial (see [`Solver::reaching`])
#[derive(Default)]
struct Culprits {
    contradicted: [OnceCell<FxHashSet<ObligationId>>; 2],
    ambiguous: OnceCell<FxHashSet<ObligationId>>,
    /// Those that bound a variable whose solution would refer to itself (see
    /// [`Solver::cyclic`])
    cyclic: OnceCell<FxHashSet<ObligationId>>,
}

/// The path [`Solver::history`] reached an obligation by
#[derive(Clone, Copy)]
struct Trail<'a> {
    /// Each obligation reached, with the index of the one it was reached from
    /// and the edge from it
    steps: &'a [(ObligationId, Option<(usize, Dependency)>)],
    at: usize,
}

impl Trail<'_> {
    /// The obligations on the path, from the root
    fn to_vec(self) -> Vec<ObligationId> {
        let mut path = Vec::new();
        let mut at = Some(self.at);
        while let Some(index) = at {
            let (id, ref parent) = self.steps[index];
            path.push(id);
            at = parent.as_ref().map(|&(parent, _)| parent);
        }
        path.reverse();
        path
    }

    /// The edges the path takes, from the root
    fn edges(self) -> Vec<Dependency> {
        let mut edges = Vec::new();
        let mut at = self.at;
        while let (_, Some((parent, edge))) = &self.steps[at] {
            edges.push(edge.clone());
            at = *parent;
        }
        edges.reverse();
        edges
    }
}

impl Solver<'_> {
    /// Walk the edges recorded from `root`, depth first, visiting each
    /// obligation reached once, with the path through the first edge found to
    /// it. Without `assignments`, it doesn't take assignments. A diagnostic
    /// reads a path through one only where no other reaches its obligation, as
    /// [`Self::trace_root`] does, and as [`Self::path_to`] does. With `within`,
    /// it visits only those obligations, which must include every one on a
    /// path to one the visit looks for (see [`Self::reaching`]).
    fn history(
        &self,
        root: ObligationId,
        assignments: bool,
        within: Option<&FxHashSet<ObligationId>>,
        mut visit: impl FnMut(ObligationId, Trail<'_>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let inside = |id| within.is_none_or(|within| within.contains(&id));
        if !inside(root) {
            return Continue(());
        }
        let mut steps = vec![(root, None)];
        let mut history = vec![0];
        let mut seen = FxHashSet::from_iter([root]);
        while let Some(at) = history.pop() {
            let id = steps[at].0;
            visit(id, Trail { steps: &steps, at })?;
            for dependency in self.dependencies(id) {
                if !assignments && dependency.step == Step::Assignment
                    || !inside(dependency.obligation)
                    || !seen.insert(dependency.obligation)
                {
                    continue;
                }
                history.push(steps.len());
                steps.push((dependency.obligation, Some((at, dependency))));
            }
        }
        Continue(())
    }

    /// The obligations that reach a contradicted or ambiguous one `target`
    /// accepts, by the edges [`Self::history`] walks
    fn reaching(
        &self,
        assignments: bool,
        target: impl Fn(ObligationId) -> bool,
    ) -> FxHashSet<ObligationId> {
        let mut pending: Vec<ObligationId> = self
            .every_flagged()
            .into_iter()
            .filter(|&id| target(id))
            .collect();
        let mut reaching: FxHashSet<ObligationId> = pending.iter().copied().collect();
        while let Some(id) = pending.pop() {
            for link in self.parents(id) {
                if (assignments || !link.assignment) && reaching.insert(link.parent) {
                    pending.push(link.parent);
                }
            }
        }
        reaching
    }

    /// The edges of the path a diagnostic would read from a root to `target`,
    /// with the root's provenance: from the first root, in the order they're
    /// registered, that reaches it as [`Self::history`] walks, preferring one
    /// that doesn't take an assignment. The roots of solvers this one is
    /// nested in come first, as a fork's follow its parent's once absorbed.
    fn path_to(&self, target: ObligationId) -> Option<(Provenance, Vec<Dependency>)> {
        let roots = self.every_root();
        for assignments in [false, true] {
            for root in &roots {
                let mut found = None;
                let _ = self.history(root.obligation, assignments, None, |id, path| {
                    if id != target {
                        return Continue(());
                    }
                    found = Some(path.edges());
                    Break(())
                });
                if let Some(edges) = found {
                    return Some((root.provenance.clone(), edges));
                }
            }
        }
        None
    }

    /// The roots of this solver and those it's nested in, outermost first
    fn every_root(&self) -> Vec<&Root> {
        let mut solvers = vec![self];
        while let Some(parent) = solvers.last().and_then(|solver| solver.open_parent()) {
            solvers.push(parent);
        }
        solvers
            .iter()
            .rev()
            .flat_map(|solver| &solver.tables.roots)
            .collect()
    }

    /// The provenance of the first root that judges `obligation`, of this
    /// solver or one it's nested in, if one does
    pub(super) fn root_provenance(&self, obligation: ObligationId) -> Provenance {
        self.every_root()
            .into_iter()
            .find(|root| root.obligation == obligation)
            .map(|root| root.provenance.clone())
            .unwrap_or(Provenance::NONE)
    }

    /// The origins of an obligation's sides, as carried along the path a
    /// diagnostic would read to it (see [`Self::path_to`]). `found` holds
    /// those already found, and `None` for one being found, which a cycle
    /// back to it finds nothing of.
    fn origins(
        &self,
        obligation: ObligationId,
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> Provenance {
        if let Some(origins) = found.get(&obligation) {
            return origins.clone().unwrap_or(Provenance::NONE);
        }
        found.insert(obligation, None);
        let origins = match self.path_to(obligation) {
            Some((provenance, edges)) => self
                .carry(provenance, &edges, found)
                .pop()
                .expect("a path has its root"),
            None => Provenance::NONE,
        };
        found.insert(obligation, Some(origins.clone()));
        origins
    }

    /// The origins of each obligation on a path from a root with
    /// `provenance`, by the edges it takes. Each child keeps its parent's, except where a step says
    /// otherwise:
    ///
    /// - A call's arguments are the call's, and an item or key of them is
    ///   the argument. What it's passed to has no origin of its own. The
    ///   items a rest takes are the arguments they come from.
    /// - A bound propagation `L <: U` takes the side its partner imposed from
    ///   its partner, and the other from its parent.
    /// - An assignment's child takes its actual side from its parent, a
    ///   source of the variable's bounds: what the variable was drawn from,
    ///   or where it stands, through the assignment's hub. It takes its
    ///   expected side from its own path.
    ///
    /// - A step into a contravariant position swaps them, as it does the
    ///   sides. Which one is found is a reader's to track.
    fn carry(
        &self,
        provenance: Provenance,
        edges: &[Dependency],
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> Vec<Provenance> {
        let mut origins = vec![provenance];
        for dependency in edges {
            let carried = origins.last().expect("a path has its root").clone();
            origins.push(self.carry_edge(carried, dependency, found));
        }
        origins
    }

    /// The origins of the obligation `dependency` reaches from one with
    /// `carried` (see [`Self::carry`])
    fn carry_edge(
        &self,
        carried: Provenance,
        dependency: &Dependency,
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> Provenance {
        match (dependency, &carried.actual) {
            (
                Dependency {
                    step: Step::Arguments,
                    ..
                },
                Some(Origin {
                    kind: OriginKind::Call { arguments, .. },
                    site,
                }),
            ) => Provenance {
                actual: Some(Origin {
                    kind: OriginKind::Arguments(arguments.clone()),
                    site: *site,
                }),
                expected: carried.expected,
            },
            (
                Dependency {
                    step: Step::Item(index) | Step::Key(index),
                    ..
                },
                Some(Origin {
                    kind: OriginKind::Arguments(arguments),
                    ..
                }),
            ) => Provenance {
                actual: arguments
                    .get(*index)
                    .map(|&span| Origin::local(OriginKind::Expression, span)),
                expected: None,
            },
            // A rest's items are the arguments it takes
            (
                Dependency {
                    step: Step::Rest(items) | Step::Repeat(items),
                    ..
                },
                Some(Origin {
                    kind: OriginKind::Arguments(arguments),
                    site,
                }),
            ) => Provenance {
                actual: Some(Origin {
                    kind: OriginKind::Arguments(
                        items
                            .iter()
                            .filter_map(|&index| arguments.get(index).copied())
                            .collect(),
                    ),
                    site: *site,
                }),
                expected: carried.expected,
            },
            (
                Dependency {
                    step: Step::BoundPropagation,
                    partner: Some(partner),
                    ..
                },
                _,
            ) => {
                let other = self.origins(partner.obligation, found);
                match partner.upper {
                    true => Provenance {
                        actual: carried.actual,
                        expected: other.expected,
                    },
                    false => Provenance {
                        actual: other.actual,
                        expected: carried.expected,
                    },
                }
            }
            // An assignment's hub passes its source's on
            (
                Dependency {
                    step: Step::Assignment,
                    ..
                },
                _,
            ) if matches!(self.relation(dependency.obligation), Relation::Assigned(_)) => carried,
            (
                Dependency {
                    step: Step::Assignment,
                    ..
                },
                _,
            ) => Provenance {
                actual: carried.actual,
                expected: self.origins(dependency.obligation, found).expected,
            },
            // The child's sides are its parent's, swapped
            (dependency, _) if dependency.step.reverses() => Provenance {
                actual: carried.expected,
                expected: carried.actual,
            },
            _ => carried,
        }
    }
}
