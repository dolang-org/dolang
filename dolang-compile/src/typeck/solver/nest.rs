//! What solvers nested in one another share (#900)

use std::{
    cell::{Cell, OnceCell, RefCell, RefMut},
    fmt,
    hash::Hash,
    iter,
};

use dolang_util::{
    intern,
    mono::{MonoHashMap, MonoVec},
};
use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{
    Alternatives, Bases, Bounds, Constructor, DeclId, Dependency, Environment, EnvironmentId,
    GenericMember, InferVarId, Inversion, Issue, Link, Lookup, Members, ObligationId,
    ObligationLayer, PackItems, Partner, Relation, Residual, Rest, Root, Route, Scope, ScopeId,
    Signature, Skolem, SkolemId, Solver, State, Status, Step, Term, TypeId, Variable,
    VariableLayer, VariableState,
};

/// A work budget, shared by a solver and the solvers nested in it. Each unit of
/// work spends one; once spent, it stays exhausted. It's there to stop work
/// that doesn't converge, not to bound the size of what's checked, so one that
/// covers work growing with its input grows with it (see [`Self::grant`]).
pub(crate) struct Gas {
    limit: Cell<usize>,
    used: Cell<usize>,
    exhausted: Cell<bool>,
    /// The items of the longest schema folded so far (see
    /// [`Self::grant_items`])
    folded: Cell<usize>,
    /// What the work charged to it did, for the trace
    counts: Cell<Counts>,
}

/// What the work charged to a budget did: the budgets of parts taken over (see
/// [`Gas::extend`]), the trials made, the variables assigned, with how many
/// of those by a default, and what settling took (see [`Solver::settle`]): the
/// passes that committed a choice and the defaults tried
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counts {
    pub(crate) parts: usize,
    pub(crate) trials: usize,
    pub(crate) assigned: usize,
    pub(crate) defaulted: usize,
    pub(crate) settles: usize,
    pub(crate) tried: usize,
}

impl fmt::Display for Counts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} taken over, {} trials, {} assigned ({} by default), {} settles ({} tried)",
            self.parts, self.trials, self.assigned, self.defaulted, self.settles, self.tried
        )
    }
}

impl Gas {
    /// The budget of a query whose caller has no reason to choose one
    pub(crate) const WORK: usize = 100_000;

    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit: Cell::new(limit),
            used: Cell::new(0),
            exhausted: Cell::new(false),
            folded: Cell::new(0),
            counts: Cell::default(),
        }
    }

    /// Spend one unit, marking the budget exhausted if none is left
    pub(super) fn spend(&self) -> Result<(), Residual> {
        if self.used.get() >= self.limit.get() {
            self.exhausted.set(true);
            return Err(Residual::Exhausted);
        }
        self.used.set(self.used.get() + 1);
        Ok(())
    }

    /// Run `f`, then refund what it spent, as rendering does
    #[cfg(feature = "debug")]
    pub(super) fn refunded<T>(&self, f: impl FnOnce() -> T) -> T {
        let (used, exhausted) = (self.used.get(), self.exhausted.get());
        let result = f();
        self.used.set(used);
        self.exhausted.set(exhausted);
        result
    }

    /// Add the budget of a part of the work that would otherwise have one of
    /// its own, so that what it costs doesn't leave less for the rest
    pub(crate) fn grant(&self) {
        self.limit.set(self.limit.get() + Self::WORK);
        self.count(|counts| counts.parts += 1);
    }

    /// Add a part's budget for each item of a schema of `items` being folded
    /// that no schema folded so far had. A fold's trials fold the same items
    /// again, and its steps fold what is left of them, so a step's schema is
    /// granted for only where it's the longest yet: the budget grows with the
    /// items, and a fold that repeats them without converging runs out.
    pub(crate) fn grant_items(&self, items: usize) {
        for _ in self.folded.get()..items {
            self.grant();
        }
        self.folded.set(self.folded.get().max(items));
    }

    /// Add the budget `part` had for a part of the work, with what was added to
    /// it, as the work of taking that part over grows with it
    pub(crate) fn extend(&self, part: &Gas) {
        self.limit.set(self.limit.get() + part.limit.get());
        let theirs = part.counts.get();
        self.count(|counts| {
            counts.parts += 1 + theirs.parts;
            counts.trials += theirs.trials;
            counts.assigned += theirs.assigned;
            counts.defaulted += theirs.defaulted;
            counts.settles += theirs.settles;
            counts.tried += theirs.tried;
        });
    }

    /// Record something the work did
    pub(super) fn count(&self, record: impl FnOnce(&mut Counts)) {
        let mut counts = self.counts.get();
        record(&mut counts);
        self.counts.set(counts);
    }

    #[cfg(any(test, feature = "debug"))]
    pub(crate) fn counts(&self) -> Counts {
        self.counts.get()
    }

    /// Mark the budget exhausted, as a budget of its own that a part of the
    /// work ran out of exhausts the whole's
    pub(crate) fn exhaust(&self) {
        self.exhausted.set(true);
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.exhausted.get()
    }

    #[cfg(any(test, feature = "debug"))]
    pub(crate) fn used(&self) -> usize {
        self.used.get()
    }

    #[cfg(any(test, feature = "debug"))]
    pub(crate) fn limit(&self) -> usize {
        self.limit.get()
    }
}

impl Default for Gas {
    fn default() -> Self {
        Self::new(Self::WORK)
    }
}

/// The verdicts of the probes a flow run's solvers made with no probe around
/// them, which hold for any solver making the run's assumptions (#1280)
#[derive(Default)]
pub(crate) struct Verdicts(RefCell<FxHashMap<(TypeId, TypeId), Status>>);

