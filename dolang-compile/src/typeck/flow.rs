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
mod interproc;
mod live;
mod member;
mod narrow;
mod overload;
mod problem;
mod results;
mod rule;
mod settle;
mod shown;
mod state;
#[cfg(test)]
mod tests;
#[cfg(feature = "debug")]
mod trace;
mod tree;

use dolang_util::sort::SortDyn;

use crate::diag::INVALID_SPAN;
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    mem,
    sync::Arc,
};

use bitvec::boxed::BitBox;
use eval::Eval;
pub(crate) use eval::{class_object, function_value};
use interproc::{Ambient, Interproc, Source, Template, instantiate_block};
use problem::MemberUse;
pub(super) use problem::Misfit;
pub(crate) use problem::Problem;
pub use results::Role;
pub(crate) use results::{Detail, Results, Seen, Subject, collate, sort};
use rustc_hash::{FxHashMap, FxHashSet};
use settle::{Blocked, Settling};
pub(crate) use settle::{Settle, settle};
pub(crate) use state::Fact;
use state::{Contexts, CtxId, Group, Link, May, Operand, State, VarState};
#[cfg(test)]
use tree::Tree;
pub(crate) use tree::{Layout, analyze};

use super::{
    cfg::{
        BlockId, EscapeKind, Expect, Expr, ExprKind, FuncId, FuncKind, Ir, Origin, Pattern,
        PatternItem, PatternKey, Run, Step, Tag, Target, Terminal, VarFlags, VarId,
    },
    elab::{Designated, Tables},
    settings::{Level, Settings, Unions},
    solver::{Gas, Outcome, Presence, Provenance, Residual, Solver, Status, Verdicts, Widening},
    types::{
        Argument, Database, DeclId, Element, Function, Intrinsic, Kind, Literal, Multiplicity,
        SchemaItem, Type, TypeId, UnitId,
    },
};
use crate::{RestKind, diag::Span, typeck::report::Report};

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

/// Fixed-point worklist, block states, contexts, and defaulting rounds
struct Worklist {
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
    /// The blocks whose latest run left a rule undecided for more than the
    /// results of the `do` blocks it was passed: defaulting it can give those
    /// blocks more than it has
    gaps: FxHashSet<(BlockId, CtxId)>,
    /// The `do` blocks that the rules of each block's latest run were passed
    passes: FxHashMap<(BlockId, CtxId), Vec<FuncId>>,
    /// The block a rule last ran in that was passed each `do` block, which
    /// types it
    typed: FxHashMap<FuncId, (BlockId, CtxId)>,
    /// The rules, by span, a run of which ran out of its budget
    exhausted: FxHashSet<Span>,
    /// How many blocks have run
    epoch: u64,
}

/// Transient state for the currently executing block, step, or union trial
#[derive(Default)]
struct StepState {
    /// The function of the running block
    current: Option<FuncId>,
    /// The running function's variables that may have escaped at the running
    /// step, starting from its block's [`Block::escaped`](super::cfg::Block::escaped)
    escaped: BitBox,
    /// The first call in the running step or terminal that gave bottom, which
    /// ends its path
    diverged: Option<Divergence>,
    /// The span of the iteratee the running step binds, whose rule locks none
    /// of its literals in (see [`VarFlags::ITERATEE`])
    iteratee: Option<Span>,
    /// How many uses flow has found invalid, in any pass: a missing member, a
    /// misused one, or, while `trying`, a rule blamed for a contradiction. An
    /// alternative of a union fails if it adds to it (see
    /// [`Flow::each_alternative`]).
    failures: usize,
    /// How deeply alternatives of a union are being tried, each of which fails
    /// if `failures` grows while it's used
    trying: usize,
}

/// Configuration shared by every [`Solver`] a flow run constructs
struct Solvers<'a> {
    db: &'a Database,
    /// The declarations whose rigids states may hold, which every solver assumes,
    /// each with the rigids its group is checked under
    scope: Vec<(DeclId, Arc<[TypeId]>)>,
    settings: &'a Settings,
    /// The verdicts of probes every solver for the run shares (see
    /// [`Solver::share`])
    verdicts: &'a Verdicts,
    #[cfg(feature = "debug")]
    names: &'a dyn super::types::Names,
}

