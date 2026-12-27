//! Settling a decorator region, of a method or an exported def or class: what
//! its decorators give, found by a flow run over the region's blocks alone.
//!
//! The run starts at the region's entry, where every annotated variable of the
//! module holds its annotation, an export's variable whose region settled holds
//! what it settled to, and every other one is unassigned. It stops at its exit.
//! It iterates and defaults as any run does, so the application is typed by
//! flow's own call rule. Its final pass reports the region's problems.
//!
//! A region doesn't settle if any of these happen:
//! - it creates a function, as a `do` block does, whose body would need a run of
//!   its own;
//! - it has a handler;
//! - it reads a variable that's neither annotated nor assigned in the region;
//! - it reaches a member, export or export's variable that a region not yet
//!   settled stands for.
//!
//! The run is abandoned where it's blocked. Only the last can change: the driver
//! runs the region again once that declaration settles.
//!
//! In a generic class, the method's value is its declared type at its class's
//! rigids, and what the region gives is abstracted back over the class's binders.
//! If a type parameter of another declaration escapes into it, the member is of
//! unknown type, which is diagnosed as a value no typelib can write (see
//! [`quote`]).
//! Each run has its own verdicts, so nothing it decides outlives it.

use std::{cell::Cell, sync::Arc};

use rustc_hash::FxHashSet;

use super::{Flow, Layout, Results, sort};
use crate::typeck::{
    cfg::{Expect, FuncId, Ir, Origin, Owner, Region, Run, Step, VarFlags, VarId},
    elab::{
        Tables,
        quote::{self, Unquotable},
    },
    flow::state::{CtxId, Group, May, State, VarState},
    solver::Verdicts,
    types::{Database, DeclId, SettledMember, Shared, Type, TypeId},
};

/// What a settle run settles
pub(super) struct Settling<'a> {
    pub(super) region: &'a Region,
    /// What first blocked it, if anything has
    blocked: Cell<Option<Blocked>>,
}

impl Settling<'_> {
    /// Note what blocks the run, unless something already has
    pub(super) fn block(&self, blocked: Blocked) {
        if self.blocked.get().is_none() {
            self.blocked.set(Some(blocked));
        }
    }
}

/// What blocks a settle run
#[derive(Clone, Copy)]
pub(super) enum Blocked {
    /// It read a variable that's neither annotated nor assigned in its region
    Read,
    /// It reached this decorated member, accessor or export, or an export's
    /// variable, not settled yet
    Decl(DeclId),
}

/// What settling a region concludes
pub(crate) enum Settle {
    /// It settled: the run's fork, what the run concluded, what its declaration
    /// settled to, and why that can't be quoted, if a type parameter of another
    /// declaration escaped into it, which leaves it unknown
    Settled(Box<(Database, Results, SettledMember, Option<Unquotable>)>),
    /// It reached this decorated member, accessor or export, or an export's
    /// variable, before it settled
    Blocked(DeclId),
    /// It can't settle
    Failed,
}

/// Settle a decorator region in a fork of `layer`, the unit's with the
/// declarations settled so far, from the unit's module run
pub(crate) fn settle(
    ir: &Ir,
    layout: &Layout,
    run: &Run,
    region: &Region,
    layer: &Arc<Shared>,
    tables: &Tables<'_>,
    logging: bool,
) -> Settle {
    if !confined(ir, region) {
        return Settle::Failed;
    }
    let db = Database::fork(layer);
    let verdicts = Verdicts::default();
    let mut flow = Flow::new(ir, layout, run, &db, &verdicts, tables, false);
    flow.logging = logging;
    flow.settling = Some(Settling {
        region,
        blocked: Cell::new(None),
    });
    // A method's value is seen at its class's rigids
    let class = match region.owner {
        Owner::Method { class, .. } => Some(class),
        Owner::Export { .. } => None,
    };
    let rigids = match class {
        Some(class) => tables.group_rigids(&db, (class, 0)),
        None => Vec::new(),
    };
    if let Some(class) = class
        && !rigids.is_empty()
        && !flow.solvers.scope.iter().any(|(decl, _)| *decl == class)
    {
        flow.solvers.scope.push((class, rigids.clone().into()));
    }
    let (results, ty, callable) = match flow.settle_region() {
        Ok(Some(settled)) => settled,
        Ok(None) | Err(Blocked::Read) => return Settle::Failed,
        Err(Blocked::Decl(decl)) => return Settle::Blocked(decl),
    };
    let ty = match class {
        // An export's value is whatever its decorators give, but an overloaded
        // def's is its overloads, with what they give as their implementation
        None if tables.sig_count(region.decl) == 1 => {
            let member = SettledMember::Declared(ty);
            return Settle::Settled(Box::new((db, results, member, None)));
        }
        Some(class) if !rigids.is_empty() => match db.abstract_rigids(ty, class) {
            Ok(ty) => ty,
            Err(_) => {
                let member = match callable {
                    true => SettledMember::Method(db.unknown()),
                    false => SettledMember::Value(db.unknown()),
                };
                return Settle::Settled(Box::new((db, results, member, Some(quote::ESCAPED))));
            }
        },
        _ => ty,
    };
    let member = match callable {
        true => SettledMember::Method(ty),
        false => SettledMember::Value(ty),
    };
    Settle::Settled(Box::new((db, results, member, None)))
}

