//! Type narrowing, unpack-group correlation, and truthiness.

use std::collections::VecDeque;

use super::{
    At, Flow,
    state::{Link, State},
};
use crate::typeck::{
    cfg::{Against, Assume, Relation},
    elab::Designated,
    solver::{Gas, NarrowTarget},
    r#type::{Literal, Type, TypeId},
};

impl Flow<'_, '_> {
    /// Narrow a variable whose type the running function caches. Returns whether
    /// anything is left.
    pub(super) fn assume(&mut self, at: At, state: &mut State, assume: &Assume) -> bool {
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
        };
        let Some(target) = target else {
            return true;
        };
        if matches!(target, NarrowTarget::Literal(_)) && assume.relation != Relation::Exact {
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
                NarrowTarget::Literal(ty) | NarrowTarget::Instance(ty) => self.trace_type(ty),
                NarrowTarget::Shape { .. } => "a pattern".into(),
            },
            self.trace_type(fact.ty),
            self.trace_type(narrowed),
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
    pub(super) fn truthy(&self, ty: TypeId) -> TypeId {
        let gas = Gas::default();
        let solver = self.solver(&gas);
        [Literal::Nil, Literal::Bool(false)]
            .into_iter()
            .fold(ty, |ty, literal| {
                let target = NarrowTarget::Literal(self.db.intern(Type::Literal(literal)));
                solver.narrow(ty, Relation::Exact, true, target)
            })
    }
}
