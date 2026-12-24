//! Type flow analysis of a unit's typing CFG.
//!
//! The analysis finds, at each point of the graph, the type each variable may hold
//! and whether it may still be unassigned, iterating to a fixed point over one work
//! queue per run: a function and the functions nested in it that can't be
//! analyzed apart from it ([`Ir::runs`]). A block's state is stored per context:
//! the stack of `finally` tags it was entered with, so a `finally` entered
//! normally and one entered to rethrow are never joined. States only grow. They
//! join where control merges, and where an edge retreats in the queue's order the
//! join widens once it has grown too often; an annotated local widens to its
//! annotation instead.
//!
//! An assignment is a strong update along its path, and a literal assigned to a
//! declared local decays to its class when the class fits the local's annotation.
//! A default keeps its variable's annotation when it fits, and a `nil` or symbol
//! literal that doesn't is a sentinel joined into the variable's type.
//! Narrowing applies a condition's relations to the variable it tests, making the
//! edge unreachable when nothing is left. A branch on a duplicated stack entry
//! also narrows the entry it copied, which a short circuit leaves as its result.
//!
//! State shared between functions isn't flow-sensitive. An ivar joins into an
//! accumulator, which every function but its owner reads it as. Its owner holds
//! its type in its state, and narrows it there. It joins what its owner holds when
//! a function it escapes through is created, at a [`Step::Capture`], and each
//! assignment where it may have escaped after, as does every other function's
//! assignment: no function that reads or assigns it can run before. Where that is
//! was decided before flow, by paths alone
//! ([`Block::escaped`](super::cfg::Block::escaped)): a binding other than a
//! `def`'s or `class`'s, which are hoisted, makes a fresh cell that no function
//! has captured yet. Where a volatile variable, one another function assigns, may
//! have escaped, any call could change it, so its owner reads the accumulator
//! there too, keeping only whether it may be unassigned, and doesn't narrow it. An
//! importer may change an exported variable at any time, so its owner always
//! does. A non-local return joins its value into its def's result the same way,
//! as does a `do` block's signature: what the calls it's passed to give its
//! parameters and channels, and its result. A block that reads a joined type depends on it, and is queued again
//! when it grows.
//!
//! A function also caches each ivar it captures that lowering found cacheable,
//! loading it from the accumulator at its entry ([`Step::Cache`]), and narrows it
//! there. A spawned function may run between any two of its owner's steps, so
//! only a variable that doesn't change once it escapes keeps what a test showed:
//! one its owner assigns where it may have escaped is read from the accumulator
//! by every function that captures it.
//!
//! A run's accumulators for the variables it captures from runs above it
//! ([`Run::inherited`]) start from what those runs concluded, and nothing in it
//! changes them. A run detached late starts once the run it's detached from
//! finishes, with that run's final accumulators, and one detached early starts
//! before it does, with what it inherited. Each run is a rayon task with a fork
//! of its own of the unit's layer, the database lowering interned in, so what it
//! concludes doesn't depend on which run finishes first.
//!
//! A step that can throw joins its state before it into its handler, with the
//! exception alone on the stack. A step or terminal with a call that gives bottom
//! ends its path there, after reaching its handler. The call may never return,
//! or what it gives may not be known yet: its callee, an argument, or its rule's
//! decision. Either way nothing after it is known to run, and the block runs
//! again when what it waits on grows.
//!
//! Calls, collection literals, binary strings, interpolations, `for` items and
//! unpacking patterns are checking rules, each solved by a solver of its own (see
//! [`rule`]). Rules that look up members give the dynamic type. When the queue
//! empties, each function's earliest block whose latest run left a rule undecided
//! runs again, with the rules it left undecided defaulting from then on, and
//! iteration resumes, in rounds until no block has one. A rule the block reaches
//! past those isn't defaulting until a round finds it left undecided in turn, so
//! the `do` blocks it's passed run with what it determines before any default
//! decides it. A rule with a check it couldn't
//! resolve counts as undecided. Once none is left, the `do` block parameters and
//! channels that nothing gave anything become dynamic, which may start more
//! rounds. Then a final pass runs every block once more over its final state,
//! defaulting any rule it leaves undecided, to record what each variable reference
//! and binding saw and to report: contradicted rules, values that don't fit an
//! annotation or a declared result, and reads that may be unassigned. A block in a
//! `finally` is judged once per context, and a problem at a span is reported once.
//!
//! The final pass also warns about the code a call decided never to return makes
//! unreachable. A call that is all of a statement, as its root expression or a
//! result's value, or all of a short circuit's operand, ends its path as `throw`
//! would, so the warning goes to the next step or terminal of its block that has
//! a span, if any. Otherwise what's unreachable is the rest of the step or
//! terminal the call is in.

/// Trace under `typeck.flow`
macro_rules! trace {
    ($($arg:tt)*) => {
        dolang_util::debug_eprintln!(topic: "typeck.flow", $($arg)*)
    };
}

mod eval;
mod live;
mod member;
mod overload;
mod problem;
mod rule;
mod settle;
mod shown;
mod state;
#[cfg(test)]
mod tests;
#[cfg(feature = "debug")]
mod trace;

use dolang_util::sort::SortDyn;

use crate::diag::INVALID_SPAN;
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    mem,
    ops::ControlFlow,
    sync::{Arc, Mutex},
};

use bitvec::{bitbox, boxed::BitBox};
pub(crate) use eval::{class_object, function_value};
use problem::MemberUse;
pub(super) use problem::Misfit;
pub(crate) use problem::Problem;
use rustc_hash::{FxHashMap, FxHashSet};
use settle::{Blocked, Settling};
pub(crate) use settle::{Settle, settle};
pub(crate) use state::Fact;
use state::{Contexts, CtxId, Group, Link, May, Operand, State, VarState};

use super::{
    cfg::{
        Against, Assume, BlockId, EscapeKind, Expr, ExprKind, FuncId, FuncKind, Ir, Origin,
        Pattern, PatternItem, PatternKey, Run, RunId, Step, Tag, Target, Terminal, VarFlags, VarId,
    },
    elab::{Designated, Tables},
    settings::{Level, Settings, Unions},
    solver::{
        Diagnostic, Gas, NarrowTarget, Outcome, Presence, Provenance, Residual, Solver, Status,
        Verdicts, Widening,
    },
    r#type::{
        Argument, Copies, Database, DeclId, Element, Function, Intrinsic, Kind, Literal, MemberKey,
        Multiplicity, SchemaItem, Shared, SymbolId, Type, TypeId, UnitId,
    },
};
use crate::{Mode, RestKind, diag::Span, typeck::report::Report};

/// What flow concluded about a unit
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Results {
    /// What each variable reference read and each binding bound. A run logs them
    /// as the reporting pass sees them, once for each context; once collated (see
    /// [`collate`]), they're sorted by span and role, one for each.
    pub(crate) facts: Vec<((Span, Role), Seen)>,
    /// What the reporting pass diagnosed, each once
    pub(crate) problems: Vec<Problem>,
    /// The checks it couldn't decide, each once
    pub(crate) unresolved: Vec<(Span, Residual)>,
    /// A value a check at a span turns on whose type the checker can't follow
    /// (see [`Subject`]). One at a span with no undecided check says nothing,
    /// so they aren't rewound.
    pub(crate) subjects: Vec<(Span, Subject)>,
}

/// A value typed by a schema family or a mapped schema, which a check that
/// uses it may be left undecided for
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Subject {
    /// The value's span
    pub(crate) value: Span,
    /// What types it, as a diagnostic says it
    pub(crate) what: Box<str>,
}

/// What [`Results::rewind`] restores
pub(crate) struct Mark {
    facts: usize,
    problems: Vec<Problem>,
    unresolved: Vec<(Span, Residual)>,
}

impl Results {
    /// Where to rewind to. Facts are only appended, but a problem can be
    /// amended in place.
    pub(crate) fn mark(&self) -> Mark {
        Mark {
            facts: self.facts.len(),
            problems: self.problems.clone(),
            unresolved: self.unresolved.clone(),
        }
    }

    /// Forget what was recorded since `mark`
    pub(crate) fn rewind(&mut self, mark: Mark) {
        self.facts.truncate(mark.facts);
        self.problems = mark.problems;
        self.unresolved = mark.unresolved;
    }
}

/// What a fact at a span is about
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// A variable reference, which sees its variable's narrowed type
    Read,
    /// A binding, which sees the value it bound
    Bind,
    /// An expression's type; a `do` block's is its instantiated function type
    Value,
    /// The type an expression was evaluated against, where one was expected of
    /// it
    Expected,
    /// A member use written in source, which sees the class declaring the
    /// member it reached; a union receiver's reaches one in each alternative
    Member,
    /// A call written in source, which sees the signature it reached,
    /// instantiated, and the overload it chose
    Callee,
    /// A module's item, named by a path through the module, which sees the
    /// item's value
    Item,
    /// A name written in a type, which refers to a declaration or a binder. A
    /// path through a module is judged at the name ending it.
    Reference,
    /// A type written in source: an annotation, a return type, a bound or
    /// default, an alias's definition or a supertype
    Annotation,
    /// A class's, alias's, def's or method's name, which sees the declaration:
    /// one of a def's or method's `@def` signatures each sees its own
    Declaration,
}

/// What a reference, binding, expression, member use or call saw, joined over
/// every context. A member use's type is its class's declaration, and a call's
/// is the signature it reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) fact: Fact,
    pub(crate) detail: Detail,
}

/// What else a fact says, by its role
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Detail {
    None,
    /// The variable a reference read or a binding bound, when it has a name
    Var(VarId),
    /// The key of the member a member use reached
    Member(MemberKey),
    /// The index of the overload a call chose among its function's `@def`
    /// signatures
    Overload(u32),
    /// The module an item is named through, and the item's name
    Item(UnitId, SymbolId),
}

impl Seen {
    /// What an expression saw of type `ty`
    pub(crate) fn ty(ty: TypeId) -> Self {
        Self {
            fact: Fact {
                ty,
                unassigned: false,
            },
            detail: Detail::None,
        }
    }

    /// What keeps it apart from what else has its span and role: a member use's
    /// class and member and a call's signature and overload don't join
    fn apart(&self, role: Role) -> Option<(TypeId, Detail)> {
        matches!(role, Role::Member | Role::Callee).then_some((self.fact.ty, self.detail))
    }

    /// Join what was seen at the same span and role
    pub(crate) fn join(&mut self, other: Self, lub: impl FnOnce(TypeId, TypeId) -> TypeId) {
        self.fact.ty = lub(self.fact.ty, other.fact.ty);
        self.fact.unassigned |= other.fact.unassigned;
        // A match's scrutinee is read through a variable without a name at the
        // span of the one it was copied from
        if self.detail == Detail::None {
            self.detail = other.detail;
        }
    }
}

/// What flow needs of a unit's graph before it sees any type, which each of its
/// runs reads
pub(crate) struct Layout {
    unit: UnitId,
    blocks: Blocks,
    /// By function, the variable in each slot of its states: those it owns, then
    /// those it caches
    vars: Box<[Box<[VarId]>]>,
    /// Each variable's slot in a function's states
    slots: FxHashMap<(FuncId, VarId), usize>,
    /// By block, the slots of its function live at its entry
    live: Box<[BitBox]>,
}

impl Layout {
    pub(crate) fn new(ir: &Ir) -> Self {
        let blocks = order(ir);
        let mut slots = FxHashMap::default();
        let mut vars = Vec::new();
        for (id, func) in ir.funcs() {
            let cached = ir
                .block(func.entry)
                .steps
                .first()
                .and_then(|step| match step {
                    Step::Cache(vars) => Some(&vars[..]),
                    _ => None,
                });
            let func_vars: Box<[VarId]> = func
                .vars
                .iter()
                .chain(cached.into_iter().flatten())
                .copied()
                .collect();
            for (slot, &var) in func_vars.iter().enumerate() {
                slots.insert((id, var), slot);
            }
            vars.push(func_vars);
        }
        let unit = ir
            .funcs()
            .find_map(|(_, func)| match func.kind {
                FuncKind::Module(unit) => Some(unit),
                FuncKind::Decl(_) | FuncKind::DefaultInit(_) | FuncKind::ClassDefaults(_) => None,
            })
            .expect("a unit's graph has its module function");
        let live = live::live(ir, &vars, &slots, &blocks.rank);
        Self {
            unit,
            blocks,
            vars: vars.into(),
            slots,
            live,
        }
    }
}

/// Analyze each of a unit's `runs` in a fork of its own of the unit's `layer`,
/// giving each run's fork and what it concluded, by run ID. Facts are logged only
/// when `logging`, for an analysis.
pub(crate) fn analyze(
    ir: &Ir,
    layout: &Layout,
    runs: &[Run],
    layer: &Arc<Shared>,
    tables: &Tables<'_>,
    logging: bool,
) -> Vec<(Database, Results)> {
    Tree::new(ir, layout, runs, layer, tables, false, logging).finish()
}

/// Analyzes a unit's runs, each as a rayon task spawned once the run it's
/// detached from is forked, if early, or finished, if late
struct Tree<'a, 'u> {
    ir: &'a Ir,
    layout: &'a Layout,
    runs: &'a [Run],
    layer: &'a Arc<Shared>,
    tables: &'a Tables<'u>,
    /// Whether each run takes its queue's last entry rather than its first
    reversed: bool,
    /// Whether each run's final pass logs facts
    logging: bool,
    /// Each run's fork and results, by run ID, set by the task that analyzed it
    #[expect(clippy::type_complexity, reason = "one slot per run")]
    outputs: Box<[Mutex<Option<(Database, Results)>>]>,
    /// What each run concluded under an overload, by run and the overload's
    /// name, which [`Tree::finish`] folds into the run's results
    variants: Mutex<Vec<(RunId, Span, Results)>>,
}

impl<'a, 'u> Tree<'a, 'u> {
    fn new(
        ir: &'a Ir,
        layout: &'a Layout,
        runs: &'a [Run],
        layer: &'a Arc<Shared>,
        tables: &'a Tables<'u>,
        reversed: bool,
        logging: bool,
    ) -> Self {
        Self {
            ir,
            layout,
            runs,
            layer,
            tables,
            reversed,
            logging,
            outputs: runs.iter().map(|_| Mutex::new(None)).collect(),
            variants: Mutex::new(Vec::new()),
        }
    }