impl Verdicts {
    pub(super) fn get(&self, actual: TypeId, expected: TypeId) -> Option<Status> {
        self.0.borrow().get(&(actual, expected)).copied()
    }

    pub(super) fn insert(&self, actual: TypeId, expected: TypeId, status: Status) {
        self.0.borrow_mut().insert((actual, expected), status);
    }
}

/// The solver a solver is nested in, and how. Only the accessors here reach
/// it, and nothing changes it while it's a parent.
pub(super) struct Parent<'a> {
    solver: &'a Solver<'a>,
    nesting: Nesting,
}

impl Drop for Parent<'_> {
    fn drop(&mut self) {
        self.solver.child.set(false);
    }
}

/// How a solver is nested in its parent. An open solver sees all its parent's
/// state; a closed one, only its environments and the caches of what its
/// assumptions imply, so it solves from nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Nesting {
    /// An open trial of an alternative (see [`Solver::trial`])
    Trial,
    /// An open solver its caller constrains (see [`Solver::fork`])
    Fork,
    /// A closed proof of `actual <: expected` (see [`Solver::probe`]). It's
    /// a premise of a judgment if `premise` is the judgment's guard bit (see
    /// [`Solver::guarded`]), or else a query whose answer steers a choice.
    Probe {
        actual: TypeId,
        expected: TypeId,
        premise: Option<bool>,
    },
    /// A closed solver for a side query, whose answers are queries'
    Side,
}

/// What a probe would be of a judgment a probe it's nested in is proving (see
/// [`Solver::revisit`])
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Revisit {
    /// It revisits none
    Fresh,
    /// It revisits one it may not assume
    Cycle,
    /// It revisits one it may assume
    Assumed,
}

impl Nesting {
    fn is_open(self) -> bool {
        matches!(self, Self::Trial | Self::Fork)
    }
}

impl<'db> Solver<'db> {
    /// A solver nested in this one, whose work is charged to `gas`. It records
    /// what it changes itself, so nothing solved on it reaches this one, which
    /// can't change while it's live. An open one processes what this one has
    /// queued, as this one would.
    pub(super) fn child<'a>(&'a self, nesting: Nesting, gas: &'a Gas) -> Solver<'a> {
        assert!(
            !self.child.replace(true),
            "a solver nested in one that already has a live one"
        );
        let open = nesting.is_open();
        let queue = MonoVec::new();
        if open {
            for &id in self.queue.iter() {
                queue.push(id);
            }
        }
        Solver {
            db: self.db,
            bases: Bases {
                variables: self.variable_count(),
                obligations: self.obligation_count(),
                environments: self.environment_count(),
                skolems: self.skolem_count(),
                scopes: self.scope_count(),
            },
            environments: intern::Table::new(),
            variables: MonoVec::new(),
            layers: MonoVec::new(),
            overlays: MonoHashMap::default(),
            first_variable: match open {
                true => self.first_variable,
                false => self.variable_count(),
            },
            dirty: RefCell::new(match open {
                true => self.dirty.borrow().clone(),
                false => Vec::new(),
            }),
            leaves: RefCell::default(),
            reified: RefCell::default(),
            instantiations: RefCell::default(),
            skolemizations: RefCell::default(),
            inversions: RefCell::default(),
            pack_items: RefCell::default(),
            splits: RefCell::default(),
            skolems: MonoVec::new(),
            scopes: MonoVec::new(),
            relations: MonoVec::new(),
            obligations: MonoVec::new(),
            obligation_overlays: MonoHashMap::default(),
            obligation_index: MonoHashMap::default(),
            queue,
            roots: Vec::new(),
            flagged: MonoVec::new(),
            gas,
            verdicts: self.verdicts,
            depth: self.depth,
            scope: self.scope.clone(),
            groups: self.groups.clone(),
            settings: self.settings,
            lenient: self.lenient && nesting == Nesting::Fork,
            explain_rejections: self.explain_rejections && nesting == Nesting::Fork,
            rigid_bounds: RefCell::default(),
            closed: open && self.closed,
            alternatives: RefCell::default(),
            constructors: RefCell::default(),
            default_constructions: RefCell::default(),
            generic_members: RefCell::default(),
            repeated: RefCell::default(),
            fields_active: RefCell::default(),
            inherits: true,
            generation: Cell::new(self.generation.get()),
            trials_from: match open {
                true => self.trials_from,
                false => self.obligation_count(),
            },
            owned: self.owned.filter(|_| open),
            blinded: FxHashMap::default(),
            tracks: self.tracks || matches!(nesting, Nesting::Probe { .. }),
            parent: Some(Parent {
                solver: self,
                nesting,
            }),
            child: Cell::new(false),
            #[cfg(feature = "debug")]
            names: self.names,
            #[cfg(feature = "debug")]
            indent: self.indent + 1,
        }
    }

    /// The solver this one is nested in, if any
    pub(super) fn parent(&self) -> Option<&'db Solver<'db>> {
        self.parent.as_ref().map(|parent| parent.solver)
    }

    /// The solver this one is nested in, if it's open
    pub(super) fn open_parent(&self) -> Option<&'db Solver<'db>> {
        self.parent
            .as_ref()
            .filter(|parent| parent.nesting.is_open())
            .map(|parent| parent.solver)
    }

    /// The solver this one is nested in, which holds the entries below its
    /// bases. Only an open solver sees those other than environments.
    fn outer(&self) -> &'db Solver<'db> {
        self.parent()
            .expect("an entry of a solver this one isn't nested in")
    }

