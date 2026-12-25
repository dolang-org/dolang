//! A deliberately incomplete subtype engine over a sealed declaration database.
//!
//! Views capture immutable substitution environments. Append-only bounds constrain
//! inference variables; separate assignments commit fully resolved solutions,
//! either forced or defaulted at the caller's request. Assignments wake dependent
//! judgments without rewriting stored terms.
//!
//! Subtype judgments assume well-formed inputs. Callers must establish generic
//! argument bounds and validate declaration bodies and supertypes under their
//! binder assumptions. Nested declarations have their captured binders lambda-lifted
//! and are closed outside their own binder groups. Exposure performs substitution
//! without rechecking bounds or scanning declarations for free references.
//!
//! A declaration is checked by assuming it: its binders become rigids, whose bounds
//! are the only binder bounds taken as facts. Those include the bounds its item
//! projections imply (see [`Database::implied_bounds`]), which instantiation
//! establishes as it does declared ones. Any other declaration's rigid has
//! escaped its check.
//!
//! # Terms
//!
//! A term is an inference variable or a [`TypeView`]: a canonical type with an
//! interned environment, a chain of frames each substituting one binder group.
//! A substitution keeps its own environment, so open arguments and nested
//! quantifiers need neither inference IDs in canonical types nor eager
//! rebuilding. Resolving a free reference switches to its replacement's
//! environment. Exposing a declaration resets to its empty defining
//! environment, and instantiating it extends that with the arguments. No
//! solver ID ever enters the canonical database: [`Solver::reify`] rebuilds a
//! fully resolved view, and an unsolved variable leaves a residual.
//!
//! # Quantifiers and scopes
//!
//! A quantifier on the left is instantiated: each binder gets a fresh variable,
//! bounded by its binder's bound, recorded per obligation so reprocessing makes
//! no new ones. A quantifier on the right is skolemized: its body must hold for
//! every choice, so it must hold for fresh skolems, which never leave the
//! solver. Each skolemization opens a scope inside the obligation's innermost
//! one. A variable sees only the skolems of its own scope and those around it.
//! An escaping lower bound that is a whole skolem is promoted to the skolem's
//! bound, and any other escaping bound leaves its judgment residual. A
//! solution holding skolems is chosen only by identity, never joined or
//! probed. At quiescence the solver settles its scopes' variables itself,
//! innermost first; the root scope's are left to the caller unless the solver
//! is closed. A quantified type on the right of a variable or a class instance
//! is residual, since that would need impredicative instantiation.
//!
//! # Fixed point and commitment
//!
//! Obligations are interned by their operands and environments, and can be
//! reduced again. Each has a replaceable current reduction and subscribes to
//! the variables it mentions, which queue it when they're assigned. Reduction
//! and candidate evaluation alternate until neither has work. Adding a
//! constraint resumes the fixed point, and an unchanged solve does nothing.
//!
//! A variable is assigned in one of two ways:
//!
//! - **Forced**: the join of its reifiable lower bounds, `C`, is admitted by
//!   every reifiable upper bound and proved below one of them, so the bounds
//!   force `C`. A bound holding the dynamic type admits `C` but never forces
//!   it, since consistency isn't antisymmetric. So forcing never assigns
//!   `Unknown`.
//! - **Defaulted**, at the caller's request ([`Solver::default`]): the join of
//!   its lower bounds once they are all solved. `Unknown` among them makes it
//!   `Unknown`. A type variable with no lower bound is never defaulted. A
//!   default decays fresh literals unless that would break a bound. Rules
//!   decay only where a literal would lock in ([`Solver::locked`]), and
//!   [`Solver::raised`] helps a caller choose what to default.
//!
//! Defaulted assignments are marked, so a contradiction through one is
//! reported as an inference choice. An occurs check labels judgments that
//! wait on a variable whose candidate would contain itself.
//!
//! # Outcomes and reporting
//!
//! Each root is proven, contradicted or residual; quiescence alone proves
//! nothing. A work budget covers the solver's lifetime, forks and probes
//! included, and exhausting it ([`Residual::Exhausted`]) leaves everything
//! pending undecided. A structural limit ([`Residual::Limit`]) leaves only the
//! judgment that reached it undecided.
//!
//! A root carries origins for its actual and expected sides, and obligations
//! keep historical labeled edges, so a contradiction is explained along a path
//! to every root it reaches. A path without an assignment edge is preferred. A
//! contravariant step swaps which side is which. A root made by
//! [`Solver::expect`] bounds what a rule's result is expected to be, and a
//! contradiction derived from it ([`Solver::derived`]) is left to whatever set
//! the expectation, which reads the result apart from it
//! ([`Solver::reify_apart`]).