/// Whether a region's blocks create no function and have no handler
fn confined(ir: &Ir, region: &Region) -> bool {
    let mut seen = FxHashSet::default();
    let mut pending = vec![region.entry];
    while let Some(block) = pending.pop() {
        if block == region.exit || !seen.insert(block) {
            continue;
        }
        let data = ir.block(block);
        if data.handler.is_some()
            || data
                .steps
                .iter()
                .any(|step| matches!(step, Step::Capture(_)))
        {
            return false;
        }
        pending.extend(data.terminal.successors());
    }
    true
}

impl Flow<'_, '_> {
    /// Run a settle run's region from its entry, giving what its final pass
    /// concluded and the type bound to the region's result where it exits, with
    /// whether it's callable, if it reached the exit, unless it was blocked
    fn settle_region(mut self) -> Result<Option<(Results, TypeId, bool)>, Blocked> {
        let settling = self.settling.as_ref().expect("a settle run");
        let region = settling.region;
        let bottom = self.db.bottom();
        let module = self.ir.block(region.entry).func;
        // An annotated variable reads as its annotation, wherever it's read from
        let module_vars = &self.layout.vars[module.index()];
        let mut vars = Vec::with_capacity(module_vars.len());
        for &var in module_vars {
            let slot = match self.annotation(var) {
                Some(ty) => {
                    self.accumulator(var).ty = ty;
                    VarState {
                        ty,
                        may: May::empty(),
                        link: None,
                    }
                }
                None => VarState {
                    ty: bottom,
                    may: match self.ir.var(var).flags.contains(VarFlags::BOTTOM) {
                        true => May::empty(),
                        false => May::UNASSIGNED,
                    },
                    link: None,
                },
            };
            vars.push(slot);
        }
        let state = State {
            vars,
            stack: Vec::new(),
            dup: false,
            groups: vec![Group::default(); self.ir.func(module).groups as usize],
        };
        self.merge(region.entry, CtxId::ROOT, state);
        self.iterate();
        if let Some(blocked) = self.blocked() {
            return Err(blocked);
        }
        let mut results = self.final_pass();
        sort(&mut results.problems, &mut results.unresolved);
        let Some(entry) = self.worklist.states.get(&(region.exit, CtxId::ROOT)) else {
            return Ok(None);
        };
        let ty = entry.state.vars[self.slot(region.result)].ty;
        Ok(Some((results, ty, self.callable(ty))))
    }

    /// In a settle run, what has blocked it, if anything
    pub(super) fn blocked(&self) -> Option<Blocked> {
        self.settling.as_ref()?.blocked.get()
    }

    /// In a settle run, the value of its region's own method, at its class's
    /// rigids when the method is lifted over them
    pub(super) fn settled_method(&self, func: FuncId, decl: DeclId) -> Option<TypeId> {
        let region = self.settling.as_ref()?.region;
        let Owner::Method { class, func: own } = region.owner else {
            return None;
        };
        if own != func
            || self
                .tables
                .lifted(decl)
                .is_none_or(|lifted| lifted.is_empty())
            || self.tables.sig_count(decl) != 1
        {
            return None;
        }
        let count = match self.db.ty(self.db.declaration(class).ty) {
            Type::Quantified { binders, .. } => binders.len(),
            _ => 0,
        };
        let (_, rigids) = self
            .solvers
            .scope
            .iter()
            .find(|(owner, _)| *owner == class)?;
        let split = self.db.split(self.db.declaration(decl).ty, count);
        Some(self.db.substitute(split, rigids))
    }

    /// In a settle run, note reaching `decl`, a decorated member, accessor or
    /// export, if it's not settled yet
    pub(super) fn placeholder(&self, decl: DeclId) {
        let Some(settling) = &self.settling else {
            return;
        };
        if self.db.declaration(decl).source.decorated && self.db.settled(decl).is_none() {
            settling.block(Blocked::Decl(decl));
        }
    }

    /// The value of an exported def or class whose decorators settled, if they
    /// have: what they gave, or for an overloaded def, its overloads, which
    /// describe what they gave
    pub(super) fn settled_decl(&self, decl: DeclId) -> Option<TypeId> {
        Some(match self.db.settled(decl)? {
            SettledMember::Declared(ty) => ty,
            SettledMember::Method(_) => self.db.intern(Type::Overloaded {
                overloads: (self.db.overloads(decl).iter())
                    .map(|&overload| self.db.declaration(overload).ty)
                    .collect(),
                function: Some(decl),
            }),
            SettledMember::Value(_) => self.db.unknown(),
        })
    }

    /// The type a variable reads as wherever it's read from: its annotation, or
    /// for an export's variable that its region binds, what its decorators
    /// settled to, once they have
    pub(super) fn annotation(&self, var: VarId) -> Option<TypeId> {
        let data = self.ir.var(var);
        if matches!(data.origin, Origin::Expect { .. }) {
            return None;
        }
        data.annotation
            .or_else(|| self.settled_decl(self.ir.settled_var(var)?))
    }

    /// The expectation a variable gives a value assigned or bound to it: its
    /// annotation as `Exact`, or for an `Origin::Expect` temporary, its carried
    /// expectation (`Exact` or `Hint`)
    pub(super) fn var_expectation(&self, var: VarId) -> Option<Expect> {
        if let Some(annotation) = self.annotation(var) {
            return Some(Expect::Exact(annotation));
        }
        let data = self.ir.var(var);
        if let Origin::Expect { hint } = data.origin {
            let ty = data.annotation?;
            return Some(if hint {
                Expect::Hint(ty)
            } else {
                Expect::Exact(ty)
            });
        }
        None
    }
}
