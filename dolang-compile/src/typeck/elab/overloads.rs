//! Disjointness of a function's overloads.
//!
//! A call with known arguments must fit at most one overload of what it calls,
//! so each two overloads of a def or method must be told apart by what a call
//! passes: their parameters, as a family's cases are by their items (see
//! `solver/overlap.rs`). Results and channels tell none apart. Overloads that
//! aren't apart are reported where the later is declared.
//!
//! The body is checked under each overload, so overlapping ones aren't unsound.
//! They leave a call both accept without one overload to take its result, its
//! binders and a `do` argument's parameters from.
//!
//! The overloads are the function's type, not its implementation's signature,
//! so what the implementation annotates has no effect, but for a method's
//! receiver, which its overloads' receivers are bounded by (see
//! `specialize.rs`). Such an annotation is warned of.

use super::{
    DeclNode, Diag, InertAnnotation, OverlappingOverloads, Tables, UnitDiag, UnitId,
    sig::method_scope,
};
use crate::{
    diag::Span,
    typeck::{
        solver::{Gas, Hint, Solver},
        r#type::{Database, Kind, Literal, Scope, TypeId},
    },
};

pub(crate) fn overloads(db: &Database, tables: &Tables<'_>, diags: &mut Vec<UnitDiag>) {
    for id in tables.decl_ids() {
        let decl = tables.decl(id);
        // A typelib's overloads were checked when it was written
        let Some(node) = decl.surface() else {
            continue;
        };
        inert(tables, node, decl.unit, diags);
        let primary = decl.primary_sig();
        let named: Vec<(usize, Span)> = match node {
            DeclNode::Defs(defs) => (defs.iter().enumerate())
                .filter(|&(sig, def)| Some(sig) != primary && def.type_only)
                .map(|(sig, def)| (sig, def.name.span))
                .collect(),
            DeclNode::Methods(methods) => (methods.iter().enumerate())
                .filter(|&(sig, method)| Some(sig) != primary && method.overload)
                .map(|(sig, method)| (sig, method.name.span))
                .collect(),
            _ => continue,
        };
        if named.len() < 2 {
            continue;
        }
        let gas = Gas::default();
        let mut solver = Solver::new(db, &gas);
        let mut assumed = Vec::new();
        // An overload whose parameters aren't known is apart from none
        let unknown = db.unknown_of(Kind::Schema);
        let params: Vec<TypeId> = named
            .iter()
            .map(|&(sig, _)| {
                for binder in tables.group((id, sig)).into_iter().flatten() {
                    let key = (binder.decl, binder.sig);
                    let owner = tables.sig_decl(key).expect("every signature is declared");
                    if !assumed.contains(&owner) {
                        assumed.push(owner);
                        solver.assume_group(owner, tables.group_rigids(db, key));
                    }
                }
                let declared = tables.declared_signature(db, id, sig);
                declared.map_or(unknown, |function| function.params)
            })
            .collect();
        let name = decl.name.expect("a def or method is named");
        let name = tables.name(decl.unit, name);
        let key = |key: TypeId| match db.literal(key) {
            Some(&Literal::Sym(key)) => Some(db.symbol(key).to_owned()),
            _ => None,
        };
        for (first, second, hint) in solver.overload_overlaps(&params) {
            let hint = hint.and_then(|hint: Hint| Some((key(hint.key)?, hint.requires == first)));
            let diag = OverlappingOverloads {
                span: named[second].1,
                name: name.to_string(),
                first: named[first].1,
                hint,
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
    }
}

/// Warn of each annotation an overloaded def's or method's implementation
/// writes but for its receiver's
fn inert(tables: &Tables<'_>, node: &DeclNode, unit: UnitId, diags: &mut Vec<UnitDiag>) {
    let Some(sig) = node.overloaded_impl() else {
        return;
    };
    let receiver = match node {
        DeclNode::Methods(methods) => method_scope(&methods[sig]) != Scope::Static,
        _ => false,
    };
    let func = node.signature(sig);
    let params = (func.params.iter())
        .enumerate()
        .filter(|&(index, _)| !(receiver && index == 0))
        .filter_map(|(_, param)| param.annot);
    let ambient = [func.input, func.output, func.ret].into_iter().flatten();
    for site in params.chain(ambient) {
        let span = tables.site_ty(site).span();
        diags.push((unit, Diag::new(InertAnnotation { span })));
    }
}
