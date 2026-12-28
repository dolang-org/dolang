//! Carried binders: which binders of a class are necessarily witnessed by a value
//! held in every instance, and whether that storage may be mutated.
//!
//! A binder is carried when every instance of the class necessarily holds a value
//! its argument describes (or, for a schema binder, entries fitting the schema
//! with its required items present).
//!
//! Base cases:
//! - A qualifying (private) field typed directly as a binder `T` carries `T`
//!   mutably: assign-before-escape in `(init)` guarantees the slot holds a value.
//! - A private phantom field applying `std.Carried[...]` or `std.MutCarried[...]`
//!   to direct binder arguments (`T` or `...S`) carries them immutably or mutably.
//!
//! Propagation:
//! - A qualifying field or supertype applying a class or transparent alias to a
//!   direct binder argument at a carried binder propagates carriage, composing
//!   with `Carried::Mutable` for a mutable field and `Carried::Immutable` for a
//!   supertype or transparent alias body.
//! - Public fields don't qualify (a getter override could stand in and diverge).
//! - Protocols don't carry binders (methods can diverge).
//! - Union-typed fields and transformed arguments don't propagate carriage.
//!
//! Solved as a least fixed point on `None < Immutable < Mutable`: every binder
//! starts `None`, so cyclic self-references without a well-founded witness stay
//! `None`, and joining `Immutable` with `Mutable` conservatively yields `Mutable`.
//! Declarations loaded from a typelib reuse their recorded facts.

use std::hash::Hash;

use rustc_hash::FxHashMap;

use super::{
    BinderRef, DeclNode, Designated, Fill, Head, Referent, Tables, UnitFacts,
    surface::{Member, Ref, TypeExpr, TypeParam, TypeQuant},
};
use crate::typeck::types::{Carried, DeclId, DeclKind, Intrinsic, UnitId};

/// Infer the carried status of every local class (and transparent alias) binder.
pub(crate) fn carried(tables: &mut Tables<'_>) {
    let mut collect = Collect {
        tables: &*tables,
        unit: UnitId::from_index(0),
        decl: DeclId::from_index(0),
        bases: Vec::new(),
        edges: Vec::new(),
    };
    let mut local_decls = Vec::new();
    for decl in tables.decl_ids() {
        if tables.info(tables.unit_of(decl)).source.is_none() {
            continue;
        }
        if !matches!(tables.decl(decl).kind, DeclKind::Class | DeclKind::Alias) {
            continue;
        }
        local_decls.push(decl);
        collect.decl(decl);
    }
    let bases = collect.bases;
    let edges = collect.edges;

    let mut fixed = FxHashMap::default();
    for (index, facts) in tables.facts.iter().enumerate() {
        let UnitFacts::Lent(library) = facts else {
            continue;
        };
        let shift = tables.base(UnitId::from_index(index)).decls;
        for (&binder, &carried) in &library.facts.carried {
            if carried != Carried::None {
                fixed.insert(binder.raised(shift), carried);
            }
        }
    }

    let solved = solve(&bases, &edges, fixed);
    for decl in local_decls {
        for slot in 0..tables.binder_count(decl, 0) {
            let binder = BinderRef { decl, sig: 0, slot };
            if let Some(&carried) = solved.get(&binder)
                && carried != Carried::None
            {
                tables.facts_mut(decl).carried.insert(binder, carried);
            }
        }
    }
}

/// Solve the monotone least fixed point on `None < Immutable < Mutable`.
fn solve<K: Copy + Eq + Hash>(
    bases: &[(K, Carried)],
    edges: &[(K, Carried, K)],
    mut values: FxHashMap<K, Carried>,
) -> FxHashMap<K, Carried> {
    for &(dst, kind) in bases {
        if kind != Carried::None {
            values
                .entry(dst)
                .and_modify(|v| *v = v.join(kind))
                .or_insert(kind);
        }
    }
    loop {
        let mut changed = false;
        for &(dst, step, src) in edges {
            let target = values.get(&src).copied().unwrap_or(Carried::None);
            let propagated = step.then(target);
            if propagated == Carried::None {
                continue;
            }
            let current = values.get(&dst).copied().unwrap_or(Carried::None);
            let next = current.join(propagated);
            if next != current {
                values.insert(dst, next);
                changed = true;
            }
        }
        if !changed {
            return values;
        }
    }
}

struct Collect<'t, 'u> {
    tables: &'t Tables<'u>,
    unit: UnitId,
    decl: DeclId,
    bases: Vec<(BinderRef, Carried)>,
    edges: Vec<(BinderRef, Carried, BinderRef)>,
}