    /// [`Self::outer`], for an entry only an open solver sees
    fn enclosing(&self) -> &'db Solver<'db> {
        self.open_parent()
            .expect("an entry a closed solver doesn't see")
    }

    /// Whether a probe of `actual <: expected` would revisit one it's nested
    /// in, and if so, whether it may assume what that one proves. `from` is the
    /// guard bit of the judgment it would be a premise of, if it would be one.
    ///
    /// The revisit is assumed only if a guarded step lies between the two
    /// (coinduction: #761's contractive aliases make this sound, and its
    /// regular ones keep the judgments a probe meets finite), and only if
    /// each probe between them is a premise. A query's answer may steer
    /// choices, which an assumption must not, and nothing proven under an
    /// assumption is cached outside the probe that makes it, since a solver
    /// writes only its own caches and goes with its probe.
    pub(super) fn revisit(&self, actual: TypeId, expected: TypeId, from: Option<bool>) -> Revisit {
        let mut guarded = from.unwrap_or(false);
        let mut premise = from.is_some();
        let links = iter::successors(self.parent.as_ref(), |parent| parent.solver.parent.as_ref());
        for link in links {
            match link.nesting {
                Nesting::Probe {
                    actual: a,
                    expected: b,
                    premise: link_premise,
                } => {
                    if (a, b) == (actual, expected) {
                        return match guarded && premise {
                            true => Revisit::Assumed,
                            false => Revisit::Cycle,
                        };
                    }
                    match link_premise {
                        Some(bit) => guarded |= bit,
                        None => premise = false,
                    }
                }
                Nesting::Side => premise = false,
                // An open solver's judgments are guarded from its parent's root
                Nesting::Trial | Nesting::Fork => {}
            }
        }
        Revisit::Fresh
    }

    /// How many trials it's nested in
    pub(super) fn trial_depth(&self) -> usize {
        iter::successors(self.parent.as_ref(), |parent| parent.solver.parent.as_ref())
            .filter(|parent| parent.nesting == Nesting::Trial)
            .count()
    }
}

/// What a variable's bounds have done since solving last looked at them
#[derive(Clone, Copy, Debug)]
pub(super) struct Mark {
    /// Whether they may have changed since the assignment pass last tried the
    /// variable (see [`Solver::clean`])
    assign: bool,
    settle: Settle,
}

impl Mark {
    const NEW: Self = Self {
        assign: false,
        settle: Settle::Due,
    };
}

/// Whether settling tries a default for a variable (see [`Solver::settle`])
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settle {
    /// It hasn't been tried as its bounds are
    Due,
    /// None was found as its bounds are
    Failed,
    /// None is found until this variable, which its lower bounds hold, is
    /// solved
    Waiting(InferVarId),
}

/// The tables, as the solver sees them through the layers of the solvers it's
/// nested in. Each layer records what its solver adds: entries it creates,
/// changes to the state of others, and additions to the sets that only grow.
/// An entry below a table's base is its parent's.
impl<'db> Solver<'db> {
    /// Assert that no solver nested in this one is live, before changing it
    pub(super) fn writable(&self) {
        assert!(
            !self.child.get(),
            "a solver changed while a solver nested in it is live"
        );
    }

    /// How many variables it sees
    pub(super) fn variable_count(&self) -> usize {
        self.bases.variables + self.variables.len()
    }

    /// The variables it sees: a closed solver's are its own
    pub(super) fn variable_ids(&self) -> impl Iterator<Item = InferVarId> + use<> {
        (self.first_variable..self.variable_count()).map(InferVarId::new)
    }

    /// What a variable is
    pub(super) fn variable(&self, id: InferVarId) -> &Variable {
        match id.index().checked_sub(self.bases.variables) {
            Some(index) => &self.variables[index],
            None => self.enclosing().variable(id),
        }
    }

    /// A new variable
    pub(super) fn push_variable(&self, variable: Variable) -> InferVarId {
        self.writable();
        let id = InferVarId::new(self.variable_count());
        self.variables.push(variable);
        self.layers.push(VariableLayer::default());
        self.dirty.borrow_mut().push(Mark::NEW);
        id
    }

    /// The layer this solver records changes to a variable in, starting from
    /// its parent's resolution of it
    fn layer_mut(&self, id: InferVarId) -> &VariableLayer {
        self.writable();
        match id.index().checked_sub(self.bases.variables) {
            Some(index) => &self.layers[index],
            None => self.overlays.get_or_insert_with(&id.index(), |&index| {
                let layer = VariableLayer {
                    state: self.enclosing().state(id).clone(),
                    ..VariableLayer::default()
                };
                (index, layer)
            }),
        }
    }

    /// Visit each layer that records a variable, outermost first
    fn variable_layers(&self, id: InferVarId, visit: &mut impl FnMut(&VariableLayer)) {
        match id.index().checked_sub(self.bases.variables) {
            Some(index) => visit(&self.layers[index]),
            None => {
                self.enclosing().variable_layers(id, visit);
                if let Some(layer) = self.overlays.get(&id.index()) {
                    visit(layer);
                }
            }
        }
    }

    /// A variable's resolution
    pub(super) fn state(&self, id: InferVarId) -> &VariableState {
        match id.index().checked_sub(self.bases.variables) {
            Some(index) => &self.layers[index].state,
            None => match self.overlays.get(&id.index()) {
                Some(layer) => &layer.state,
                None => self.enclosing().state(id),
            },
        }
    }

    /// A variable's resolution, to change
    pub(super) fn state_mut(&self, id: InferVarId) -> &VariableState {
        &self.layer_mut(id).state
    }