    /// Analyze every run, gathering their outputs by run ID, whichever thread
    /// finished first
    fn finish(self) -> Vec<(Database, Results)> {
        let root = Database::fork(self.layer);
        rayon::scope(|scope| {
            self.run(scope, RunId::module(), root, FxHashMap::default(), false);
        });
        let mut outputs: Vec<(Database, Results)> = self
            .outputs
            .into_iter()
            .map(|output| {
                output
                    .into_inner()
                    .expect("no run panicked")
                    .expect("every run is analyzed")
            })
            .collect();
        // In run and overload order, whichever thread finished first
        let mut variants = self.variants.into_inner().expect("no run panicked");
        variants.sort_by_key_dyn(&mut |&(id, span, _)| (id.index(), span));
        let mut variants = variants.into_iter().peekable();
        while let Some((id, span, results)) = variants.next() {
            let mut folded = vec![(span, results)];
            while let Some((_, span, results)) = variants.next_if(|(next, ..)| *next == id) {
                folded.push((span, results));
            }
            overload::fold(&mut outputs[id.index()].1, folded);
        }
        outputs
    }

    /// Analyze a run in `db` from what it `inherited`, spawning the runs detached
    /// from it. A run that is `varied`, being late below an overloaded def, is
    /// checked under each overload instead: what it finds here is only its
    /// facts.
    fn run<'s>(
        &'s self,
        scope: &rayon::Scope<'s>,
        id: RunId,
        db: Database,
        inherited: FxHashMap<VarId, TypeId>,
        varied: bool,
    ) {
        let run = &self.runs[id.index()];
        for &child in &run.early {
            let (db, inherited) = self.fork(&db, &inherited, child);
            scope.spawn(move |scope| self.run(scope, child, db, inherited, false));
        }
        // Its solvers share their probes' verdicts, which hold only for its
        // database and assumptions
        let verdicts = Verdicts::default();
        let mut flow = Flow::new(
            self.ir,
            self.layout,
            run,
            &db,
            &verdicts,
            self.tables,
            self.reversed,
        );
        flow.logging = self.logging;
        let overloads = overload::overloads(self.ir, self.tables, run);
        let kept = (!overloads.is_empty()).then(|| inherited.clone());
        let (mut results, accumulators) = flow.analyze(inherited);
        // An overloaded def's implementation's signature isn't its type, so its
        // body is checked only under its overloads (see `overload::fold`)
        let varied = varied || kept.is_some();
        if varied {
            results.problems.clear();
            results.unresolved.clear();
        }
        // Each overload's variant, and the late runs below it, which inherit
        // what it concluded; early runs depend on nothing it concludes
        if let Some(inherited) = kept {
            for (sig, span) in overloads {
                let (db, inherited) = self.fork(&db, &inherited, id);
                scope.spawn(move |scope| {
                    self.variant(scope, id, db, inherited, Some(sig), span);
                });
            }
        }
        for &child in &run.late {
            let (db, inherited) = self.fork(&db, &accumulators, child);
            scope.spawn(move |scope| self.run(scope, child, db, inherited, varied));
        }
        *self.outputs[id.index()].lock().expect("no run panicked") = Some((db, results));
    }

    /// Analyze a run under an overload named at `span`: the overloaded root's
    /// variant under its signature `sig`, or with `None`, a late run below one,
    /// as it is, from what the variant concluded. Its results are folded into
    /// the run's once every run is analyzed.
    fn variant<'s>(
        &'s self,
        scope: &rayon::Scope<'s>,
        id: RunId,
        db: Database,
        inherited: FxHashMap<VarId, TypeId>,
        sig: Option<usize>,
        span: Span,
    ) {
        let run = &self.runs[id.index()];
        let verdicts = Verdicts::default();
        let mut flow = Flow::new(
            self.ir,
            self.layout,
            run,
            &db,
            &verdicts,
            self.tables,
            self.reversed,
        );
        if let Some(sig) = sig {
            flow.vary(&db, sig, span);
        }
        let (results, accumulators) = flow.analyze(inherited);
        dolang_util::debug_eprintln!(
            topic: "typeck.overload",
            "variant {span:?} of run {}: {} functions, {} problems",
            id.index(),
            run.funcs.len(),
            results.problems.len()
        );
        for &child in &run.late {
            let (db, inherited) = self.fork(&db, &accumulators, child);
            scope.spawn(move |scope| self.variant(scope, child, db, inherited, None, span));
        }
        self.variants
            .lock()
            .expect("no run panicked")
            .push((id, span, results));
    }

    /// A fork for a run detached from one analyzed in `parent`, with what it
    /// inherits copied from `types`: the parent's inherited types for an early
    /// run, and its final accumulators for a late one, bottom where it has none
    fn fork(
        &self,
        parent: &Database,
        types: &FxHashMap<VarId, TypeId>,
        child: RunId,
    ) -> (Database, FxHashMap<VarId, TypeId>) {
        let mut db = Database::fork(self.layer);
        let mut copies = Copies::default();
        let mut copier = db.copier(parent, &mut copies);
        let inherited = self.runs[child.index()]
            .inherited
            .iter()
            .map(|&var| {
                let ty = types.get(&var).copied().unwrap_or(parent.bottom());
                (var, copier.ty(ty))
            })
            .collect();
        (db, inherited)
    }
}

/// Put the problems and undecided checks a unit's runs gave, each run's in turn,
/// in source order. Those at one span keep their order.
pub(crate) fn sort(problems: &mut [Problem], unresolved: &mut [(Span, Residual)]) {
    problems.sort_by_key_dyn(&mut |problem| problem.span());
    unresolved.sort_by_key_dyn(&mut |&(span, _)| span);
}

/// Sort logged facts by span and role, joining those at the same span and role,
/// except what [`Seen::apart`] keeps apart
pub(crate) fn collate(
    facts: &mut Vec<((Span, Role), Seen)>,
    lub: impl Fn(TypeId, TypeId) -> TypeId,
) {
    facts.sort_by_key_dyn(&mut |&((span, role), seen)| (span, role, seen.apart(role)));
    facts.dedup_by(|((span, role), seen), ((kept_span, kept_role), kept)| {
        let same =
            (*span, *role) == (*kept_span, *kept_role) && seen.apart(*role) == kept.apart(*role);
        if same {
            kept.join(*seen, &lub);
        }
        same
    });
}

/// The type a variable is read as by functions that don't cache it, which every
/// value that reaches them joins
struct Accumulator {
    ty: TypeId,
    widening: Widening,
    /// The blocks that read it, queued again when it grows
    readers: FxHashSet<(BlockId, CtxId)>,
}

/// What a `do` block's output is when the call it's passed to leaves the item
/// types of the sink it gives open, for the block's writes to infer them: the
/// sink, with a reference at depth 0 to slot `i` for the `i`th open item, and
/// each slot's kind. A call may expect other outputs of the block as well, as a
/// pipeline's stage that may be last is given both a pipe and the pipeline's
/// own output. Its body is then the union of them all, so a write has to fit
/// each, and `sink` is the union of those that are sinks with items left
/// unsolved, which share the slots: what's written goes to each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Template {
    pub(super) body: TypeId,
    pub(super) sink: TypeId,
    pub(super) kinds: Vec<Kind>,
}

/// What a call gives a `do` block's output as a template
#[derive(Default)]
enum Templated {
    #[default]
    None,
    Some(Template),
    /// Calls gave it different ones, so its output is inferred as it would be
    /// without one
    Conflicting,
}

/// A `do` block's output that its writes infer (see [`Template`]), by its
/// signature variable
#[derive(Default)]
struct Written {
    template: Templated,
    /// By slot, the join of what the block's steps wrote, `Never` until one
    /// does, with the spans of the calls that wrote it
    items: Vec<(TypeId, Vec<Span>)>,
    /// The blocks that read it, queued again when it changes
    readers: FxHashSet<(BlockId, CtxId)>,
}

/// The output a call passes its callee
#[derive(Clone, Debug)]
pub(super) enum Ambient {
    Closed(Option<TypeId>),
    /// The running `do` block's, which its calls infer the items of
    Open(Template),
}

/// Where each block falls in the queue
struct Blocks {
    /// Each block's place in the queue: its reverse postorder index
    rank: Box<[u32]>,
    /// The blocks an edge that retreats in that order targets: the widening points
    widens: BitBox,
}

/// What gives a `do` block's parameter or channel its type
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The rule at a span, run in a block and context, that the block is
    /// passed to
    Rule(BlockId, CtxId, Span),
    /// Nothing: it's dynamic (see [`Flow::dynamic_signatures`])
    Dynamic,
}

/// What a `do` block's parameter or channel has been given (see [`Flow::give`])
#[derive(Default)]
struct Given {
    /// What each source last gave it, with the run of a block that gave it
    sources: Vec<(Source, u64, TypeId)>,
    /// How often what it's given has replaced, rather than grown, what it was
    replaced: u32,
}

/// What the rules a `do` block is passed to expect of its result (see
/// [`Flow::expect_result`])
#[derive(Default)]
struct Expected {
    /// What each source last expected, with the run of a block that expected it
    sources: Vec<(Source, u64, Option<TypeId>)>,
    /// What all of them expect alike, if they do
    ty: Option<TypeId>,
    /// How often that has changed
    changed: u32,
}

/// A block's state in a context
struct Entry {
    state: State,
    /// Each slot's widening state where the block is a widening point, and
    /// otherwise none
    widenings: Box<[Widening]>,
}

/// A call that gave bottom
#[derive(Clone, Copy)]
struct Divergence {
    span: Span,
    /// Whether it's decided never to return, rather than not known yet to
    decided: bool,
}

/// Where a block is being analyzed
#[derive(Clone, Copy)]
struct At {
    block: BlockId,
    ctx: CtxId,
    func: FuncId,
}

/// What a fresh collection can be, as a type and its argument, by its class,
/// the argument's kind and what's expected of it
type Candidates = FxHashMap<(DeclId, Kind, TypeId), Vec<(TypeId, TypeId)>>;

struct Flow<'a, 'u> {
    ir: &'a Ir,
    layout: &'a Layout,
    run: &'a Run,
    db: &'a Database,
    /// The verdicts of probes every solver for the run shares (see
    /// [`Solver::share`])
    verdicts: &'a Verdicts,
    /// What a fresh collection of a class can be to be an expected type (see
    /// [`Flow::fresh_candidates`]), which holds while the run's rigids do
    candidates: RefCell<Candidates>,
    tables: &'a Tables<'u>,
    unit: UnitId,
    /// By function, its declared type under its rigids, if it's a function type;
    /// known only for the run's functions
    declared: Box<[Option<Function>]>,
    /// The accumulator of each ivar, and of each result a non-local return gives
    /// a value, once a value joins it or a block reads it
    accumulators: FxHashMap<VarId, Accumulator>,
    /// The `do` block outputs its writes infer, by signature variable
    written: FxHashMap<VarId, Written>,
    /// The function of the running block
    current: Option<FuncId>,
    /// The declarations whose rigids states may hold, which every solver assumes,
    /// each with the rigids its group is checked under
    scope: Vec<(DeclId, Arc<[TypeId]>)>,
    contexts: Contexts,
    states: FxHashMap<(BlockId, CtxId), Entry>,
    /// Deduplicating priority queue ordered by reverse-postorder rank; both
    /// forward and reversed traversal need its order.
    queue: BTreeSet<(u32, BlockId, CtxId)>,
    /// Take the queue's last entry rather than its first, to show that the result
    /// doesn't depend on the order
    reversed: bool,
    /// The rules, by span, that each block's latest run left undecided
    unsettled: FxHashMap<(BlockId, CtxId), Vec<Span>>,
    /// The rules, by block and span, that a round has left to default: each is
    /// defaulting in every run from then on
    defaulted: FxHashSet<(BlockId, CtxId, Span)>,
    /// What each `do` block's parameters and channels have been given
    given: FxHashMap<VarId, Given>,
    /// The `do` block each signature variable is a parameter or channel of
    signatures: FxHashMap<VarId, FuncId>,
    /// The `do` block each signature variable is the result of
    result_funcs: FxHashMap<VarId, FuncId>,
    /// What's expected of each `do` block's result, by its result's signature
    /// variable
    expected: FxHashMap<VarId, Expected>,
    /// The block a rule last ran in that was passed each `do` block, which
    /// types it
    typed: FxHashMap<FuncId, (BlockId, CtxId)>,
    /// The `do` blocks that the rules of each block's latest run were passed
    passes: FxHashMap<(BlockId, CtxId), Vec<FuncId>>,
    /// The blocks whose latest run left a rule undecided for more than the
    /// results of the `do` blocks it was passed: defaulting it can give those
    /// blocks more than it has
    gaps: FxHashSet<(BlockId, CtxId)>,
    /// The `do` blocks whose values have waited for their parameters and
    /// channels outside a rule that types them: no rule types such a block, so
    /// nothing else gives them anything
    awaited: FxHashSet<FuncId>,
    /// The rules, by span, a run of which ran out of its budget
    exhausted: FxHashSet<Span>,
    /// How many blocks have run
    epoch: u64,
    /// The first call in the running step or terminal that gave bottom, which
    /// ends its path
    diverged: Option<Divergence>,
    /// The span of the iteratee the running step binds, whose rule locks none
    /// of its literals in (see [`VarFlags::ITERATEE`])
    iteratee: Option<Span>,
    /// Filled by the final pass, which leaves states alone
    results: Option<Results>,
    /// How many uses flow has found invalid, in any pass: a missing member, a
    /// misused one, or, while `trying`, a rule blamed for a contradiction. An
    /// alternative of a union fails if it adds to it (see
    /// [`Flow::each_alternative`]).
    failures: usize,
    /// How deeply alternatives of a union are being tried, each of which fails
    /// if `failures` grows while it's used
    trying: usize,
    /// Whether the final pass logs facts, for an analysis
    logging: bool,
    /// The running function's variables that may have escaped at the running
    /// step, starting from its block's [`Block::escaped`](super::cfg::Block::escaped)
    escaped: BitBox,
    /// In a settle run, the region it settles
    settling: Option<Settling<'a>>,
    /// In a variant, the overload it checks its root under
    variant: Option<overload::Variant>,
}

fn build_solver<'g>(
    db: &'g Database,
    gas: &'g Gas,
    scope: &[(DeclId, Arc<[TypeId]>)],
    settings: &'g Settings,
    verdicts: &'g Verdicts,
    observing: bool,
    #[cfg(feature = "debug")] tables: &'g Tables<'_>,
) -> Solver<'g> {
    let mut solver = Solver::new(db, gas);
    for (decl, rigids) in scope {
        solver.assume_group(*decl, Arc::clone(rigids));
    }
    solver.under(settings);
    if !observing {
        solver.quiet();
    }
    // Last, since assuming more stops a solver sharing them
    solver.share(verdicts);
    #[cfg(feature = "debug")]
    {
        solver.named(tables, crate::typeck::r#type::Style::Full);
    }
    solver
}