impl<'a> Solvers<'a> {
    fn build<'g>(&self, gas: &'g Gas, observing: bool) -> Solver<'g>
    where
        'a: 'g,
    {
        let mut solver = match observing {
            true => Solver::new(self.db, gas),
            false => Solver::quiet(self.db, gas),
        };
        for (decl, rigids) in &self.scope {
            solver.assume_group(*decl, Arc::clone(rigids));
        }
        solver.under(self.settings);
        // Last, since assuming more stops a solver sharing them
        solver.share(self.verdicts);
        #[cfg(feature = "debug")]
        {
            solver.named(self.names, crate::typeck::types::Style::Full);
        }
        solver
    }

    fn lazy<'s, 'g>(&'s self, gas: &'g Gas, observing: bool) -> LazySolver<'s, 'g>
    where
        'a: 'g,
    {
        LazySolver {
            solvers: self,
            gas,
            observing,
            solver: None,
        }
    }
}

/// Builds at most one [`Solver`] on first use, sharing one [`Gas`] budget
struct LazySolver<'s, 'g> {
    solvers: &'s Solvers<'g>,
    gas: &'g Gas,
    observing: bool,
    solver: Option<Solver<'g>>,
}

impl<'g> LazySolver<'_, 'g> {
    fn get(&mut self) -> &Solver<'g> {
        self.solver
            .get_or_insert_with(|| self.solvers.build(self.gas, self.observing))
    }

    fn lub(&mut self, a: TypeId, b: TypeId) -> TypeId {
        let bottom = self.solvers.db.bottom();
        if a == b || b == bottom {
            a
        } else if a == bottom {
            b
        } else {
            self.get().lub(a, b)
        }
    }
}