    /// Mark a variable's bounds as changed: by a new bound, or with `solved`,
    /// by the assignment of that variable, which they hold. A default that
    /// waits on a variable (see [`Self::settled`]) keeps waiting unless that
    /// one was solved, or `released` says otherwise.
    pub(super) fn dirty(
        &self,
        id: InferVarId,
        solved: Option<InferVarId>,
        released: impl FnOnce() -> bool,
    ) {
        let index = id.index() - self.first_variable;
        let waiting = matches!(
            self.dirty.borrow()[index].settle,
            Settle::Waiting(blocker) if solved != Some(blocker)
        );
        let due = !waiting || released();
        let mark = &mut self.dirty.borrow_mut()[index];
        mark.assign = true;
        if due {
            mark.settle = Settle::Due;
        }
    }

    /// Clear a variable's mark for assignment, returning whether it was marked
    pub(super) fn clean(&self, id: InferVarId) -> bool {
        let mark = &mut self.dirty.borrow_mut()[id.index() - self.first_variable];
        std::mem::take(&mut mark.assign)
    }

    /// Whether a default for a variable may now be found: its bounds may have
    /// changed since one last failed, and it doesn't wait on a variable that's
    /// still unsolved (see [`Self::settled`])
    pub(super) fn unsettled(&self, id: InferVarId) -> bool {
        self.dirty.borrow()[id.index() - self.first_variable].settle == Settle::Due
    }

    /// Record that no default was found for a variable as its bounds are. With
    /// a `blocker`, an unsolved variable its lower bounds hold, none is found
    /// until that one is solved, whatever else its bounds gain.
    pub(super) fn settled(&self, id: InferVarId, blocker: Option<InferVarId>) {
        self.dirty.borrow_mut()[id.index() - self.first_variable].settle = match blocker {
            Some(blocker) => Settle::Waiting(blocker),
            None => Settle::Failed,
        };
    }

    pub(crate) fn bounds(&self, id: InferVarId) -> Bounds {
        let mut bounds = Bounds::default();
        self.variable_layers(id, &mut |layer| {
            for (lower, terms) in [(true, &mut bounds.lower), (false, &mut bounds.upper)] {
                // Layers record a term again only for a new source
                let first = terms.is_empty();
                for (&term, _) in layer.bounds.side(lower).iter() {
                    if first || !terms.contains(&term) {
                        terms.push(term);
                    }
                }
            }
        });
        bounds
    }

    /// One side of a variable's bounds, each with the obligations that imposed it
    pub(crate) fn bound_sources(
        &self,
        id: InferVarId,
        lower: bool,
    ) -> Vec<(Term, Vec<ObligationId>)> {
        let mut found: Vec<(Term, Vec<ObligationId>)> = Vec::new();
        self.variable_layers(id, &mut |layer| {
            let first = found.is_empty();
            for (&term, sources) in layer.bounds.side(lower).iter() {
                let sources = sources.iter().copied();
                match (!first)
                    .then(|| found.iter_mut().find(|(known, _)| *known == term))
                    .flatten()
                {
                    Some((_, known)) => known.extend(sources),
                    None => found.push((term, sources.collect())),
                }
            }
        });
        found
    }

    /// The obligations that imposed a bound on a variable
    pub(super) fn term_sources(
        &self,
        id: InferVarId,
        lower: bool,
        term: Term,
    ) -> Vec<ObligationId> {
        let mut found = Vec::new();
        self.variable_layers(id, &mut |layer| {
            if let Some(sources) = layer.bounds.side(lower).get(&term) {
                found.extend(sources.iter().copied());
            }
        });
        found
    }

    /// Record that `source` imposes a bound on a variable, returning whether it
    /// hadn't already
    pub(super) fn insert_bound(
        &self,
        id: InferVarId,
        lower: bool,
        term: Term,
        source: ObligationId,
    ) -> bool {
        let mut known = false;
        self.variable_layers(id, &mut |layer| {
            known |= layer
                .bounds
                .side(lower)
                .get(&term)
                .is_some_and(|sources| sources.contains(&source));
        });
        !known
            && self
                .layer_mut(id)
                .bounds
                .side(lower)
                .get_or_insert_with(&term, |term| (*term, Members::default()))
                .insert(source)
    }

    /// The obligations that supported a variable's assignment
    pub(super) fn support(&self, id: InferVarId) -> Vec<ObligationId> {
        let mut found = Vec::new();
        self.variable_layers(id, &mut |layer| found.extend(layer.support.iter().copied()));
        found
    }

    pub(super) fn add_support(&self, id: InferVarId, source: ObligationId) {
        let mut known = false;
        self.variable_layers(id, &mut |layer| known |= layer.support.contains(&source));
        if !known {
            self.layer_mut(id).support.insert(source);
        }
    }

    /// The obligations a variable's assignment wakes
    pub(super) fn subscribers(&self, id: InferVarId) -> Vec<ObligationId> {
        let mut found = Vec::new();
        self.variable_layers(id, &mut |layer| {
            found.extend(layer.subscribers.iter().copied())
        });
        found
    }

    pub(super) fn add_subscriber(&self, id: InferVarId, obligation: ObligationId) {
        let mut known = false;
        self.variable_layers(id, &mut |layer| {
            known |= layer.subscribers.contains(&obligation)
        });
        if !known {
            self.layer_mut(id).subscribers.insert(obligation);
        }
    }

    /// The variables whose bounds hold a variable, which its assignment marks
    /// (see [`Self::dirty`])
    pub(super) fn watchers(&self, id: InferVarId) -> Vec<InferVarId> {
        let mut found = Vec::new();
        self.variable_layers(id, &mut |layer| {
            found.extend(layer.watchers.iter().copied())
        });
        found
    }