use std::{
    cell::{Cell, OnceCell},
    ops::ControlFlow::{self, Break, Continue},
    rc::Rc,
    sync::Arc,
};

use dolang_util::{alias, mono::MonoVec, sort::SortDyn};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::typeck::settings::{Settings, Unions};

use super::types::{
    Argument, Binder, Binding, BoundRef, Database, DeclId, DeclKind, Element, FieldAccess,
    Function, Intrinsic, Kind, Literal, Mapping, Multiplicity, Promotion, Rest, Restriction,
    SchemaItem, SymbolId, Type, TypeId, UnionMember, Variance,
};

use nest::{AssumptionCaches, Context, Memos, Scratch, Tables};
use types::{
    Abstract, Bases, Carry, DEPTH, DefaultOptions, Environment, GenericMember, Head, Inversion,
    Link, Members, MetaForm, MroWalk, Nominal, ObligationLayer, PackItems, Reification, Root,
    Route, Scope, Skolem, State, Variable, VariableFlags, VariableLayer, VariableRole,
    VariableState, Visited, Walk,
};
pub(crate) use types::{
    Bounds, Call, CallArgument, Conformance, ConstraintId, Contradicted, Contradiction, Dependency,
    Diagnostic, EnvironmentId, Fill, InferVarId, Issue, Node, ObligationId, Origin, OriginKind,
    Outcome, Partner, Provenance, Reach, Relation, Residual, ResidualClass, ScopeId, Site,
    SkolemId, Status, Step, Supertypes, Term, TypeView,
};

/// All solver IDs are local to this solver and those nested in it, just as type
/// IDs are database-local. A solver nested in another sees its parent's tables
/// and records its own changes, so nothing solved on it reaches the parent (see
/// [`Solver::trial`]).
pub(crate) struct Solver<'db> {
    db: &'db Database,
    /// The work budget, shared with the solvers nested in this one
    gas: &'db Gas,
    tables: Tables,
    memos: Memos,
    caches: AssumptionCaches,
    scratch: Scratch,
    ctx: Context<'db>,
    /// The solver this one is nested in, if any (#900)
    parent: Option<Parent<'db>>,
    /// Whether a solver nested in this one is live, which nothing may change
    /// this one under
    child: Cell<bool>,
}

/// `Solver` is covariant in its database lifetime, which nested solvers that
/// borrow their parent rely on (#900)
fn _covariant<'a, 'b: 'a>(solver: Solver<'b>) -> Solver<'a> {
    solver
}

/// Trace under `typeck.solver`, indented by how deeply the solver is nested
macro_rules! trace {
    ($solver:expr, $($arg:tt)*) => {
        dolang_util::debug_eprintln!(
            topic: "typeck.solver",
            "{:indent$}{}",
            "",
            format_args!($($arg)*),
            indent = 2 * $solver.ctx.indent
        )
    };
}

impl<'db> Solver<'db> {
    /// A solver whose work is charged to `gas`
    pub(crate) fn new(db: &'db Database, gas: &'db Gas) -> Self {
        Self::with_depth(db, gas, DEPTH)
    }

    /// [`Self::new`], skipping explanations for rejected alternatives whose
    /// rejections won't be read
    pub(crate) fn quiet(db: &'db Database, gas: &'db Gas) -> Self {
        Self::build(db, gas, DEPTH, false)
    }

    /// [`Self::new`], with traversals recursing at most `depth` deep
    pub(crate) fn with_depth(db: &'db Database, gas: &'db Gas, depth: usize) -> Self {
        Self::build(db, gas, depth, true)
    }

    fn build(db: &'db Database, gas: &'db Gas, depth: usize, explain_rejections: bool) -> Self {
        assert!(db.is_sealed(), "solver requires a sealed database");
        Self {
            db,
            gas,
            tables: Tables::root(),
            memos: Memos::default(),
            caches: AssumptionCaches::default(),
            scratch: Scratch::default(),
            ctx: Context::root(depth, explain_rejections),
            parent: None,
            child: Cell::new(false),
        }
    }

    /// Render types in traces with `names` in `style`, if `typeck.solver` is traced
    #[cfg(feature = "debug")]
    pub(crate) fn named(
        &mut self,
        names: &'db dyn super::types::Names,
        style: super::types::Style,
    ) {
        if dolang_util::debug_enabled!("typeck.solver") {
            self.ctx.names = Some((names, style));
        }
    }

