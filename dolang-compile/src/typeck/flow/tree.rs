//! Graph layout, reverse-postorder ranking, and the rayon run-tree scheduler.

use std::sync::{Arc, Mutex};

use bitvec::{bitbox, boxed::BitBox};
use dolang_util::sort::SortDyn;
use rustc_hash::FxHashMap;

use super::{Flow, Results, live, overload};
use crate::{
    diag::Span,
    typeck::{
        cfg::{BlockId, FuncId, FuncKind, Ir, Run, RunId, Step, Tag, Terminal, VarId},
        elab::Tables,
        solver::Verdicts,
        types::{Copies, Database, Shared, TypeId, UnitId},
    },
};

/// Where each block falls in the queue
pub(super) struct Blocks {
    /// Each block's place in the queue: its reverse postorder index
    pub(super) rank: Box<[u32]>,
    /// The blocks an edge that retreats in that order targets: the widening points
    pub(super) widens: BitBox,
}

/// What flow needs of a unit's graph before it sees any type, which each of its
/// runs reads
pub(crate) struct Layout {
    pub(super) unit: UnitId,
    pub(super) blocks: Blocks,
    /// By function, the variable in each slot of its states: those it owns, then
    /// those it caches
    pub(super) vars: Box<[Box<[VarId]>]>,
    /// Each variable's slot in a function's states
    pub(super) slots: FxHashMap<(FuncId, VarId), usize>,
    /// By block, the slots of its function live at its entry
    pub(super) live: Box<[BitBox]>,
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

/// One flow run's forked database and results, set by the task that analyzed it
type OutputSlot = Mutex<Option<(Database, Results)>>;

/// Analyzes a unit's runs, each as a rayon task spawned once the run it's
/// detached from is forked, if early, or finished, if late
pub(super) struct Tree<'a, 'u> {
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
    outputs: Box<[OutputSlot]>,
    /// What each run concluded under an overload, by run and the overload's
    /// name, which [`Tree::finish`] folds into the run's results
    variants: Mutex<Vec<(RunId, Span, Results)>>,
}

impl<'a, 'u> Tree<'a, 'u> {
    pub(super) fn new(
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
    pub(super) fn finish(self) -> Vec<(Database, Results)> {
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