    pub(super) fn add_watcher(&self, id: InferVarId, watcher: InferVarId) {
        let mut known = false;
        self.variable_layers(id, &mut |layer| known |= layer.watchers.contains(&watcher));
        if !known {
            self.layer_mut(id).watchers.insert(watcher);
        }
    }

    /// How many obligations it sees
    pub(super) fn obligation_count(&self) -> usize {
        self.bases.obligations + self.relations.len()
    }

    /// The relation an obligation judges
    pub(crate) fn relation(&self, id: ObligationId) -> Relation {
        self.judged(id).0
    }

    /// Whether an obligation was reached through a guarded step (see
    /// [`Solver::guards`]) since the root of the probe it's in. Outside a
    /// probe, none is.
    pub(super) fn guarded(&self, id: ObligationId) -> bool {
        self.judged(id).1.guarded
    }

    /// Whether an obligation is lenient (see [`Route::lenient`])
    pub(super) fn lenient_at(&self, id: ObligationId) -> bool {
        self.judged(id).1.lenient
    }

    /// How a root this solver judges is reached
    pub(super) fn root_route(&self) -> Route {
        Route {
            guarded: false,
            lenient: self.lenient,
        }
    }

    fn judged(&self, id: ObligationId) -> (Relation, Route) {
        match id.index().checked_sub(self.bases.obligations) {
            Some(index) => self.relations[index],
            None => self.enclosing().judged(id),
        }
    }

    /// The obligation judging a relation, reached guarded or not, if it's
    /// interned
    pub(super) fn interned(&self, key: &(Relation, Route)) -> Option<ObligationId> {
        self.obligation_index
            .get(key)
            .copied()
            .or_else(|| self.open_parent()?.interned(key))
    }

    /// Intern a new obligation
    pub(super) fn push_obligation(&self, key: (Relation, Route)) -> ObligationId {
        self.writable();
        let id = ObligationId::new(self.obligation_count());
        self.relations.push(key);
        self.obligations.push(ObligationLayer {
            state: Cell::new(State::Pending),
            queued: Cell::new(false),
            active: RefCell::new(Vec::new()),
            dependencies: MonoVec::new(),
            edges: OnceCell::new(),
            parents: MonoVec::new(),
        });
        self.obligation_index.try_insert(key, id).unwrap();
        id
    }

    /// The layer holding an obligation's processing as this solver sees it
    pub(super) fn progress(&self, id: ObligationId) -> &ObligationLayer {
        match id.index().checked_sub(self.bases.obligations) {
            Some(index) => &self.obligations[index],
            None => match self.obligation_overlays.get(&id.index()) {
                Some(layer) => layer,
                None => self.enclosing().progress(id),
            },
        }
    }

    /// The layer this solver records an obligation's processing in, starting
    /// from its parent's
    pub(super) fn progress_mut(&self, id: ObligationId) -> &ObligationLayer {
        self.writable();
        match id.index().checked_sub(self.bases.obligations) {
            Some(index) => &self.obligations[index],
            None => self
                .obligation_overlays
                .get_or_insert_with(&id.index(), |&index| {
                    let outer = self.enclosing().progress(id);
                    let layer = ObligationLayer {
                        state: outer.state.clone(),
                        queued: outer.queued.clone(),
                        active: outer.active.clone(),
                        dependencies: MonoVec::new(),
                        edges: OnceCell::new(),
                        parents: MonoVec::new(),
                    };
                    (index, layer)
                }),
        }
    }

    /// Visit each layer that records an obligation, outermost first
    fn obligation_layers(&self, id: ObligationId, visit: &mut impl FnMut(&ObligationLayer)) {
        match id.index().checked_sub(self.bases.obligations) {
            Some(index) => visit(&self.obligations[index]),
            None => {
                self.enclosing().obligation_layers(id, visit);
                if let Some(layer) = self.obligation_overlays.get(&id.index()) {
                    visit(layer);
                }
            }
        }
    }

    /// The edges from an obligation to those derived from it, in the order
    /// they were recorded
    pub(crate) fn dependencies(&self, id: ObligationId) -> Vec<Dependency> {
        let mut found = Vec::new();
        self.obligation_layers(id, &mut |layer| {
            found.extend(layer.dependencies.iter().cloned());
        });
        found
    }

    /// The edges into an obligation, outermost layer first
    pub(super) fn parents(&self, id: ObligationId) -> Vec<Link> {
        let mut found = Vec::new();
        self.obligation_layers(id, &mut |layer| {
            found.extend(layer.parents.iter().copied());
        });
        found
    }

    /// Record an edge from `parent` to `child`, unless it's recorded, and the
    /// link back to it
    pub(super) fn add_dependency(
        &self,
        parent: ObligationId,
        child: ObligationId,
        step: Step,
        partner: Option<Partner>,
    ) {
        let link = Link::new(parent, &step, partner);
        if self.push_dependency(parent, child, step, partner) {
            self.progress_mut(child).parents.push(link);
        }
    }

    /// Record an edge from `parent` to `child` unless it's recorded, without
    /// the link back. Whether it wasn't.
    fn push_dependency(
        &self,
        parent: ObligationId,
        child: ObligationId,
        step: Step,
        partner: Option<Partner>,
    ) -> bool {
        let edge = (child, step);
        let mut known = false;
        self.obligation_layers(parent, &mut |layer| known |= layer.records(&edge));
        if !known {
            self.progress_mut(parent).record(edge, partner);
        }
        !known
    }