    /// A term for a trace: its type, if it reifies, and otherwise its type with
    /// its environment's group, `?n` for an unsolved variable, or `!n` for a skolem
    #[cfg(feature = "debug")]
    fn render(&self, term: Term) -> String {
        match term {
            Term::Infer(id) => match self.assignment(id) {
                Some(assigned) => self.render(assigned),
                None => format!("?{}", id.0),
            },
            Term::Skolem(id) => format!("!{}", id.0),
            Term::View(view) => {
                let Some((names, style)) = self.ctx.names else {
                    return format!("{view:?}");
                };
                // Rendering mustn't spend the work it limits
                let reified = self.gas.refunded(|| self.reify(term));
                if let Ok(ty) = reified {
                    return self.db.render(ty, names, style);
                }
                let group = self.frame(view.environment).group.clone();
                let group: Vec<String> = group.into_iter().map(|term| self.render(term)).collect();
                let ty = self.db.render(view.ty, names, style);
                format!("{ty} with [{}]", group.join(", "))
            }
        }
    }

    /// A relation for a trace: `actual <: expected`, or a call as
    /// `callee(arguments) -> result`
    #[cfg(feature = "debug")]
    fn render_relation(&self, relation: Relation) -> String {
        match relation {
            Relation::Subtype {
                actual, expected, ..
            } => format!("{} <: {}", self.render(actual), self.render(expected)),
            Relation::Call(call) => {
                let channel = |sigil, term: Option<Term>| {
                    term.map(|term| format!(" {sigil}{}", self.render(term)))
                        .unwrap_or_default()
                };
                format!(
                    "{}({}){}{} -> {}",
                    self.render(call.callee),
                    self.render(call.arguments),
                    channel('<', call.input),
                    channel('>', call.output),
                    self.render(call.result)
                )
            }
            Relation::Empty(schema) => format!("{{}} <: {}", self.render(schema)),
            Relation::Assigned(id) => format!("assignment of {}", self.render(Term::Infer(id))),
            Relation::Case {
                actual,
                expected,
                index,
                ..
            } => format!(
                "{} <: case {index} of {}",
                self.render(actual),
                self.render(expected)
            ),
        }
    }

    /// Declare that no caller will default the root scope's variables, as in a
    /// judgment between two declarations' types. Solving then settles them after
    /// every skolem scope's, as it settles those.
    pub(crate) fn close(&mut self) {
        self.ctx.closed = true;
    }

    /// Check `decl`: its rigids' bounds become assumptions. The rigids of any other
    /// declaration have escaped their own check.
    pub(crate) fn assume(&mut self, decl: DeclId) {
        self.ctx.scope.insert(decl);
        // A rigid of `decl` no longer escapes
        self.scratch.reified.get_mut().clear();
        self.ctx.inherits = false;
        self.ctx.verdicts = None;
        self.caches.clear_members();
    }

    /// Assume `decl` with its group checked as `rigids`, as a body is: a binder
    /// lifted from an enclosing declaration is that declaration's rigid, so its
    /// own binders' bounds refer to the rigids its body sees
    pub(crate) fn assume_group(&mut self, decl: DeclId, rigids: impl Into<Arc<[TypeId]>>) {
        self.assume(decl);
        self.ctx.groups.insert(decl, rigids.into());
        self.caches.rigid_bounds.get_mut().clear();
    }

    /// Check the assumed declarations as a unit with `settings` would. Without
    /// sound bodies, an omitted channel's rigid is bounded by `Unknown`, so the
    /// body's use of it is dynamic.
    pub(crate) fn under(&mut self, settings: &'db Settings) {
        self.ctx.settings = settings;
        self.ctx.lenient = settings.unions() == Unions::Any;
        if !settings.sound_bodies() {
            self.ctx.inherits = false;
            self.ctx.verdicts = None;
            self.caches.rigid_bounds.get_mut().clear();
        }
    }

    /// Judge the roots constrained from here on strictly, whatever the
    /// settings: a union on the actual side must fit with every member
    pub(crate) fn strictly(&mut self) {
        self.ctx.lenient = false;
    }