impl<'a, 'u> Flow<'a, 'u> {
    fn new(
        ir: &'a Ir,
        layout: &'a Layout,
        run: &'a Run,
        db: &'a Database,
        verdicts: &'a Verdicts,
        tables: &'a Tables<'u>,
        reversed: bool,
    ) -> Self {
        let mut declared = vec![None; layout.vars.len()];
        for &id in &run.funcs {
            if let FuncKind::Decl(decl) = ir.func(id).kind {
                declared[id.index()] = declared_function(db, tables, decl);
            }
        }
        // What it inherits may hold the rigids of the functions its root is
        // nested in
        let ancestors = std::iter::successors(ir.func(run.root).parent, |&id| ir.func(id).parent);
        let mut scope = Vec::new();
        for id in run.funcs.iter().copied().chain(ancestors) {
            if let Some(decl) = ir.func(id).kind.scope() {
                let key = (decl, tables.primary_sig(decl));
                for binder in tables.group(key).into_iter().flatten() {
                    let key = (binder.decl, binder.sig);
                    let owner = tables.sig_decl(key).expect("every signature is declared");
                    if !scope.iter().any(|(decl, _)| *decl == owner) {
                        scope.push((owner, tables.group_rigids(db, key).into()));
                    }
                }
            }
        }
        let signatures = run
            .funcs
            .iter()
            .filter_map(|&id| Some((id, ir.func(id).signature.as_ref()?)))
            .flat_map(|(id, signature)| {
                let vars = signature.params.iter().copied();
                let channels = [signature.input, signature.output];
                vars.chain(channels).flatten().map(move |var| (var, id))
            })
            .collect();
        let result_funcs = run
            .funcs
            .iter()
            .filter_map(|&id| Some((ir.func(id).signature.as_ref()?.result?, id)))
            .collect();
        Self {
            ir,
            layout,
            run,
            db,
            verdicts,
            candidates: RefCell::default(),
            tables,
            unit: layout.unit,
            declared: declared.into(),
            accumulators: FxHashMap::default(),
            written: FxHashMap::default(),
            current: None,
            scope,
            contexts: Contexts::new(),
            states: FxHashMap::default(),
            queue: BTreeSet::new(),
            reversed,
            unsettled: FxHashMap::default(),
            defaulted: FxHashSet::default(),
            given: FxHashMap::default(),
            signatures,
            result_funcs,
            expected: FxHashMap::default(),
            typed: FxHashMap::default(),
            passes: FxHashMap::default(),
            gaps: FxHashSet::default(),
            awaited: FxHashSet::default(),
            epoch: 0,
            exhausted: FxHashSet::default(),
            diverged: None,
            iteratee: None,
            results: None,
            failures: 0,
            trying: 0,
            logging: false,
            escaped: BitBox::default(),
            settling: None,
            variant: None,
        }
    }

    /// Iterate to a fixed point in rounds from what the run inherits, then record
    /// what each reference and binding saw, and report. Gives the final
    /// accumulators too.
    fn analyze(
        mut self,
        inherited: FxHashMap<VarId, TypeId>,
    ) -> (Results, FxHashMap<VarId, TypeId>) {
        // What an importer may assign an exported variable is already joined
        for (_, func) in self.ir.funcs() {
            for &var in &func.vars {
                let data = self.ir.var(var);
                if data.flags.contains(VarFlags::EXPORTED) {
                    let ty = self.annotation(var).unwrap_or(self.db.unknown());
                    self.accumulator(var).ty = ty;
                }
            }
        }
        // The runs above it finished, and nothing in it joins these
        for (var, ty) in inherited {
            self.accumulator(var).ty = ty;
        }
        for &id in &self.run.funcs.clone() {
            self.enter(id);
        }
        self.iterate();
        let mut results = self.final_pass();
        sort(&mut results.problems, &mut results.unresolved);
        let accumulators = self
            .accumulators
            .into_iter()
            .map(|(var, accumulator)| (var, accumulator.ty))
            .collect();
        (results, accumulators)
    }

    /// Iterate to a fixed point from the states merged so far, in rounds that
    /// leave to default the rules each function's earliest undecided block left
    /// undecided
    fn iterate(&mut self) {
        loop {
            loop {
                let next = if self.reversed {
                    self.queue.pop_last()
                } else {
                    self.queue.pop_first()
                };
                let Some((_, block, ctx)) = next else {
                    break;
                };
                self.run(block, ctx);
                // A blocked settle run is abandoned
                if self.blocked().is_some() {
                    return;
                }
            }
            // A `do` block value waiting for its parameters and channels waits on
            // nothing a defaulting round would decide, which could instead see the
            // blocks its call is passed before that call types them
            let awaited: Vec<FuncId> = self.awaited.iter().copied().collect();
            if self.dynamic_signatures(&awaited) {
                continue;
            }
            // Upstream first: in each function, its earliest block with an undecided
            // rule. A later rule in that block runs after its inputs.
            let mut earliest: FxHashMap<FuncId, u32> = FxHashMap::default();
            for &(block, _) in self.unsettled.keys() {
                let rank = self.layout.blocks.rank[block.index()];
                let entry = earliest.entry(self.ir.block(block).func).or_insert(rank);
                *entry = (*entry).min(rank);
            }
            let ir = self.ir;
            // Whether `func` is `outer` or in it
            let within = |func: FuncId, outer: FuncId| {
                let mut next = Some(func);
                while let Some(id) = next {
                    if id == outer {
                        return true;
                    }
                    next = ir.func(id).parent;
                }
                false
            };
            // A `do` block waits for what types it. A rule it's passed to that's
            // undecided for more than its blocks' results defaults first, and
            // then gives it more. One that nothing has given a parameter or
            // channel waits while anything outside it is left to default, which
            // may reach or decide the call it's passed to. So does a block in
            // one that waits.
            let waits = |this: &Self, func: FuncId| {
                let mut next = Some(func);
                while let Some(id) = next {
                    let typing = this.typed.get(&id);
                    if typing.is_some_and(|site| this.gaps.contains(site))
                        || this.awaits_signature(id)
                            && earliest.keys().any(|&other| !within(other, id))
                    {
                        return true;
                    }
                    next = ir.func(id).parent;
                }
                false
            };
            // Nothing is left to give these `do` block parameters and channels
            // anything
            let stranded: Vec<FuncId> = self
                .run
                .funcs
                .iter()
                .copied()
                .filter(|&func| self.awaits_signature(func) && !waits(self, func))
                .collect();
            if self.dynamic_signatures(&stranded) {
                continue;
            }
            if earliest.is_empty() {
                break;
            }
            let ranked = |this: &Self, &(block, _): &(BlockId, CtxId)| {
                earliest.get(&ir.block(block).func) == Some(&this.layout.blocks.rank[block.index()])
            };
            let candidates: Vec<_> = self
                .unsettled
                .keys()
                .copied()
                .filter(|key| ranked(self, key))
                .collect();
            let ready: Vec<_> = candidates
                .iter()
                .copied()
                .filter(|&(block, _)| !waits(self, ir.block(block).func))
                .collect();
            // A rule undecided only for the results of the blocks it's passed
            // waits for what those blocks leave undecided, which defaults first:
            // a result nothing more can give is then one that's never produced
            let inner = |func: FuncId| {
                let mut ready = ready.iter();
                ready.any(|&(block, _)| within(ir.block(block).func, func))
            };
            let mut marked: Vec<_> = ready
                .iter()
                .copied()
                .filter(|key| {
                    let passes = self.passes.get(key);
                    self.gaps.contains(key)
                        || !passes.is_some_and(|funcs| funcs.iter().any(|&func| inner(func)))
                })
                .collect();
            // Each waits on another: the round defaults them all
            if marked.is_empty() {
                marked = candidates;
            }
            trace!(
                "defaulting round: {}",
                marked
                    .iter()
                    .map(|&(block, ctx)| self.place(block, ctx))
                    .collect::<Vec<_>>()
                    .join("; ")
            );
            for (block, ctx) in marked {
                for &span in &self.unsettled[&(block, ctx)] {
                    self.defaulted.insert((block, ctx, span));
                }
                self.enqueue(block, ctx);
            }
        }
    }

    /// Run every block once more over its final state, recording what each
    /// reference and binding saw, and reporting. A settle run leaves out its
    /// region's exit, which isn't in the region.
    fn final_pass(&mut self) -> Results {
        trace!("final pass");
        self.results = Some(Results::default());
        let mut keys: Vec<_> = self.states.keys().copied().collect();
        keys.sort_by_key_dyn(&mut |&(block, ctx)| {
            (self.layout.blocks.rank[block.index()], block, ctx)
        });
        for (block, ctx) in keys {
            if self
                .settling
                .as_ref()
                .is_some_and(|settling| settling.region.exit == block)
            {
                continue;
            }
            self.run(block, ctx);
        }
        self.results.take().expect("recorded by the final pass")
    }