    /// The obligations this solver and those it's nested in found contradicted
    /// or ambiguous, that it sees
    pub(super) fn every_flagged(&self) -> Vec<ObligationId> {
        let mut found: Vec<ObligationId> = self.flagged.iter().copied().collect();
        let mut solver = self;
        while let Some(parent) = solver.open_parent() {
            found.extend(parent.flagged.iter().copied());
            solver = parent;
        }
        found
    }

    /// How many environments it sees
    fn environment_count(&self) -> usize {
        self.bases.environments + self.environments.len()
    }

    /// Whether an environment exists
    pub(super) fn has_environment(&self, id: EnvironmentId) -> bool {
        id.index() < self.environment_count()
    }

    /// A substitution frame
    pub(super) fn frame(&self, id: EnvironmentId) -> &Environment {
        match id.index().checked_sub(self.bases.environments) {
            Some(index) => self
                .environments
                .get_by_index(index)
                .expect("an environment of this solver"),
            None => self.outer().frame(id),
        }
    }

    /// A substitution frame's ID, if it's interned
    fn find_frame(&self, environment: &Environment) -> Option<EnvironmentId> {
        self.environments
            .get(environment)
            .map(|id| EnvironmentId::new(self.bases.environments + id.index()))
            .or_else(|| self.parent()?.find_frame(environment))
    }

    /// Intern a substitution frame
    pub(super) fn intern_frame(&self, environment: Environment) -> EnvironmentId {
        self.writable();
        if let Some(id) = self
            .parent()
            .and_then(|parent| parent.find_frame(&environment))
        {
            return id;
        }
        EnvironmentId::new(
            self.bases.environments + self.environments.id_owned(environment).index(),
        )
    }

    /// How many skolems it sees
    pub(super) fn skolem_count(&self) -> usize {
        self.bases.skolems + self.skolems.len()
    }

    pub(super) fn skolem(&self, id: SkolemId) -> &Skolem {
        match id.index().checked_sub(self.bases.skolems) {
            Some(index) => &self.skolems[index],
            None => self.enclosing().skolem(id),
        }
    }

    pub(super) fn push_skolem(&self, skolem: Skolem) -> SkolemId {
        self.writable();
        let id = SkolemId::new(self.skolem_count());
        self.skolems.push(skolem);
        id
    }

    /// How many skolemization scopes it sees
    fn scope_count(&self) -> usize {
        self.bases.scopes + self.scopes.len()
    }

    /// A skolemization's extent. A closed solver sees its parent's, which
    /// include the root scope.
    pub(super) fn extent(&self, id: ScopeId) -> &Scope {
        match id.index().checked_sub(self.bases.scopes) {
            Some(index) => &self.scopes[index],
            None => self.outer().extent(id),
        }
    }

    pub(super) fn push_scope(&self, scope: Scope) -> ScopeId {
        self.writable();
        let id = ScopeId::new(self.scope_count());
        self.scopes.push(scope);
        id
    }

    /// The environment an obligation's instantiation created, if it has one
    pub(super) fn instantiation_of(&self, obligation: ObligationId) -> Option<EnvironmentId> {
        self.instantiations
            .borrow()
            .get(&obligation)
            .copied()
            .or_else(|| self.open_parent()?.instantiation_of(obligation))
    }

    pub(super) fn record_instantiation(
        &self,
        obligation: ObligationId,
        environment: EnvironmentId,
    ) {
        self.writable();
        self.instantiations
            .borrow_mut()
            .insert(obligation, environment);
    }

    /// The environment of skolems an obligation's skolemization created, if it
    /// has one
    pub(super) fn skolemization_of(&self, obligation: ObligationId) -> Option<EnvironmentId> {
        self.skolemizations
            .borrow()
            .get(&obligation)
            .copied()
            .or_else(|| self.open_parent()?.skolemization_of(obligation))
    }

    /// What an obligation's inversion of a mapping in `lanes` created, if it
    /// has one
    pub(super) fn inversion_of(&self, obligation: ObligationId, lanes: Rest) -> Option<Inversion> {
        self.inversions
            .borrow()
            .get(&(obligation, lanes))
            .copied()
            .or_else(|| self.open_parent()?.inversion_of(obligation, lanes))
    }

    pub(super) fn record_inversion(
        &self,
        obligation: ObligationId,
        lanes: Rest,
        packs: PackItems,
        inversion: Inversion,
    ) {
        self.writable();
        self.inversions
            .borrow_mut()
            .insert((obligation, lanes), inversion);
        self.pack_items
            .borrow_mut()
            .entry(packs)
            .or_insert(inversion.variables);
    }

    /// The remainder variable an obligation's split created, if it has one
    pub(super) fn split_of(&self, obligation: ObligationId) -> Option<Term> {
        self.splits
            .borrow()
            .get(&obligation)
            .copied()
            .or_else(|| self.open_parent()?.split_of(obligation))
    }

    pub(super) fn record_split(&self, obligation: ObligationId, remainder: Term) {
        self.writable();
        self.splits.borrow_mut().insert(obligation, remainder);
    }

    pub(super) fn record_skolemization(
        &self,
        obligation: ObligationId,
        environment: EnvironmentId,
    ) {
        self.writable();
        self.skolemizations
            .borrow_mut()
            .insert(obligation, environment);
    }

    /// What one of the caches of what the solver's assumptions imply holds for
    /// `key`. A solver nested in another makes its assumptions until it makes
    /// its own, and sees its caches until then.
    pub(super) fn cached<K: Hash + Eq, V: Clone>(
        &self,
        cache: for<'s> fn(&'s Solver<'db>) -> &'s RefCell<FxHashMap<K, V>>,
        key: &K,
    ) -> Option<V> {
        if let Some(value) = cache(self).borrow().get(key) {
            return Some(value.clone());
        }
        if !self.inherits {
            return None;
        }
        self.parent()?.cached(cache, key)
    }

