//! What solvers nested in one another share (#900), and the grouped state
//! tables, memos, caches, and context carried on [`Solver`].

use std::{
    cell::{Cell, OnceCell, RefCell, RefMut},
    fmt,
    hash::Hash,
    iter,
    rc::Rc,
    sync::Arc,
};

use dolang_util::{
    intern,
    mono::{MonoHashMap, MonoVec},
};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use crate::typeck::settings::{STRICT, Settings};

use super::{
    Alternatives, Bases, Bounds, Constructor, DeclId, Dependency, Environment, EnvironmentId,
    FieldAccess, GenericMember, InferVarId, Inversion, Issue, Link, Lookup, Members, ObligationId,
    ObligationLayer, PackItems, Partner, Reification, Relation, Residual, Rest, Root, Route, Scope,
    ScopeId, Signature, Skolem, SkolemId, Solver, State, Status, Step, Term, TypeId, Variable,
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

/// Append-only solver tables, overlays on a parent's entries, work queue,
/// diagnostic roots, and bound/assignment generation counter.
pub(super) struct Tables {
    /// Where each table's own entries begin. Every table is reached through
    /// accessors that account for it.
    pub(super) bases: Bases,
    pub(super) environments: intern::Table<Environment, EnvironmentId>,
    pub(super) variables: MonoVec<Variable>,
    pub(super) layers: MonoVec<VariableLayer>,
    /// What it records of its parent's variables, by ID
    pub(super) overlays: MonoHashMap<usize, VariableLayer, FxBuildHasher>,
    /// For each variable, by ID from `ctx.first_variable`, whether its bounds
    /// may have changed since solving last tried to assign it, and whether
    /// settling tries a default for it (see [`Solver::settle`])
    pub(super) dirty: RefCell<Vec<Mark>>,
    pub(super) skolems: MonoVec<Skolem>,
    pub(super) scopes: MonoVec<Scope>,
    // Intern only the relation and its guard bit; processing state and
    // diagnostic edges do not participate in identity and can grow while
    // existing nodes are borrowed.
    pub(super) relations: MonoVec<(Relation, Route)>,
    pub(super) obligations: MonoVec<ObligationLayer>,
    /// What it records of its parent's obligations' processing, by ID
    pub(super) obligation_overlays: MonoHashMap<usize, ObligationLayer, FxBuildHasher>,
    pub(super) obligation_index: MonoHashMap<(Relation, Route), ObligationId, FxBuildHasher>,
    pub(super) queue: MonoVec<ObligationId>,
    pub(super) roots: Vec<Root>,
    /// The obligations it found contradicted or ambiguous, which a diagnostic
    /// walks to, though reprocessing may since have cleared some
    pub(super) flagged: MonoVec<ObligationId>,
    /// Counts changes to bounds and assignments, so trials rerun only after
    /// what they saw has grown
    pub(super) generation: Cell<usize>,
}

impl Tables {
    /// Initial tables for a root solver, pre-populated with environment 0 and
    /// root scope 0.
    pub(super) fn root() -> Self {
        let environments = intern::Table::new();
        environments.id_owned(Environment {
            parent: EnvironmentId::new(0),
            group: vec![],
        });
        let scopes = MonoVec::new();
        scopes.push(Scope {
            parent: ScopeId::new(0),
            depth: 0,
        });
        Self {
            bases: Bases::default(),
            environments,
            variables: MonoVec::new(),
            layers: MonoVec::new(),
            overlays: MonoHashMap::default(),
            dirty: RefCell::new(Vec::new()),
            skolems: MonoVec::new(),
            scopes,
            relations: MonoVec::new(),
            obligations: MonoVec::new(),
            obligation_overlays: MonoHashMap::default(),
            obligation_index: MonoHashMap::default(),
            queue: MonoVec::new(),
            roots: Vec::new(),
            flagged: MonoVec::new(),
            generation: Cell::new(0),
        }
    }

    /// Child tables anchored at `bases`. An open child clones its parent's
    /// queue and dirty marks so it processes what the parent had pending.
    fn child(&self, open: bool, bases: Bases) -> Self {
        let queue = MonoVec::new();
        if open {
            for &id in self.queue.iter() {
                queue.push(id);
            }
        }
        Self {
            bases,
            environments: intern::Table::new(),
            variables: MonoVec::new(),
            layers: MonoVec::new(),
            overlays: MonoHashMap::default(),
            dirty: RefCell::new(match open {
                true => self.dirty.borrow().clone(),
                false => Vec::new(),
            }),
            skolems: MonoVec::new(),
            scopes: MonoVec::new(),
            relations: MonoVec::new(),
            obligations: MonoVec::new(),
            obligation_overlays: MonoHashMap::default(),
            obligation_index: MonoHashMap::default(),
            queue,
            roots: Vec::new(),
            flagged: MonoVec::new(),
            generation: Cell::new(self.generation.get()),
        }
    }
}

/// Per-obligation and per-term memos inherited by open children and committed
/// back into the parent on [`Solver::commit`].
#[derive(Default)]
pub(super) struct Memos {
    /// The environment each quantifier instantiation created, by the obligation
    /// that instantiated it, so reprocessing reuses its variables
    pub(super) instantiations: RefCell<FxHashMap<ObligationId, EnvironmentId>>,
    /// The environment of skolems each skolemization created, by the obligation
    /// that skolemized, so reprocessing reuses its skolems
    pub(super) skolemizations: RefCell<FxHashMap<ObligationId, EnvironmentId>>,
    /// What each inversion of a mapping created, by the obligation that
    /// inverted it and the mapping's lanes, so reprocessing reuses its
    /// variables and derives the same judgments
    pub(super) inversions: RefCell<FxHashMap<(ObligationId, Rest), Inversion>>,
    /// The item variables inversions created, by the packs they stand for the
    /// items of, so every mapping over the same packs is inverted into the same
    /// variables (see [`PackItems`])
    pub(super) pack_items: RefCell<FxHashMap<PackItems, EnvironmentId>>,
    /// The remainder variable each split created, by the obligation that split,
    /// so reprocessing reuses it
    pub(super) splits: RefCell<FxHashMap<ObligationId, Term>>,
    /// The judgments that need one of their alternatives to hold, by obligation
    pub(super) alternatives: RefCell<FxHashMap<ObligationId, Alternatives>>,
    /// What trials judge in place of a term, as a `do` block whose result
    /// mustn't choose an alternative (see [`Solver::blind`])
    pub(super) blinded: RefCell<FxHashMap<Term, Term>>,
}

impl Memos {
    fn extend(&mut self, other: Self) {
        self.instantiations
            .get_mut()
            .extend(other.instantiations.into_inner());
        self.skolemizations
            .get_mut()
            .extend(other.skolemizations.into_inner());
        self.inversions
            .get_mut()
            .extend(other.inversions.into_inner());
        self.pack_items
            .get_mut()
            .extend(other.pack_items.into_inner());
        self.splits.get_mut().extend(other.splits.into_inner());
        self.alternatives
            .get_mut()
            .extend(other.alternatives.into_inner());
        self.blinded.get_mut().extend(other.blinded.into_inner());
    }
}

/// Caches of facts implied by the solver's current assumptions, inherited while
/// `ctx.inherits` holds and merged into the parent when a fork commits under
/// the same assumptions.
#[derive(Default)]
pub(super) struct AssumptionCaches {
    /// Each rigid's bounds, once computed
    pub(super) rigid_bounds: RefCell<FxHashMap<TypeId, Vec<(TypeId, Step)>>>,
    /// How each class's object is called, once found: its exact object, or a
    /// `Type` of the class
    pub(super) constructors: RefCell<FxHashMap<(DeclId, bool), Constructor>>,
    /// Each class's default construction, once found
    pub(super) default_constructions: RefCell<FxHashMap<DeclId, Option<Option<Signature>>>>,
    /// Each member of a generic class's object, once found
    pub(super) generic_members: RefCell<FxHashMap<GenericMember, Result<Lookup, Issue>>>,
}

impl AssumptionCaches {
    pub(super) fn clear_members(&mut self) {
        self.constructors.get_mut().clear();
        self.default_constructions.get_mut().clear();
        self.generic_members.get_mut().clear();
    }

    fn extend(&mut self, other: Self) {
        self.rigid_bounds
            .get_mut()
            .extend(other.rigid_bounds.into_inner());
        self.constructors
            .get_mut()
            .extend(other.constructors.into_inner());
        self.default_constructions
            .get_mut()
            .extend(other.default_constructions.into_inner());
        self.generic_members
            .get_mut()
            .extend(other.generic_members.into_inner());
    }
}

/// Ephemeral per-solver caches and active-walk guards that are never committed
/// in a [`Delta`].
#[derive(Default)]
pub(super) struct Scratch {
    /// The variables and skolems of each term it has walked (see
    /// [`Solver::own_leaves`])
    pub(super) leaves: RefCell<FxHashMap<Term, Rc<[Term]>>>,
    /// What each bound the assignment pass has reified gave, with how many
    /// unsolved variables it held (see [`Solver::reify_bound`])
    pub(super) reified: RefCell<FxHashMap<Term, Reification>>,
    /// Whether each declaration's ancestry reaches each protocol as several
    /// instances, once found. It depends on declarations alone, so only the
    /// outermost solver keeps it (see [`Solver::repeated`]).
    pub(super) repeated: RefCell<FxHashMap<(DeclId, DeclId), bool>>,
    /// The member schemas being found, whose members' types may mention them
    pub(super) fields_active: RefCell<Vec<(TypeId, FieldAccess)>>,
}

/// Solver configuration, assumed declarations, settings, nesting boundaries,
/// and debug tracing state. Covariant in `'db`.
pub(super) struct Context<'db> {
    /// The verdicts of probes shared by the solvers of a flow run, while this
    /// one makes the run's assumptions (see [`Solver::share`])
    pub(super) verdicts: Option<&'db Verdicts>,
    /// How deeply traversals may recurse
    pub(super) depth: usize,
    /// The declarations being checked, whose rigids' bounds are assumptions
    pub(super) scope: FxHashSet<DeclId>,
    /// The rigids an assumed declaration's group is checked under, where they
    /// aren't its own: a binder lifted from an enclosing declaration is that
    /// declaration's rigid (see [`Solver::assume_group`])
    pub(super) groups: FxHashMap<DeclId, Arc<[TypeId]>>,
    /// How the unit whose code is checked is checked. Without
    /// [`sound_bodies`](Settings::sound_bodies), its body sees an omitted
    /// channel as `Unknown` rather than `Value`, and the solver makes up
    /// `Unknown` where it would otherwise take a sound type or leave the judgment
    /// unresolved: in widening, `meet` and narrowing.
    pub(super) settings: &'db Settings,
    /// Whether the roots it judges are lenient (see [`Route::lenient`]): not
    /// with [`Unions::All`], nor in probes, side queries and trials, which stay
    /// strict unless a trial is retried leniently
    pub(super) lenient: bool,
    /// Whether failed alternatives re-run their trials to explain why none fit.
    /// Disabled inside non-committing child solvers and non-observing flow
    /// passes where rejections are never read.
    pub(super) explain_rejections: bool,
    /// Whether the judgments own the root scope's variables, so solving settles
    /// them as it settles a skolem scope's
    pub(super) closed: bool,
    /// Whether it makes the assumptions its parent does, so their caches hold
    /// for it too
    pub(super) inherits: bool,
    /// Whether it's nested in a probe, so its obligations' guard bits count
    /// (see [`Solver::guarded`])
    pub(super) tracks: bool,
    /// The first variable it sees: a closed solver sees only its own
    pub(super) first_variable: usize,
    /// The first obligation whose alternatives a trial's fork judges: the
    /// judgments it was forked with are its parent's to judge
    pub(super) trials_from: usize,
    /// The first variable a trial's fork owns, if it settles the variables it
    /// creates as a closed solver settles the root scope's: nothing outside the
    /// trial sees them
    pub(super) owned: Option<usize>,
    /// How traces render a type (see [`Solver::named`])
    #[cfg(feature = "debug")]
    pub(super) names: Option<(
        &'db dyn super::super::types::Names,
        super::super::types::Style,
    )>,
    /// How many trials and side queries the solver is nested in, which indents
    /// its traces
    #[cfg(feature = "debug")]
    pub(super) indent: usize,
}

