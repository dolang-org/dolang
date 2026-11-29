//! A lenient solver's unions on the actual side, which need only one member
//! that may fit

use super::*;

fn union(db: &Database, members: &[TypeId]) -> TypeId {
    db.intern(Type::Union(
        members.iter().copied().map(UnionMember::Type).collect(),
    ))
}

fn check_gradual(db: &Database, a: TypeId, b: TypeId) -> Outcome {
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    s.under(&GRADUAL);
    s.constrain(s.closed(a), s.closed(b), Provenance::default());
    s.solve().remove(0)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_union_fits_if_one_member_does() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let actual = union(&db, &[a, b]);
    let expected = union(&db, &[b, c]);
    db.seal();
    assert_eq!(check_gradual(&db, actual, expected).status, Status::Proven);
    assert_eq!(check(&db, actual, expected).status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_union_no_member_of_which_fits_reports_each() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let actual = union(&db, &[a, b]);
    db.seal();
    let lenient = check_gradual(&db, actual, c);
    let strict = check(&db, actual, c);
    assert_eq!(lenient.status, Status::Contradicted);
    assert_eq!(lenient.diagnostics.len(), strict.diagnostics.len());
    assert_eq!(lenient.diagnostics.len(), 2);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_member_fits_through_its_own_members() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let inner = union(&db, &[a, b]);
    let named = alias(&mut db, "U", inner);
    let actual = union(&db, &[c, named]);
    db.seal();
    assert_eq!(check_gradual(&db, actual, b).status, Status::Proven);
    assert_eq!(check(&db, actual, b).status, Status::Contradicted);
}

/// The lattice and narrowing rest on probes, which stay strict
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_probe_stays_strict() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let actual = union(&db, &[a, b]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.under(&GRADUAL);
    assert_eq!(s.holds(actual, b), Status::Contradicted);
}

/// Overloads are tried strictly first, and leniently only if that rejects
/// each, choosing the one it leaves possible
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_overload_a_union_partly_fits_is_chosen_if_none_fits_wholly() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let set = db.intern(Type::Overloaded {
        overloads: [function(&db, &[a], a), function(&db, &[b], b)]
            .into_iter()
            .collect(),
        implementation: None,
        function: None,
    });
    let argument = union(&db, &[a, c]);
    db.seal();
    for gradual in [false, true] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        if gradual {
            s.under(&GRADUAL);
        }
        let r = s.infer();
        let positional = [CallArgument::Positional(s.closed(argument))];
        let callee = s.closed(set);
        constrain_call(&mut s, callee, &positional, r, None);
        let outcome = s.solve().remove(0);
        if gradual {
            assert_ne!(outcome.status, Status::Contradicted, "{outcome:?}");
            let lower: Vec<Term> = s.bounds(variable_id(r)).lower().collect();
            assert_eq!(lower.len(), 1);
            assert!(s.same(lower[0], s.closed(a)).unwrap());
        } else {
            assert!(contradiction(&outcome, Contradiction::NoOverload));
        }
    }
}

/// A lenient retry that leaves several overloads possible doesn't choose, so
/// the strict rejections say why
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn overloads_a_union_partly_fits_alike_are_rejected() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let set = db.intern(Type::Overloaded {
        overloads: [function(&db, &[a], a), function(&db, &[b], b)]
            .into_iter()
            .collect(),
        implementation: None,
        function: None,
    });
    let argument = union(&db, &[a, b]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.under(&GRADUAL);
    let r = s.infer();
    let positional = [CallArgument::Positional(s.closed(argument))];
    let callee = s.closed(set);
    constrain_call(&mut s, callee, &positional, r, None);
    let outcome = s.solve().remove(0);
    assert!(contradiction(&outcome, Contradiction::NoOverload));
    assert_eq!(s.rejections(outcome.diagnostics[0].path[0]).len(), 2);
}