impl<'t> Collect<'t, '_> {
    fn decl(&mut self, id: DeclId) {
        let tables = self.tables;
        self.decl = id;
        self.unit = tables.decl(id).unit;
        match tables.surface(id) {
            DeclNode::Class(class) => {
                for super_ref in &class.supers {
                    if let Some(target) = self.carrier_decl(&super_ref.head) {
                        self.app(target, &super_ref.args, Carried::Immutable);
                    }
                }
                for member in &class.members {
                    let Member::Field(field) = member else {
                        continue;
                    };
                    if field.public {
                        continue;
                    }
                    let Some(annot) = field.annot else {
                        continue;
                    };
                    let ty = tables.site_ty(annot);
                    if let Some((kind, args)) = tables.carried_phantom(ty) {
                        for arg in args {
                            if let Some(binder) = self.phantom_binder(arg) {
                                self.bases.push((binder, kind));
                            }
                        }
                        continue;
                    }
                    self.ty(ty, Carried::Mutable);
                }
            }
            DeclNode::Alias(alias) => {
                if let Some(body) = alias.body
                    && tables.alias(id) != Some(&Head::Error)
                {
                    self.ty(tables.site_ty(body), Carried::Immutable);
                }
            }
            _ => {}
        }
    }

    fn ty(&mut self, ty: &'t TypeExpr, step: Carried) {
        match ty.ungrouped() {
            TypeExpr::Name(head) => {
                if let Some(binder) = self.own_binder(head) {
                    self.bases.push((binder, step));
                }
            }
            TypeExpr::App { base, args, .. } => {
                if let TypeExpr::Name(head) = base.ungrouped()
                    && let Some(target) = self.carrier_decl(head)
                {
                    self.app(target, args, step);
                }
            }
            TypeExpr::Tuple { params, .. } => {
                let role = Designated::Intrinsic(Intrinsic::Tuple);
                if let Some(target) = self.tables.designated_decl(role) {
                    self.app(target, params, step);
                }
            }
            TypeExpr::Pack { params, .. } => {
                if let Some(target) = self.tables.designated_decl(Designated::Pack) {
                    self.app(target, params, step);
                }
            }
            _ => {}
        }
    }

    fn app(&mut self, target: DeclId, args: &'t [TypeParam], step: Carried) {
        let fills = self.tables.fill(self.unit, target, args);
        for (arg, fill) in args.iter().zip(fills) {
            let (slot, binder) = match fill {
                Fill::Binder(slot) => (slot, self.required_binder(arg)),
                Fill::Expand(Some(slot)) => (slot, self.included_binder(arg)),
                Fill::Item(slot) => (slot, self.required_binder(arg)),
                _ => continue,
            };
            if let Some(binder) = binder {
                self.edges.push((
                    binder,
                    step,
                    BinderRef {
                        decl: target,
                        sig: 0,
                        slot,
                    },
                ));
            }
        }
    }

    /// A class or transparent alias that can carry binders
    fn carrier_decl(&self, head: &Ref) -> Option<DeclId> {
        let Some(&Referent::Decl(decl)) = self.tables.linked(head.link) else {
            return None;
        };
        matches!(
            self.tables.decl(decl).kind,
            DeclKind::Class | DeclKind::Alias
        )
        .then_some(decl)
    }

    /// A binder of the current declaration, if `head` refers to one
    fn own_binder(&self, head: &Ref) -> Option<BinderRef> {
        let Some(&Referent::Binder(binder)) = self.tables.linked(head.link) else {
            return None;
        };
        (binder.decl == self.decl && binder.sig == 0).then_some(binder)
    }

    /// A direct type or `...S` schema binder in `Carried[...]` / `MutCarried[...]`
    fn phantom_binder(&self, arg: &TypeParam) -> Option<BinderRef> {
        match arg {
            TypeParam::Pos {
                quant: None | Some(TypeQuant::Include),
                ty,
            } => match ty.ungrouped() {
                TypeExpr::Name(head) => self.own_binder(head),
                _ => None,
            },
            _ => None,
        }
    }

    /// A required positional or keyed argument whose value is a direct own binder
    fn required_binder(&self, arg: &TypeParam) -> Option<BinderRef> {
        match arg {
            TypeParam::Pos { quant: None, ty }
            | TypeParam::Key {
                quant: None, ty, ..
            } => match ty.ungrouped() {
                TypeExpr::Name(head) => self.own_binder(head),
                _ => None,
            },
            _ => None,
        }
    }

    /// An included `...S` schema argument whose schema is a direct own binder
    fn included_binder(&self, arg: &TypeParam) -> Option<BinderRef> {
        match arg {
            TypeParam::Pos {
                quant: Some(TypeQuant::Include),
                ty,
            } => match ty.ungrouped() {
                TypeExpr::Name(head) => self.own_binder(head),
                _ => None,
            },
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