    /// How the checked unit is checked (see [`Self::under`])
    pub(crate) fn settings(&self) -> &'db Settings {
        self.ctx.settings
    }

    /// Share the verdicts of the probes it and the solvers nested in it make
    /// with no probe around them, through `verdicts`, and use those already
    /// there. They hold only while it makes its current assumptions, so
    /// assuming more stops it sharing them.
    pub(crate) fn share(&mut self, verdicts: &'db Verdicts) {
        self.ctx.verdicts = Some(verdicts);
    }

    /// A solver nested in this one, whose work is charged to `gas`. Nothing
    /// solved on it reaches this one.
    pub(crate) fn fork<'a>(&'a self, gas: &'a Gas) -> Solver<'a> {
        self.child(Nesting::Fork, gas)
    }

    /// A closed solver for a side query about `class`, its rigids assumed,
    /// spending this one's budget
    pub(super) fn side_query(&self, class: DeclId) -> Solver<'_> {
        let mut solver = self.child(Nesting::Side, self.gas);
        solver.ctx.depth = DEPTH;
        solver.assume(class);
        solver
    }

    /// Assume `decl`, and return an environment that interprets its group as its
    /// rigids. Its type, supertypes and members viewed there are what is checked.
    pub(crate) fn rigid_environment(&mut self, decl: DeclId) -> EnvironmentId {
        self.assume(decl);
        let group = self
            .db
            .rigids(decl)
            .into_iter()
            .map(|ty| self.closed(ty))
            .collect();
        self.intern_environment(self.empty_environment(), group)
    }

    /// An environment inside `parent` that interprets the group of `quantified`, a
    /// quantified type viewed there, as skolems bounded by its binders' bounds:
    /// what a type written in its function is checked under. A type that isn't
    /// quantified opens no group.
    pub(crate) fn skolem_environment(
        &mut self,
        parent: EnvironmentId,
        quantified: TypeId,
    ) -> EnvironmentId {
        let Type::Quantified { binders, .. } = self.db.ty(quantified) else {
            return parent;
        };
        let view = TypeView {
            ty: quantified,
            environment: parent,
        };
        let scope = self.enter(self.scope(&[Term::View(view)]).unwrap_or(ScopeId::new(0)));
        self.skolemize(view, binders, scope)
    }

    pub(crate) fn empty_environment(&self) -> EnvironmentId {
        EnvironmentId::new(0)
    }

    pub(crate) fn environment(&mut self, parent: EnvironmentId, group: Vec<Term>) -> EnvironmentId {
        self.intern_environment(parent, group)
    }

    /// Intern a substitution frame; an empty group introduces no binder depth.
    fn intern_environment(&self, parent: EnvironmentId, group: Vec<Term>) -> EnvironmentId {
        assert!(self.has_environment(parent));
        for &term in &group {
            self.kind(term);
        }
        if group.is_empty() {
            return parent;
        }
        self.intern_frame(Environment { parent, group })
    }

    pub(crate) fn view(&self, ty: TypeId, environment: EnvironmentId) -> Term {
        self.db.ty(ty);
        assert!(self.has_environment(environment));
        Term::View(TypeView { ty, environment })
    }

    pub(crate) fn closed(&self, ty: TypeId) -> Term {
        self.view(ty, self.empty_environment())
    }

    /// The schema of items passed as arguments are
    pub(crate) fn arguments_schema(&self, args: &[(Multiplicity, CallArgument)]) -> Term {
        let mut group = Vec::new();
        let schema = self.arguments(args, &mut group);
        let environment = self.intern_environment(self.empty_environment(), group);
        self.view(schema, environment)
    }

    /// Arguments' schema, with a hole in `group` for each term
    fn arguments(&self, args: &[(Multiplicity, CallArgument)], group: &mut Vec<Term>) -> TypeId {
        let mut slot = |term: Term, kind| hole(self.db, group, term, kind);
        let items: Vec<_> = args
            .iter()
            .map(|&(multiplicity, arg)| SchemaItem {
                multiplicity,
                element: match arg {
                    CallArgument::Positional(term) => Element::Positional(slot(term, Kind::Type)),
                    CallArgument::Keyword(name, term) => Element::Keyed {
                        key: self.db.intern(Type::Literal(Literal::Sym(name))),
                        value: slot(term, Kind::Type),
                    },
                    CallArgument::Pair(key, value) => Element::Keyed {
                        key: slot(key, Kind::Type),
                        value: slot(value, Kind::Type),
                    },
                    CallArgument::Spread(term) => Element::Include(slot(term, Kind::Schema)),
                },
            })
            .collect();
        self.db.intern(Type::Schema(items.into()))
    }

    /// Whether the work budget has run out
    pub(crate) fn exhausted(&self) -> bool {
        self.gas.is_exhausted()
    }

    fn subscribe(&self, obligation: ObligationId) -> Result<(), Residual> {
        let mut leaves = FxHashSet::default();
        match self.relation(obligation) {
            Relation::Subtype {
                actual, expected, ..
            }
            | Relation::Case {
                actual, expected, ..
            } => {
                self.leaves(actual, 0, 0, &mut leaves)?;
                self.leaves(expected, 0, 0, &mut leaves)?;
            }
            // A call waits only on its callee: what it derives waits on the rest
            Relation::Call(call) => self.leaves(call.callee, 0, 0, &mut leaves)?,
            Relation::Empty(schema) => self.leaves(schema, 0, 0, &mut leaves)?,
            Relation::Assigned(_) => {}
        }
        for leaf in leaves {
            let Term::Infer(variable) = leaf else {
                continue;
            };
            self.add_subscriber(variable, obligation);
            if self.assignment(variable).is_some() {
                let hub = self.assignment_hub(variable);
                self.link(hub, obligation, Step::Assignment, None);
            }
        }
        Ok(())
    }

    fn schedule(&self, id: ObligationId) {
        if !self.progress_mut(id).queued.replace(true) {
            self.tables.queue.push(id);
        }
    }

    /// A closed solver nested in this one, with its scope, spending its budget
    fn nested(&self, nesting: Nesting) -> Result<Solver<'_>, Residual> {
        self.spend()?;
        if self.ctx.depth <= 1 {
            return Err(Residual::Limit);
        }
        let mut nested = self.child(nesting, self.gas);
        nested.ctx.depth = self.ctx.depth - 1;
        Ok(nested)
    }

    /// Closed proof queries cannot create inference bounds or leak alternative
    /// edges. The answer is a query's (see [`Nesting::Probe`]). Only its status
    /// is wanted, so a probe stops at the first contradiction (see
    /// [`Self::quiesce_until`]).
    fn probe(&self, actual: TypeId, expected: TypeId) -> Result<Status, Residual> {
        Ok(self.probe_cycle(actual, expected, None)?.0)
    }

    /// Whether `actual <: expected` holds, for a caller that needs only the
    /// status: a probe, so it stops at the first contradiction. A judgment that
    /// runs out of budget is unresolved, as a solve reports it.
    pub(crate) fn holds(&self, actual: TypeId, expected: TypeId) -> Status {
        self.probe(actual, expected).unwrap_or(Status::Unresolved)
    }

    /// [`Self::probe`], as a premise of `from` if given, and whether an
    /// unresolved result rests on a cycle: a probe of a judgment an enclosing
    /// probe is proving that it may not assume (see [`Self::revisit`]), or a
    /// nested [`Residual::Recursive`] or [`Residual::Cycle`]. Such a cycle is
    /// left unresolved rather than unfolded until the work budget runs out.
    fn probe_cycle(
        &self,
        actual: TypeId,
        expected: TypeId,
        from: Option<ObligationId>,
    ) -> Result<(Status, bool), Residual> {
        let premise = from.map(|obligation| self.guarded(obligation));
        match self.revisit(actual, expected, premise) {
            Revisit::Fresh => {}
            Revisit::Cycle => {
                trace!(self, "probe revisits an enclosing judgment");
                return Ok((Status::Unresolved, true));
            }
            Revisit::Assumed => {
                trace!(self, "probe assumes an enclosing judgment");
                return Ok((Status::Proven, false));
            }
        }
        if let Some(status) = self.ctx.verdicts.and_then(|v| v.get(actual, expected)) {
            trace!(self, "probe answered from the cache");
            return Ok((status, false));
        }
        let (status, cycle) = self.prove(actual, expected, premise)?;
        // A probe nested in another may assume or revisit the judgments of
        // those around it (see [`Self::revisit`]), so only an outermost one's
        // verdict holds elsewhere
        if let Some(verdicts) = self.ctx.verdicts
            && !self.ctx.tracks
            && status != Status::Unresolved
        {
            verdicts.insert(actual, expected, status);
        }
        Ok((status, cycle))
    }

    /// Solve a probe of `actual <: expected` on a nested solver (see
    /// [`Self::probe_cycle`])
    fn prove(
        &self,
        actual: TypeId,
        expected: TypeId,
        premise: Option<bool>,
    ) -> Result<(Status, bool), Residual> {
        let mut proof = self.nested(Nesting::Probe {
            actual,
            expected,
            premise,
        })?;
        proof.constrain(
            proof.closed(actual),
            proof.closed(expected),
            Provenance::probe(),
        );
        if proof.quiesce_until(true).is_some() && !self.gas.is_exhausted() {
            return Ok((Status::Contradicted, false));
        }
        let result = proof.report().remove(0);
        if self.gas.is_exhausted() {
            return Err(Residual::Exhausted);
        }
        if result
            .diagnostics
            .iter()
            .any(|d| d.issue == Residual::Limit.into())
        {
            return Err(Residual::Limit);
        }
        let cycle = result.status == Status::Unresolved
            && result.diagnostics.iter().any(|d| {
                matches!(
                    d.issue,
                    Issue::Residual(Residual::Recursive | Residual::Cycle)
                )
            });
        Ok((result.status, cycle))
    }

    /// The obligation a constraint judges. Unlike the constraint's ID, it
    /// keeps its ID when a fork is absorbed.
    pub(crate) fn obligation(&self, id: ConstraintId) -> ObligationId {
        self.tables.roots[id.index()].obligation
    }

    /// Check the term IDs and return their kind
    fn kind(&self, term: Term) -> Kind {
        match term {
            Term::Infer(id) => self.variable(id).kind,
            Term::Skolem(id) => self.skolem(id).kind,
            Term::View(view) => {
                assert!(self.has_environment(view.environment));
                self.db.kind(view.ty)
            }
        }
    }

    /// Register a diagnostic root and enqueue its relation, sharing any existing obligation.
    pub(crate) fn constrain(
        &mut self,
        actual: Term,
        expected: Term,
        provenance: Provenance,
    ) -> ConstraintId {
        assert_eq!(
            self.kind(actual),
            self.kind(expected),
            "constraint kind mismatch"
        );
        trace!(
            self,
            "#{}: {} <: {}",
            self.tables.roots.len(),
            self.render(actual),
            self.render(expected)
        );
        let relation = Relation::Subtype {
            actual,
            expected,
            fill: Fill::Arguments,
        };
        let obligation = self.enqueue(relation, self.root_route());
        self.root(obligation, provenance)
    }

    /// Register a diagnostic root bounding what a rule's result is expected to
    /// be, as [`Self::constrain`] does. What derives from it alone doesn't
    /// reject an alternative, so what's expected of a result doesn't choose
    /// how it's made (see [`Self::expected`]).
    pub(crate) fn expect(
        &mut self,
        actual: Term,
        expected: Term,
        provenance: Provenance,
    ) -> ConstraintId {
        let id = self.constrain(actual, expected, provenance);
        self.tables.roots[id.index()].expectation = true;
        id
    }

    /// [`Self::constrain`], as the bound an argument held back takes from
    /// what's expected of it, as a fresh array does from the type that gives
    /// it. What the argument is found as leaves that out (see
    /// [`Self::seeded`]).
    pub(crate) fn seed(
        &mut self,
        actual: Term,
        expected: Term,
        provenance: Provenance,
    ) -> ConstraintId {
        let id = self.constrain(actual, expected, provenance);
        self.tables.roots[id.index()].seed = true;
        id
    }

    /// The obligations its own constraints judge, apart from those of the
    /// solvers it's nested in
    pub(crate) fn root_obligations(&self) -> impl Iterator<Item = ObligationId> {
        self.tables.roots.iter().map(|root| root.obligation)
    }

    /// Register as a diagnostic root that `schema` admits no items, as an empty
    /// dict's must. It's judged once `schema` is solved, and bounds nothing
    /// before then, so it doesn't choose `schema` itself.
    pub(crate) fn constrain_empty(&mut self, schema: Term, provenance: Provenance) -> ConstraintId {
        assert_eq!(self.kind(schema), Kind::Schema, "empty kind mismatch");
        let relation = Relation::Empty(schema);
        trace!(
            self,
            "#{}: {}",
            self.tables.roots.len(),
            self.render_relation(relation)
        );
        let obligation = self.enqueue(relation, self.root_route());
        self.root(obligation, provenance)
    }

    /// Register a call of `callee` as a diagnostic root (see [`Call`]).
    /// `arguments` is a schema, as [`Self::arguments_schema`] builds.
    /// Contradictions and derivations under [`Step::Arguments`] name an argument
    /// by its index among the arguments, through [`Step::Item`] and [`Step::Key`].
    /// An overloaded callee's overloads are tried against the arguments' twin
    /// (see [`Self::blind`]), with the result `Value`.
    pub(crate) fn constrain_call(&mut self, call: Call, provenance: Provenance) -> ConstraintId {
        assert_eq!(self.kind(call.callee), Kind::Type, "call kind mismatch");
        assert_eq!(
            self.kind(call.arguments),
            Kind::Schema,
            "call kind mismatch"
        );
        trace!(
            self,
            "#{}: {}",
            self.tables.roots.len(),
            self.render_relation(Relation::Call(call))
        );
        let obligation = self.enqueue(Relation::Call(call), self.root_route());
        self.root(obligation, provenance)
    }

    fn root(&mut self, obligation: ObligationId, provenance: Provenance) -> ConstraintId {
        let id = ConstraintId::new(self.tables.roots.len());
        self.tables.roots.push(Root {
            obligation,
            provenance,
            expectation: false,
            seed: false,
        });
        id
    }

    /// Intern a relation, reached guarded or not, and queue it only on first
    /// insertion.
    fn enqueue(&self, relation: Relation, route: Route) -> ObligationId {
        let key = (relation, route);
        if let Some(id) = self.interned(&key) {
            return id;
        }
        let id = self.push_obligation(key);
        self.schedule(id);
        id
    }

    /// Add a child subtype obligation and a labeled dependency from its parent.
    fn derive(&self, parent: ObligationId, actual: Term, expected: Term, step: Step) {
        assert_eq!(
            self.kind(actual),
            self.kind(expected),
            "derived constraint kind mismatch"
        );
        // A type argument's schema is the items a value holds, and functions
        // relate parameter lists. Bounds settle with the actual side filling
        // freely, the stricter reading.
        let fill = match (&step, self.relation(parent)) {
            (Step::Argument { .. } | Step::Rest(_) | Step::Repeat(_), _) => Fill::Contents,
            (Step::Parameters, _) => Fill::Parameters,
            (Step::Arguments | Step::BoundPropagation | Step::Assignment, _) => Fill::Arguments,
            (_, parent) => parent.fill(),
        };
        let relation = Relation::Subtype {
            actual,
            expected,
            fill,
        };
        self.derive_relation(parent, relation, step, None);
    }

    /// Add the child `actual <: expected` of a bound propagation, from a
    /// parent that imposed one bound and its partner that imposed the other
    fn propagate(&self, parent: ObligationId, actual: Term, expected: Term, partner: Partner) {
        assert_eq!(
            self.kind(actual),
            self.kind(expected),
            "derived constraint kind mismatch"
        );
        let relation = Relation::Subtype {
            actual,
            expected,
            fill: Fill::Arguments,
        };
        self.derive_relation(parent, relation, Step::BoundPropagation, Some(partner));
    }

    /// Add a child call obligation and a labeled dependency from its parent, a
    /// call whose callee it calls in its place
    fn derive_call(&self, parent: ObligationId, call: Call, step: Step) {
        assert_eq!(
            self.kind(call.callee),
            Kind::Type,
            "derived call kind mismatch"
        );
        self.derive_relation(parent, Relation::Call(call), step, None);
    }

    /// Add a child obligation and a labeled dependency from its parent
    fn derive_relation(
        &self,
        parent: ObligationId,
        relation: Relation,
        step: Step,
        partner: Option<Partner>,
    ) {
        // Recursion through variables is the occurs check's (see
        // [`Self::cyclic`]), so a step through one starts unguarded
        let guarded = self.ctx.tracks
            && !matches!(step, Step::BoundPropagation | Step::Assignment)
            && (self.guarded(parent) || self.guards(&step, self.relation(parent), relation));
        // A propagated bound is lenient only if both that imposed it are
        let lenient = self.lenient_at(parent)
            && step.keeps_value()
            && partner.is_none_or(|partner| self.lenient_at(partner.obligation));
        let child = self.enqueue(relation, Route { guarded, lenient });
        if step != Step::BoundPropagation && step != Step::Assignment {
            self.progress_mut(parent)
                .active
                .borrow_mut()
                .push((child, step.clone()));
        }
        self.link(parent, child, step, partner);
    }

    /// Whether `step` from `parent` to `child` takes a value apart, as a
    /// recursive alias must on each cycle (see `elab::wellformed`): a class's
    /// type argument, a function type's part, a schema item's type or key, but
    /// not an included schema, whose items are the schema's own, or a member a
    /// protocol requires of a class judged by its structure
    fn guards(&self, step: &Step, parent: Relation, child: Relation) -> bool {
        match step {
            Step::Argument { .. } | Step::Member { .. } => true,
            Step::Parameters | Step::Return | Step::Input | Step::Output => {
                matches!(parent, Relation::Subtype { .. })
            }
            Step::Item(_) | Step::Key(_) => match child {
                Relation::Subtype { actual, .. } => self.kind(actual) == Kind::Type,
                Relation::Call(_)
                | Relation::Empty(_)
                | Relation::Case { .. }
                | Relation::Assigned(_) => false,
            },
            _ => false,
        }
    }

    fn link(
        &self,
        parent: ObligationId,
        child: ObligationId,
        step: Step,
        partner: Option<Partner>,
    ) {
        self.add_dependency(parent, child, step, partner);
    }

    /// Charge the work budget, permanently marking exhaustion on failure.
    fn spend(&self) -> Result<(), Residual> {
        self.gas.spend()
    }

    /// Reject a traversal that reaches the configured recursion limit.
    fn depth(&self, depth: usize) -> Result<(), Residual> {
        if depth >= self.ctx.depth {
            Err(Residual::Limit)
        } else {
            Ok(())
        }
    }

    /// Process queued obligations to quiescence or exhaustion and report each submitted root.
    pub(crate) fn solve(&mut self) -> Vec<Outcome> {
        self.quiesce();
        self.report()
    }

    /// Process queued obligations to quiescence or exhaustion. Trials then judge
    /// alternatives, and settling a scope's variables commits choices, so solving
    /// resumes after each one that changes something. Nothing is reported: a
    /// caller that wants each root's outcome uses [`Self::solve`].
    pub(crate) fn quiesce(&mut self) {
        self.quiesce_until(false);
    }

    /// [`Self::quiesce`], stopping at the first contradiction if `contradicted`.
    /// A solver's own derivations are conjunctive and contradictions are final,
    /// since bounds only grow, so in a closed solver with one root that
    /// contradiction decides the root. Alternatives are rejected on forks and
    /// contradict the judgment only once none is left. The contradiction
    /// stopped at, if any.
    fn quiesce_until(&mut self, contradicted: bool) -> Option<Contradiction> {
        loop {
            loop {
                while !self.gas.is_exhausted() && !self.tables.queue.is_empty() {
                    let mut batch = std::mem::take(&mut self.tables.queue);
                    for id in batch.drain() {
                        let node = self.progress_mut(id);
                        node.queued.set(false);
                        node.active.borrow_mut().clear();
                        let result = self
                            .spend()
                            .map_err(Issue::from)
                            .and_then(|()| self.subscribe(id).map_err(Issue::from))
                            .and_then(|()| self.reduce(id));
                        node.state.set(match result {
                            Ok(()) => State::Reduced,
                            Err(issue) => State::Issue(issue),
                        });
                        if let Err(Issue::Contradiction(_) | Issue::Residual(Residual::Ambiguous)) =
                            result
                        {
                            self.tables.flagged.push(id);
                        }
                        if contradicted && let Err(Issue::Contradiction(found)) = result {
                            trace!(self, "#0: Contradicted ({found:?}), stopping");
                            return Some(found);
                        }
                        if self.gas.is_exhausted() {
                            break;
                        }
                    }
                }
                if self.gas.is_exhausted() {
                    break;
                }
                let mut assigned = false;
                for id in self.variable_ids() {
                    if self.clean(id) && self.assignment(id).is_none() {
                        match self.try_assign(id) {
                            Ok(changed) => assigned |= changed,
                            // Spending marked the budget exhausted. A structural
                            // limit only leaves this variable unassigned.
                            Err(Residual::Exhausted) => break,
                            Err(_) => {}
                        }
                    }
                }
                if !assigned && self.tables.queue.is_empty() {
                    break;
                }
            }
            if self.gas.is_exhausted() {
                break;
            }
            if !self.try_alternatives() && !self.assign_results() && !self.settle() {
                break;
            }
        }
        None
    }
}