    /// Read the record of a judgment's alternatives, if it has one
    pub(super) fn alternative_record<R>(
        &self,
        obligation: ObligationId,
        read: impl FnOnce(&Alternatives) -> R,
    ) -> Option<R> {
        if let Some(record) = self.alternatives.borrow().get(&obligation) {
            return Some(read(record));
        }
        self.open_parent()?.alternative_record(obligation, read)
    }

    /// Whether a judgment has alternatives
    pub(super) fn has_alternatives(&self, obligation: ObligationId) -> bool {
        self.alternative_record(obligation, |_| ()).is_some()
    }

    pub(super) fn add_alternatives(&self, obligation: ObligationId, record: Alternatives) {
        self.writable();
        self.alternatives.borrow_mut().insert(obligation, record);
    }

    /// The record of a judgment's alternatives, to change, starting from its
    /// parent's
    pub(super) fn alternative_record_mut(
        &self,
        obligation: ObligationId,
    ) -> RefMut<'_, Alternatives> {
        self.writable();
        RefMut::map(self.alternatives.borrow_mut(), |records| {
            records.entry(obligation).or_insert_with(|| {
                self.enclosing()
                    .alternative_record(obligation, Alternatives::clone)
                    .expect("a judgment with alternatives")
            })
        })
    }

    /// The judgments from `from` on that have alternatives
    pub(super) fn alternative_ids(&self, from: usize) -> Vec<ObligationId> {
        let records = self.alternatives.borrow();
        let mut ids: Vec<ObligationId> = records
            .keys()
            .copied()
            .filter(|id| id.index() >= from)
            .collect();
        if from < self.bases.obligations
            && let Some(parent) = self.open_parent()
        {
            ids.extend(
                parent
                    .alternative_ids(from)
                    .into_iter()
                    .filter(|id| !records.contains_key(id)),
            );
        }
        ids
    }

    /// The item variables an inversion over the same packs created, if one has
    pub(super) fn pack_items_of(&self, key: &PackItems) -> Option<EnvironmentId> {
        self.pack_items
            .borrow()
            .get(key)
            .copied()
            .or_else(|| self.open_parent()?.pack_items_of(key))
    }

    /// What trials judge in place of `term`, if anything (see [`Solver::blind`])
    pub(super) fn blinded(&self, term: Term) -> Option<Term> {
        self.blinded
            .get(&term)
            .copied()
            .or_else(|| self.open_parent()?.blinded(term))
    }
}

/// What a fork records, taken from it by [`Solver::commit`] for its parent to
/// absorb (see [`Solver::absorb`])
pub(crate) struct Delta {
    bases: Bases,
    environments: intern::Table<Environment, EnvironmentId>,
    variables: MonoVec<Variable>,
    layers: MonoVec<VariableLayer>,
    overlays: MonoHashMap<usize, VariableLayer, FxBuildHasher>,
    dirty: Vec<Mark>,
    instantiations: FxHashMap<ObligationId, EnvironmentId>,
    skolemizations: FxHashMap<ObligationId, EnvironmentId>,
    inversions: FxHashMap<(ObligationId, Rest), Inversion>,
    pack_items: FxHashMap<PackItems, EnvironmentId>,
    splits: FxHashMap<ObligationId, Term>,
    skolems: MonoVec<Skolem>,
    scopes: MonoVec<Scope>,
    relations: MonoVec<(Relation, Route)>,
    obligations: MonoVec<ObligationLayer>,
    obligation_overlays: MonoHashMap<usize, ObligationLayer, FxBuildHasher>,
    queue: MonoVec<ObligationId>,
    roots: Vec<Root>,
    flagged: MonoVec<ObligationId>,
    alternatives: FxHashMap<ObligationId, Alternatives>,
    blinded: FxHashMap<Term, Term>,
    /// The caches of what its assumptions imply, if they're its parent's
    caches: Option<Caches>,
    generation: usize,
}

/// A solver's caches of what its assumptions imply
struct Caches {
    rigid_bounds: FxHashMap<TypeId, Vec<(TypeId, Step)>>,
    constructors: FxHashMap<(DeclId, bool), Constructor>,
    default_constructions: FxHashMap<DeclId, Option<Option<Signature>>>,
    generic_members: FxHashMap<GenericMember, Result<Lookup, Issue>>,
}

impl<'db> Solver<'db> {
    /// What this fork records, for its parent to absorb (see
    /// [`Solver::absorb`]). It ends the fork, so its parent can change again.
    pub(crate) fn commit(self) -> Delta {
        let Solver {
            bases,
            environments,
            variables,
            layers,
            overlays,
            dirty,
            instantiations,
            skolemizations,
            inversions,
            pack_items,
            splits,
            skolems,
            scopes,
            relations,
            obligations,
            obligation_overlays,
            queue,
            roots,
            flagged,
            rigid_bounds,
            alternatives,
            constructors,
            default_constructions,
            generic_members,
            inherits,
            generation,
            blinded,
            parent,
            ..
        } = self;
        let parent = parent.expect("a fork to commit");
        assert_eq!(parent.nesting, Nesting::Fork, "only a fork commits");
        drop(parent);
        let caches = inherits.then(|| Caches {
            rigid_bounds: rigid_bounds.into_inner(),
            constructors: constructors.into_inner(),
            default_constructions: default_constructions.into_inner(),
            generic_members: generic_members.into_inner(),
        });
        Delta {
            bases,
            environments,
            variables,
            layers,
            overlays,
            dirty: dirty.into_inner(),
            instantiations: instantiations.into_inner(),
            skolemizations: skolemizations.into_inner(),
            inversions: inversions.into_inner(),
            pack_items: pack_items.into_inner(),
            splits: splits.into_inner(),
            skolems,
            scopes,
            relations,
            obligations,
            obligation_overlays,
            queue,
            roots,
            flagged,
            alternatives: alternatives.into_inner(),
            blinded,
            caches,
            generation: generation.get(),
        }
    }