impl<'db> Context<'db> {
    pub(super) fn root(depth: usize, explain_rejections: bool) -> Self {
        Self {
            verdicts: None,
            depth,
            scope: FxHashSet::default(),
            groups: FxHashMap::default(),
            settings: &STRICT,
            lenient: false,
            explain_rejections,
            closed: false,
            inherits: true,
            tracks: false,
            first_variable: 0,
            trials_from: 0,
            owned: None,
            #[cfg(feature = "debug")]
            names: None,
            #[cfg(feature = "debug")]
            indent: 0,
        }
    }

    fn child(&self, nesting: Nesting, var_count: usize, obl_count: usize) -> Self {
        let open = nesting.is_open();
        Self {
            verdicts: self.verdicts,
            depth: self.depth,
            scope: self.scope.clone(),
            groups: self.groups.clone(),
            settings: self.settings,
            lenient: self.lenient && nesting == Nesting::Fork,
            explain_rejections: self.explain_rejections && nesting == Nesting::Fork,
            closed: open && self.closed,
            inherits: true,
            tracks: self.tracks || matches!(nesting, Nesting::Probe { .. }),
            first_variable: match open {
                true => self.first_variable,
                false => var_count,
            },
            trials_from: match open {
                true => self.trials_from,
                false => obl_count,
            },
            owned: self.owned.filter(|_| open),
            #[cfg(feature = "debug")]
            names: self.names,
            #[cfg(feature = "debug")]
            indent: self.indent + 1,
        }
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
        let bases = Bases {
            variables: self.variable_count(),
            obligations: self.obligation_count(),
            environments: self.environment_count(),
            skolems: self.skolem_count(),
            scopes: self.scope_count(),
        };
        Solver {
            db: self.db,
            gas,
            tables: self.tables.child(nesting.is_open(), bases),
            memos: Memos::default(),
            caches: AssumptionCaches::default(),
            scratch: Scratch::default(),
            ctx: self.ctx.child(nesting, bases.variables, bases.obligations),
            parent: Some(Parent {
                solver: self,
                nesting,
            }),
            child: Cell::new(false),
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
        self.tables.bases.variables + self.tables.variables.len()
    }

    /// The variables it sees: a closed solver's are its own
    pub(super) fn variable_ids(&self) -> impl Iterator<Item = InferVarId> + use<> {
        (self.ctx.first_variable..self.variable_count()).map(InferVarId::new)
    }

    /// What a variable is
    pub(super) fn variable(&self, id: InferVarId) -> &Variable {
        match id.index().checked_sub(self.tables.bases.variables) {
            Some(index) => &self.tables.variables[index],
            None => self.enclosing().variable(id),
        }
    }

    /// A new variable
    pub(super) fn push_variable(&self, variable: Variable) -> InferVarId {
        self.writable();
        let id = InferVarId::new(self.variable_count());
        self.tables.variables.push(variable);
        self.tables.layers.push(VariableLayer::default());
        self.tables.dirty.borrow_mut().push(Mark::NEW);
        id
    }

    /// The layer this solver records changes to a variable in, starting from
    /// its parent's resolution of it
    fn layer_mut(&self, id: InferVarId) -> &VariableLayer {
        self.writable();
        match id.index().checked_sub(self.tables.bases.variables) {
            Some(index) => &self.tables.layers[index],
            None => self
                .tables
                .overlays
                .get_or_insert_with(&id.index(), |&index| {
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
        match id.index().checked_sub(self.tables.bases.variables) {
            Some(index) => visit(&self.tables.layers[index]),
            None => {
                self.enclosing().variable_layers(id, visit);
                if let Some(layer) = self.tables.overlays.get(&id.index()) {
                    visit(layer);
                }
            }
        }
    }

    /// A variable's resolution
    pub(super) fn state(&self, id: InferVarId) -> &VariableState {
        match id.index().checked_sub(self.tables.bases.variables) {
            Some(index) => &self.tables.layers[index].state,
            None => match self.tables.overlays.get(&id.index()) {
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
        let index = id.index() - self.ctx.first_variable;
        let waiting = matches!(
            self.tables.dirty.borrow()[index].settle,
            Settle::Waiting(blocker) if solved != Some(blocker)
        );
        let due = !waiting || released();
        let mark = &mut self.tables.dirty.borrow_mut()[index];
        mark.assign = true;
        if due {
            mark.settle = Settle::Due;
        }
    }

    /// Clear a variable's mark for assignment, returning whether it was marked
    pub(super) fn clean(&self, id: InferVarId) -> bool {
        let mark = &mut self.tables.dirty.borrow_mut()[id.index() - self.ctx.first_variable];
        std::mem::take(&mut mark.assign)
    }

    /// Whether a default for a variable may now be found: its bounds may have
    /// changed since one last failed, and it doesn't wait on a variable that's
    /// still unsolved (see [`Self::settled`])
    pub(super) fn unsettled(&self, id: InferVarId) -> bool {
        self.tables.dirty.borrow()[id.index() - self.ctx.first_variable].settle == Settle::Due
    }

    /// Record that no default was found for a variable as its bounds are. With
    /// a `blocker`, an unsolved variable its lower bounds hold, none is found
    /// until that one is solved, whatever else its bounds gain.
    pub(super) fn settled(&self, id: InferVarId, blocker: Option<InferVarId>) {
        self.tables.dirty.borrow_mut()[id.index() - self.ctx.first_variable].settle = match blocker
        {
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

    /// Collect all members of one append-only set on `id` across its layers
    fn variable_members<T: Copy + Eq + Hash>(
        &self,
        id: InferVarId,
        field: fn(&VariableLayer) -> &Members<T>,
    ) -> Vec<T> {
        let mut found = Vec::new();
        self.variable_layers(id, &mut |layer| found.extend(field(layer).iter().copied()));
        found
    }

    /// Insert `member` into one append-only set on `id` if no layer already has it
    fn add_variable_member<T: Copy + Eq + Hash>(
        &self,
        id: InferVarId,
        field: fn(&VariableLayer) -> &Members<T>,
        member: T,
    ) {
        let mut known = false;
        self.variable_layers(id, &mut |layer| known |= field(layer).contains(&member));
        if !known {
            field(self.layer_mut(id)).insert(member);
        }
    }

    /// The obligations that supported a variable's assignment
    pub(super) fn support(&self, id: InferVarId) -> Vec<ObligationId> {
        self.variable_members(id, |layer| &layer.support)
    }

    pub(super) fn add_support(&self, id: InferVarId, source: ObligationId) {
        self.add_variable_member(id, |layer| &layer.support, source);
    }

    /// The obligations a variable's assignment wakes
    pub(super) fn subscribers(&self, id: InferVarId) -> Vec<ObligationId> {
        self.variable_members(id, |layer| &layer.subscribers)
    }

    pub(super) fn add_subscriber(&self, id: InferVarId, obligation: ObligationId) {
        self.add_variable_member(id, |layer| &layer.subscribers, obligation);
    }

    /// The variables whose bounds hold a variable, which its assignment marks
    /// (see [`Self::dirty`])
    pub(super) fn watchers(&self, id: InferVarId) -> Vec<InferVarId> {
        self.variable_members(id, |layer| &layer.watchers)
    }

    pub(super) fn add_watcher(&self, id: InferVarId, watcher: InferVarId) {
        self.add_variable_member(id, |layer| &layer.watchers, watcher);
    }

    /// How many obligations it sees
    pub(super) fn obligation_count(&self) -> usize {
        self.tables.bases.obligations + self.tables.relations.len()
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
            lenient: self.ctx.lenient,
        }
    }

    fn judged(&self, id: ObligationId) -> (Relation, Route) {
        match id.index().checked_sub(self.tables.bases.obligations) {
            Some(index) => self.tables.relations[index],
            None => self.enclosing().judged(id),
        }
    }

    /// The obligation judging a relation, reached guarded or not, if it's
    /// interned
    pub(super) fn interned(&self, key: &(Relation, Route)) -> Option<ObligationId> {
        self.tables
            .obligation_index
            .get(key)
            .copied()
            .or_else(|| self.open_parent()?.interned(key))
    }

    /// Intern a new obligation
    pub(super) fn push_obligation(&self, key: (Relation, Route)) -> ObligationId {
        self.writable();
        let id = ObligationId::new(self.obligation_count());
        self.tables.relations.push(key);
        self.tables.obligations.push(ObligationLayer {
            state: Cell::new(State::Pending),
            queued: Cell::new(false),
            active: RefCell::new(Vec::new()),
            dependencies: MonoVec::new(),
            edges: OnceCell::new(),
            parents: MonoVec::new(),
        });
        self.tables.obligation_index.try_insert(key, id).unwrap();
        id
    }

    /// The layer holding an obligation's processing as this solver sees it
    pub(super) fn progress(&self, id: ObligationId) -> &ObligationLayer {
        match id.index().checked_sub(self.tables.bases.obligations) {
            Some(index) => &self.tables.obligations[index],
            None => match self.tables.obligation_overlays.get(&id.index()) {
                Some(layer) => layer,
                None => self.enclosing().progress(id),
            },
        }
    }

    /// The layer this solver records an obligation's processing in, starting
    /// from its parent's
    pub(super) fn progress_mut(&self, id: ObligationId) -> &ObligationLayer {
        self.writable();
        match id.index().checked_sub(self.tables.bases.obligations) {
            Some(index) => &self.tables.obligations[index],
            None => self
                .tables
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
        match id.index().checked_sub(self.tables.bases.obligations) {
            Some(index) => visit(&self.tables.obligations[index]),
            None => {
                self.enclosing().obligation_layers(id, visit);
                if let Some(layer) = self.tables.obligation_overlays.get(&id.index()) {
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
        let mut found: Vec<ObligationId> = self.tables.flagged.iter().copied().collect();
        let mut solver = self;
        while let Some(parent) = solver.open_parent() {
            found.extend(parent.tables.flagged.iter().copied());
            solver = parent;
        }
        found
    }

    /// How many environments it sees
    fn environment_count(&self) -> usize {
        self.tables.bases.environments + self.tables.environments.len()
    }

    /// Whether an environment exists
    pub(super) fn has_environment(&self, id: EnvironmentId) -> bool {
        id.index() < self.environment_count()
    }

    /// A substitution frame
    pub(super) fn frame(&self, id: EnvironmentId) -> &Environment {
        match id.index().checked_sub(self.tables.bases.environments) {
            Some(index) => self
                .tables
                .environments
                .get_by_index(index)
                .expect("an environment of this solver"),
            None => self.outer().frame(id),
        }
    }

    /// A substitution frame's ID, if it's interned
    fn find_frame(&self, environment: &Environment) -> Option<EnvironmentId> {
        self.tables
            .environments
            .get(environment)
            .map(|id| EnvironmentId::new(self.tables.bases.environments + id.index()))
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
            self.tables.bases.environments + self.tables.environments.id_owned(environment).index(),
        )
    }

    /// How many skolems it sees
    pub(super) fn skolem_count(&self) -> usize {
        self.tables.bases.skolems + self.tables.skolems.len()
    }

    pub(super) fn skolem(&self, id: SkolemId) -> &Skolem {
        match id.index().checked_sub(self.tables.bases.skolems) {
            Some(index) => &self.tables.skolems[index],
            None => self.enclosing().skolem(id),
        }
    }

    pub(super) fn push_skolem(&self, skolem: Skolem) -> SkolemId {
        self.writable();
        let id = SkolemId::new(self.skolem_count());
        self.tables.skolems.push(skolem);
        id
    }

    /// How many skolemization scopes it sees
    fn scope_count(&self) -> usize {
        self.tables.bases.scopes + self.tables.scopes.len()
    }

    /// A skolemization's extent. A closed solver sees its parent's, which
    /// include the root scope.
    pub(super) fn extent(&self, id: ScopeId) -> &Scope {
        match id.index().checked_sub(self.tables.bases.scopes) {
            Some(index) => &self.tables.scopes[index],
            None => self.outer().extent(id),
        }
    }

    pub(super) fn push_scope(&self, scope: Scope) -> ScopeId {
        self.writable();
        let id = ScopeId::new(self.scope_count());
        self.tables.scopes.push(scope);
        id
    }

    /// Look up a `Copy` value in one of the open-parent memo tables
    fn open_memo<K: Hash + Eq, V: Copy>(
        &self,
        map: fn(&Memos) -> &RefCell<FxHashMap<K, V>>,
        key: &K,
    ) -> Option<V> {
        map(&self.memos)
            .borrow()
            .get(key)
            .copied()
            .or_else(|| self.open_parent()?.open_memo(map, key))
    }

    /// The environment an obligation's instantiation created, if it has one
    pub(super) fn instantiation_of(&self, obligation: ObligationId) -> Option<EnvironmentId> {
        self.open_memo(|m| &m.instantiations, &obligation)
    }

    pub(super) fn record_instantiation(
        &self,
        obligation: ObligationId,
        environment: EnvironmentId,
    ) {
        self.writable();
        self.memos
            .instantiations
            .borrow_mut()
            .insert(obligation, environment);
    }

    /// The environment of skolems an obligation's skolemization created, if it
    /// has one
    pub(super) fn skolemization_of(&self, obligation: ObligationId) -> Option<EnvironmentId> {
        self.open_memo(|m| &m.skolemizations, &obligation)
    }

    pub(super) fn record_skolemization(
        &self,
        obligation: ObligationId,
        environment: EnvironmentId,
    ) {
        self.writable();
        self.memos
            .skolemizations
            .borrow_mut()
            .insert(obligation, environment);
    }

    /// What an obligation's inversion of a mapping in `lanes` created, if it
    /// has one
    pub(super) fn inversion_of(&self, obligation: ObligationId, lanes: Rest) -> Option<Inversion> {
        self.open_memo(|m| &m.inversions, &(obligation, lanes))
    }

    pub(super) fn record_inversion(
        &self,
        obligation: ObligationId,
        lanes: Rest,
        packs: PackItems,
        inversion: Inversion,
    ) {
        self.writable();
        self.memos
            .inversions
            .borrow_mut()
            .insert((obligation, lanes), inversion);
        self.memos
            .pack_items
            .borrow_mut()
            .entry(packs)
            .or_insert(inversion.variables);
    }

    /// The remainder variable an obligation's split created, if it has one
    pub(super) fn split_of(&self, obligation: ObligationId) -> Option<Term> {
        self.open_memo(|m| &m.splits, &obligation)
    }

    pub(super) fn record_split(&self, obligation: ObligationId, remainder: Term) {
        self.writable();
        self.memos.splits.borrow_mut().insert(obligation, remainder);
    }

    /// The item variables an inversion over the same packs created, if one has
    pub(super) fn pack_items_of(&self, key: &PackItems) -> Option<EnvironmentId> {
        self.open_memo(|m| &m.pack_items, key)
    }

    /// What trials judge in place of `term`, if anything (see [`Solver::blind`])
    pub(super) fn blinded(&self, term: Term) -> Option<Term> {
        self.open_memo(|m| &m.blinded, &term)
    }

    /// What one of the caches of what the solver's assumptions imply holds for
    /// `key`. A solver nested in another makes its assumptions until it makes
    /// its own, and sees its caches until then.
    pub(super) fn cached<K: Hash + Eq, V: Clone>(
        &self,
        cache: fn(&AssumptionCaches) -> &RefCell<FxHashMap<K, V>>,
        key: &K,
    ) -> Option<V> {
        if let Some(value) = cache(&self.caches).borrow().get(key) {
            return Some(value.clone());
        }
        if !self.ctx.inherits {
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
        if let Some(record) = self.memos.alternatives.borrow().get(&obligation) {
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
        self.memos
            .alternatives
            .borrow_mut()
            .insert(obligation, record);
    }

    /// The record of a judgment's alternatives, to change, starting from its
    /// parent's
    pub(super) fn alternative_record_mut(
        &self,
        obligation: ObligationId,
    ) -> RefMut<'_, Alternatives> {
        self.writable();
        RefMut::map(self.memos.alternatives.borrow_mut(), |records| {
            records.entry(obligation).or_insert_with(|| {
                self.enclosing()
                    .alternative_record(obligation, Alternatives::clone)
                    .expect("a judgment with alternatives")
            })
        })
    }

    /// The judgments from `from` on that have alternatives
    pub(super) fn alternative_ids(&self, from: usize) -> Vec<ObligationId> {
        let records = self.memos.alternatives.borrow();
        let mut ids: Vec<ObligationId> = records
            .keys()
            .copied()
            .filter(|id| id.index() >= from)
            .collect();
        if from < self.tables.bases.obligations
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
}

/// What a fork records, taken from it by [`Solver::commit`] for its parent to
/// absorb (see [`Solver::absorb`])
pub(crate) struct Delta {
    tables: Tables,
    memos: Memos,
    /// The caches of what its assumptions imply, if they're its parent's
    caches: Option<AssumptionCaches>,
}

impl<'db> Solver<'db> {
    /// What this fork records, for its parent to absorb (see
    /// [`Solver::absorb`]). It ends the fork, so its parent can change again.
    pub(crate) fn commit(self) -> Delta {
        let Solver {
            tables,
            memos,
            caches,
            ctx,
            parent,
            ..
        } = self;
        let parent = parent.expect("a fork to commit");
        assert_eq!(parent.nesting, Nesting::Fork, "only a fork commits");
        drop(parent);
        Delta {
            tables,
            memos,
            caches: ctx.inherits.then_some(caches),
        }
    }

    /// Take over what a fork of this one recorded, as if this one had done it:
    /// its entries keep their IDs, and its changes to this one's entries apply
    /// here. Nothing may have changed this one since the fork. Its constraints
    /// follow this one's, so [`Solver::solve`] gives their outcomes after this
    /// one's, though the IDs the fork gave them count from its own first.
    pub(crate) fn absorb(&mut self, delta: Delta) {
        let Delta {
            tables:
                Tables {
                    bases,
                    environments,
                    mut variables,
                    mut layers,
                    overlays,
                    dirty,
                    mut skolems,
                    mut scopes,
                    mut relations,
                    mut obligations,
                    obligation_overlays,
                    obligation_index: _,
                    queue,
                    roots,
                    mut flagged,
                    generation,
                },
            memos,
            caches,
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
            let id = self.tables.environments.id_owned(environment.clone());
            debug_assert_eq!(
                self.tables.bases.environments + id.index(),
                bases.environments + index
            );
        }
        for (variable, layer) in variables.drain().zip(layers.drain()) {
            self.tables.variables.push(variable);
            self.tables.layers.push(layer);
        }
        // An open fork's marks start from this one's
        *self.tables.dirty.get_mut() = dirty.into_inner();
        for skolem in skolems.drain() {
            self.tables.skolems.push(skolem);
        }
        for scope in scopes.drain() {
            self.tables.scopes.push(scope);
        }
        for (key, layer) in relations.drain().zip(obligations.drain()) {
            let id = ObligationId::new(self.obligation_count());
            self.tables.relations.push(key);
            self.tables.obligations.push(layer);
            self.tables.obligation_index.try_insert(key, id).unwrap();
        }
        // An open fork's queue starts from this one's
        self.tables.queue = queue;
        self.tables.roots.extend(roots);
        for id in flagged.drain() {
            self.tables.flagged.push(id);
        }
        self.memos.extend(memos);
        if let Some(caches) = caches {
            self.caches.extend(caches);
        }
        self.tables.generation.set(generation.get());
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
        id.index() >= self.tables.bases.variables
    }
}
