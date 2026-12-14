//! Captures: the binders of enclosing declarations that each declaration is lifted
//! over.
//!
//! Functions, closures and aliases need the outer binders they name anywhere in
//! their signatures or bodies. Classes and protocols are top-level declarations
//! and capture no outer binders. A declaration also needs what each alias it names
//! needs, since a reference passes those as leading arguments, and what each
//! declaration nested in it needs, since they are in scope there. A method needs
//! all of its class's binders. A lifted binder keeps its bound, so a declaration
//! also needs what the bound of each binder it needs names. The least solution,
//! less the declaration's own binders, is what it is lifted over, outermost
//! declaration first and in slot order.

use dolang_util::sort::SortDyn;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Ambient, BinderRef, DeclNode, Referent, Role, Tables, sig,
    surface::{Ref, TypeExpr, TypeParam},
};
use crate::typeck::r#type::{DeclId, DeclKind, UnitId};

/// Find the binders every declaration is lifted over.
pub(crate) fn captures(tables: &mut Tables<'_>) {
    let count = tables.decl_id_count();
    let mut needs = Needs {
        tables: &*tables,
        binders: vec![FxHashSet::default(); count],
        deps: vec![Vec::new(); count],
        bounds: FxHashMap::default(),
        ambient: None,
        expanding: Vec::new(),
    };
    for (_, site) in tables.sites() {
        needs.ambient = site.ambient;
        if let Some((decl, _)) = site.group() {
            needs.ty(decl.index(), site.unit, &site.ty);
        }
        if let Role::Bound(binder) = site.role {
            let node = needs.binders.len();
            needs.binders.push(FxHashSet::default());
            needs.deps.push(Vec::new());
            needs.bounds.insert(binder, node);
            needs.ty(node, site.unit, &site.ty);
        }
    }
    for id in tables.decl_ids() {
        let index = id.index();
        let decl = tables.decl(id);
        if let Some((outer, _)) = decl.outer {
            needs.deps[outer.index()].push(id);
            // A method is lifted over its class's whole group
            if let Some(DeclNode::Methods(_)) = decl.surface() {
                needs.deps[index].push(outer);
                for slot in 0..tables.binder_count(outer, 0) {
                    needs.binders[index].insert(BinderRef {
                        decl: outer,
                        sig: 0,
                        slot,
                    });
                }
            }
        }
    }
    let Needs {
        mut binders,
        deps,
        bounds,
        ..
    } = needs;

    // Every set only grows, so iterating to a fixed point finds the least solution
    let mut changed = true;
    while changed {
        changed = false;
        for index in 0..binders.len() {
            let mut add = Vec::new();
            // What a declaration needs excludes its own binders
            for dep in &deps[index] {
                for binder in &binders[dep.index()] {
                    if binder.decl != *dep {
                        add.push(*binder);
                    }
                }
            }
            if index < count {
                for binder in &binders[index] {
                    if let Some(&node) = bounds.get(binder)
                        && binder.decl.index() != index
                    {
                        add.extend(binders[node].iter().copied());
                    }
                }
            }
            add.retain(|binder| binder.decl.index() != index && !binders[index].contains(binder));
            changed |= !add.is_empty();
            binders[index].extend(add);
        }
    }

    for (index, set) in binders.into_iter().take(count).enumerate() {
        let id = DeclId::from_index(index);
        // A signature's database declaration is lifted with its declaration
        let Some(decl) = tables.try_decl(id) else {
            continue;
        };
        // A typelib's declaration is lifted as it records
        if !decl.is_sourced() {
            continue;
        }
        // A quantified type is interpreted inside the group it is written in, not
        // lifted, but what its bounds name is needed by its enclosing declaration
        let mut lifted: Vec<_> = match decl.kind {
            DeclKind::Quantifier => Vec::new(),
            _ => set.into_iter().filter(|binder| binder.decl != id).collect(),
        };
        // BinderRef orders enclosing declarations first, then signature and slot;
        // these positions become the leading arguments of lifted declarations.
        lifted.sort_unstable_dyn();
        if matches!(decl.surface(), Some(DeclNode::Class(_))) {
            debug_assert!(decl.outer.is_none());
            debug_assert!(
                lifted.is_empty(),
                "a top-level class captures outer binders"
            );
        }
        debug_assert!(
            lifted
                .iter()
                .all(|binder| encloses(tables, binder.decl, binder.sig, id)),
            "{id:?} captures a binder of a declaration that does not enclose it"
        );
        tables.facts_mut(id).lifted.insert(id, lifted);
    }
}