    /// Take over what a fork of this one recorded, as if this one had done it:
    /// its entries keep their IDs, and its changes to this one's entries apply
    /// here. Nothing may have changed this one since the fork. Its constraints
    /// follow this one's, so [`Solver::solve`] gives their outcomes after this
    /// one's, though the IDs the fork gave them count from its own first.
    pub(crate) fn absorb(&mut self, delta: Delta) {
        let Delta {
            bases,
            environments,
            mut variables,
            mut layers,
            overlays,
            dirty,
            instantiations,
            skolemizations,
            inversions,
            pack_items,
            splits,
            mut skolems,
            mut scopes,
            mut relations,
            mut obligations,
            obligation_overlays,
            queue,
            roots,
            mut flagged,
            alternatives,
            blinded,
            caches,
            generation,
        } = delta;
        assert!(
            bases.variables == self.variable_count()
                && bases.obligations == self.obligation_count()
                && bases.environments == self.environment_count()
                && bases.skolems == self.skolem_count()
                && bases.scopes == self.scope_count(),
            "a fork absorbed into a solver changed since"
        );
        // Changes to this one's entries first, while its tables are as the
        // fork saw them
        for (&index, layer) in overlays.iter() {
            let id = InferVarId::new(index);
            let state = self.state_mut(id);
            state.assignment.set(layer.state.assignment.get());
            state.flags.set(layer.state.flags.get());
            state.fallback.set(layer.state.fallback.get());
            for lower in [true, false] {
                for (&term, sources) in layer.bounds.side(lower).iter() {
                    for &source in sources.iter() {
                        self.insert_bound(id, lower, term, source);
                    }
                }
            }
            for &source in layer.support.iter() {
                self.add_support(id, source);
            }
            for &obligation in layer.subscribers.iter() {
                self.add_subscriber(id, obligation);
            }
            for &watcher in layer.watchers.iter() {
                self.add_watcher(id, watcher);
            }
        }
        for (&index, layer) in obligation_overlays.iter() {
            let id = ObligationId::new(index);
            let progress = self.progress_mut(id);
            progress.state.set(layer.state.get());
            progress.queued.set(layer.queued.get());
            *progress.active.borrow_mut() = layer.active.borrow().clone();
            // The fork recorded links with its edges: those into this one's
            // obligations are in its overlays, and those into its own
            // obligations come with them
            for dependency in layer.dependencies.iter() {
                self.push_dependency(
                    id,
                    dependency.obligation,
                    dependency.step.clone(),
                    dependency.partner,
                );
            }
            for &link in layer.parents.iter() {
                self.progress_mut(id).parents.push(link);
            }
        }
        for index in 0..environments.len() {
            let environment = environments.get_by_index(index).expect("a frame");
            let id = self.environments.id_owned(environment.clone());
            debug_assert_eq!(
                self.bases.environments + id.index(),
                bases.environments + index
            );
        }
        for (variable, layer) in variables.drain().zip(layers.drain()) {
            self.variables.push(variable);
            self.layers.push(layer);
        }
        // An open fork's marks start from this one's
        *self.dirty.get_mut() = dirty;
        for skolem in skolems.drain() {
            self.skolems.push(skolem);
        }
        for scope in scopes.drain() {
            self.scopes.push(scope);
        }
        for (key, layer) in relations.drain().zip(obligations.drain()) {
            let id = ObligationId::new(self.obligation_count());
            self.relations.push(key);
            self.obligations.push(layer);
            self.obligation_index.try_insert(key, id).unwrap();
        }
        // An open fork's queue starts from this one's
        self.queue = queue;
        self.roots.extend(roots);
        for id in flagged.drain() {
            self.flagged.push(id);
        }
        self.instantiations.get_mut().extend(instantiations);
        self.skolemizations.get_mut().extend(skolemizations);
        self.inversions.get_mut().extend(inversions);
        self.pack_items.get_mut().extend(pack_items);
        self.splits.get_mut().extend(splits);
        self.alternatives.get_mut().extend(alternatives);
        self.blinded.extend(blinded);
        if let Some(caches) = caches {
            self.rigid_bounds.get_mut().extend(caches.rigid_bounds);
            self.constructors.get_mut().extend(caches.constructors);
            self.default_constructions
                .get_mut()
                .extend(caches.default_constructions);
            self.generic_members
                .get_mut()
                .extend(caches.generic_members);
        }
        self.generation.set(generation);
    }

    /// Run `f` on a fork of this one whose work is charged to `gas`, and take
    /// over what it records if `f` says to keep it
    pub(crate) fn nest<R>(&mut self, gas: &Gas, f: impl FnOnce(&mut Solver<'_>) -> (R, bool)) -> R {
        let (result, delta) = {
            let mut fork = self.fork(gas);
            let (result, keep) = f(&mut fork);
            (result, keep.then(|| fork.commit()))
        };
        if let Some(delta) = delta {
            self.absorb(delta);
        }
        result
    }

    /// Whether a variable is this solver's own, rather than one it sees in
    /// the solver it's nested in
    pub(crate) fn owns(&self, id: InferVarId) -> bool {
        id.index() >= self.bases.variables
    }
}