/// A hole at depth 0 in `group`, filled by `term`
fn hole(db: &Database, group: &mut Vec<Term>, term: Term, kind: Kind) -> TypeId {
    group.push(term);
    db.intern(Type::Bound {
        reference: BoundRef::new(0, group.len() - 1),
        kind,
    })
}

mod alternatives;
mod call;
mod callable;
mod conform;
mod expose;
mod family;
mod fields;
mod item;
mod lattice;
mod member;
mod narrow;
mod nest;
mod overlap;
mod projection;
mod reduce;
mod reify;
mod report;
mod schema;
mod types;
mod unpack;
mod vars;

use alternatives::Alternatives;
pub(crate) use callable::{Constructor, Signature, bound_method};
pub(crate) use conform::{Inheritance, Masked, Requirement, RequirementKind};
pub(crate) use lattice::Widening;
pub(crate) use member::{ClassObject, FoundKind, Lookup, Signatures};
pub(crate) use narrow::Target as NarrowTarget;
pub(crate) use nest::{Gas, Verdicts};
use nest::{Nesting, Parent, Revisit};
pub(crate) use overlap::{Hint, Unadmitted, Vacancy};
use projection::{Approximation, Evaluation};
pub(crate) use schema::ItemPlace;
use schema::UpperSchema;
pub(crate) use unpack::{Bound, PatternShape, Presence, Reason, Unpacked};

#[cfg(test)]
mod tests;
