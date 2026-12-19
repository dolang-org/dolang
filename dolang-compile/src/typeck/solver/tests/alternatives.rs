use super::*;

fn union(db: &Database, members: &[TypeId]) -> TypeId {
    db.intern(Type::Union(
        members.iter().copied().map(UnionMember::Type).collect(),
    ))
}

/// `?0`, the first variable of an environment
fn var(db: &Database) -> TypeId {
    reference(db, 0, 0)
}

fn lower(s: &Solver<'_>, variable: Term) -> Vec<Term> {
    s.bounds(variable_id(variable)).lower().collect()
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rejected_member_leaves_the_one_to_infer_through() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let expected = union(&db, &[b, var(&db)]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(a), s.view(expected, e), Provenance::default());
    assert_eq!(s.solve()[0].status, Status::Unresolved);
    let lower = lower(&s, t);
    assert_eq!(lower.len(), 1);
    assert!(s.same(lower[0], s.closed(a)).unwrap());
    assert_eq!(default_all(&mut s)[0].status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn what_is_expected_of_a_result_does_not_reject_a_member() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let expected = union(&db, &[b, var(&db)]);
    db.seal();
    let gas = Gas::default();
    // Expected to be `B`, the variable is still the member `A` infers through,
    // and only the expectation is contradicted
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(a), s.view(expected, e), Provenance::default());
    let expectation = s.expect(t, s.closed(b), Provenance::default());
    let outcomes = s.solve();
    assert_eq!(outcomes[expectation.index()].status, Status::Contradicted);
    let found = lower(&s, t);
    assert_eq!(found.len(), 1);
    assert!(s.same(found[0], s.closed(a)).unwrap());
    // Found apart from what derives from the expectation, the variable is `A`
    let apart = s.derived(s.obligation(expectation));
    assert_eq!(s.reify_apart(t, &apart), Ok(a));
    // As any other constraint, it rejects the member, and so every member
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(a), s.view(expected, e), Provenance::default());
    s.constrain(t, s.closed(b), Provenance::default());
    assert_ne!(s.solve()[0].status, Status::Proven);
    assert!(lower(&s, t).is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn several_possible_members_are_ambiguous_and_leak_nothing() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let expected = union(&db, &[reference(&db, 0, 0), reference(&db, 0, 1)]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let (t, u) = (s.infer(), s.infer());
    let e = s.environment(s.empty_environment(), vec![t, u]);
    s.constrain(s.closed(a), s.view(expected, e), Provenance::default());
    let outcome = s.solve().remove(0);
    assert_eq!(outcome.status, Status::Unresolved);
    assert!(has(&outcome, Residual::Ambiguous.into()));
    for variable in [t, u] {
        let bounds = s.bounds(variable_id(variable));
        assert_eq!(bounds.lower().count() + bounds.upper().count(), 0);
    }
    // Nothing bounds either from below, so defaulting can't choose
    assert!(has(&default_all(&mut s)[0], Residual::Ambiguous.into()));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_member_proven_without_bounds_is_chosen_beside_possible_ones() {
    let mut db = Database::new();
    let parent = nominal(&mut db, "Parent", vec![], vec![]);
    let child = nominal(&mut db, "Child", vec![], vec![parent]);
    let expected = union(&db, &[parent, var(&db)]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(child), s.view(expected, e), Provenance::default());
    assert_eq!(s.solve()[0].status, Status::Proven);
    assert!(lower(&s, t).is_empty());
}

/// A choice waits for bounds that reject the other members, and doesn't depend
/// on the order constraints arrive in
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn growing_bounds_settle_an_ambiguity_in_any_order() {
    for later in [false, true] {
        let mut db = Database::new();
        let a = nominal(&mut db, "A", vec![], vec![]);
        let b = nominal(&mut db, "B", vec![], vec![]);
        let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
        let actual = apply(&db, boxed, &[var(&db)]);
        let boxed_a = apply(&db, boxed, &[a]);
        let boxed_b = apply(&db, boxed, &[b]);
        let expected = union(&db, &[boxed_a, boxed_b]);
        db.seal();
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let x = s.infer();
        let e = s.environment(s.empty_environment(), vec![x]);
        if !later {
            s.constrain(s.closed(a), x, Provenance::default());
        }
        let root = s.constrain(s.view(actual, e), s.closed(expected), Provenance::default());
        if later {
            assert!(has(&s.solve()[root.index()], Residual::Ambiguous.into()));
            s.constrain(s.closed(a), x, Provenance::default());
        }
        let outcome = s.solve().remove(root.index());
        assert!(!has(&outcome, Residual::Ambiguous.into()), "{later}");
        let upper: Vec<Term> = s.bounds(variable_id(x)).upper().collect();
        assert_eq!(upper.len(), 1);
        assert!(s.same(upper[0], s.closed(a)).unwrap());
        assert_eq!(default_all(&mut s)[root.index()].status, Status::Proven);
    }
}

/// A judgment with alternatives whose terms have since closed is judged by
/// probes, which add no bound: the member that holds is chosen, and where none
/// does, the judgment is what it would be had trials rejected each
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn alternatives_that_closed_are_probed() {
    for fits in [true, false] {
        let mut db = Database::new();
        let a = nominal(&mut db, "A", vec![], vec![]);
        let b = nominal(&mut db, "B", vec![], vec![]);
        let c = nominal(&mut db, "C", vec![], vec![]);
        let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
        let actual = apply(&db, boxed, &[var(&db)]);
        let boxed_a = apply(&db, boxed, &[a]);
        let boxed_b = apply(&db, boxed, &[b]);
        let expected = union(&db, &[boxed_a, boxed_b]);
        db.seal();
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let x = s.infer();
        let e = s.environment(s.empty_environment(), vec![x]);
        let root = s.constrain(s.view(actual, e), s.closed(expected), Provenance::default());
        assert!(has(&s.solve()[root.index()], Residual::Ambiguous.into()));
        let item = s.closed(if fits { a } else { c });
        s.constrain(item, x, Provenance::default());
        s.constrain(x, item, Provenance::default());
        let outcome = s.solve().remove(root.index());
        assert!(!has(&outcome, Residual::Ambiguous.into()), "{fits}");
        match fits {
            true => assert_eq!(outcome.status, Status::Proven),
            // A `Box[C]` may be split between two `Box` members
            false => assert_eq!(outcome.status, Status::Unresolved),
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_union_inside_a_chosen_member_is_judged_in_turn() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let actual = apply(&db, boxed, &[a]);
    let inner = union(&db, &[b, var(&db)]);
    let boxed_inner = apply(&db, boxed, &[inner]);
    let expected = union(&db, &[boxed_inner, c]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(actual), s.view(expected, e), Provenance::default());
    s.solve();
    let lower = lower(&s, t);
    assert_eq!(lower.len(), 1);
    assert!(s.same(lower[0], s.closed(a)).unwrap());
    assert_eq!(default_all(&mut s)[0].status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_function_infers_through_the_function_member() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![]);
    let func = nominal(&mut db, "Func", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Func, func);
    let actual = function(&db, &[var(&db)], a);
    let callback = function(&db, &[b], a);
    let expected = union(&db, &[callback, c]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let p = s.infer();
    let e = s.environment(s.empty_environment(), vec![p]);
    s.constrain(s.view(actual, e), s.closed(expected), Provenance::default());
    s.solve();
    let lower = lower(&s, p);
    assert_eq!(lower.len(), 1);
    assert!(s.same(lower[0], s.closed(b)).unwrap());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rejecting_every_member_contradicts_a_literal_or_class() {
    let mut db = Database::new();
    int(&mut db);
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let leaf = final_class(&mut db, "Leaf", vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let boxed_var = apply(&db, boxed, &[var(&db)]);
    let literals = union(&db, &[two, boxed_var]);
    let classes = union(&db, &[b, boxed_var]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(one), s.view(literals, e), Provenance::default());
    s.constrain(s.closed(a), s.view(classes, e), Provenance::default());
    s.constrain(s.closed(leaf), s.view(classes, e), Provenance::default());
    let outcomes = s.solve();
    assert!(contradiction(&outcomes[0], Contradiction::Outside));
    // An `A` of its own, or of a subclass inheriting only it, is no `Box`
    assert!(contradiction(&outcomes[1], Contradiction::Outside));
    assert!(contradiction(&outcomes[2], Contradiction::Outside));
    assert!(lower(&s, t).is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rejecting_a_sole_reached_member_contradicts_a_class() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let either = union(&db, &[int, str]);
    let mixed = apply(&db, boxed, &[either]);
    let sole = nominal(&mut db, "Sole", vec![], vec![mixed]);
    let boxed_var = apply(&db, boxed, &[var(&db)]);
    let one = union(&db, &[int, boxed_var]);
    let boxes = union(&db, &[apply(&db, boxed, &[int]), boxed_var]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(t, s.closed(str), Provenance::default());
    s.constrain(s.closed(sole), s.view(one, e), Provenance::default());
    s.constrain(s.closed(mixed), s.view(boxes, e), Provenance::default());
    let outcomes = s.solve();
    // No other member collects the `Sole`s that aren't `Box[Str]`s
    assert!(contradiction(&outcomes[1], Contradiction::Outside));
    // A `Box[Int | Str]` may be split between two `Box` members
    assert_eq!(outcomes[2].status, Status::Unresolved);
}

/// Exhausting the budget inside a trial is never a proof
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn exhaustion_in_a_trial_is_residual() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let expected = union(&db, &[b, var(&db)]);
    db.seal();
    let mut exhausted = false;
    for work in 0..200 {
        let gas = Gas::new(work);
        let mut s = Solver::new(&db, &gas);
        let t = s.infer();
        let e = s.environment(s.empty_environment(), vec![t]);
        s.constrain(s.closed(a), s.view(expected, e), Provenance::default());
        let outcome = default_all(&mut s).remove(0);
        // A probe that exhausts its share leaves a default untaken, so a short
        // budget can leave the judgment unresolved without a limit of its own
        assert_ne!(outcome.status, Status::Contradicted, "{work}");
        if has(&outcome, Residual::Exhausted.into()) {
            exhausted = true;
            assert_eq!(outcome.status, Status::Unresolved, "{work}");
        }
    }
    assert!(exhausted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_invariant_position_in_a_possible_member_locks_its_variable() {
    let mut db = Database::new();
    let marked = nominal(&mut db, "Marked", vec![binder(Variance::Invariant)], vec![]);
    let str_class = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str_class);
    // As a term gives it, so a default may decay it
    let value = db.intern(Type::Fresh(Literal::Str("a".into())));
    let marked_str = apply(&db, marked, &[str_class]);
    let expected = union(&db, &[var(&db), apply(&db, marked, &[var(&db)])]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(value), s.view(expected, e), Provenance::default());
    s.constrain(
        s.closed(marked_str),
        s.view(expected, e),
        Provenance::default(),
    );
    let outcomes = s.solve();
    assert!(has(&outcomes[1], Residual::Ambiguous.into()));
    // `"a"` would rule out `Marked[?0]` for `Marked[Str]`, so `?0` decays
    let locked = s.locked(&[], false).unwrap();
    assert!(locked.contains(&variable_id(t)));
    assert_eq!(s.default_with(variable_id(t), true), Ok(str_class));
    assert!(
        s.solve()
            .iter()
            .all(|outcome| outcome.status == Status::Proven)
    );
}

/// Each member of a union that's below a union with a member to infer through
/// chooses its own, and every choice bounds the same variable. Choosing among
/// them takes work in proportion to their number.
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn choices_that_bound_one_variable_take_linear_work() {
    let mut db = Database::new();
    int(&mut db);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let expected = union(&db, &[var(&db), apply(&db, boxed, &[var(&db)])]);
    // Literals as terms give them, which aren't related as a run
    let literals: Vec<TypeId> = (0..64).map(|n| fresh(&db, n)).collect();
    let (narrow, wide) = (union(&db, &literals[..32]), union(&db, &literals));
    db.seal();
    let work = |actual: TypeId, members: usize| {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let t = s.infer();
        let e = s.environment(s.empty_environment(), vec![t]);
        s.constrain(s.closed(actual), s.view(expected, e), Provenance::default());
        // Trials choose before a default can be found
        s.solve();
        assert_eq!(lower(&s, t).len(), members);
        let outcome = default_all(&mut s).remove(0);
        assert_eq!(outcome.status, Status::Proven);
        gas.used()
    };
    let (narrow, wide) = (work(narrow, 32), work(wide, 64));
    assert!(wide < narrow * 5 / 2, "{narrow} for 32, {wide} for 64");
}

/// A union of literals of one class below a union with a member to infer
/// through chooses once for them all: the variable takes the union as one
/// bound, whatever its width
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_run_of_literals_chooses_a_member_once() {
    let mut db = Database::new();
    int(&mut db);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let expected = union(&db, &[var(&db), apply(&db, boxed, &[var(&db)])]);
    let literals: Vec<TypeId> = (0..64).map(|n| literal(&db, n)).collect();
    let run = union(&db, &literals);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(run), s.view(expected, e), Provenance::default());
    s.solve();
    assert_eq!(lower(&s, t), [s.closed(run)]);
    assert_eq!(gas.counts().trials, 2);
    let outcome = default_all(&mut s).remove(0);
    assert_eq!(outcome.status, Status::Proven);
    assert_eq!(s.reify(t), Ok(run));
}

/// The literals a union lists are below it, so only the rest of a run are
/// below its other members
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_run_leaves_a_variable_the_literals_a_union_does_not_list() {
    let mut db = Database::new();
    int(&mut db);
    let [one, two, three] = [1, 2, 3].map(|n| literal(&db, n));
    let run = union(&db, &[one, two, three]);
    let expected = union(&db, &[one, var(&db)]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let e = s.environment(s.empty_environment(), vec![t]);
    s.constrain(s.closed(run), s.view(expected, e), Provenance::default());
    s.solve();
    assert_eq!(lower(&s, t), [s.closed(union(&db, &[two, three]))]);
    assert_eq!(gas.counts().trials, 0);
}

/// A closed member that isn't a literal takes every literal of a run or none
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_run_is_below_closed_members_as_one_of_its_literals_is() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str_class = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str_class);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let boxed_str = apply(&db, boxed, &[str_class]);
    let [one, two, three, four] = [1, 2, 3, 4].map(|n| literal(&db, n));
    let run = union(&db, &[one, two]);
    db.seal();
    let fits = |actual, expected| check(&db, actual, expected).status;
    assert_eq!(fits(run, int), Status::Proven);
    assert_eq!(fits(run, str_class), Status::Contradicted);
    assert_eq!(fits(run, union(&db, &[one, two, three])), Status::Proven);
    assert_eq!(fits(run, union(&db, &[str_class, int])), Status::Proven);
    assert_eq!(fits(run, union(&db, &[one, int])), Status::Proven);
    assert_eq!(fits(run, union(&db, &[one, three])), Status::Contradicted);
    assert_eq!(
        fits(run, union(&db, &[one, str_class, boxed_str])),
        Status::Contradicted
    );
    // Beside members that aren't literals of its class, a run is still one
    let mixed = union(&db, &[one, str_class, four]);
    assert_eq!(
        fits(mixed, union(&db, &[one, four, str_class])),
        Status::Proven
    );
    assert_eq!(
        fits(mixed, union(&db, &[one, str_class])),
        Status::Contradicted
    );
}

/// Variables could each take some of a run's literals, by their bounds, so two
/// of them leave it undecided rather than contradicted
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_run_two_variables_reject_is_residual() {
    let mut db = Database::new();
    int(&mut db);
    let [one, two] = [1, 2].map(|n| literal(&db, n));
    let run = union(&db, &[one, two]);
    let expected = union(&db, &[reference(&db, 0, 0), reference(&db, 0, 1)]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let (t, u) = (s.infer(), s.infer());
    let e = s.environment(s.empty_environment(), vec![t, u]);
    s.constrain(s.closed(run), s.view(expected, e), Provenance::default());
    // Each variable takes one of the literals, and neither both
    s.constrain(t, s.closed(one), Provenance::default());
    s.constrain(u, s.closed(two), Provenance::default());
    let outcome = s.solve().remove(0);
    assert_eq!(outcome.status, Status::Unresolved);
}
