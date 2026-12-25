//! Overloaded functions: one overload chosen by trials at a call

use super::*;

fn overloaded(db: &Database, overloads: &[TypeId]) -> TypeId {
    db.intern(Type::Overloaded {
        overloads: overloads.iter().copied().collect(),
        function: None,
    })
}

/// `?0` and `?1`, the first two variables of an environment
fn vars(db: &Database) -> (TypeId, TypeId) {
    (reference(db, 0, 0), reference(db, 0, 1))
}

fn lower(s: &Solver<'_>, variable: Term) -> Vec<Term> {
    s.bounds(variable_id(variable)).lower().collect()
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn no_overload_fitting_contradicts_and_keeps_each_rejection() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let overloads = [function(&db, &[a], a), function(&db, &[b], b)];
    let set = overloaded(&db, &overloads);
    let call = function(&db, &[c], reference(&db, 0, 0));
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let r = s.infer();
    let e = s.environment(s.empty_environment(), vec![r]);
    s.constrain(s.closed(set), s.view(call, e), Provenance::default());
    let outcome = s.solve().remove(0);
    assert!(contradiction(&outcome, Contradiction::NoOverload));
    let root = outcome.diagnostics[0].path[0];
    let rejections = s.rejections(root);
    assert_eq!(rejections.len(), 2);
    // Each keeps the overload it tried and why: `C` isn't its parameter's class
    for (rejection, (overload, parameter)) in rejections
        .iter()
        .zip([(overloads[0], a), (overloads[1], b)])
    {
        assert_eq!(rejection.overload, Some(overload));
        let [cause] = &rejection.contradictions[..] else {
            panic!("one contradiction: {:?}", rejection.contradictions);
        };
        assert_eq!(cause.contradiction, Contradiction::UnrelatedNominals);
        let leaf = cause.path.last().expect("a path");
        assert_eq!(leaf.sides, Some((Some(c), Some(parameter))));
        assert!(cause.path[1..].iter().all(|node| node.step.is_some()));
    }
    assert!(lower(&s, r).is_empty());
}

/// What a call's result is expected to be doesn't choose, but is related to
/// what's chosen
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn only_the_arguments_choose_an_overload() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let set = overloaded(&db, &[function(&db, &[a], c), function(&db, &[b], b)]);
    let call = function(&db, &[a], b);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.constrain(s.closed(set), s.closed(call), Provenance::default());
    let outcome = s.solve().remove(0);
    assert!(contradiction(&outcome, Contradiction::UnrelatedNominals));
    assert!(!has(
        &outcome,
        Issue::Contradiction(Contradiction::NoOverload)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rejected_overload_leaves_no_bounds() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let set = overloaded(&db, &[function(&db, &[b], b), function(&db, &[a], a)]);
    let (x, r) = vars(&db);
    let call = function(&db, &[x], r);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let (x, r) = (s.infer(), s.infer());
    let e = s.environment(s.empty_environment(), vec![x, r]);
    s.constrain(s.closed(a), x, Provenance::default());
    s.constrain(s.closed(set), s.view(call, e), Provenance::default());
    s.solve();
    let upper: Vec<Term> = s.bounds(variable_id(x)).upper().collect();
    assert_eq!(upper.len(), 1);
    assert!(s.same(upper[0], s.closed(a)).unwrap());
    assert_eq!(default_all(&mut s)[1].status, Status::Proven);
    assert!(s.same(s.closed(s.reify(r).unwrap()), s.closed(a)).unwrap());
}

/// An ambiguous call waits for what its caller later bounds its arguments by,
/// as a default does
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_ambiguity_waits_for_later_bounds() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let set = overloaded(&db, &[function(&db, &[a], a), function(&db, &[b], b)]);
    let (x, r) = vars(&db);
    let call = function(&db, &[x], r);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let (x, r) = (s.infer(), s.infer());
    let e = s.environment(s.empty_environment(), vec![x, r]);
    let root = s.constrain(s.closed(set), s.view(call, e), Provenance::default());
    let outcome = s.solve().remove(root.index());
    assert!(has(&outcome, Residual::Ambiguous.into()));
    assert_eq!(s.possible(outcome.diagnostics[0].path[0]), vec![0, 1]);
    s.constrain(s.closed(b), x, Provenance::default());
    assert!(!has(&s.solve()[root.index()], Residual::Ambiguous.into()));
    assert!(s.same(lower(&s, r)[0], s.closed(b)).unwrap());
    assert_eq!(default_all(&mut s)[root.index()].status, Status::Proven);
}

/// Anywhere but on the left of a function type, an overloaded function is a
/// `Func`, whatever its implementation's signature; what's below it is below
/// each of its overloads
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn elsewhere_an_overloaded_function_is_a_func() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let base = nominal(&mut db, "Base", vec![], vec![]);
    let func = nominal(&mut db, "Func", vec![], vec![base]);
    db.set_intrinsic(Intrinsic::Func, func);
    let (fa, fb) = (function(&db, &[a], a), function(&db, &[b], b));
    let set = overloaded(&db, &[fa, fb]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let outcomes = [
        s.constrain(s.closed(set), s.closed(base), Provenance::default()),
        s.constrain(s.closed(set), s.closed(a), Provenance::default()),
        s.constrain(s.closed(fa), s.closed(set), Provenance::default()),
        s.constrain(s.closed(set), s.closed(set), Provenance::default()),
    ];
    let solved = s.solve();
    let status = |index: usize| solved[outcomes[index].index()].status;
    assert_eq!(status(0), Status::Proven);
    assert_eq!(status(1), Status::Contradicted);
    assert_eq!(status(2), Status::Contradicted);
    assert_eq!(status(3), Status::Proven);
}

/// A quiet solver still reports `NoOverload` when every overload is rejected,
/// and panics if a caller reads its skipped rejections
#[test]
#[should_panic(expected = "rejections read from a quiet solver")]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn quiet_solver_panics_on_rejections() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let overloads = [function(&db, &[a], a), function(&db, &[b], b)];
    let set = overloaded(&db, &overloads);
    let call = function(&db, &[c], reference(&db, 0, 0));
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::quiet(&db, &gas);
    let r = s.infer();
    let e = s.environment(s.empty_environment(), vec![r]);
    s.constrain(s.closed(set), s.view(call, e), Provenance::default());
    let outcome = s.solve().remove(0);
    assert!(contradiction(&outcome, Contradiction::NoOverload));
    let root = outcome.diagnostics[0].path[0];
    let _ = s.rejections(root);
}

/// A quiet solver also panics if `case_rejections` is read
#[test]
#[should_panic(expected = "case rejections read from a quiet solver")]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn quiet_solver_panics_on_case_rejections() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    db.seal();
    let family = db.declarations().next().unwrap().0;
    let gas = Gas::default();
    let mut s = Solver::quiet(&db, &gas);
    let c = s.constrain(s.closed(a), s.closed(a), Provenance::default());
    let _ = s.case_rejections(s.obligation(c), family);
}