/// Whether the signature `sig` of `outer` encloses `decl`
fn encloses(tables: &Tables<'_>, outer: DeclId, sig: usize, decl: DeclId) -> bool {
    let mut at = tables.decl(decl).outer;
    while let Some(found) = at {
        if found == (outer, sig) {
            return true;
        }
        at = tables.decl(found.0).outer;
    }
    false
}

struct Needs<'t, 'u> {
    tables: &'t Tables<'u>,
    /// The binders each declaration, and then each binder's bound, names directly,
    /// and then all it needs
    binders: Vec<FxHashSet<BinderRef>>,
    /// The declarations whose needs each declaration or bound shares
    deps: Vec<Vec<DeclId>>,
    /// Each bounded binder's entry in `binders` and `deps`
    bounds: FxHashMap<BinderRef, usize>,
    /// The signature whose channels function types in the site being walked take
    /// when they omit their own
    ambient: Option<(DeclId, usize)>,
    /// The written channels being walked in place of a function type's own
    expanding: Vec<(DeclId, usize, usize)>,
}

impl Needs<'_, '_> {
    fn name(&mut self, node: usize, head: &Ref) {
        let tables = self.tables;
        match tables.linked(head.link) {
            // A quantified type's binders are its own, reached by depth
            Some(&Referent::Binder(binder))
                if tables.decl(binder.decl).kind == DeclKind::Quantifier => {}
            Some(&Referent::Binder(binder)) => {
                self.binders[node].insert(binder);
            }
            Some(&Referent::Decl(named))
                if matches!(
                    tables.decl(named).kind,
                    DeclKind::Alias | DeclKind::OpaqueAlias
                ) =>
            {
                self.deps[node].push(named);
            }
            _ => {}
        }
    }

    fn ty(&mut self, node: usize, unit: UnitId, ty: &TypeExpr) {
        match ty {
            TypeExpr::Name(head) => {
                self.name(node, head);
            }
            TypeExpr::Const { .. } | TypeExpr::Error { .. } => {}
            TypeExpr::App { base, args, .. } => {
                self.ty(node, unit, base);
                for ty in args.iter().flat_map(TypeParam::tys) {
                    self.ty(node, unit, ty);
                }
            }
            TypeExpr::Schema { params, .. }
            | TypeExpr::Tuple { params, .. }
            | TypeExpr::Pack { params, .. } => self.params(node, unit, params),
            TypeExpr::Group { ty, .. } => self.ty(node, unit, ty),
            TypeExpr::Union { members, .. } => {
                for member in members {
                    self.ty(node, unit, member);
                }
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                self.params(node, unit, params);
                for ty in [input, output].into_iter().flatten() {
                    self.ty(node, unit, ty);
                }
                self.ty(node, unit, ret);
                let written = [input.is_some(), output.is_some()];
                let ambients = sig::func_channels(self.tables, self.ambient, written);
                for (index, ambient) in ambients.into_iter().enumerate() {
                    self.ambient(node, ambient, index);
                }
            }
            TypeExpr::Quantified { decl, func, .. } => {
                let outer = self.ambient.replace((*decl, 0));
                self.ty(node, unit, func);
                self.ambient = outer;
            }
        }
    }

    fn params(&mut self, node: usize, unit: UnitId, params: &[TypeParam]) {
        for ty in params.iter().flat_map(TypeParam::tys) {
            self.ty(node, unit, ty);
        }
    }

    fn ambient(&mut self, node: usize, ambient: Ambient, index: usize) {
        let quantifier = |decl| self.tables.decl(decl).kind == DeclKind::Quantifier;
        match ambient {
            // A quantified type's channels are its own binders, or are written in it
            Ambient::Implicit(BinderRef { decl, .. }) | Ambient::Of(decl, _)
                if quantifier(decl) => {}
            Ambient::Implicit(binder) => {
                self.binders[node].insert(binder);
            }
            Ambient::Of(owner, sig) => {
                let func = sig::function(self.tables, owner, sig);
                let Some(implicit) = [func.input, func.output][index] else {
                    return;
                };
                if self.expanding.contains(&(owner, sig, index)) {
                    return;
                }
                self.expanding.push((owner, sig, index));
                let site = self.tables.site(implicit);
                let outer = std::mem::replace(&mut self.ambient, site.ambient);
                self.ty(node, site.unit, &site.ty);
                self.ambient = outer;
                self.expanding.pop();
            }
            Ambient::Written | Ambient::Value => {}
        }
    }
}
