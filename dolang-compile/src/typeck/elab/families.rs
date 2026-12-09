//! Disjointness of a schema family's cases.
//!
//! A schema must fit at most one case of a family, so each two of its cases must
//! be told apart by what a value's own form shows (see `solver/overlap.rs`).
//! Cases that aren't are reported, as is a case no schema fits. What tells each
//! case of a sound family from the others is recorded in the family's
//! declaration, where matching a schema against the cases reads it.
//!
//! A family of a typelib is recorded the same way and never reported.

use super::{DeclNode, Diag, EmptyCase, OverlappingCases, Tables, UnadmittedCase, UnitDiag};
use crate::typeck::{
    solver::{Gas, Hint, Solver, Vacancy},
    r#type::{Database, Literal, TypeId},
};

pub(crate) fn families(db: &mut Database, tables: &Tables<'_>, diags: &mut Vec<UnitDiag>) {
    let mut found = Vec::new();
    for id in tables.decl_ids() {
        let decl = tables.decl(id);
        let DeclNode::Family(family) = &decl.node else {
            continue;
        };
        let gas = Gas::default();
        let solver = Solver::new(db, &gas);
        let overlaps = solver.overlaps(id);
        // Cases that aren't disjoint are told apart by their keys alone, which
        // leaves a schema that fits several undecided
        let sound = overlaps.overlapping.is_empty()
            && overlaps.empty.is_empty()
            && overlaps.unadmitted.is_empty();
        if sound {
            found.push((id, overlaps.discriminants));
        }
        if sound || tables.info(decl.unit).source.is_none() {
            continue;
        }
        let name = decl.name.expect("a family is named");
        let name = tables.name(decl.unit, name);
        let span = |case: usize| match &tables.decl(family.cases[case].quantifier).node {
            DeclNode::Quantifier(quantifier) => quantifier.span,
            _ => unreachable!("a case's binders are a quantifier's"),
        };
        let key = |key: TypeId| match db.literal(key) {
            Some(&Literal::Sym(key)) => Some(db.symbol(key).to_owned()),
            _ => None,
        };
        for &(case, restriction) in &overlaps.unadmitted {
            let diag = UnadmittedCase {
                span: span(case),
                family: name.to_string(),
                case: case + 1,
                restriction,
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
        for &(case, vacancy) in &overlaps.empty {
            let diag = EmptyCase {
                span: span(case),
                family: name.to_string(),
                case: case + 1,
                key: match vacancy {
                    Vacancy::Item(item) => item.and_then(key),
                    Vacancy::Endless => None,
                },
                endless: matches!(vacancy, Vacancy::Endless),
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
        for &(first, second, hint) in &overlaps.overlapping {
            let hint = hint
                .and_then(|hint: Hint| Some((key(hint.key)?, hint.requires + 1, hint.allows + 1)));
            let diag = OverlappingCases {
                span: span(second),
                family: name.to_string(),
                first: (first + 1, span(first)),
                second: second + 1,
                hint,
                inductive: overlaps.inductive,
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
    }
    // A typelib's families are told apart as it was written
    let written = (tables.facts.iter()).flat_map(|facts| facts.discriminants.iter().cloned());
    for (id, discriminants) in found.into_iter().chain(written) {
        db.discriminate(id, discriminants);
    }
}