    /// How the unit being checked is checked
    fn settings(&self) -> &'a Settings {
        &self.tables.info(self.unit).settings
    }

    /// Where the checker can't type a construct: the check is recorded as
    /// undecided where gaps are reported. Either way, `Unknown` stands for the
    /// result.
    fn gap(&mut self, span: Span, reason: &'static str) -> TypeId {
        if self.settings().undecided() != Level::Quiet {
            self.undecided(span, Residual::Unsupported(reason));
        }
        self.db.unknown()
    }

    /// A solver that holds the run's rigids as its assumptions, its work
    /// charged to `gas`
    fn solver<'g>(&self, gas: &'g Gas) -> Solver<'g>
    where
        'a: 'g,
    {
        build_solver(
            self.db,
            gas,
            &self.scope,
            self.settings(),
            self.verdicts,
            self.observing(),
            #[cfg(feature = "debug")]
            self.tables,
        )
    }

    fn lub(&self, a: TypeId, b: TypeId) -> TypeId {
        let bottom = self.db.bottom();
        if a == b || b == bottom {
            a
        } else if a == bottom {
            b
        } else {
            self.solver(&Gas::default()).lub(a, b)
        }
    }

    pub(super) fn lub_all(&self, types: impl IntoIterator<Item = TypeId>) -> TypeId {
        let bottom = self.db.bottom();
        let mut joined = bottom;
        let gas = Gas::default();
        let mut solver = None;
        for ty in types {
            if ty == bottom || ty == joined {
                continue;
            }
            if joined == bottom {
                joined = ty;
                continue;
            }
            let solver = solver.get_or_insert_with(|| self.solver(&gas));
            joined = solver.lub(joined, ty);
        }
        joined
    }

    /// Relate two closed types, reading the outcome with the solver that
    /// found it. Unless `strict`, a union `actual` may fit leniently, as the
    /// unit's settings say (see [`Solver::strictly`]).
    fn relate<R>(
        &self,
        actual: TypeId,
        expected: TypeId,
        strict: bool,
        read: impl FnOnce(&Solver<'_>, Outcome) -> R,
    ) -> R {
        let gas = Gas::default();
        let mut solver = self.solver(&gas);
        if strict {
            solver.strictly();
        }
        // Nothing defaults an instantiation's variables after this, so solving
        // settles them
        solver.close();
        solver.constrain(
            solver.closed(actual),
            solver.closed(expected),
            Provenance::probe(),
        );
        let outcome = solver.solve().remove(0);
        read(&solver, outcome)
    }

    /// Whether one closed type is a subtype of another, where only the status
    /// is wanted (see [`Solver::holds`])
    fn holds(&self, actual: TypeId, expected: TypeId) -> Status {
        self.solver(&Gas::default()).holds(actual, expected)
    }

    /// Whether `actual` can be shown to be a subtype of `expected`
    fn below(&self, actual: TypeId, expected: TypeId) -> bool {
        self.holds(actual, expected) == Status::Proven
    }

    /// Report a problem, once
    fn problem(&mut self, problem: Problem) {
        let Some(results) = &mut self.results else {
            return;
        };
        if problem.span() != INVALID_SPAN && !results.problems.contains(&problem) {
            results.problems.push(problem);
        }
    }

    /// Note that a check at `span` turns on `value`, if a schema family or a
    /// mapped schema types it: the check may be left undecided for that
    fn turns_on(&mut self, span: Span, value: (TypeId, Span)) {
        if self.results.is_none() || span == INVALID_SPAN {
            return;
        }
        let Some(what) = self.opaque(value.0, 3) else {
            return;
        };
        let results = self.results.as_mut().expect("observing");
        if !results.subjects.iter().any(|&(at, _)| at == span) {
            let subject = Subject {
                value: value.1,
                what: what.into(),
            };
            results.subjects.push((span, subject));
        }
    }

    /// Record a check that couldn't be decided, once
    fn undecided(&mut self, span: Span, residual: Residual) {
        let Some(results) = &mut self.results else {
            return;
        };
        if span != INVALID_SPAN && !results.unresolved.contains(&(span, residual)) {
            results.unresolved.push((span, residual));
        }
    }

    /// Check a value against a variable's annotation, or a function's declared
    /// result, when reporting
    fn check(&mut self, at: At, var: VarId, ty: TypeId, span: Span) {
        if !self.observing() || span == INVALID_SPAN || ty == self.db.bottom() {
            return;
        }
        let (annotation, result) = match self.annotation(var) {
            Some(annotation) => (annotation, false),
            None => match self.result_annotation(var, at) {
                Some(annotation) => (annotation, true),
                None => return,
            },
        };
        if self.conform(ty, annotation, false, span) == Status::Contradicted {
            let (found, annotation) = self.pair(ty, annotation);
            self.problem(Problem::Annotation {
                span,
                found,
                annotation,
                result,
            });
        }
    }

    /// Relate a value at `span` to the type it's checked against, strictly if
    /// `strict` (see [`Self::relate`]), recording the check if it can't be
    /// decided. A contradiction is the caller's to report.
    fn conform(&mut self, ty: TypeId, expected: TypeId, strict: bool, span: Span) -> Status {
        let (status, unsettled) = self.relate(ty, expected, strict, |solver, outcome| {
            let unsettled = (outcome.status == Status::Unresolved)
                .then(|| self.unsettled(span, solver, &outcome));
            (outcome.status, unsettled)
        });
        if let Some(unsettled) = unsettled {
            self.settle_unresolved(unsettled);
        }
        status
    }

    /// The declared result a function's result variable is checked against: a
    /// def's, or a `do` block's written one
    fn result_annotation(&mut self, var: VarId, at: At) -> Option<TypeId> {
        let data = self.ir.var(var);
        if data.origin != Origin::Result {
            return None;
        }
        let func = self.ir.func(data.owner);
        if func
            .signature
            .as_ref()
            .is_some_and(|sig| sig.result.is_some())
        {
            return None;
        }
        let result = self.declared_at(data.owner, at)?.result;
        (result != self.db.unknown()).then_some(result)
    }

    /// What a function's result variable is expected to be: its declared result,
    /// or for a `do` block whose result is inferred, what the rules it's passed
    /// to expect alike (see [`Flow::expect_result`])
    fn result_expectation(&mut self, var: VarId, at: At) -> Option<TypeId> {
        if let Some(result) = self.result_annotation(var, at) {
            return Some(result);
        }
        let data = self.ir.var(var);
        if data.origin != Origin::Result {
            return None;
        }
        let signature = self.ir.func(data.owner).signature.as_ref()?;
        self.expected.get(&signature.result?)?.ty
    }

    /// A function's declared type, a `do` block's with its omitted channels as
    /// their signature variables are joined at `at`
    fn declared_at(&mut self, func: FuncId, at: At) -> Option<Function> {
        let declared = self.declared[func.index()].as_ref()?.clone();
        let ir = self.ir;
        let Some(signature) = &ir.func(func).signature else {
            return Some(declared);
        };
        let own: Vec<TypeId> = [signature.input, signature.output]
            .into_iter()
            .flatten()
            .map(|var| self.joined(var, at))
            .collect();
        Some(instantiate_block(self.db, &declared, &own))
    }

    /// The ambient channels a function's calls pass, when it declares them. A `do`
    /// block's omitted channels are inferred like its parameters, as what the
    /// calls it's passed to give them, which its block then depends on. A unit's
    /// top level has those of its mode (see [`Flow::top_channels`]).
    fn channels(&mut self, at: At) -> (Option<TypeId>, Option<TypeId>) {
        let Some(declared) = self.declared_at(at.func, at) else {
            return match self.ir.func(at.func).kind {
                FuncKind::Module(unit) => self.top_channels(unit),
                _ => (None, None),
            };
        };
        let signature = self.ir.func(at.func).signature.as_ref();
        let (input, output) = signature.map_or((None, None), |sig| (sig.input, sig.output));
        let written = output.and_then(|var| Some((var, self.template(var, at)?)));
        let mut channel = |var: Option<VarId>, declared| match var {
            Some(var) => Some(self.joined(var, at)),
            None => declared,
        };
        let input = channel(input, declared.input);
        let output = match written {
            None => channel(output, declared.output),
            Some((var, template)) => {
                let written = self.written_items(var, at);
                let items: Vec<TypeId> = written.iter().map(|&(ty, _)| ty).collect();
                Some(self.db.instantiate(template.body, &items))
            }
        };
        (input, output)
    }

    /// A unit's top-level channels. A module has none, as `Value`: any strand may
    /// import it, and the runtime isolates its body. A script or REPL turn has the
    /// embedding's script channels, `strand.ScriptIn` and `strand.ScriptOut`,
    /// which are dynamic when nothing is nominated or `strand` isn't checked.
    fn top_channels(&self, unit: UnitId) -> (Option<TypeId>, Option<TypeId>) {
        let module = (self.tables.info(unit).source)
            .is_none_or(|source| matches!(source.mode, Mode::Module { .. }));
        if module {
            let top = Some(self.db.top());
            return (top, top);
        }
        let channel = |role| {
            let decl = self.designated(role)?;
            Some(self.db.intern(Type::Decl(decl)))
        };
        (
            channel(Designated::ScriptIn),
            channel(Designated::ScriptOut),
        )
    }

    /// The ambient channels a call passes: the caller's, or `Value` for each to
    /// a callee that runs without them. A `do` block's output whose writes
    /// infer its items is passed open.
    fn passed_channels(&mut self, at: At, isolated: bool) -> (Option<TypeId>, Ambient) {
        if isolated {
            return (Some(self.db.top()), Ambient::Closed(Some(self.db.top())));
        }
        if let Some(template) = self.step_template(at) {
            return (self.channels(at).0, Ambient::Open(template));
        }
        let (input, output) = self.channels(at);
        (input, Ambient::Closed(output))
    }

    /// The template of the running `do` block's output, if its writes infer its
    /// items, making the block depend on it
    fn step_template(&mut self, at: At) -> Option<Template> {
        let var = self.step_output(at)?;
        self.template(var, at)
    }

    /// The signature variable of the running `do` block's output, if its
    /// signature leaves that to the call it's passed to
    fn step_output(&self, at: At) -> Option<VarId> {
        self.ir.func(at.func).signature.as_ref()?.output
    }

    /// Whether a signature variable is a `do` block's output
    fn block_output(&self, var: VarId) -> bool {
        self.signatures.get(&var).is_some_and(|&func| {
            self.ir
                .func(func)
                .signature
                .as_ref()
                .is_some_and(|signature| signature.output == Some(var))
        })
    }

    /// The template a call gave a `do` block's output, by its signature
    /// variable, unless calls gave it different ones, making the block depend on
    /// it
    fn template(&mut self, var: VarId, at: At) -> Option<Template> {
        let written = self.written.entry(var).or_default();
        written.readers.insert((at.block, at.ctx));
        match &written.template {
            Templated::Some(template) => Some(template.clone()),
            Templated::None | Templated::Conflicting => None,
        }
    }

    /// What a `do` block's writes gave each slot of its output's template, by
    /// its signature variable, making the block depend on it
    fn written_items(&mut self, var: VarId, at: At) -> Vec<(TypeId, Vec<Span>)> {
        let written = self.written.entry(var).or_default();
        written.readers.insert((at.block, at.ctx));
        written.items.clone()
    }

    /// Join a template a call gives a `do` block's output into what calls gave
    /// it, queueing its readers if that changed
    fn join_template(&mut self, var: VarId, template: Template) {
        if self.observing() {
            return;
        }
        let bottom = self.db.bottom();
        let written = self.written.entry(var).or_default();
        let joined = match &written.template {
            Templated::None => {
                written.items = vec![(bottom, Vec::new()); template.kinds.len()];
                Templated::Some(template)
            }
            Templated::Some(other) if *other == template => return,
            Templated::Some(_) => Templated::Conflicting,
            Templated::Conflicting => return,
        };
        trace!(
            "template of {}: {}",
            self.var_name(var),
            match &joined {
                Templated::Some(template) => self.show(template.body),
                _ => "conflicting".into(),
            }
        );
        let written = self.written.get_mut(&var).expect("just entered");
        written.template = joined;
        let readers = written.readers.clone();
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Join what a step of a `do` block wrote into each slot of its output's
    /// template, with the spans of the calls that wrote it, queueing its readers
    /// if that grew
    fn join_written(&mut self, var: VarId, items: Vec<(TypeId, Vec<Span>)>) {
        if self.observing() {
            return;
        }
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let Some(written) = self.written.get_mut(&var) else {
            return;
        };
        let mut grew = false;
        for ((joined, spans), (ty, written)) in written.items.iter_mut().zip(items) {
            let new = solver.lub(*joined, ty);
            if new != *joined {
                *joined = new;
                grew = true;
            }
            for span in written {
                if !spans.contains(&span) {
                    spans.push(span);
                }
            }
        }
        if !grew {
            return;
        }
        let readers = written.readers.clone();
        trace!("written into {}", self.var_name(var));
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    fn observing(&self) -> bool {
        self.results.is_some()
    }

    fn enqueue(&mut self, block: BlockId, ctx: CtxId) {
        // A settle run stops where its region ends
        let exit = self.settling.as_ref().map(|settling| settling.region.exit);
        if !self.observing() && exit != Some(block) {
            self.queue
                .insert((self.layout.blocks.rank[block.index()], block, ctx));
        }
    }

    /// Record what a reference or binding of `var` at `span` saw
    fn record(&mut self, span: Span, role: Role, var: VarId, fact: Fact) {
        let named = matches!(
            self.ir.var(var).origin,
            Origin::Source(..) | Origin::Field(_)
        );
        let seen = Seen {
            fact,
            detail: if named {
                Detail::Var(var)
            } else {
                Detail::None
            },
        };
        self.log(span, role, seen);
    }

    /// Log what was seen at `span`, if the check was asked for an analysis
    pub(super) fn log(&mut self, span: Span, role: Role, seen: Seen) {
        if !self.logging || span == INVALID_SPAN {
            return;
        }
        if let Some(results) = &mut self.results {
            results.facts.push(((span, role), seen));
        }
    }

    /// Continue to `target` from a block in `ctx`, leaving any `finally` bodies the
    /// target isn't in
    fn flow(&mut self, ctx: CtxId, target: BlockId, state: State) {
        let depth = self.ir.block(target).depth;
        let ctx = self.contexts.truncate(ctx, depth);
        self.merge(target, ctx, state);
    }

    /// Join a state into a block's, queueing the block if it grew. What's dead at
    /// its entry is forgotten first, so it doesn't grow with values nothing reads.
    fn merge(&mut self, block: BlockId, ctx: CtxId, mut state: State) {
        if self.observing() {
            return;
        }
        // A settle run reads its region's result at the exit, where nothing else
        // does
        if self
            .settling
            .as_ref()
            .is_none_or(|settling| settling.region.exit != block)
        {
            self.mask(block, &mut state);
        }
        let key = (block, ctx);
        let Some(entry) = self.states.get_mut(&key) else {
            trace!(
                "enter {}: {}",
                self.place(block, ctx),
                self.render_state(block, &state)
            );
            let widenings = match self.layout.blocks.widens[block.index()] {
                true => vec![Widening::default(); state.vars.len()].into(),
                false => Box::default(),
            };
            self.states.insert(key, Entry { state, widenings });
            self.enqueue(block, ctx);
            return;
        };
        assert_eq!(
            entry.state.stack.len(),
            state.stack.len(),
            "b{} is entered at two stack depths",
            block.index()
        );
        let bottom = self.db.bottom();
        let db = self.db;
        let ir = self.ir;
        let scope = &self.scope;
        let settings = &self.tables.info(self.unit).settings;
        let verdicts = self.verdicts;
        let observing = self.results.is_some();
        #[cfg(feature = "debug")]
        let tables = self.tables;
        let gas = Gas::default();
        let mut solver = None;
        macro_rules! solver {
            () => {
                solver.get_or_insert_with(|| {
                    build_solver(
                        db,
                        &gas,
                        scope,
                        settings,
                        verdicts,
                        observing,
                        #[cfg(feature = "debug")]
                        tables,
                    )
                })
            };
        }
        let mut grew = false;
        let func = ir.block(block).func;
        for (slot, (old, new)) in entry.state.vars.iter_mut().zip(&state.vars).enumerate() {
            let old_ty = old.ty;
            if old_ty != new.ty {
                let ty = if let Some(widening) = entry.widenings.get_mut(slot) {
                    let var = self.layout.vars[func.index()][slot];
                    let solver = solver!();
                    let joined = solver.lub(old_ty, new.ty);
                    let widened = widening.join(solver, old_ty, new.ty);
                    if widened != joined {
                        settle::annotation_of(ir, db, var).unwrap_or(widened)
                    } else {
                        widened
                    }
                } else if new.ty == bottom {
                    old_ty
                } else if old_ty == bottom {
                    new.ty
                } else {
                    solver!().lub(old_ty, new.ty)
                };
                if ty != old_ty {
                    old.ty = ty;
                    grew = true;
                }
            }
            let may = old.may | new.may;
            if may != old.may {
                old.may = may;
                grew = true;
            }
            let link = Self::same_link(bottom, (old_ty, old.link), (new.ty, new.link));
            if link != old.link {
                old.link = link;
                grew = true;
            }
        }
        for (old, new) in entry.state.stack.iter_mut().zip(&state.stack) {
            let old_ty = old.ty;
            if old_ty != new.ty {
                let ty = if new.ty == bottom {
                    old_ty
                } else if old_ty == bottom {
                    new.ty
                } else {
                    solver!().lub(old_ty, new.ty)
                };
                if ty != old_ty {
                    old.ty = ty;
                    grew = true;
                }
            }
            let link = Self::same_link(bottom, (old_ty, old.link), (new.ty, new.link));
            if link != old.link {
                old.link = link;
                grew = true;
            }
        }
        let dup = entry.state.dup && state.dup;
        if dup != entry.state.dup {
            entry.state.dup = dup;
            grew = true;
        }
        // Check which groups remain linked before joining them, so unlinked
        // groups are cleared directly
        let mut linked = vec![false; entry.state.groups.len()];
        for link in entry
            .state
            .vars
            .iter()
            .map(|var| var.link)
            .chain(entry.state.stack.iter().map(|operand| operand.link))
            .flatten()
        {
            linked[link.group.index()] = true;
        }
        for ((old, new), is_linked) in entry.state.groups.iter_mut().zip(&state.groups).zip(linked)
        {
            if !is_linked {
                if !old.columns.is_empty() {
                    old.columns.clear();
                    grew = true;
                }
                continue;
            }
            if old == new {
                continue;
            }
            for (column, other) in old.columns.iter_mut().zip(&new.columns) {
                for (cell, &ty) in column.iter_mut().zip(other) {
                    if *cell == ty || ty == bottom {
                        continue;
                    }
                    let joined = if *cell == bottom {
                        ty
                    } else {
                        solver!().lub(*cell, ty)
                    };
                    if joined != *cell {
                        *cell = joined;
                        grew = true;
                    }
                }
            }
            if new.columns.len() > old.columns.len() {
                old.columns
                    .extend_from_slice(&new.columns[old.columns.len()..]);
                grew = true;
            }
        }
        drop(solver);
        if grew {
            trace!(
                "grow {}: {}",
                self.place(block, ctx),
                self.render_state(block, &self.states[&key].state)
            );
            self.enqueue(block, ctx);
        }
    }

    /// Reset each slot dead at a block's entry, and each group nothing left links to
    fn mask(&self, block: BlockId, state: &mut State) {
        let live = &self.layout.live[block.index()];
        let bottom = self.db.bottom();
        for (slot, var) in state.vars.iter_mut().enumerate() {
            if !live[slot] {
                *var = VarState {
                    ty: bottom,
                    may: May::empty(),
                    link: None,
                };
            }
        }
        Self::unlinked_groups(state);
    }

    /// Reset each group that no slot or operand links to, which nothing can
    /// correlate through until an unpack replaces it
    fn unlinked_groups(state: &mut State) {
        let mut linked = vec![false; state.groups.len()];
        let links = state
            .vars
            .iter()
            .map(|var| var.link)
            .chain(state.stack.iter().map(|operand| operand.link))
            .flatten();
        for link in links {
            linked[link.group.index()] = true;
        }
        for (group, linked) in state.groups.iter_mut().zip(linked) {
            if !linked {
                *group = Group::default();
            }
        }
    }

    /// The link two paths' values keep where they join: the one both have, or
    /// one's where the other holds no value
    fn same_link(
        bottom: TypeId,
        old: (TypeId, Option<Link>),
        new: (TypeId, Option<Link>),
    ) -> Option<Link> {
        match (old, new) {
            ((_, old), (_, new)) if old == new => old,
            ((ty, _), (_, new)) if ty == bottom => new,
            ((_, old), (ty, _)) if ty == bottom => old,
            _ => None,
        }
    }

    /// Join a value into a variable's joined type, queueing its readers if it grew.
    /// It widens as a join at a widening point does, an annotated variable to its
    /// annotation.
    fn join(&mut self, var: VarId, ty: TypeId) {
        if self.observing() {
            return;
        }
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let annotation = self.annotation(var);
        let accumulator = self.accumulator(var);
        let old = accumulator.ty;
        let joined = solver.lub(old, ty);
        let new = match (accumulator.widening.join(&solver, old, ty), annotation) {
            (widened, Some(annotation)) if widened != joined => annotation,
            (widened, _) => widened,
        };
        if new == old {
            return;
        }
        accumulator.ty = new;
        let readers = accumulator.readers.clone();
        trace!("accumulate {}: {}", self.var_name(var), self.show(new));
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// A variable's slot in its owner's states
    fn slot(&self, var: VarId) -> usize {
        let owner = self.ir.var(var).owner;
        self.layout.slots[&(owner, var)]
    }

    /// The slot of a capture the running function caches
    fn cached(&self, at: At, var: VarId) -> Option<usize> {
        if self.ir.var(var).owner == at.func {
            return None;
        }
        self.layout.slots.get(&(at.func, var)).copied()
    }

    /// A variable's accumulator, made bottom if it has none yet
    fn accumulator(&mut self, var: VarId) -> &mut Accumulator {
        let bottom = self.db.bottom();
        self.accumulators.entry(var).or_insert_with(|| Accumulator {
            ty: bottom,
            widening: Widening::default(),
            readers: FxHashSet::default(),
        })
    }

    /// Give a `do` block's parameter or channel what `source` concludes for it,
    /// in place of what it concluded before: a rule passes a block what it
    /// finds while the block's result isn't known, and again once it is, and
    /// only the last stands. The variable's type is the join of what each
    /// source last gave. If that's no longer above what it was, what the block
    /// found with the earlier type is forgotten, and it runs again from its
    /// entry. A variable replaced too often joins what it's given from then on,
    /// which widens.
    fn give(&mut self, var: VarId, source: Source, ty: TypeId) {
        /// How often a variable is replaced
        const REPLACED: u32 = 16;
        if self.observing() {
            return;
        }
        let epoch = self.epoch;
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let given = self.given.entry(var).or_default();
        if given.replaced >= REPLACED {
            return self.join(var, ty);
        }
        // What one run of a block gives it more than once, as each alternative
        // of a callee's union does, is joined
        match given.sources.iter_mut().find(|(from, ..)| *from == source) {
            Some((_, at, given)) => {
                let new = match *at == epoch {
                    true => solver.lub(*given, ty),
                    false => ty,
                };
                *at = epoch;
                if *given == new {
                    return;
                }
                *given = new;
            }
            None => given.sources.push((source, epoch, ty)),
        }
        let bottom = self.db.bottom();
        let new = given
            .sources
            .iter()
            .fold(bottom, |joined, &(.., ty)| solver.lub(joined, ty));
        let old = self.accumulator(var).ty;
        if new == old {
            return;
        }
        let grew = self.below(old, new);
        let accumulator = self.accumulator(var);
        accumulator.ty = new;
        let readers = accumulator.readers.clone();
        trace!(
            "{} {}: {}",
            if grew { "accumulate" } else { "replace" },
            self.var_name(var),
            self.show(new)
        );
        if !grew {
            self.given.entry(var).or_default().replaced += 1;
            if let Some(&block) = self.signatures.get(&var) {
                self.restart(block);
            }
        }
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Have a `do` block's result, by its signature variable, be checked against
    /// what `source` expects of it, in place of what it expected before. The
    /// result is checked against what every source expects alike, or nothing if
    /// they differ. When that changes, what the block found is forgotten, its
    /// result included, and it runs again from its entry. One that changes too
    /// often is checked against nothing from then on.
    fn expect_result(&mut self, var: VarId, source: Source, ty: Option<TypeId>) {
        /// How often what's expected of a result changes
        const CHANGED: u32 = 16;
        if self.observing() {
            return;
        }
        let epoch = self.epoch;
        let expected = self.expected.entry(var).or_default();
        if expected.changed >= CHANGED {
            return;
        }
        // What one run of a block expects more than once is expected only if
        // it's expected alike
        match expected
            .sources
            .iter_mut()
            .find(|(from, ..)| *from == source)
        {
            Some((_, at, old)) => {
                let new = match *at == epoch && *old != ty {
                    true => None,
                    false => ty,
                };
                *at = epoch;
                if *old == new {
                    return;
                }
                *old = new;
            }
            None => expected.sources.push((source, epoch, ty)),
        }
        let mut sources = expected.sources.iter().map(|&(.., ty)| ty);
        let first = sources.next().flatten();
        let new = first.filter(|&first| sources.all(|ty| ty == Some(first)));
        if new == expected.ty {
            return;
        }
        expected.changed += 1;
        let new = match expected.changed >= CHANGED {
            true => None,
            false => new,
        };
        expected.ty = new;
        trace!(
            "expect {}: {}",
            self.var_name(var),
            new.map_or("nothing".into(), |ty| self.show(ty))
        );
        let Some(&func) = self.result_funcs.get(&var) else {
            return;
        };
        let bottom = self.db.bottom();
        let accumulator = self.accumulator(var);
        accumulator.ty = bottom;
        accumulator.widening = Widening::default();
        let readers = accumulator.readers.clone();
        self.restart(func);
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Forget what a function's blocks, and those of the functions in it, have
    /// found, and run it again from its entry
    fn restart(&mut self, func: FuncId) {
        let ir = self.ir;
        let within = |block: BlockId| {
            let mut next = Some(ir.block(block).func);
            while let Some(id) = next {
                if id == func {
                    return true;
                }
                next = ir.func(id).parent;
            }
            false
        };
        self.states.retain(|&(block, _), _| !within(block));
        self.queue.retain(|&(_, block, _)| !within(block));
        self.unsettled.retain(|&(block, _), _| !within(block));
        self.defaulted.retain(|&(block, _, _)| !within(block));
        self.gaps.retain(|&(block, _)| !within(block));
        self.passes.retain(|&(block, _), _| !within(block));
        let funcs: Vec<FuncId> = self
            .run
            .funcs
            .iter()
            .copied()
            .filter(|&id| within(ir.func(id).entry))
            .collect();
        for id in funcs {
            self.enter(id);
        }
    }

    /// Enter a function with nothing assigned
    fn enter(&mut self, id: FuncId) {
        let bottom = self.db.bottom();
        let func = self.ir.func(id);
        // A cached capture is loaded before it's read
        let vars = self.layout.vars[id.index()]
            .iter()
            .map(|&var| {
                let data = self.ir.var(var);
                VarState {
                    ty: bottom,
                    may: if data.owner != id || data.flags.contains(VarFlags::BOTTOM) {
                        May::empty()
                    } else {
                        May::UNASSIGNED
                    },
                    link: None,
                }
            })
            .collect();
        let state = State {
            vars,
            stack: Vec::new(),
            dup: false,
            groups: vec![Group::default(); func.groups as usize],
        };
        self.merge(func.entry, CtxId::ROOT, state);
    }

    /// Whether `func` is a `do` block with a parameter or channel left to the
    /// calls it's passed to that's still bottom, other than an output its writes
    /// infer
    fn awaits_signature(&self, func: FuncId) -> bool {
        let Some(signature) = &self.ir.func(func).signature else {
            return false;
        };
        let bottom = self.db.bottom();
        signature
            .params
            .iter()
            .copied()
            .chain([signature.input, signature.output])
            .flatten()
            .filter(|var| {
                !self
                    .written
                    .get(var)
                    .is_some_and(|written| matches!(written.template, Templated::Some(_)))
            })
            .any(|var| {
                self.accumulators
                    .get(&var)
                    .is_none_or(|accumulator| accumulator.ty == bottom)
            })
    }

    /// Make each parameter and channel of the given `do` blocks that's still
    /// bottom dynamic, saying whether there was one. In a sound body, each
    /// instead takes `Value`, as a def's omitted channel is seen there.
    fn dynamic_signatures(&mut self, funcs: &[FuncId]) -> bool {
        let bottom = self.db.bottom();
        let unknown = match self.settings().sound_bodies() {
            true => self.db.top(),
            false => self.db.unknown(),
        };
        let [input, output] = [unknown; 2];
        let ir = self.ir;
        let vars: Vec<(VarId, TypeId)> = self
            .run
            .funcs
            .iter()
            .filter(|func| funcs.contains(func))
            .filter_map(|&id| ir.func(id).signature.as_ref())
            .flat_map(|signature| {
                signature
                    .params
                    .iter()
                    .map(|&var| (var, unknown))
                    .chain([(signature.input, input), (signature.output, output)])
                    .filter_map(|(var, ty)| Some((var?, ty)))
            })
            // An output its writes infer has no other source
            .filter(|(var, _)| {
                !self
                    .written
                    .get(var)
                    .is_some_and(|written| matches!(written.template, Templated::Some(_)))
            })
            .filter(|(var, _)| {
                self.accumulators
                    .get(var)
                    .is_none_or(|acc| acc.ty == bottom)
            })
            .collect();
        for &(var, ty) in &vars {
            trace!("no call gives {}", self.var_name(var));
            self.give(var, Source::Dynamic, ty);
        }
        !vars.is_empty()
    }

    /// A variable's joined type, without making a block depend on it
    fn peek(&mut self, var: VarId) -> TypeId {
        self.accumulator(var).ty
    }

    /// A variable's joined type, making the block depend on it
    fn joined(&mut self, var: VarId, at: At) -> TypeId {
        let accumulator = self.accumulator(var);
        accumulator.readers.insert((at.block, at.ctx));
        accumulator.ty
    }

    fn run(&mut self, block: BlockId, ctx: CtxId) {
        let Some(mut state) = self
            .states
            .get(&(block, ctx))
            .map(|entry| entry.state.clone())
        else {
            return;
        };
        if !self.observing() {
            self.unsettled.remove(&(block, ctx));
            self.gaps.remove(&(block, ctx));
            self.passes.remove(&(block, ctx));
        }
        self.epoch += 1;
        trace!(
            "run {}{}: {}",
            self.place(block, ctx),
            if self.observing() { " (final)" } else { "" },
            self.render_state(block, &state)
        );
        let ir = self.ir;
        let data = ir.block(block);
        let func = ir.func(data.func);
        self.current = Some(data.func);
        self.escaped.clone_from(&data.escaped);
        let at = At {
            block,
            ctx,
            func: data.func,
        };
        if block == func.entry {
            if self
                .variant
                .as_ref()
                .is_some_and(|variant| variant.func == at.func)
            {
                if !self.bind_overload(at, &mut state) {
                    return;
                }
            } else {
                self.bind_params(at, &mut state);
            }
        }
        if block == func.exit {
            // A non-local return's value
            let returned = self.joined(func.result, at);
            let fact = &mut state.vars[self.slot(func.result)];
            fact.ty = self.lub(fact.ty, returned);
        }
        for (index, step) in data.steps.iter().enumerate() {
            if throws(step) {
                self.raise(at.ctx, data.handler, &state);
            }
            if !self.step(at, &mut state, step) {
                self.unreachable(at.block, index);
                return;
            }
        }
        self.terminal(at, state);
        self.unreachable(at.block, data.steps.len());
    }

    /// In the final pass, warn about the code a call decided never to return
    /// makes unreachable, if one ended the path at the step `index` of `block`,
    /// or past its last step, at its terminal
    fn unreachable(&mut self, block: BlockId, index: usize) {
        let Some(Divergence {
            span: call,
            decided: true,
        }) = self.diverged
        else {
            return;
        };
        if !self.observing() {
            return;
        }
        let data = self.ir.block(block);
        let span = match data.steps.get(index) {
            // The call is the whole statement: what's unreachable is what follows
            Some(Step::Eval(value) | Step::Push(value)) if value.span == call => None,
            Some(Step::Assign(Target::Var { var, value }))
                if value.span == call
                    && !matches!(self.ir.var(*var).origin, Origin::Source(..)) =>
            {
                None
            }
            // An assignment through `(set)` or `(assign)` is that call
            Some(Step::Assign(Target::Field { span, .. } | Target::Index { span, .. }))
                if *span == call =>
            {
                None
            }
            Some(step) => Some(step_span(step)),
            None => Some(data.terminal.span()),
        };
        let span = span.or_else(|| {
            // What lowering made up, as an assignment's `nil` value, isn't code
            data.steps[index + 1..]
                .iter()
                .filter(|step| {
                    !matches!(
                        step,
                        Step::Eval(value) | Step::Push(value) | Step::Assign(Target::Var { value, .. })
                            if value.synthetic
                    )
                })
                .map(step_span)
                .chain([data.terminal.span()])
                .find(|&span| span != INVALID_SPAN)
        });
        if let Some(span) = span.filter(|&span| span != INVALID_SPAN) {
            self.problem(Problem::Unreachable { span, call });
        }
    }

    /// Join a state into a handler, with the exception alone on the stack. Which
    /// exceptions a body raises isn't modeled, so the exception is `Value`.
    fn raise(&mut self, ctx: CtxId, handler: Option<BlockId>, state: &State) {
        let Some(handler) = handler else {
            return;
        };
        let state = State {
            vars: state.vars.clone(),
            stack: vec![Operand::new(self.db.top())],
            dup: false,
            groups: state.groups.clone(),
        };
        self.flow(ctx, handler, state);
    }

    /// The operands of a step or terminal's holes, popped from the stack in
    /// evaluation order
    fn operands(state: &mut State, count: usize) -> VecDeque<TypeId> {
        let at = state
            .stack
            .len()
            .checked_sub(count)
            .expect("an operand for each hole");
        state.stack.drain(at..).map(|operand| operand.ty).collect()
    }

    /// A call at `span` gave bottom, so the running step or terminal ends its
    /// path: for good if it's `decided` never to return, and otherwise until what
    /// it waits on grows. The first such call is the one it stops at.
    fn diverge(&mut self, span: Span, decided: bool) {
        if self.diverged.is_none() {
            trace!(
                "{}: {}",
                self.tables.locate(self.unit, span),
                match decided {
                    true => "never returns",
                    false => "gives nothing yet",
                }
            );
            self.diverged = Some(Divergence { span, decided });
        }
    }

    /// Apply a step. Returns whether its end is reachable: not if its pattern
    /// can't match, its narrowing leaves nothing, or a call in it gives bottom.
    fn step(&mut self, at: At, state: &mut State, step: &Step) -> bool {
        state.dup = false;
        self.diverged = None;
        match step {
            Step::Let { pattern, value } => {
                let link = self.source_link(at, state, value);
                let source = self.source_var(at, value);
                let mut operands = Self::operands(state, holes(value));
                let expected = match *pattern {
                    Pattern::Bind(var) => self.annotation(var),
                    Pattern::Unpack { .. } => None,
                };
                let iteratee = match *pattern {
                    Pattern::Bind(var) if self.ir.var(var).flags.contains(VarFlags::ITERATEE) => {
                        Some(value.span)
                    }
                    _ => None,
                };
                let outer = mem::replace(&mut self.iteratee, iteratee);
                let ty = self.expect(at, state, &mut operands, value, expected);
                self.iteratee = outer;
                if self.diverged.is_some() {
                    return false;
                }
                let bound = self.bind(at, state, pattern, (ty, source), value.span, true);
                if let Pattern::Bind(var) = *pattern {
                    self.relink(at, state, var, link);
                }
                return bound;
            }
            Step::Assign(target) => {
                let value = target.value();
                let count = match target {
                    Target::Var { .. } | Target::Import { .. } => 0,
                    Target::Field { object, .. } => holes(object),
                    Target::Index { object, args, .. } => holes(object) + holes(args[0].pos()),
                };
                let link = self.source_link(at, state, value);
                let mut operands = Self::operands(state, count + holes(value));
                match *target {
                    Target::Var { var, .. } => {
                        let expected = match self.annotation(var) {
                            Some(annotation) => Some(annotation),
                            None => self.result_expectation(var, at),
                        };
                        let ty = self.expect(at, state, &mut operands, value, expected);
                        if self.diverged.is_some() {
                            return false;
                        }
                        self.assign(at, state, var, ty, value.span);
                        self.relink(at, state, var, link);
                    }
                    Target::Field {
                        ref object,
                        member,
                        value: ref item,
                        span,
                    } => {
                        self.set(at, state, &mut operands, object, member, item, span);
                    }
                    Target::Index {
                        ref object,
                        ref args,
                        span,
                    } => {
                        self.assign_index(at, state, &mut operands, object, &args[..], span);
                    }
                    Target::Import {
                        module, item, span, ..
                    } => {
                        let expected = self.written_import(module, item, span);
                        let ty = self.expect(at, state, &mut operands, value, expected);
                        if self.diverged.is_some() {
                            return false;
                        }
                        match expected {
                            Some(expected) => self.store(at, ty, expected, value.span),
                            None if self.observing() && span != INVALID_SPAN => {
                                self.problem(Problem::MemberUse {
                                    span,
                                    name: self.db.symbol(item).to_owned(),
                                    misuse: MemberUse::Module,
                                });
                            }
                            None => {}
                        }
                    }
                }
            }
            Step::Default { var, value } => {
                // In a variant, a parameter every call passes has no default, and
                // one none passes has only its default
                let presence = self.presence(at, *var);
                if presence == Some(Presence::Present) {
                    return true;
                }
                let mut operands = Self::operands(state, holes(value));
                let annotation = self.annotation(*var);
                // Without an annotation, what the default leaves open may be
                // what the item has where it's present
                let present = (annotation.is_none() && self.ir.var(*var).owner == at.func)
                    .then(|| state.vars[self.slot(*var)].ty)
                    .filter(|&ty| ty != self.db.bottom() && !self.db.contains_unknown(ty));
                let ty = match present {
                    Some(present) => self.default_above(at, state, &mut operands, value, present),
                    None => self.expect(at, state, &mut operands, value, annotation),
                };
                if self.diverged.is_some() {
                    return false;
                }
                let ty = match (presence, self.db.literal(ty)) {
                    (Some(Presence::Absent), Some(Literal::Nil | Literal::Sym(_))) => ty,
                    _ => self.default(*var, ty, value.span),
                };
                trace!("default {}: {}", self.var_name(*var), self.show(ty));
                let data = self.ir.var(*var);
                if data.owner == at.func {
                    let slot = self.slot(*var);
                    state.vars[slot].ty = self.lub(state.vars[slot].ty, ty);
                    // Where the item is absent, each column has bottom for it
                    if let Some(link) = state.vars[slot].link {
                        let row = link.row as usize;
                        let group = &mut state.groups[link.group.index()];
                        for column in &mut group.columns {
                            column[row] = self.lub(column[row], ty);
                        }
                    }
                }
                if self.publishes(at, *var) {
                    self.join(*var, ty);
                }
            }
            Step::Eval(value) => {
                let mut operands = Self::operands(state, holes(value));
                self.eval(at, state, &mut operands, value);
            }
            Step::Push(value) => {
                let link = self.source_link(at, state, value);
                let mut operands = Self::operands(state, holes(value));
                let ty = self.eval(at, state, &mut operands, value);
                state.stack.push(Operand { ty, link });
            }
            Step::Dup => {
                let top = *state.stack.last().expect("a value to duplicate");
                state.stack.push(top);
                state.dup = true;
            }
            Step::Pop => {
                state.stack.pop().expect("a value to discard");
            }
            Step::Assume(assume) => return self.assume(at, state, assume),
            Step::Capture(funcs) => {
                for &func in funcs {
                    for &var in &self.ir.func(func).escapes {
                        self.escape(state, var);
                        let slot = self.slot(var);
                        self.escaped.set(slot, true);
                    }
                }
            }
            &Step::Escape {
                span,
                kind,
                except,
                supers,
            } => {
                for &var in &self.ir.func(at.func).fields {
                    if Some(var) != except {
                        self.publish_field(state, var, span, kind);
                    }
                }
                if supers {
                    for &var in &self.ir.func(at.func).supers {
                        self.require_super(state, var, span, kind);
                    }
                }
            }
            Step::Cache(vars) => {
                for &var in vars {
                    let ty = self.joined(var, at);
                    state.vars[self.layout.slots[&(at.func, var)]].ty = ty;
                }
            }
        }
        self.diverged.is_none()
    }

    /// A variable escapes through a function being created: what its owner holds
    /// joins its accumulator, and every assignment after does too. A type that
    /// doesn't fit its annotation, such as one with a default's sentinel, joins
    /// with the annotation.
    fn escape(&mut self, state: &State, var: VarId) {
        let ty = state.vars[self.slot(var)].ty;
        let ty = match self.annotation(var) {
            Some(annotation) if self.holds(ty, annotation) == Status::Contradicted => {
                self.lub(annotation, ty)
            }
            _ => ty,
        };
        self.join(var, ty);
    }

    /// An `(init)`'s receiver becomes observable at `span` while a field's variable
    /// holds what it does: reported if that doesn't fit the field's annotation,
    /// strictly, since a member that doesn't is what the field may still hold,
    /// such as a default's sentinel.
    /// Anything may assign the field from here on, so the variable takes the
    /// annotation.
    fn publish_field(&mut self, state: &mut State, var: VarId, span: Span, kind: EscapeKind) {
        let slot = self.slot(var);
        let ty = state.vars[slot].ty;
        let Some(annotation) = self.annotation(var) else {
            state.vars[slot].ty = self.db.unknown();
            return;
        };
        if self.observing()
            && ty != self.db.bottom()
            && self.conform(ty, annotation, true, span) == Status::Contradicted
        {
            let Origin::Field(key) = self.ir.var(var).origin else {
                unreachable!("an `(init)` tracks fields")
            };
            let hash = if key.private { "#" } else { "" };
            let field = format!("{hash}{}", self.db.symbol(key.name));
            let (found, annotation) = self.pair(ty, annotation);
            self.problem(Problem::Uninitialized {
                span,
                field,
                found,
                annotation,
                kind,
            });
        }
        state.vars[slot].ty = annotation;
    }

    /// An `(init)`'s receiver becomes observable at `span`: reported unless a
    /// superclass's flag says it's initialized. It's reported once, so the flag
    /// says so from here on.
    fn require_super(&mut self, state: &mut State, var: VarId, span: Span, kind: EscapeKind) {
        let slot = self.slot(var);
        let ty = state.vars[slot].ty;
        let initialized = self.db.intern(Type::Literal(Literal::Bool(true)));
        if self.observing()
            && ty != self.db.bottom()
            && self.holds(ty, initialized) != Status::Proven
        {
            let Origin::Super(class) = self.ir.var(var).origin else {
                unreachable!("an `(init)` tracks superclasses")
            };
            let class = self.shown(self.db.intern(Type::Decl(class)));
            self.problem(Problem::SuperUninitialized { span, class, kind });
        }
        state.vars[slot].ty = initialized;
    }

    /// Whether assigning a variable joins its accumulator: an ivar's assignment by
    /// another function, or by its owner where it may have escaped
    fn publishes(&self, at: At, var: VarId) -> bool {
        let data = self.ir.var(var);
        data.flags.contains(VarFlags::INTERPROCEDURAL)
            && (data.owner != at.func || self.escaped(var))
    }

    /// Whether the running function, which owns a variable, reads it from its
    /// accumulator: it's exported, or volatile and may have escaped, so another
    /// function may have assigned it
    fn reads_through(&self, var: VarId) -> bool {
        let flags = self.ir.var(var).flags;
        flags.contains(VarFlags::EXPORTED)
            || (flags.contains(VarFlags::VOLATILE) && self.escaped(var))
    }

    /// Whether a variable the running function owns may have escaped at the
    /// running step: an exported variable or a `do` block's signature always may
    fn escaped(&self, var: VarId) -> bool {
        let data = self.ir.var(var);
        data.flags.contains(VarFlags::EXPORTED)
            || data.origin == Origin::Signature
            || self.escaped[self.slot(var)]
    }

    /// The type an assignment stores: a literal assigned to a declared local or a
    /// field decays to its class, when that fits the annotation. In a gradual
    /// unit, a union that fits the annotation only through some of its members
    /// gives the annotation (see [`Solver::strictly`]). A field keeps its
    /// annotation instead of a value that doesn't fit, which is reported where it's
    /// written. An unannotated local no importer can assign keeps the literals no write can widen: each
    /// assignment is a strong update, and a join covers them all, so only those a
    /// value of its type could be written through decay (see
    /// [`Database::decay_locked`]), since writing through the value doesn't
    /// assign the local.
    fn settle(&mut self, var: VarId, ty: TypeId) -> TypeId {
        let var = self.ir.var(var);
        if let (Origin::Field(_), Some(annotation)) = (var.origin, var.annotation)
            && self.holds(ty, annotation) == Status::Contradicted
        {
            return annotation;
        }
        if !matches!(var.origin, Origin::Source(..) | Origin::Field(_)) {
            return ty;
        }
        if matches!(var.origin, Origin::Source(..))
            && var.annotation.is_none()
            && !var.flags.contains(VarFlags::EXPORTED)
        {
            return self.db.decay_locked(ty);
        }
        let decayed = self.db.decay(ty);
        let Some(annotation) = var.annotation else {
            return decayed;
        };
        let lenient = self.settings().unions() == Unions::Any;
        if decayed == ty && !lenient {
            return ty;
        }
        if self.below(decayed, annotation) {
            return decayed;
        }
        // A union that fits only through some of its members gives the
        // annotation, the others dropped
        if lenient
            && self.relate(decayed, annotation, false, |_, outcome| outcome.status)
                == Status::Proven
        {
            return annotation;
        }
        ty
    }

    /// The type a default at `span` joins into its variable. Without an
    /// annotation, it keeps the literals no write can widen, as an assignment
    /// does (see [`Flow::settle`]). An annotated variable keeps its annotation
    /// when the default fits it, and otherwise takes a `nil` or symbol literal as
    /// a sentinel, which the body narrows away; any other default is reported.
    fn default(&mut self, var: VarId, ty: TypeId, span: Span) -> TypeId {
        let decayed = self.db.decay(ty);
        let Some(annotation) = self.annotation(var) else {
            return self.db.decay_locked(ty);
        };
        if ty == self.db.bottom() || self.below(decayed, annotation) {
            return annotation;
        }
        if let Some(Literal::Nil | Literal::Sym(_)) = self.db.literal(ty) {
            return self.lub(annotation, ty);
        }
        let (status, unsettled) = self.relate(ty, annotation, false, |solver, outcome| {
            let unsettled = (outcome.status == Status::Unresolved)
                .then(|| self.unsettled(span, solver, &outcome));
            (outcome.status, unsettled)
        });
        if status == Status::Contradicted {
            let (found, annotation) = self.pair(ty, annotation);
            self.problem(Problem::Default {
                span,
                found,
                annotation,
            });
        }
        if let Some(unsettled) = unsettled {
            self.settle_unresolved(unsettled);
        }
        annotation
    }

    /// Assign a variable, strongly where its owner holds it, checking the value at
    /// `span` against its annotation. Returns the type stored.
    fn assign(&mut self, at: At, state: &mut State, var: VarId, ty: TypeId, span: Span) -> TypeId {
        self.check(at, var, ty, span);
        let ty = self.settle(var, ty);
        let data = self.ir.var(var);
        if data.owner == at.func {
            let slot = &mut state.vars[self.slot(var)];
            slot.ty = ty;
            slot.may.remove(May::UNASSIGNED);
            slot.link = None;
        }
        if self.publishes(at, var) {
            // A value that doesn't fit the annotation is reported where it's
            // written, and every read elsewhere sees the annotation instead
            let joined = match self.annotation(var) {
                Some(annotation) if self.holds(ty, annotation) == Status::Contradicted => {
                    annotation
                }
                _ => self.contained(at, var, ty, span),
            };
            self.join(var, joined);
        }
        ty
    }

    /// A value a function gives a variable of an enclosing one, if its type
    /// holds only binders that function declares or is lifted over. Any other is
    /// a binder of a function between them, which means nothing outside it: the
    /// value is reported and is dynamic there. A `do` block's result is exempt,
    /// since it's only read as the result of the block's type, which is generic
    /// over the binders the block writes.
    fn contained(&mut self, at: At, var: VarId, ty: TypeId, span: Span) -> TypeId {
        let (db, ir, tables) = (self.db, self.ir, self.tables);
        let owner = ir.var(var).owner;
        let signature = ir.func(at.func).signature.as_ref();
        if owner == at.func || signature.is_some_and(|signature| signature.result == Some(var)) {
            return ty;
        }
        let mut scope = None;
        let escaped = db.walk(ty, |id, _| {
            if !matches!(db.ty(id), Type::Rigid { .. }) {
                return ControlFlow::Continue(());
            }
            let scope = scope.get_or_insert_with(|| match ir.func(owner).kind.scope() {
                Some(decl) => tables.group_rigids(db, (decl, tables.primary_sig(decl))),
                None => Vec::new(),
            });
            match scope.contains(&id) {
                true => ControlFlow::Continue(()),
                false => ControlFlow::Break(id),
            }
        });
        let ControlFlow::Break(binder) = escaped else {
            return ty;
        };
        let found = self.subject(ty);
        let binder = (binder != ty).then(|| self.subject(binder));
        self.problem(Problem::Escaped {
            span,
            found,
            binder,
        });
        db.unknown()
    }

    /// Bind a pattern to a value at `span`, recording each binding, and linking
    /// the variable the value was read from, if any, to the whole of an unpack
    /// that correlates. Unpacking is a rule. Returns whether the pattern can
    /// match, reporting it if it can't. An `irrefutable` pattern raises on a
    /// mismatch, so a strict unit requires it to match every value of the type.
    fn bind(
        &mut self,
        at: At,
        state: &mut State,
        pattern: &Pattern,
        (ty, source): (TypeId, Option<VarId>),
        span: Span,
        irrefutable: bool,
    ) -> bool {
        match *pattern {
            Pattern::Bind(var) => self.binding(at, state, var, ty, span),
            Pattern::Unpack { ref items, group } => {
                let Some((types, columns)) = self.unpack(at, state, items, ty, span, irrefutable)
                else {
                    if self.observing() {
                        let found = self.subject(ty);
                        self.problem(Problem::Impossible { span, found });
                    }
                    return false;
                };
                // The group's earlier unpack no longer correlates anything
                let unlinked = |link: &mut Option<Link>| {
                    if link.is_some_and(|link| link.group == group) {
                        *link = None;
                    }
                };
                for var in &mut state.vars {
                    unlinked(&mut var.link);
                }
                for operand in &mut state.stack {
                    unlinked(&mut operand.link);
                }
                let correlated = !columns.columns.is_empty();
                state.groups[group.index()] = columns;
                // The most recent unpack of a variable correlates it, unless an
                // item rebinds it
                if correlated && let Some(source) = source {
                    let row = u32::try_from(items.len()).expect("too many pattern items");
                    let link = Some(Link { group, row });
                    self.relink(at, state, source, link);
                    // It holds only what its row's columns do, which is nothing
                    // until the unpack gives something
                    let slot = &mut state.vars[self.slot(source)];
                    if slot.link == link {
                        let gas = Gas::default();
                        let solver = self.solver(&gas);
                        let whole = state.groups[group.index()]
                            .columns
                            .iter()
                            .fold(self.db.bottom(), |joined, column| {
                                solver.lub(joined, column[items.len()])
                            });
                        slot.ty = solver.refine(slot.ty, whole);
                    }
                }
                for (row, (item, ty)) in items.iter().zip(types).enumerate() {
                    if let Some(var) = item.var {
                        let span = match self.ir.var(var).origin {
                            Origin::Source(span, _) => span,
                            _ => INVALID_SPAN,
                        };
                        self.binding(at, state, var, ty, span);
                        if correlated {
                            let row = u32::try_from(row).expect("too many pattern items");
                            self.relink(at, state, var, Some(Link { group, row }));
                        }
                    }
                }
            }
        }
        true
    }

    /// The group row a value comes from: a variable's own, or the top operand's
    /// for an operand, before it's taken
    fn source_link(&self, at: At, state: &State, value: &Expr) -> Option<Link> {
        match value.kind {
            ExprKind::Operand => state.stack.last()?.link,
            _ => state.vars[self.slot(self.source_var(at, value)?)].link,
        }
    }

    /// The variable the running function owns that a value is read from
    fn source_var(&self, at: At, value: &Expr) -> Option<VarId> {
        match value.kind {
            ExprKind::Var(var) | ExprKind::Copy(var) if self.ir.var(var).owner == at.func => {
                Some(var)
            }
            _ => None,
        }
    }

    /// Link a variable the running function owns to a group row, once it's
    /// assigned
    fn relink(&self, at: At, state: &mut State, var: VarId, link: Option<Link>) {
        if self.ir.var(var).owner == at.func {
            state.vars[self.slot(var)].link = link;
        }
    }

    /// Bind a variable, checking the value at `span` against its annotation
    fn binding(&mut self, at: At, state: &mut State, var: VarId, ty: TypeId, span: Span) {
        let data = self.ir.var(var);
        if data.owner == at.func && !data.flags.contains(VarFlags::HOISTED) {
            // A fresh cell, which no function has captured yet
            let slot = self.slot(var);
            self.escaped.set(slot, false);
        }
        let ty = self.assign(at, state, var, ty, span);
        if let Origin::Source(span, _) = self.ir.var(var).origin {
            let fact = Fact {
                ty,
                unassigned: false,
            };
            self.record(span, Role::Bind, var, fact);
        }
    }

    /// Bind a function's parameters at its entry. A def's come from its declared
    /// type, and a `do` block's from its signature variables, or else its declared
    /// type.
    fn bind_params(&mut self, at: At, state: &mut State) {
        let func = self.ir.func(at.func);
        if !matches!(func.kind, FuncKind::Decl(_)) {
            return;
        }
        let Pattern::Unpack { items, .. } = &func.params else {
            unreachable!("parameters are a pattern of items")
        };
        let declared = self
            .declared_params(at, items)
            .unwrap_or_else(|| vec![self.db.unknown(); items.len()]);
        let types: Vec<TypeId> = match &func.signature {
            Some(signature) => signature
                .params
                .iter()
                .zip(declared)
                .map(|(&slot, declared)| match slot {
                    Some(var) => self.joined(var, at),
                    None => declared,
                })
                .collect(),
            None => declared,
        };
        for (item, ty) in items.iter().zip(types) {
            if let Some(var) = item.var {
                self.binding(at, state, var, ty, INVALID_SPAN);
            }
        }
    }

    /// The types a function's declared type gives its parameters, under its
    /// rigids: a single its item's type, and a rest a `Tuple` or `Pack` of its
    /// items, as the runtime binds it. `None` without a declared type. If they
    /// don't line up, each parameter is a gap.
    fn declared_params(&mut self, at: At, params: &[PatternItem]) -> Option<Vec<TypeId>> {
        let schema = self.declared_at(at.func, at)?.params;
        let shares = match self.db.ty(schema) {
            Type::Schema(items) => shares(params, items),
            _ => None,
        };
        let Some(shares) = shares else {
            let types = params
                .iter()
                .map(|param| match param.var.map(|var| self.ir.var(var).origin) {
                    Some(Origin::Source(span, _)) => {
                        self.gap(span, "a parameter its declared type doesn't line up with")
                    }
                    _ => self.db.unknown(),
                })
                .collect();
            return Some(types);
        };
        let types = params
            .iter()
            .zip(shares)
            .map(|(param, share)| match (&param.key, share) {
                (&PatternKey::Rest(kind), items) => self.rest_type(kind, items),
                (_, [item]) => match item.element {
                    Element::Positional(ty) | Element::Keyed { value: ty, .. } => ty,
                    Element::Include(_) | Element::Map(_) => unreachable!("not a rest"),
                },
                _ => unreachable!("a single's share is one item"),
            })
            .collect();
        Some(types)
    }

    /// What a rest of `kind` binds for its share of a parameter schema: a `*` rest
    /// a `Tuple`, and any other a `Pack`
    fn rest_type(&self, kind: RestKind, items: &[SchemaItem]) -> TypeId {
        let base = match kind {
            RestKind::Pos => self.intrinsic(Intrinsic::Tuple),
            RestKind::Key | RestKind::Mixed => self.designated_type(Designated::Pack),
        };
        if base == self.db.unknown() {
            return base;
        }
        let schema = self.db.intern(Type::Schema(items.to_vec().into()));
        self.db.intern(Type::Apply {
            base,
            args: vec![Argument::Positional(schema)].into(),
            kind: Kind::Type,
        })
    }

    /// What a variable holds: its fact where its owner or the running function
    /// caches its type, and its joined type elsewhere. An owner reading through
    /// still knows whether it may be unassigned.
    fn read(&mut self, at: At, state: &State, var: VarId) -> Fact {
        let data = self.ir.var(var);
        if let Some(slot) = self.cached(at, var) {
            return Fact {
                ty: state.vars[slot].ty,
                unassigned: false,
            };
        }
        if data.owner != at.func {
            return Fact {
                ty: self.joined(var, at),
                unassigned: false,
            };
        }
        let fact = state.vars[self.slot(var)].fact();
        // A settle run reads only what's annotated or assigned in its region, or
        // an export's variable once its region settles
        if fact.unassigned
            && let Some(settling) = &self.settling
        {
            settling.block(match self.ir.settled_var(var) {
                Some(decl) => Blocked::Decl(decl),
                None => Blocked::Read,
            });
        }
        if !self.reads_through(var) {
            return fact;
        }
        Fact {
            ty: self.joined(var, at),
            unassigned: fact.unassigned,
        }
    }

    /// Narrow a variable whose type the running function caches. Returns whether
    /// anything is left.
    fn assume(&mut self, at: At, state: &mut State, assume: &Assume) -> bool {
        let data = self.ir.var(assume.var);
        let slot = if data.owner == at.func {
            if self.reads_through(assume.var) {
                // An accumulator isn't narrowed
                return true;
            }
            self.slot(assume.var)
        } else {
            match self.cached(at, assume.var) {
                Some(slot) => slot,
                None => return true,
            }
        };
        let mut none = VecDeque::new();
        let bottom = self.db.bottom();
        // An operand with no value yet, such as a captured variable whose
        // accumulator hasn't grown, leaves nothing: narrowing nothing would let the
        // edge's state join a wider type than the operand later narrows to
        let shape;
        let target = match &assume.against {
            &Against::Decl(decl) => Some(NarrowTarget::Class(decl)),
            Against::Shape(items) => match self.designated(Designated::Unpack) {
                Some(unpack) => {
                    shape = self.pattern_shape(at, state, items);
                    Some(NarrowTarget::Shape {
                        unpack,
                        pattern: &shape,
                    })
                }
                None => None,
            },
            Against::Class(class) => {
                let ty = self.eval(at, state, &mut none, class);
                if ty == bottom {
                    return false;
                }
                match self.object_target(ty) {
                    // A failed test against a `Type[C]` may leave a `C`
                    Some((_, false)) if assume.negated => return true,
                    target => target.map(|(target, _)| target),
                }
            }
            Against::Value(value) => {
                let ty = self.eval(at, state, &mut none, value);
                if ty == bottom {
                    return false;
                }
                let literal = self.db.literal(ty).is_some();
                literal.then(|| NarrowTarget::Literal(self.db.regular(ty)))
            }
            &Against::Type(ty) => match self.db.literal(ty) {
                Some(_) => Some(NarrowTarget::Literal(self.db.regular(ty))),
                _ => self.class_of_instance(ty).map(NarrowTarget::Class),
            },
        };
        let Some(target) = target else {
            return true;
        };
        if matches!(target, NarrowTarget::Literal(_))
            && assume.relation != super::cfg::Relation::Exact
        {
            return true;
        }
        let fact = &mut state.vars[slot];
        if fact.ty == bottom {
            return true;
        }
        let gas = Gas::default();
        let narrowed = self
            .solver(&gas)
            .narrow(fact.ty, assume.relation, assume.negated, target);
        trace!(
            "assume {}{} {:?} {}: {} to {}{}",
            if assume.negated { "not " } else { "" },
            self.var_name(assume.var),
            assume.relation,
            match target {
                NarrowTarget::Class(decl) => self.tables.qualified(decl),
                NarrowTarget::Literal(ty) | NarrowTarget::Instance(ty) => self.show(ty),
                NarrowTarget::Shape { .. } => "a pattern".into(),
            },
            self.show(fact.ty),
            self.show(narrowed),
            if narrowed == bottom {
                " (unreachable)"
            } else {
                ""
            }
        );
        fact.ty = narrowed;
        let link = fact.link;
        narrowed != bottom && link.is_none_or(|link| self.correlate(state, link, narrowed))
    }

    /// Drop the columns of a group where a value narrowed to `narrowed` can't lie,
    /// by its row, and refine each value linked to the group by what its row's
    /// remaining columns give, which hold it on their own. Returns whether any
    /// column is left.
    fn correlate(&self, state: &mut State, link: Link, narrowed: TypeId) -> bool {
        let bottom = self.db.bottom();
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let group = &mut state.groups[link.group.index()];
        if group.columns.is_empty() {
            return true;
        }
        let row = link.row as usize;
        let mut dropped = false;
        for column in &mut group.columns {
            if column[row] != bottom && solver.disjoint_types(column[row], narrowed) {
                column.fill(bottom);
                dropped = true;
            }
        }
        if !dropped {
            return true;
        }
        trace!(
            "correlate g{}.{}: dropped columns",
            link.group.index(),
            link.row
        );
        let rows = group.columns.first().map_or(0, |column| column.len());
        let rows: Vec<TypeId> = (0..rows)
            .map(|row| {
                group
                    .columns
                    .iter()
                    .fold(bottom, |joined, column| solver.lub(joined, column[row]))
            })
            .collect();
        if rows.iter().all(|&ty| ty == bottom) {
            return false;
        }
        let refined = |ty: &mut TypeId, linked: Option<Link>| {
            if let Some(other) = linked
                && other.group == link.group
            {
                *ty = solver.refine(*ty, rows[other.row as usize]);
            }
        };
        for var in &mut state.vars {
            refined(&mut var.ty, var.link);
        }
        for operand in &mut state.stack {
            refined(&mut operand.ty, operand.link);
        }
        true
    }

    /// A type narrowed to its truthy values: without `nil` and `false`, the only
    /// values always falsy
    fn truthy(&self, ty: TypeId) -> TypeId {
        let gas = Gas::default();
        let solver = self.solver(&gas);
        [Literal::Nil, Literal::Bool(false)]
            .into_iter()
            .fold(ty, |ty, literal| {
                let target = NarrowTarget::Literal(self.db.intern(Type::Literal(literal)));
                solver.narrow(ty, super::cfg::Relation::Exact, true, target)
            })
    }

    /// Continue from a block's end along the edges its terminal takes. None is
    /// taken if a call in it gives bottom, though the handler still is where it
    /// can throw first.
    fn terminal(&mut self, at: At, mut state: State) {
        let data = self.ir.block(at.block);
        self.diverged = None;
        match &data.terminal {
            &Terminal::Branch { target, .. } => self.flow(at.ctx, target, state),
            Terminal::If { cond, then, else_ } => {
                if has_rule(cond) {
                    self.raise(at.ctx, data.handler, &state);
                }
                let dup = state.dup && matches!(cond.kind, ExprKind::Operand);
                state.dup = false;
                let mut operands = Self::operands(&mut state, holes(cond));
                self.eval(at, &mut state, &mut operands, cond);
                if self.diverged.is_some() {
                    return;
                }
                let mut truthy = state.clone();
                if dup {
                    // The value copied for the test is the one left
                    let top = &mut truthy.stack.last_mut().expect("the copied value").ty;
                    let bottom = self.db.bottom();
                    let narrowed = self.truthy(*top);
                    let empty = narrowed == bottom && *top != bottom;
                    *top = narrowed;
                    if empty {
                        self.flow(at.ctx, *else_, state);
                        return;
                    }
                }
                self.flow(at.ctx, *then, truthy);
                self.flow(at.ctx, *else_, state);
            }
            Terminal::Unpack {
                pattern,
                value,
                then,
                else_,
            } => {
                let source = self.source_var(at, value);
                let mut operands = Self::operands(&mut state, holes(value));
                self.raise(at.ctx, data.handler, &state);
                let ty = self.eval(at, &mut state, &mut operands, value);
                if self.diverged.is_some() {
                    return;
                }
                let mut bound = state.clone();
                if self.bind(at, &mut bound, pattern, (ty, source), value.span, false) {
                    self.flow(at.ctx, *then, bound);
                }
                self.flow(at.ctx, *else_, state);
            }
            Terminal::Catch { clauses, otherwise } => {
                let count = clauses.iter().map(|(class, _)| holes(class)).sum();
                let mut operands = Self::operands(&mut state, count);
                if clauses.iter().any(|(class, _)| has_rule(class)) {
                    self.raise(at.ctx, data.handler, &state);
                }
                let gas = Gas::default();
                let solver = self.solver(&gas);
                // A clause whose class isn't known, or a catch-all, binds a
                // dynamic exception unless bodies are sound
                let classed = self.settings().sound_bodies();
                let unknown = self.db.unknown();
                let unclassed = |rest| match classed {
                    true => rest,
                    false => unknown,
                };
                let mut rest = state.stack.last().expect("the exception").ty;
                for (class, clause) in clauses {
                    let ty = self.eval(at, &mut state, &mut operands, class);
                    if self.diverged.is_some() {
                        return;
                    }
                    let caught = match self.object_target(ty) {
                        Some((target, exact)) => {
                            let upper = super::cfg::Relation::Upper;
                            let caught = solver.narrow(rest, upper, false, target);
                            // A `Type[C]` may be a subclass's, leaving a `C` uncaught
                            if exact {
                                rest = solver.narrow(rest, upper, true, target);
                            }
                            caught
                        }
                        None => unclassed(rest),
                    };
                    if caught != self.db.bottom() {
                        let mut entered = state.clone();
                        *entered.stack.last_mut().expect("the exception") = Operand::new(caught);
                        self.flow(at.ctx, *clause, entered);
                    }
                }
                // A generated rethrow only pops the exception, so this is for a catch-all
                *state.stack.last_mut().expect("the exception") = Operand::new(unclassed(rest));
                self.flow(at.ctx, *otherwise, state);
            }
            Terminal::Next {
                iter,
                pattern,
                body,
                exit,
                span,
            } => {
                self.raise(at.ctx, data.handler, &state);
                let iteratee = iter.map(|iter| self.read(at, &state, iter).ty);
                let item = self.next(at, &mut state, iteratee, *span);
                if self.diverged.is_some() {
                    return;
                }
                let mut bound = state.clone();
                if self.bind(at, &mut bound, pattern, (item, None), *span, true) {
                    self.flow(at.ctx, *body, bound);
                }
                self.flow(at.ctx, *exit, state);
            }
            &Terminal::ElseFallthrough { span, kind } => {
                self.raise(at.ctx, data.handler, &state);
                if self.observing() {
                    self.problem(Problem::ElseFallthrough { span, kind });
                }
            }
            Terminal::Throw(value) => {
                if has_rule(value) {
                    self.raise(at.ctx, data.handler, &state);
                }
                let mut operands = Self::operands(&mut state, holes(value));
                self.eval(at, &mut state, &mut operands, value);
                if self.diverged.is_some() {
                    return;
                }
                self.raise(at.ctx, data.handler, &state);
            }
            &Terminal::Leave { entry, tag } => {
                let ctx = self.contexts.push(at.ctx, tag);
                self.merge(entry, ctx, state);
            }
            Terminal::EndFinally => {
                let tags = self.contexts.tags(at.ctx);
                let tag = *tags.last().expect("a `finally` is entered with a tag");
                let depth = u32::try_from(tags.len() - 1).expect("depths fit");
                let outer = self.contexts.truncate(at.ctx, depth);
                match tag {
                    Tag::Goto(target) => self.flow(outer, target, state),
                    Tag::Rethrow => self.raise(outer, data.handler, &state),
                }
            }
            Terminal::Guard { next, targets } => {
                for &target in targets {
                    let mut jumped = state.clone();
                    jumped.stack.clear();
                    jumped.dup = false;
                    self.flow(at.ctx, target, jumped);
                }
                self.flow(at.ctx, *next, state);
            }
            Terminal::ReturnFrom { func, value } => {
                if has_rule(value) {
                    self.raise(at.ctx, data.handler, &state);
                }
                let result = self.ir.func(*func).result;
                let expected = self.result_expectation(result, at);
                let mut operands = Self::operands(&mut state, holes(value));
                let ty = self.expect(at, &mut state, &mut operands, value, expected);
                if self.diverged.is_some() {
                    return;
                }
                self.check(at, result, ty, value.span);
                self.join(result, ty);
            }
            Terminal::Return | Terminal::Escape(_) | Terminal::Unreachable => {}
        }
    }

    /// The declaration a designated role of `std` or `strand` is, if it's checked
    fn designated(&self, role: Designated) -> Option<DeclId> {
        self.tables.designated_decl(role)
    }

    /// A designated class's instance type, or `Unknown` if it isn't checked
    fn designated_type(&self, role: Designated) -> TypeId {
        self.designated(role)
            .map_or(self.db.unknown(), |decl| self.db.intern(Type::Decl(decl)))
    }

    fn intrinsic(&self, intrinsic: Intrinsic) -> TypeId {
        self.db.intrinsic(intrinsic).unwrap_or(self.db.unknown())
    }

    /// A literal term's type, which is fresh
    fn literal(&self, literal: &Literal) -> TypeId {
        self.db.intern(Type::Fresh(literal.clone()))
    }
}

/// A declaration's type under its rigids, if it's a function type. An overloaded
/// def's implementation isn't described by its type until overloads are resolved.
fn declared_function(db: &Database, tables: &Tables<'_>, decl: DeclId) -> Option<Function> {
    // An overloaded function's body is checked against its implementation's
    // signature, which its own ID holds; without one, it has no body
    if tables.sig_count(decl) > 1 && tables.decl(decl).primary_sig().is_none() {
        return None;
    }
    tables.declared_signature(db, decl, tables.primary_sig(decl))
}

/// A `do` block's declared type with `own`, a type for each channel it omits,
/// in place of its references to them. A function type its signature writes
/// without a channel shares the block's.
///
/// The block isn't generic over a channel even when nothing at a use
/// constrains it: generalizing that one is #743's.
pub(super) fn instantiate_block(db: &Database, declared: &Function, own: &[TypeId]) -> Function {
    if own.is_empty() {
        return declared.clone();
    }
    let instantiate = |ty| db.instantiate(ty, own);
    Function {
        params: instantiate(declared.params),
        result: instantiate(declared.result),
        input: declared.input.map(instantiate),
        output: declared.output.map(instantiate),
    }
}

/// Why an undecided check's outcome is undecided, each reason once
fn residuals<'a>(diagnostics: impl IntoIterator<Item = &'a Diagnostic>) -> Vec<Residual> {
    let mut residuals = Vec::new();
    for diagnostic in diagnostics {
        if let super::solver::Issue::Residual(residual) = diagnostic.issue
            && !residuals.contains(&residual)
        {
            residuals.push(residual);
        }
    }
    // Running out of work leaves what it didn't get to undecided too
    if residuals.contains(&Residual::Exhausted) {
        return vec![Residual::Exhausted];
    }
    if residuals.is_empty() {
        residuals.push(Residual::Unsupported("no reason recorded"));
    }
    residuals
}

/// How many operand holes an expression has
fn holes(expr: &Expr) -> usize {
    let mut count = 0;
    expr.walk(&mut |expr| count += usize::from(matches!(expr.kind, ExprKind::Operand)));
    count
}

fn has_rule(expr: &Expr) -> bool {
    let mut found = false;
    expr.walk(&mut |expr| found |= expr.is_rule());
    found
}

/// The span of the source a step evaluates, or `INVALID_SPAN` if it evaluates
/// none
fn step_span(step: &Step) -> Span {
    match step {
        Step::Let { value, .. }
        | Step::Default { value, .. }
        | Step::Eval(value)
        | Step::Push(value)
        | Step::Assign(Target::Var { value, .. } | Target::Import { value, .. }) => value.span,
        Step::Assign(Target::Field { span, .. } | Target::Index { span, .. }) => *span,
        Step::Dup
        | Step::Pop
        | Step::Assume(_)
        | Step::Capture(_)
        | Step::Cache(_)
        | Step::Escape { .. } => INVALID_SPAN,
    }
}

/// Whether a step can throw: it has a rule, which may call or fail, or it unpacks
fn throws(step: &Step) -> bool {
    match step {
        Step::Let { pattern, value } => {
            matches!(pattern, Pattern::Unpack { .. }) || has_rule(value)
        }
        Step::Assign(target) => !matches!(target, Target::Var { .. }) || has_rule(target.value()),
        Step::Default { value, .. } | Step::Eval(value) | Step::Push(value) => has_rule(value),
        Step::Dup
        | Step::Pop
        | Step::Assume(_)
        | Step::Capture(_)
        | Step::Cache(_)
        | Step::Escape { .. } => false,
    }
}

/// Each block's place in the queue, its reverse postorder index over every edge
/// from each function's entry in turn, and whether an edge to it retreats in that
/// order, which makes it a widening point. Blocks no edge reaches come last.
fn order(ir: &Ir) -> Blocks {
    let count = ir.blocks().count();
    let successors = |block: BlockId| {
        let data = ir.block(block);
        let mut next: Vec<BlockId> = data.terminal.successors().collect();
        if let Terminal::Leave {
            tag: Tag::Goto(target),
            ..
        } = data.terminal
        {
            next.push(target);
        }
        next.extend(data.handler);
        next
    };
    let mut visited = vec![false; count];
    let mut postorder = Vec::with_capacity(count);
    let roots = ir
        .funcs()
        .map(|(_, func)| func.entry)
        .chain(ir.blocks().map(|(id, _)| id));
    for root in roots {
        if visited[root.index()] {
            continue;
        }
        visited[root.index()] = true;
        let mut stack = vec![(root, successors(root), 0)];
        while let Some((block, next, index)) = stack.last_mut() {
            if let Some(&target) = next.get(*index) {
                *index += 1;
                if !visited[target.index()] {
                    visited[target.index()] = true;
                    stack.push((target, successors(target), 0));
                }
            } else {
                postorder.push(*block);
                stack.pop();
            }
        }
    }
    let mut rank = vec![0; count];
    for (index, block) in postorder.iter().rev().enumerate() {
        rank[block.index()] = u32::try_from(index).expect("graph too large");
    }
    let mut widens = bitbox![0; count];
    for (block, _) in ir.blocks() {
        for target in successors(block) {
            if rank[target.index()] <= rank[block.index()] {
                widens.set(target.index(), true);
            }
        }
    }
    Blocks {
        rank: rank.into(),
        widens,
    }
}

/// Each parameter's share of its declared schema's `items`, in order: one item
/// for a single, and for a rest an included pack or the run of repeated items its
/// kind takes. `None` if they don't line up.
fn shares<'i>(params: &[PatternItem], items: &'i [SchemaItem]) -> Option<Vec<&'i [SchemaItem]>> {
    let mut shares = Vec::with_capacity(params.len());
    let mut start = 0;
    for param in params {
        let first = items.get(start)?;
        let single = first.multiplicity != Multiplicity::Repeated
            && !matches!(first.element, Element::Include(_) | Element::Map(_));
        let len = match param.key {
            PatternKey::Rest(_)
                if matches!(first.element, Element::Include(_) | Element::Map(_)) =>
            {
                1
            }
            PatternKey::Rest(kind) => items[start..]
                .iter()
                .take_while(|item| {
                    item.multiplicity == Multiplicity::Repeated
                        && match item.element {
                            Element::Positional(_) => kind != RestKind::Key,
                            Element::Keyed { .. } => kind != RestKind::Pos,
                            Element::Include(_) | Element::Map(_) => false,
                        }
                })
                .count(),
            _ if single => 1,
            _ => return None,
        };
        if len == 0 {
            return None;
        }
        shares.push(&items[start..start + len]);
        start += len;
    }
    (start == items.len()).then_some(shares)
}