struct Flow<'a, 'u> {
    ir: &'a Ir,
    layout: &'a Layout,
    run: &'a Run,
    db: &'a Database,
    solvers: Solvers<'a>,
    /// What a fresh collection of a class can be to be an expected type (see
    /// [`Flow::fresh_candidates`]), which holds while the run's rigids do
    candidates: RefCell<Candidates>,
    tables: &'a Tables<'u>,
    unit: UnitId,
    /// By function, its declared type under its rigids, if it's a function type;
    /// known only for the run's functions
    declared: Box<[Option<Function>]>,
    /// Whether the final pass logs facts, for an analysis
    logging: bool,
    /// Filled by the final pass, which leaves states alone
    results: Option<Results>,
    /// In a settle run, the region it settles
    settling: Option<Settling<'a>>,
    /// In a variant, the overload it checks its root under
    variant: Option<overload::Variant>,
    worklist: Worklist,
    interproc: Interproc,
    step: StepState,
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
                extend_scope(&mut scope, db, tables, (decl, tables.primary_sig(decl)));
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
        let unit = layout.unit;
        Self {
            ir,
            layout,
            run,
            db,
            solvers: Solvers {
                db,
                scope,
                settings: &tables.info(unit).settings,
                verdicts,
                #[cfg(feature = "debug")]
                names: tables,
            },
            candidates: RefCell::default(),
            tables,
            unit,
            declared: declared.into(),
            logging: false,
            results: None,
            settling: None,
            variant: None,
            worklist: Worklist {
                contexts: Contexts::new(),
                states: FxHashMap::default(),
                queue: BTreeSet::new(),
                reversed,
                unsettled: FxHashMap::default(),
                defaulted: FxHashSet::default(),
                gaps: FxHashSet::default(),
                passes: FxHashMap::default(),
                typed: FxHashMap::default(),
                exhausted: FxHashSet::default(),
                epoch: 0,
            },
            interproc: Interproc {
                accumulators: FxHashMap::default(),
                written: FxHashMap::default(),
                given: FxHashMap::default(),
                expected: FxHashMap::default(),
                signatures,
                result_funcs,
                awaited: FxHashSet::default(),
            },
            step: StepState::default(),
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
        self.enter(self.run.root);
        self.iterate();
        let mut results = self.final_pass();
        sort(&mut results.problems, &mut results.unresolved);
        let accumulators = self
            .interproc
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
                let next = if self.worklist.reversed {
                    self.worklist.queue.pop_last()
                } else {
                    self.worklist.queue.pop_first()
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
            let awaited: Vec<FuncId> = self.interproc.awaited.iter().copied().collect();
            if self.dynamic_signatures(&awaited) {
                continue;
            }
            // Upstream first: in each function, its earliest block with an undecided
            // rule. A later rule in that block runs after its inputs.
            let mut earliest: FxHashMap<FuncId, u32> = FxHashMap::default();
            for &(block, _) in self.worklist.unsettled.keys() {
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
                    let typing = this.worklist.typed.get(&id);
                    if typing.is_some_and(|site| this.worklist.gaps.contains(site))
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
                .filter(|&func| {
                    self.entered(func) && self.awaits_signature(func) && !waits(self, func)
                })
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
                .worklist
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
                    let passes = self.worklist.passes.get(key);
                    self.worklist.gaps.contains(key)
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
                for &span in &self.worklist.unsettled[&(block, ctx)] {
                    self.worklist.defaulted.insert((block, ctx, span));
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
        let mut keys: Vec<_> = self.worklist.states.keys().copied().collect();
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
        self.solvers.settings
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
        self.solvers.build(gas, self.observing())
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
        let mut joined = self.db.bottom();
        let gas = Gas::default();
        let mut solver = self.solvers.lazy(&gas, self.observing());
        for ty in types {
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

    /// Report a missing member. The alternatives of a union a use finds
    /// without it are reported together, with every reason a fallback refused
    /// its name.
    pub(super) fn missing_problem(&mut self, problem: Problem) {
        if let Problem::MissingMember {
            span,
            receivers: ref found,
            within: Some(ref within),
            ref name,
            reasons: ref refusals,
        } = problem
            && let Some(results) = &mut self.results
            && let Some((receivers, refused)) =
                results
                    .problems
                    .iter_mut()
                    .find_map(|problem| match problem {
                        Problem::MissingMember {
                            span: at,
                            receivers,
                            within: Some(union),
                            name: missing,
                            reasons,
                        } if (*at, &*union, &*missing) == (span, within, name) => {
                            Some((receivers, reasons))
                        }
                        _ => None,
                    })
        {
            for receiver in found {
                if let Err(at) = receivers.binary_search(receiver) {
                    receivers.insert(at, receiver.clone());
                }
            }
            for reason in refusals {
                if !refused.contains(reason) {
                    refused.push(reason.clone());
                }
            }
            return;
        }
        self.problem(problem);
    }

    /// Make a use of each of a union's alternatives with `each`. A unit that
    /// needs every alternative to take it keeps them all. Otherwise, the
    /// alternatives whose use fails (see [`StepState::failures`]) are dropped,
    /// with what they report, unless every one fails. What a dropped alternative
    /// joined or changed of the state is kept: it only widens what's found.
    pub(super) fn each_alternative<I, T>(
        &mut self,
        items: impl IntoIterator<Item = I>,
        mut each: impl FnMut(&mut Self, I) -> T,
    ) -> Vec<T> {
        if self.settings().unions() == Unions::All {
            return items.into_iter().map(|item| each(self, item)).collect();
        }
        let before = self.step.failures;
        let mut tried = Vec::new();
        self.step.trying += 1;
        for item in items {
            let start = self.step.failures;
            let (value, own) = self.probe_results(false, |flow| each(flow, item));
            let failed = self.step.failures - start;
            tried.push((value, failed, own));
        }
        self.step.trying -= 1;
        let held = tried.iter().any(|&(_, failed, _)| failed == 0);
        self.step.failures = before;
        let mut kept = Vec::new();
        for (value, failed, own) in tried {
            if held && failed > 0 {
                continue;
            }
            self.step.failures += failed;
            if let Some(own) = own {
                let Results {
                    facts,
                    problems,
                    unresolved,
                    subjects,
                } = own;
                if let Some(results) = &mut self.results {
                    results.facts.extend(facts);
                    results.subjects.extend(subjects);
                }
                for problem in problems {
                    self.missing_problem(problem);
                }
                for (span, residual) in unresolved {
                    self.undecided(span, residual);
                }
            }
            kept.push(value);
        }
        kept
    }

    /// Run `each` on every alternative of a union use and join what they give.
    /// An alternative that never returns ends the path only if they all do.
    pub(super) fn join_alternatives<I>(
        &mut self,
        items: impl IntoIterator<Item = I>,
        each: impl FnMut(&mut Self, I) -> TypeId,
    ) -> TypeId {
        let diverged = self.step.diverged;
        let given = self.each_alternative(items, each);
        let result = self.lub_all(given);
        if result != self.db.bottom() {
            self.step.diverged = diverged;
        }
        result
    }

    /// Add a union's alternatives to `alternatives`, as the solver exposes them
    /// (see [`Solver::closed_alternatives`]). Whether `ty` is a union.
    ///
    /// [`Solver::closed_alternatives`]: crate::typeck::solver::Solver::closed_alternatives
    pub(super) fn expand(&self, ty: TypeId, alternatives: &mut Vec<Option<TypeId>>) -> bool {
        let Some(found) = self.solver(&Gas::default()).closed_alternatives(ty) else {
            return false;
        };
        for alternative in found {
            if !alternatives.contains(&alternative) {
                alternatives.push(alternative);
            }
        }
        true
    }

    /// Run `run` with an isolated `Results` buffer, restoring the previous one
    /// afterward. When `force` is true, always records into a temporary
    /// `Results` even outside the reporting pass; otherwise only isolates when
    /// already observing.
    pub(super) fn probe_results<T>(
        &mut self,
        force: bool,
        run: impl FnOnce(&mut Self) -> T,
    ) -> (T, Option<Results>) {
        let saved = match force {
            true => Some(self.results.replace(Results::default())),
            false => self.results.as_mut().map(|r| Some(std::mem::take(r))),
        };
        let value = run(self);
        let probed =
            saved.map(|saved| std::mem::replace(&mut self.results, saved).unwrap_or_default());
        (value, probed)
    }

    fn observing(&self) -> bool {
        self.results.is_some()
    }

    fn enqueue(&mut self, block: BlockId, ctx: CtxId) {
        // A settle run stops where its region ends
        let exit = self.settling.as_ref().map(|settling| settling.region.exit);
        if !self.observing() && exit != Some(block) {
            self.worklist
                .queue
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
        let ctx = self.worklist.contexts.truncate(ctx, depth);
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
        let Some(entry) = self.worklist.states.get_mut(&key) else {
            trace!(
                "enter {}: {}",
                self.place(block, ctx),
                self.render_state(block, &state)
            );
            let widenings = match self.layout.blocks.widens[block.index()] {
                true => vec![Widening::default(); state.vars.len()].into(),
                false => Box::default(),
            };
            self.worklist.states.insert(key, Entry { state, widenings });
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
        let func = self.ir.block(block).func;
        let vars = &self.layout.vars[func.index()];
        let gas = Gas::default();
        let mut solver = self.solvers.lazy(&gas, false);
        let (mut grew, widened_slots) = join_vars(
            bottom,
            vars,
            &mut entry.state.vars,
            &mut entry.widenings,
            &state.vars,
            &mut solver,
        );
        grew |= join_stack(
            bottom,
            &mut entry.state.stack,
            &mut entry.state.dup,
            &state.stack,
            state.dup,
            &mut solver,
        );
        grew |= join_groups(&mut entry.state, &state.groups, &mut solver);
        drop(solver);
        if !widened_slots.is_empty() {
            let updates: Vec<(usize, TypeId, TypeId)> = widened_slots
                .into_iter()
                .map(|w| {
                    let result = self.annotation(w.var).unwrap_or(w.widened);
                    if result != w.joined {
                        trace!(
                            "widen {} at {}: {} to {}",
                            self.var_name(w.var),
                            self.place(block, ctx),
                            self.trace_type(w.joined),
                            self.trace_type(result)
                        );
                    }
                    (w.slot, w.old_ty, result)
                })
                .collect();
            let entry = self.worklist.states.get_mut(&key).expect("entered above");
            for (slot, old_ty, result) in updates {
                if result != old_ty {
                    entry.state.vars[slot].ty = result;
                    grew = true;
                }
            }
        }
        if grew {
            trace!(
                "grow {}: {}",
                self.place(block, ctx),
                self.render_state(block, &self.worklist.states[&key].state)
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
        self.worklist.states.retain(|&(block, _), _| !within(block));
        self.worklist.queue.retain(|&(_, block, _)| !within(block));
        self.worklist
            .unsettled
            .retain(|&(block, _), _| !within(block));
        self.worklist
            .defaulted
            .retain(|&(block, _, _)| !within(block));
        self.worklist.gaps.retain(|&(block, _)| !within(block));
        self.worklist.passes.retain(|&(block, _), _| !within(block));
        self.interproc
            .awaited
            .retain(|&id| !within(ir.func(id).entry));
        self.enter(func);
    }

    /// Whether `func`'s entry block has been reached in this run
    fn entered(&self, func: FuncId) -> bool {
        self.worklist
            .states
            .contains_key(&(self.ir.func(func).entry, CtxId::ROOT))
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

    fn run(&mut self, block: BlockId, ctx: CtxId) {
        let Some(mut state) = self
            .worklist
            .states
            .get(&(block, ctx))
            .map(|entry| entry.state.clone())
        else {
            return;
        };
        if !self.observing() {
            self.worklist.unsettled.remove(&(block, ctx));
            self.worklist.gaps.remove(&(block, ctx));
            self.worklist.passes.remove(&(block, ctx));
        }
        self.worklist.epoch += 1;
        trace!(
            "run {}{}: {}",
            self.place(block, ctx),
            if self.observing() { " (final)" } else { "" },
            self.render_state(block, &state)
        );
        let ir = self.ir;
        let data = ir.block(block);
        let func = ir.func(data.func);
        self.step.current = Some(data.func);
        self.step.escaped.clone_from(&data.escaped);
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
        }) = self.step.diverged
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
        if self.step.diverged.is_none() {
            trace!(
                "{}: {}",
                self.tables.locate(self.unit, &span),
                match decided {
                    true => "never returns",
                    false => "gives nothing yet",
                }
            );
            self.step.diverged = Some(Divergence { span, decided });
        }
    }

    /// Apply a step. Returns whether its end is reachable: not if its pattern
    /// can't match, its narrowing leaves nothing, or a call in it gives bottom.
    fn step(&mut self, at: At, state: &mut State, step: &Step) -> bool {
        state.dup = false;
        self.step.diverged = None;
        match step {
            Step::Let {
                pattern,
                value,
                expected,
            } => {
                let link = self.source_link(at, state, value);
                let source = self.source_var(at, value);
                let mut operands = Self::operands(state, value.operands());
                let expected = (*expected).or_else(|| match *pattern {
                    Pattern::Bind(var) => self.var_expectation(var),
                    Pattern::Unpack { .. } => None,
                });
                let iteratee = match *pattern {
                    Pattern::Bind(var) if self.ir.var(var).flags.contains(VarFlags::ITERATEE) => {
                        Some(value.span)
                    }
                    _ => None,
                };
                let outer = mem::replace(&mut self.step.iteratee, iteratee);
                let ty = self.expect(at, state, &mut operands, value, expected);
                self.step.iteratee = outer;
                if self.step.diverged.is_some() {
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
                let mut count = 0;
                target.walk_exprs(&mut |expr| count += expr.operands());
                let link = self.source_link(at, state, value);
                let mut operands = Self::operands(state, count);
                match *target {
                    Target::Var { var, .. } => {
                        let expected = self
                            .var_expectation(var)
                            .or_else(|| self.result_expectation(var, at).map(Expect::Exact));
                        let ty = self.expect(at, state, &mut operands, value, expected);
                        if self.step.diverged.is_some() {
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
                        self.eval_ctx(at, state, &mut operands)
                            .set(object, member, item, span);
                    }
                    Target::Index {
                        ref object,
                        ref args,
                        span,
                    } => {
                        self.eval_ctx(at, state, &mut operands).assign_index(
                            object,
                            &args[..],
                            span,
                        );
                    }
                    Target::Import {
                        module, item, span, ..
                    } => {
                        let expected = self.written_import(module, item, span);
                        let ty = self.expect(
                            at,
                            state,
                            &mut operands,
                            value,
                            expected.map(Expect::Exact),
                        );
                        if self.step.diverged.is_some() {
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
                let mut operands = Self::operands(state, value.operands());
                let annotation = self.annotation(*var);
                // Without an annotation, what the default leaves open may be
                // what the item has where it's present
                let present = (annotation.is_none() && self.ir.var(*var).owner == at.func)
                    .then(|| state.vars[self.slot(*var)].ty)
                    .filter(|&ty| ty != self.db.bottom() && !self.db.contains_unknown(ty));
                let ty = match present {
                    Some(present) => self
                        .eval_ctx(at, state, &mut operands)
                        .default_above(value, present),
                    None => self.expect(
                        at,
                        state,
                        &mut operands,
                        value,
                        annotation.map(Expect::Exact),
                    ),
                };
                if self.step.diverged.is_some() {
                    return false;
                }
                let ty = match (presence, self.db.literal(ty)) {
                    (Some(Presence::Absent), Some(Literal::Nil | Literal::Sym(_))) => ty,
                    _ => self.default(*var, ty, value.span),
                };
                trace!("default {}: {}", self.var_name(*var), self.trace_type(ty));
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
                let mut operands = Self::operands(state, value.operands());
                self.eval(at, state, &mut operands, value);
            }
            Step::Push(value) => {
                let link = self.source_link(at, state, value);
                let mut operands = Self::operands(state, value.operands());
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
                        self.step.escaped.set(slot, true);
                    }
                    if self.run.funcs.contains(&func) && !self.entered(func) {
                        self.enter(func);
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
        self.step.diverged.is_none()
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
        if self.conform(ty, annotation, false, span) == Status::Contradicted {
            let (found, annotation) = self.pair(ty, annotation);
            self.problem(Problem::Default {
                span,
                found,
                annotation,
            });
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
            self.step.escaped.set(slot, false);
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

    /// Continue from a block's end along the edges its terminal takes. None is
    /// taken if a call in it gives bottom, though the handler still is where it
    /// can throw first.
    fn terminal(&mut self, at: At, mut state: State) {
        let data = self.ir.block(at.block);
        self.step.diverged = None;
        match &data.terminal {
            &Terminal::Branch { target, .. } => self.flow(at.ctx, target, state),
            Terminal::If { cond, then, else_ } => {
                if cond.has_rule() {
                    self.raise(at.ctx, data.handler, &state);
                }
                let dup = state.dup && matches!(cond.kind, ExprKind::Operand);
                state.dup = false;
                let mut operands = Self::operands(&mut state, cond.operands());
                self.eval(at, &mut state, &mut operands, cond);
                if self.step.diverged.is_some() {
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
                expected,
                then,
                else_,
            } => {
                let source = self.source_var(at, value);
                let mut operands = Self::operands(&mut state, value.operands());
                self.raise(at.ctx, data.handler, &state);
                let ty = self.expect(at, &mut state, &mut operands, value, *expected);
                if self.step.diverged.is_some() {
                    return;
                }
                let mut bound = state.clone();
                if self.bind(at, &mut bound, pattern, (ty, source), value.span, false) {
                    self.flow(at.ctx, *then, bound);
                }
                self.flow(at.ctx, *else_, state);
            }
            Terminal::Catch { clauses, otherwise } => {
                let count = clauses.iter().map(|(class, _)| class.operands()).sum();
                let mut operands = Self::operands(&mut state, count);
                if clauses.iter().any(|(class, _)| class.has_rule()) {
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
                    if self.step.diverged.is_some() {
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
                if self.step.diverged.is_some() {
                    return;
                }
                if item != self.db.bottom() {
                    let mut bound = state.clone();
                    if self.bind(at, &mut bound, pattern, (item, None), *span, true) {
                        self.flow(at.ctx, *body, bound);
                    }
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
                if value.has_rule() {
                    self.raise(at.ctx, data.handler, &state);
                }
                let mut operands = Self::operands(&mut state, value.operands());
                self.eval(at, &mut state, &mut operands, value);
                if self.step.diverged.is_some() {
                    return;
                }
                self.raise(at.ctx, data.handler, &state);
            }
            &Terminal::Leave { entry, tag } => {
                let ctx = self.worklist.contexts.push(at.ctx, tag);
                self.merge(entry, ctx, state);
            }
            Terminal::EndFinally => {
                let tags = self.worklist.contexts.tags(at.ctx);
                let tag = *tags.last().expect("a `finally` is entered with a tag");
                let depth = u32::try_from(tags.len() - 1).expect("depths fit");
                let outer = self.worklist.contexts.truncate(at.ctx, depth);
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
                if value.has_rule() {
                    self.raise(at.ctx, data.handler, &state);
                }
                let result = self.ir.func(*func).result;
                let expected = self.result_expectation(result, at).map(Expect::Exact);
                let mut operands = Self::operands(&mut state, value.operands());
                let ty = self.expect(at, &mut state, &mut operands, value, expected);
                if self.step.diverged.is_some() {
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

/// Each signature owner that `key`'s binder group refers to, with its signature
/// key
pub(super) fn scope_owners<'a>(
    tables: &'a Tables<'_>,
    key: (DeclId, usize),
) -> impl Iterator<Item = (DeclId, (DeclId, usize))> + 'a {
    tables.group(key).into_iter().flatten().map(move |binder| {
        let key = (binder.decl, binder.sig);
        let owner = tables.sig_decl(key).expect("every signature is declared");
        (owner, key)
    })
}

/// Add the rigid groups referenced by `key`'s binder group to `scope`,
/// returning whether any new group was added
pub(super) fn extend_scope(
    scope: &mut Vec<(DeclId, Arc<[TypeId]>)>,
    db: &Database,
    tables: &Tables<'_>,
    key: (DeclId, usize),
) -> bool {
    let mut added = false;
    for (owner, key) in scope_owners(tables, key) {
        if !scope.iter().any(|(decl, _)| *decl == owner) {
            scope.push((owner, tables.group_rigids(db, key).into()));
            added = true;
        }
    }
    added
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
        Step::Let {
            pattern: Pattern::Unpack { .. },
            ..
        } => true,
        Step::Assign(target) if !matches!(target, Target::Var { .. }) => true,
        Step::Assume(_) => false,
        _ => {
            let mut found = false;
            step.walk_exprs(&mut |expr| found |= expr.has_rule());
            found
        }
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

/// A variable slot whose widening diverged from a plain join in [`join_vars`]
struct WidenedSlot {
    slot: usize,
    var: VarId,
    old_ty: TypeId,
    joined: TypeId,
    widened: TypeId,
}

/// Join variable states in place, returning whether any slot grew and any slots
/// whose widening diverged from a plain join
fn join_vars(
    bottom: TypeId,
    vars: &[VarId],
    old_vars: &mut [VarState],
    widenings: &mut [Widening],
    new_vars: &[VarState],
    solver: &mut LazySolver<'_, '_>,
) -> (bool, Vec<WidenedSlot>) {
    let mut grew = false;
    let mut widened_slots = Vec::new();
    for (slot, (old, new)) in old_vars.iter_mut().zip(new_vars).enumerate() {
        let old_ty = old.ty;
        if old_ty != new.ty {
            if let Some(widening) = widenings.get_mut(slot) {
                let solver = solver.get();
                let joined = solver.lub(old_ty, new.ty);
                let widened = widening.join(solver, old_ty, new.ty);
                if widened != joined {
                    widened_slots.push(WidenedSlot {
                        slot,
                        var: vars[slot],
                        old_ty,
                        joined,
                        widened,
                    });
                } else if widened != old_ty {
                    old.ty = widened;
                    grew = true;
                }
            } else {
                let ty = solver.lub(old_ty, new.ty);
                if ty != old_ty {
                    old.ty = ty;
                    grew = true;
                }
            }
        }
        let may = old.may | new.may;
        if may != old.may {
            old.may = may;
            grew = true;
        }
        let link = Flow::same_link(bottom, (old_ty, old.link), (new.ty, new.link));
        if link != old.link {
            old.link = link;
            grew = true;
        }
    }
    (grew, widened_slots)
}

/// Join operand stacks and `dup` flags in place, returning whether either grew
fn join_stack(
    bottom: TypeId,
    old_stack: &mut [Operand],
    old_dup: &mut bool,
    new_stack: &[Operand],
    new_dup: bool,
    solver: &mut LazySolver<'_, '_>,
) -> bool {
    let mut grew = false;
    for (old, new) in old_stack.iter_mut().zip(new_stack) {
        let old_ty = old.ty;
        if old_ty != new.ty {
            let ty = solver.lub(old_ty, new.ty);
            if ty != old_ty {
                old.ty = ty;
                grew = true;
            }
        }
        let link = Flow::same_link(bottom, (old_ty, old.link), (new.ty, new.link));
        if link != old.link {
            old.link = link;
            grew = true;
        }
    }
    let dup = *old_dup && new_dup;
    if dup != *old_dup {
        *old_dup = dup;
        grew = true;
    }
    grew
}

/// Join linked unpack groups in place and clear unlinked ones, returning
/// whether any group changed
fn join_groups(
    old_state: &mut State,
    new_groups: &[Group],
    solver: &mut LazySolver<'_, '_>,
) -> bool {
    let mut linked = vec![false; old_state.groups.len()];
    for link in old_state
        .vars
        .iter()
        .map(|var| var.link)
        .chain(old_state.stack.iter().map(|operand| operand.link))
        .flatten()
    {
        linked[link.group.index()] = true;
    }
    let mut grew = false;
    for ((old, new), is_linked) in old_state.groups.iter_mut().zip(new_groups).zip(linked) {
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
                let joined = solver.lub(*cell, ty);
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
    grew
}
