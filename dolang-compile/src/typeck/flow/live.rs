//! Which of a function's slots each block may read before writing them.
//!
//! A slot dead at a block's entry holds a value no later step observes, so
//! [`Flow::merge`](super::Flow) forgets it there rather than joining it, and a
//! block isn't queued again just because a dead value grew. A read is any step
//! that consults a slot: a variable reference, a narrowing, a default, a capture
//! or an `(init)` escape. A write kills.
//!
//! Edges are those of [`Terminal::successors`], and a block's handler, which a
//! step may raise to from anywhere in it, so everything live there is live at the
//! block's entry. An `Unpack` or `Next` binds its pattern only on the edge it
//! matches on. A `finally` body's end continues to each target a `Leave` into a
//! `finally` at its depth tags, which joins the contexts of every such body in the
//! function.

use std::cmp::Reverse;

use bitvec::{bitbox, boxed::BitBox, vec::BitVec};
use dolang_util::sort::SortDyn;
use rustc_hash::FxHashMap;

use crate::typeck::cfg::{
    BlockId, Expr, ExprKind, FuncId, FuncKind, Ir, Pattern, Step, Target, Terminal, VarId,
};

/// What a block or edge does to its function's slots, in order
struct Transfer {
    /// Read before any write
    uses: BitBox,
    /// Bits kept live across the transfer (complement of definitions)
    keep: BitBox,
}

/// Collects a transfer in step order
struct Collect<'a> {
    ir: &'a Ir,
    slots: &'a FxHashMap<(FuncId, VarId), usize>,
    func: FuncId,
    transfer: Transfer,
}

impl Collect<'_> {
    fn slot(&self, var: VarId) -> Option<usize> {
        self.slots.get(&(self.func, var)).copied()
    }

    fn read(&mut self, var: VarId) {
        if let Some(slot) = self.slot(var)
            && self.transfer.keep[slot]
        {
            self.transfer.uses.set(slot, true);
        }
    }

    fn write(&mut self, var: VarId) {
        if let Some(slot) = self.slot(var) {
            self.transfer.keep.set(slot, false);
        }
    }

    fn expr(&mut self, expr: &Expr) {
        expr.walk(&mut |expr| match expr.kind {
            ExprKind::Var(var) | ExprKind::Copy(var) => self.read(var),
            _ => {}
        });
    }

    /// A pattern's bindings
    fn pattern(&mut self, pattern: &Pattern) {
        for var in pattern.vars() {
            self.write(var);
        }
    }

    fn step(&mut self, step: &Step) {
        step.walk_exprs(&mut |expr| self.expr(expr));
        match step {
            Step::Let { pattern, .. } => self.pattern(pattern),
            Step::Assign(Target::Var { var, .. }) => self.write(*var),
            Step::Default { var, .. } => {
                self.read(*var);
                self.write(*var);
            }
            Step::Assume(assume) => self.read(assume.var),
            Step::Capture(funcs) => {
                for &func in funcs {
                    for &var in &self.ir.func(func).escapes {
                        self.read(var);
                    }
                }
            }
            Step::Cache(vars) => vars.iter().for_each(|&var| self.write(var)),
            &Step::Escape { supers, .. } => {
                let func = self.ir.func(self.func);
                let supers = func.supers.iter().filter(|_| supers);
                for &var in func.fields.iter().chain(supers) {
                    self.read(var);
                }
            }
            Step::Assign(_) | Step::Eval(_) | Step::Push(_) | Step::Dup | Step::Pop => {}
        }
    }

    fn terminal(&mut self, terminal: &Terminal) {
        terminal.walk_exprs(&mut |expr| self.expr(expr));
        if let Terminal::Next {
            iter: Some(var), ..
        } = terminal
        {
            self.read(*var);
        }
    }
}

/// Each block's live slots at its entry, by block, each over its function's
/// slots. `rank` orders the sweeps, which converge faster backward.
pub(super) fn live(
    ir: &Ir,
    vars: &[Box<[VarId]>],
    slots: &FxHashMap<(FuncId, VarId), usize>,
    rank: &[u32],
) -> Box<[BitBox]> {
    let width = |block: BlockId| vars[ir.block(block).func.index()].len();
    let collect = |func: FuncId| Collect {
        ir,
        slots,
        func,
        transfer: Transfer {
            uses: bitbox![0; vars[func.index()].len()],
            keep: bitbox![1; vars[func.index()].len()],
        },
    };
    // Each block's own transfer, and by block, the target and bindings of the edge
    // its pattern matches on
    let mut blocks = Vec::new();
    let mut edges: FxHashMap<BlockId, (BlockId, Transfer)> = FxHashMap::default();
    // Where each function's `finally` bodies end continuing to, by depth
    let ends = ir.finally_ends();
    for (id, data) in ir.blocks() {
        let func = ir.func(data.func);
        let mut block = collect(data.func);
        if id == func.entry && matches!(func.kind, FuncKind::Decl(_)) {
            let Pattern::Unpack { items, .. } = &func.params else {
                unreachable!("parameters are a pattern of items")
            };
            items
                .iter()
                .filter_map(|item| item.var)
                .for_each(|var| block.write(var));
        }
        if id == func.exit {
            block.read(func.result);
        }
        data.steps.iter().for_each(|step| block.step(step));
        block.terminal(&data.terminal);
        blocks.push(block.transfer);
        for target in data.terminal.successors() {
            if let Some(pattern) = data.terminal.edge_pattern(target) {
                let mut edge = collect(data.func);
                edge.pattern(pattern);
                edges.insert(id, (target, edge.transfer));
                break;
            }
        }
    }
    let mut order: Vec<BlockId> = ir.blocks().map(|(id, _)| id).collect();
    order.sort_by_key_dyn(&mut |block| Reverse(rank[block.index()]));
    let mut live: Vec<BitBox> = ir.blocks().map(|(id, _)| bitbox![0; width(id)]).collect();
    let mut out = BitVec::new();
    let mut through = BitVec::new();
    let mut changed = true;
    while changed {
        changed = false;
        for &block in &order {
            let data = ir.block(block);
            out.clear();
            out.resize(width(block), false);
            let edge = edges.get(&block);
            for target in data.terminal.successors() {
                match edge {
                    Some((bound, edge)) if *bound == target => {
                        through.clear();
                        through.extend_from_bitslice(&live[target.index()]);
                        through &= &edge.keep;
                        through |= &edge.uses;
                        out |= &through;
                    }
                    _ => out |= &live[target.index()],
                }
            }
            if let Terminal::EndFinally = data.terminal {
                let targets = ends.get(&(data.func, data.depth)).into_iter().flatten();
                for target in targets {
                    out |= &live[target.index()];
                }
            }
            let transfer = &blocks[block.index()];
            out &= &transfer.keep;
            out |= &transfer.uses;
            if let Some(handler) = data.handler {
                out |= &live[handler.index()];
            }
            if out.as_bitslice() != *live[block.index()] {
                live[block.index()].copy_from_bitslice(&out);
                changed = true;
            }
        }
    }
    live.into()
}
