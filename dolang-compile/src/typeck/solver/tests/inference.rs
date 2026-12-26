use super::*;

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn inheritance_with_an_inference_argument_produces_bounds() {
    let mut db = Database::new();
    let r = reference(&db, 0, 0);
    let one = literal(&db, 1);
    let parent = nominal(&mut db, "Parent", vec![binder(Variance::Covariant)], vec![]);
    let supertype = apply(&db, parent, &[r]);
    let child = nominal(
        &mut db,
        "Child",
        vec![binder(Variance::Covariant)],
        vec![supertype],
    );
    let actual = apply(&db, child, &[r]);
    let expected = apply(&db, parent, &[one]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let variable = s.infer();
    let Term::Infer(id) = variable else {
        unreachable!()
    };
    let e = s.intern_environment(s.empty_environment(), vec![variable]);
    s.constrain(s.view(actual, e), s.closed(expected), Provenance::default());
    assert_eq!(s.solve()[0].status, Status::Unresolved);
    assert_eq!(s.bounds(id).upper().count(), 1);
    let upper = s.bounds(id).upper().next().unwrap();
    assert!(s.same(upper, s.closed(one)).unwrap());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn inference_chains_conflicts_duplicates_and_insertion_order() {
    for reverse in [false, true] {
        let mut db = Database::new();
        let one = literal(&db, 1);
        let two = literal(&db, 2);
        db.seal();
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let a = s.infer();
        let b = s.infer();
        let c = s.infer();
        let mut constraints = vec![(s.closed(one), a), (a, b), (b, c), (c, s.closed(two))];
        if reverse {
            constraints.reverse();
        }
        for &(a, b) in &constraints {
            s.constrain(a, b, Provenance::default());
        }
        for &(a, b) in &constraints {
            s.constrain(a, b, Provenance::default());
        }
        let results = s.solve();
        assert!(results.iter().all(|r| r.status == Status::Contradicted));
        assert_eq!(
            (0..s.obligation_count())
                .map(|id| s.relation(ObligationId::new(id)))
                .collect::<FxHashSet<_>>()
                .len(),
            s.obligation_count(),
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn multiple_bounds_and_variable_cycles_stabilize() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let a = s.infer();
    let b = s.infer();
    for (a, b) in [
        (s.closed(one), a),
        (s.closed(two), a),
        (a, b),
        (b, a),
        (b, s.closed(db.top())),
    ] {
        s.constrain(a, b, Provenance::default());
    }
    let results = s.solve();
    assert_eq!(results[4].status, Status::Proven);
    assert!(results[..4].iter().all(|r| r.status == Status::Unresolved));
    let Term::Infer(a) = a else { unreachable!() };
    let Term::Infer(b) = b else { unreachable!() };
    assert_eq!(
        s.bounds(a).lower().collect::<FxHashSet<_>>(),
        FxHashSet::from_iter([s.closed(one), s.closed(two), Term::Infer(b)])
    );
    assert_eq!(
        s.bounds(b).lower().collect::<FxHashSet<_>>(),
        FxHashSet::from_iter([s.closed(one), s.closed(two), Term::Infer(a)])
    );
    assert!(!s.gas.is_exhausted());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn new_constraints_after_quiescence_propagate() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let a = s.infer();
    s.constrain(s.closed(one), a, Provenance::default());
    assert_eq!(s.solve()[0].status, Status::Unresolved);
    s.constrain(a, s.closed(two), Provenance::default());
    assert!(s.solve().iter().all(|r| r.status == Status::Contradicted));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unrelated_classes_meet_only_through_an_intersection() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    db.seal();
    for gradual in [true, false] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        if gradual {
            s.under(&GRADUAL);
        }
        let Term::Infer(id) = s.infer() else {
            unreachable!()
        };
        s.constrain(Term::Infer(id), s.closed(a), Provenance::default());
        s.constrain(Term::Infer(id), s.closed(b), Provenance::default());
        s.solve();
        // A subclass of both is in each, so their meet isn't `Never`
        let met = s.default_upper(id);
        match gradual {
            true => assert_eq!(met, Ok(db.unknown())),
            false => assert!(met.is_err(), "{met:?}"),
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unions_meet_member_by_member() {
    let mut db = Database::new();
    let a = disjoint_class(&mut db, "A");
    let b = disjoint_class(&mut db, "B");
    let c = disjoint_class(&mut db, "C");
    let d = disjoint_class(&mut db, "D");
    db.seal();
    let union = |types: &[TypeId]| {
        db.intern(Type::Union(
            types.iter().copied().map(UnionMember::Type).collect(),
        ))
    };
    let cases = [
        (vec![union(&[a, b]), union(&[a, c])], a),
        (vec![union(&[a, b]), c], db.bottom()),
        (vec![union(&[a, b, c]), union(&[b, c, d])], union(&[b, c])),
        (vec![union(&[a, b]), union(&[b, c]), union(&[a, b, d])], b),
    ];
    for gradual in [true, false] {
        for (upper, met) in &cases {
            let gas = Gas::default();
            let mut s = Solver::new(&db, &gas);
            if gradual {
                s.under(&GRADUAL);
            }
            let var = s.infer();
            for &bound in upper {
                s.constrain(var, s.closed(bound), Provenance::default());
            }
            s.solve();
            assert_eq!(s.default_upper(variable_id(var)), Ok(*met), "{upper:?}");
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unions_need_an_intersection_only_where_members_do() {
    let mut db = Database::new();
    // `A` and `M` share the values of a subclass of both
    let a = disjoint_class(&mut db, "A");
    let b = disjoint_class(&mut db, "B");
    let m = nominal(&mut db, "M", vec![], vec![]);
    db.seal();
    let ab = db.intern(Type::Union(
        vec![UnionMember::Type(a), UnionMember::Type(b)].into(),
    ));
    for gradual in [true, false] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        if gradual {
            s.under(&GRADUAL);
        }
        let var = s.infer();
        s.constrain(var, s.closed(ab), Provenance::default());
        s.constrain(var, s.closed(m), Provenance::default());
        s.solve();
        let met = s.default_upper(variable_id(var));
        match gradual {
            true => assert_eq!(met, Ok(db.unknown())),
            false => assert!(met.is_err(), "{met:?}"),
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn bare_variables_default_to_the_meet_of_their_upper_bounds() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![a]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let id = |term| match term {
        Term::Infer(id) => id,
        _ => unreachable!(),
    };
    let met = s.infer();
    s.constrain(met, s.closed(a), Provenance::default());
    s.constrain(met, s.closed(b), Provenance::default());
    let never = s.infer();
    s.constrain(never, s.closed(db.bottom()), Provenance::default());
    let lower = s.infer();
    s.constrain(s.closed(b), lower, Provenance::default());
    s.constrain(lower, s.closed(a), Provenance::default());
    let unbounded = s.infer();
    s.solve();
    assert_eq!(s.default_upper(id(met)), Ok(b));
    assert_eq!(s.default_upper(id(never)), Ok(db.bottom()));
    assert!(s.default_upper(id(lower)).is_err());
    assert!(s.default_upper(id(unbounded)).is_err());
    // The defaulted variables' bounds hold; the one with a lower bound waits
    assert!(s.solve()[..3].iter().all(|r| r.status == Status::Proven));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_variable_below_only_bare_ones_is_bare_too() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    // `below <: above <: A`: nothing bounds either from below
    let below = s.infer();
    let above = s.infer();
    s.constrain(below, above, Provenance::default());
    s.constrain(above, s.closed(a), Provenance::default());
    s.solve();
    // `below`'s upper bound waits on `above`'s default
    assert!(s.default_upper(variable_id(below)).is_err());
    assert_eq!(s.default_upper(variable_id(above)), Ok(a));
    s.solve();
    assert_eq!(s.default_upper(variable_id(below)), Ok(a));
    assert!(s.solve().iter().all(|r| r.status == Status::Proven));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_chain_of_bare_variables_defaults_from_its_top() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![a]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    // `low <: middle <: high <: A`: nothing bounds any of them from below
    let chain = [s.infer(), s.infer(), s.infer()];
    s.constrain(chain[0], chain[1], Provenance::default());
    s.constrain(chain[1], chain[2], Provenance::default());
    s.constrain(chain[2], s.closed(a), Provenance::default());
    // `B <: bottom <: above <: top <: A`: the lowest has a lower bound
    let grounded = [s.infer(), s.infer(), s.infer()];
    s.constrain(s.closed(b), grounded[0], Provenance::default());
    s.constrain(grounded[0], grounded[1], Provenance::default());
    s.constrain(grounded[1], grounded[2], Provenance::default());
    s.constrain(grounded[2], s.closed(a), Provenance::default());
    s.solve();
    for term in grounded {
        assert!(!s.ungrounded(variable_id(term)));
        assert!(s.default_upper(variable_id(term)).is_err());
    }
    // Each waits on the default of the one above it
    for term in chain.into_iter().rev() {
        assert!(s.ungrounded(variable_id(term)));
        assert_eq!(s.default_upper(variable_id(term)), Ok(a));
        s.solve();
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn bare_schema_variables_default_to_ordered_upper_bounds() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    // {*A}, {A} below it, and the unrelated {*B}
    let repeated = items(&db, vec![positional(Multiplicity::Repeated, a)]);
    let single = items(&db, vec![positional(Multiplicity::Required, a)]);
    let other = items(&db, vec![positional(Multiplicity::Repeated, b)]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let fresh = |s: &mut Solver<'_>, upper: &[TypeId]| {
        let var = s.infer_kind(Kind::Schema, Rest::All);
        for &ty in upper {
            s.constrain(var, s.closed(ty), Provenance::default());
        }
        variable_id(var)
    };
    let bound = fresh(&mut s, &[repeated]);
    let ordered = fresh(&mut s, &[repeated, single]);
    let unordered = fresh(&mut s, &[repeated, other]);
    s.solve();
    assert_eq!(s.default_upper(bound), Ok(repeated));
    assert_eq!(s.default_upper(ordered), Ok(single));
    assert!(s.default_upper(unordered).is_err());
    assert!(s.solve()[..3].iter().all(|r| r.status == Status::Proven));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn multiple_upper_bounds_are_checked_separately() {
    let mut db = Database::new();
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let c = nominal(&mut db, "C", vec![], vec![a, b]);
    let d = nominal(&mut db, "D", vec![], vec![]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let variable = s.infer();
    s.constrain(s.closed(c), variable, Provenance::default());
    s.constrain(variable, s.closed(a), Provenance::default());
    s.constrain(variable, s.closed(b), Provenance::default());
    assert!(s.solve().iter().all(|r| r.status == Status::Unresolved));
    let Term::Infer(id) = variable else {
        unreachable!()
    };
    assert_eq!(s.bounds(id).upper().count(), 2);
    s.constrain(variable, s.closed(d), Provenance::default());
    let results = s.solve();
    assert_eq!(results[0].status, Status::Contradicted);
    assert_eq!(results[1].status, Status::Unresolved);
    assert_eq!(results[2].status, Status::Unresolved);
    assert_eq!(results[3].status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn recursive_inference_bounds_are_not_solutions() {
    let mut db = Database::new();
    let r = reference(&db, 0, 0);
    let constructor = nominal(
        &mut db,
        "Container",
        vec![binder(Variance::Covariant)],
        vec![],
    );
    let recursive = apply(&db, constructor, &[r]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let variable = s.infer();
    let env = s.intern_environment(s.empty_environment(), vec![variable]);
    s.constrain(variable, s.view(recursive, env), Provenance::default());
    s.constrain(s.view(recursive, env), variable, Provenance::default());
    assert!(s.solve().iter().all(|r| r.status == Status::Unresolved));
    assert!(!s.gas.is_exhausted());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn exact_assignments_propagate_in_both_orders_and_through_cycles() {
    for reverse in [false, true] {
        let mut db = Database::new();
        let int = nominal(&mut db, "Int", vec![], vec![]);
        db.seal();
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let a = s.infer();
        let b = s.infer();
        let c = s.infer();
        let mut pairs = vec![
            (s.closed(int), a),
            (a, b),
            (b, a),
            (b, c),
            (c, s.closed(int)),
        ];
        if reverse {
            pairs.reverse();
        }
        for (a, b) in pairs {
            s.constrain(a, b, Provenance::default());
        }
        assert!(s.solve().iter().all(|o| o.status == Status::Proven));
        for v in [a, b, c] {
            assert_eq!(s.solution(variable_id(v)), Some(int));
        }
        assert_eq!(s.unresolved().count(), 0);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn forced_union_checks_all_uppers_and_preserves_one_sided_bounds() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    let union = db.intern(Type::Union(
        vec![UnionMember::Type(one), UnionMember::Type(two)].into(),
    ));
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let unused = s.infer();
    s.constrain(s.closed(one), v, Provenance::default());
    s.constrain(s.closed(two), v, Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Unresolved));
    assert_eq!(
        s.unresolved().collect::<Vec<_>>(),
        vec![variable_id(v), variable_id(unused)]
    );
    s.constrain(v, s.closed(union), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert_eq!(s.solution(variable_id(v)), Some(union));
    let work = s.gas.used();
    s.solve();
    assert_eq!(s.gas.used(), work);
    s.constrain(v, s.closed(one), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Contradicted));
    assert_eq!(s.solution(variable_id(v)), Some(union));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn assignments_wake_nested_applications_functions_and_channels() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let r = reference(&db, 0, 0);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Covariant)], vec![]);
    let open_array = apply(&db, array, &[r]);
    let closed_array = apply(&db, array, &[one]);
    let open = db.intern(Type::Function(Function {
        params: schema(&db, &[open_array]),
        result: open_array,
        input: Some(r),
        output: Some(open_array),
        diverges: false,
    }));
    let closed = db.intern(Type::Function(Function {
        params: schema(&db, &[closed_array]),
        result: closed_array,
        input: Some(one),
        output: Some(closed_array),
        diverges: false,
    }));
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let env = s.environment(s.empty_environment(), vec![v]);
    s.constrain(s.view(open, env), s.closed(closed), Provenance::default());
    // Function variance already forces the argument; channel equality must wake too.
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert_eq!(s.reify(s.view(open, env)), Ok(closed));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_traced_unsolved_side_shows_the_bound_it_goes_on_through() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    s.constrain(v, s.closed(two), Provenance::default());
    s.constrain(s.closed(one), v, Provenance::default());
    let outcomes = s.solve();
    let mut shown = Vec::new();
    for outcome in outcomes.iter().filter(|o| o.status == Status::Contradicted) {
        for contradicted in s.explain(outcome).iter() {
            let [root, propagated, ..] = &contradicted.path[..] else {
                panic!("a path through the variable: {:?}", contradicted.path);
            };
            assert_eq!(propagated.step, Some(Step::BoundPropagation));
            // The variable's side doesn't reify, and shows the bound its
            // partner imposed
            let (actual, expected) = root.sides.expect("a subtype");
            shown.push(match root.bounds {
                (Some(lower), None) => (actual.is_none(), lower, expected),
                (None, Some(upper)) => (expected.is_none(), upper, actual),
                bounds => panic!("one side's bound: {bounds:?}"),
            });
        }
    }
    assert!(!shown.is_empty());
    for (unsolved, bound, other) in shown {
        assert!(unsolved);
        assert!(
            (bound, other) == (one, Some(two)) || (bound, other) == (two, Some(one)),
            "{bound:?} against {other:?}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_assignment_links_its_sources_to_what_it_wakes_through_a_hub() {
    let mut db = Database::new();
    let literals: Vec<TypeId> = (0..16).map(|value| literal(&db, value)).collect();
    let union = db.intern(Type::Union(
        literals.iter().copied().map(UnionMember::Type).collect(),
    ));
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    for &ty in &literals {
        s.constrain(s.closed(ty), v, Provenance::default());
    }
    s.constrain(v, s.closed(union), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    // Each bound's obligation is woken by the assignment its bound supports,
    // which links each once, into the hub or out of it
    let hub = |id: ObligationId| matches!(s.relation(id), Relation::Assigned(_));
    let mut edges = 0;
    for id in (0..s.obligation_count()).map(ObligationId::new) {
        for dependency in s.dependencies(id) {
            if dependency.step == Step::Assignment {
                assert!(hub(id) != hub(dependency.obligation));
                edges += 1;
            }
        }
    }
    assert!(edges > literals.len() && edges <= 2 * (literals.len() + 1));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn resolution_contradictions_retain_all_roots_and_assignment_paths() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    let r = reference(&db, 0, 0);
    let union = db.intern(Type::Union(
        vec![UnionMember::Type(one), UnionMember::Type(two)].into(),
    ));
    let open = function(&db, &[], r);
    let expected = function(&db, &[], one);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let env = s.environment(s.empty_environment(), vec![v]);
    s.constrain(s.closed(union), v, Provenance::default());
    s.constrain(v, s.closed(union), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    s.constrain(s.view(open, env), s.closed(expected), Provenance::default());
    let outcomes = s.solve();
    assert!(outcomes.iter().all(|o| o.status == Status::Contradicted));
    assert!((0..s.obligation_count()).any(|id| {
        s.dependencies(ObligationId::new(id))
            .iter()
            .any(|d| d.step == Step::Assignment)
    }));
    assert!(outcomes.iter().all(|o| {
        o.diagnostics
            .iter()
            .any(|d| matches!(d.issue, Issue::Contradiction(_)))
    }));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn reification_keeps_replacement_scopes_and_local_binders() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let local = reference(&db, 0, 0);
    let free = reference(&db, 1, 0);
    let open = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[local], free),
    );
    let closed = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[local], one),
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let inner = s.environment(s.empty_environment(), vec![v]);
    let outer = s.environment(s.empty_environment(), vec![s.view(local, inner)]);
    assert_eq!(s.reify(s.view(open, outer)), Err(Residual::Inference));
    s.constrain(s.closed(one), v, Provenance::default());
    s.constrain(v, s.closed(one), Provenance::default());
    s.solve();
    assert_eq!(s.reify(s.view(open, outer)), Ok(closed));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn upper_only_and_unanchored_variable_cycles_stay_unsolved() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let a = s.infer();
    let b = s.infer();
    let c = s.infer();
    for (a, b) in [(a, b), (b, a), (c, s.closed(one))] {
        s.constrain(a, b, Provenance::default());
    }
    assert!(s.solve().iter().all(|o| o.status == Status::Unresolved));
    assert_eq!(s.unresolved().count(), 3);
    let work = s.gas.used();
    s.solve();
    assert_eq!(s.gas.used(), work);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn direct_and_indirect_recursive_candidates_are_explicit_residuals() {
    for indirect in [false, true] {
        let mut db = Database::new();
        let r = reference(&db, 0, 0);
        let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
        let open = apply(&db, array, &[r]);
        db.seal();
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let a = s.infer();
        let b = if indirect { s.infer() } else { a };
        let env = s.environment(s.empty_environment(), vec![b]);
        let recursive = s.view(open, env);
        for (left, right) in [(a, recursive), (recursive, a)] {
            s.constrain(left, right, Provenance::default());
        }
        if indirect {
            s.constrain(a, b, Provenance::default());
            s.constrain(b, a, Provenance::default());
        }
        let outcomes = s.solve();
        assert!(outcomes.iter().all(|o| o.status == Status::Unresolved));
        assert!(outcomes.iter().any(|o| has(o, Residual::Cycle.into())));
        assert_eq!(s.solution(variable_id(a)), None);
        assert_eq!(s.solution(variable_id(b)), None);
        assert!(!s.gas.is_exhausted());
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_recursive_candidate_is_found_through_a_longer_cycle_of_variables() {
    // `Array[c]` is both bounds of `a`. With `around`, `c` is the same as `a`
    // through `b`; without, `a` is only below `c`, which `Value` could be.
    for around in [false, true] {
        let mut db = Database::new();
        let r = reference(&db, 0, 0);
        let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
        let open = apply(&db, array, &[r]);
        db.seal();
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let (a, b, c) = (s.infer(), s.infer(), s.infer());
        let env = s.environment(s.empty_environment(), vec![c]);
        let recursive = s.view(open, env);
        let mut related = vec![(a, recursive), (recursive, a)];
        match around {
            true => related.extend([(a, b), (b, c), (c, a)]),
            false => related.push((a, c)),
        }
        for (left, right) in related {
            s.constrain(left, right, Provenance::default());
        }
        let outcomes = s.solve();
        assert!(outcomes.iter().all(|o| o.status == Status::Unresolved));
        let labeled = outcomes.iter().any(|o| has(o, Residual::Cycle.into()));
        assert_eq!(labeled, around);
        assert_eq!(s.unresolved().count(), 3);
        assert!(!s.gas.is_exhausted());
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_chain_of_variables_keeps_its_bounds_between_neighbours() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    db.seal();
    let work = |length: usize| {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let (one, top) = (s.closed(one), s.closed(db.top()));
        let chain: Vec<Term> = (0..length).map(|_| s.infer()).collect();
        for pair in chain.windows(2) {
            s.constrain(pair[0], pair[1], Provenance::default());
        }
        s.constrain(one, chain[0], Provenance::default());
        s.constrain(chain[length - 1], top, Provenance::default());
        s.solve();
        assert!(!s.gas.is_exhausted());
        // Each has what's below and above the chain, and of the variables
        // only its neighbours
        for (index, &variable) in chain.iter().enumerate() {
            let bounds = s.bounds(variable_id(variable));
            let below = index.checked_sub(1).map(|index| chain[index]);
            let above = chain.get(index + 1).copied();
            assert_eq!(
                bounds.lower().collect::<FxHashSet<_>>(),
                FxHashSet::from_iter(below.into_iter().chain([one]))
            );
            assert_eq!(
                bounds.upper().collect::<FxHashSet<_>>(),
                FxHashSet::from_iter(above.into_iter().chain([top]))
            );
        }
        s.gas.used()
    };
    assert!(work(64) < 3 * work(32));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn bounds_meet_across_a_chain_of_variables_however_it_was_built() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    db.seal();
    let contradicted = |outcomes: Vec<Outcome>| {
        let mut outcomes = outcomes.iter();
        outcomes.any(|outcome| outcome.status == Status::Contradicted)
    };
    for reversed in [false, true] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let (one, two) = (s.closed(one), s.closed(two));
        let (a, b, c) = (s.infer(), s.infer(), s.infer());
        let mut related = vec![(one, a), (a, b), (b, c), (c, two)];
        if reversed {
            related.reverse();
        }
        for (left, right) in related {
            s.constrain(left, right, Provenance::default());
        }
        assert!(contradicted(s.solve()));
    }
    // The one between is solved before anything is below or above the others
    for lower in [false, true] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let (one, two) = (s.closed(one), s.closed(two));
        let (a, b, c) = (s.infer(), s.infer(), s.infer());
        for (left, right) in [(a, b), (b, c)] {
            s.constrain(left, right, Provenance::default());
        }
        assert!(!contradicted(s.solve()));
        for (left, right) in [(one, b), (b, one)] {
            s.constrain(left, right, Provenance::default());
        }
        assert!(!contradicted(s.solve()));
        let solution = s.solution(variable_id(b));
        assert_eq!(solution.map(|ty| s.closed(ty)), Some(one));
        match lower {
            true => s.constrain(two, a, Provenance::default()),
            false => s.constrain(c, two, Provenance::default()),
        };
        assert!(contradicted(s.solve()));
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unsupported_upper_bounds_block_commitment_without_becoming_proofs() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let two = literal(&db, 2);
    let function = function(&db, &[], one);
    // A keyed item's key isn't a positional item's type, so the expansion stays
    let keyed = items(&db, vec![keyed(Multiplicity::Required, one, two)]);
    let expanded = db.intern(Type::Union(vec![UnionMember::Expand(keyed)].into()));
    let alternatives = db.intern(Type::Union(
        vec![UnionMember::Type(two), UnionMember::Type(function)].into(),
    ));
    db.seal();
    for upper in [expanded, alternatives] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let v = s.infer();
        for (a, b) in [(s.closed(one), v), (v, s.closed(one)), (v, s.closed(upper))] {
            s.constrain(a, b, Provenance::default());
        }
        assert!(s.solve().iter().all(|o| o.status == Status::Unresolved));
        assert_eq!(s.solution(variable_id(v)), None);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn bounds_keep_context_and_sources_after_assignment_and_duplicate_roots() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let r = reference(&db, 0, 0);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
    let open = apply(&db, array, &[r]);
    let closed = apply(&db, array, &[one]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let a = s.infer();
    let b = s.infer();
    let env = s.environment(s.empty_environment(), vec![a]);
    let contextual = s.view(open, env);
    s.constrain(contextual, b, Provenance::default());
    s.constrain(b, s.closed(closed), Provenance::default());
    s.constrain(s.closed(one), a, Provenance::default());
    s.constrain(a, s.closed(one), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert!(
        s.bounds(variable_id(b))
            .lower()
            .any(|term| term == contextual)
    );
    assert_eq!(s.reify(contextual), Ok(closed));
    let work = s.gas.used();
    s.constrain(contextual, b, Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert_eq!(s.gas.used(), work);
    s.constrain(b, s.closed(db.top()), Provenance::default());
    s.solve();
    assert!(
        s.bounds(variable_id(b))
            .upper()
            .any(|term| term == s.closed(db.top()))
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn reification_preserves_binder_bounds_defaults_and_declaration_recursion() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    let local = reference(&db, 0, 0);
    let free = reference(&db, 1, 0);
    let mut open_binder = binder(Variance::Invariant);
    open_binder.bound = Some(free);
    open_binder.default = Some(free);
    let open = quantified(&db, vec![open_binder.clone()], local);
    open_binder.bound = Some(one);
    open_binder.default = Some(one);
    let closed = quantified(&db, vec![open_binder], local);
    let (decl, wrapper, source) = reserve(&mut db, DeclKind::Alias, "Recursive");
    let recursive = function(&db, &[], wrapper);
    populate(&mut db, decl, source, recursive, vec![]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let env = s.environment(s.empty_environment(), vec![s.closed(one)]);
    assert_eq!(s.reify(s.view(open, env)), Ok(closed));
    assert_eq!(s.reify(s.closed(wrapper)), Ok(wrapper));
    let v = s.infer();
    s.constrain(s.closed(wrapper), v, Provenance::default());
    s.constrain(v, s.closed(wrapper), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert_eq!(s.solution(variable_id(v)), Some(wrapper));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn explicit_exact_extreme_bounds_are_solutions_without_defaulting() {
    let mut db = Database::new();
    db.seal();
    for ty in [db.top(), db.bottom()] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let v = s.infer();
        let unused = s.infer();
        s.constrain(s.closed(ty), v, Provenance::default());
        s.constrain(v, s.closed(ty), Provenance::default());
        assert!(s.solve().iter().all(|o| o.status == Status::Proven));
        assert_eq!(s.solution(variable_id(v)), Some(ty));
        assert!(s.solution_sources(variable_id(v)).count() >= 2);
        assert_eq!(s.solution(variable_id(unused)), None);
    }
}

/// A reference to the first schema binder of the innermost group
fn schema_reference(db: &Database) -> TypeId {
    db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Schema,
    })
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn raised_variables_are_those_at_outputs() {
    let mut db = Database::new();
    let r = reference(&db, 0, 0);
    let one = literal(&db, 1);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Invariant)], vec![]);
    let source = nominal(&mut db, "Source", vec![binder(Variance::Covariant)], vec![]);
    let sink = nominal(
        &mut db,
        "Sink",
        vec![binder(Variance::Contravariant)],
        vec![],
    );
    // An alias is seen through by its binders' variances
    let callback = function(&db, &[reference(&db, 0, 0)], one);
    let callback = quantified(&db, vec![binder(Variance::Contravariant)], callback);
    let callback = alias(&mut db, "Callback", callback);
    let cases = [
        // An invariant argument
        (apply(&db, boxed, &[r]), true),
        // An alias's argument it only takes as an input
        (apply(&db, callback, &[r]), false),
        (apply(&db, sink, &[apply(&db, callback, &[r])]), true),
        // A callback's parameter, whatever the variance around it
        (apply(&db, boxed, &[function(&db, &[r], one)]), false),
        // A callback's result
        (apply(&db, boxed, &[function(&db, &[], r)]), true),
        // Contravariant twice over
        (apply(&db, sink, &[apply(&db, sink, &[r])]), true),
        (apply(&db, sink, &[r]), false),
    ];
    let schema_r = schema_reference(&db);
    let closed = schema(&db, &[one]);
    let projections = [
        // A held value can't choose the key that selects it
        (selecting(&db, false, closed, r), Kind::Type, false),
        (selecting(&db, true, closed, r), Kind::Type, false),
        // `IndexItem` joins the values it selects, and `AssignItem` meets them,
        // which wider values raise but more items lower
        (selecting(&db, false, schema_r, one), Kind::Schema, true),
        (selecting(&db, true, schema_r, one), Kind::Schema, true),
    ];
    let chained = apply(&db, source, &[r]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let held = s.infer();
    let mut vars = Vec::new();
    let cases = cases
        .into_iter()
        .map(|(ty, raised)| (ty, Kind::Type, raised))
        .chain(projections);
    for (ty, kind, raised) in cases {
        let v = s.infer_kind(kind, Rest::All);
        let e = s.intern_environment(s.empty_environment(), vec![v]);
        s.constrain(held, s.view(ty, e), Provenance::default());
        vars.push((variable_id(v), raised));
    }
    // Through another variable's upper bound
    let middle = s.infer();
    let v = s.infer();
    let e = s.intern_environment(s.empty_environment(), vec![v]);
    s.constrain(held, middle, Provenance::default());
    s.constrain(middle, s.view(chained, e), Provenance::default());
    vars.push((variable_id(v), true));
    s.solve();
    let raised = s.raised(&[held]).unwrap();
    for (index, &(v, expected)) in vars.iter().enumerate() {
        assert_eq!(raised.contains(&v), expected, "case {index}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn locked_variables_are_those_a_literal_would_fix() {
    let mut db = Database::new();
    let r = reference(&db, 0, 0);
    let one = literal(&db, 1);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Invariant)], vec![]);
    let source = nominal(&mut db, "Source", vec![binder(Variance::Covariant)], vec![]);
    let sink = nominal(
        &mut db,
        "Sink",
        vec![binder(Variance::Contravariant)],
        vec![],
    );
    let cases = [
        // An invariant argument
        (apply(&db, boxed, &[r]), true),
        // A covariant one widens later
        (apply(&db, source, &[r]), false),
        (apply(&db, sink, &[r]), true),
        // A function's parameter, unlike its result
        (function(&db, &[r], one), true),
        (function(&db, &[], r), false),
    ];
    let schema_r = schema_reference(&db);
    let closed = schema(&db, &[one]);
    let projections = [
        // A wider key raises `IndexItem` and lowers `AssignItem`
        (selecting(&db, false, closed, r), Kind::Type, false),
        (selecting(&db, true, closed, r), Kind::Type, true),
        (selecting(&db, false, schema_r, one), Kind::Schema, false),
        (selecting(&db, true, schema_r, one), Kind::Schema, true),
    ];
    let boxed_r = apply(&db, boxed, &[r]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let result = s.infer();
    let mut vars = Vec::new();
    let cases = cases
        .into_iter()
        .map(|(ty, locked)| (ty, Kind::Type, locked))
        .chain(projections);
    for (ty, kind, locked) in cases {
        let v = s.infer_kind(kind, Rest::All);
        let e = s.intern_environment(s.empty_environment(), vec![v]);
        s.constrain(s.view(ty, e), result, Provenance::default());
        vars.push((variable_id(v), locked));
    }
    // Through another variable's lower bound
    let middle = s.infer();
    let v = s.infer();
    let e = s.intern_environment(s.empty_environment(), vec![v]);
    s.constrain(middle, result, Provenance::default());
    s.constrain(s.view(boxed_r, e), middle, Provenance::default());
    vars.push((variable_id(v), true));
    // Not reached from the roots at all
    let apart = s.infer();
    s.constrain(s.closed(one), apart, Provenance::default());
    vars.push((variable_id(apart), false));
    s.solve();
    let locked = s.locked(&[(result, Variance::Covariant)], false).unwrap();
    assert!(!locked.contains(&variable_id(result)));
    for (index, &(v, expected)) in vars.iter().enumerate() {
        assert_eq!(locked.contains(&v), expected, "case {index}");
    }
    // A root taken as an input is locked itself
    let locked = s
        .locked(&[(result, Variance::Contravariant)], false)
        .unwrap();
    assert!(locked.contains(&variable_id(result)));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn schema_upper_bounds_keep_shape_and_constrain_values() {
    let mut db = Database::new();
    let int = int(&mut db);
    let key = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("name"))));
    let unknown = db.unknown();
    // Each position past the first lands on the bound's repeated one too
    let shape = items(
        &db,
        vec![
            item(Multiplicity::Required, Element::Positional(unknown)),
            item(Multiplicity::Required, Element::Positional(unknown)),
            item(
                Multiplicity::Required,
                Element::Keyed {
                    key,
                    value: unknown,
                },
            ),
        ],
    );
    let sym_class = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym_class);
    let bound = items(
        &db,
        vec![
            item(Multiplicity::Repeated, Element::Positional(int)),
            item(
                Multiplicity::Repeated,
                Element::Keyed {
                    key: sym_class,
                    value: int,
                },
            ),
        ],
    );
    let expected = items(
        &db,
        vec![
            item(Multiplicity::Required, Element::Positional(int)),
            item(Multiplicity::Required, Element::Positional(int)),
            item(Multiplicity::Required, Element::Keyed { key, value: int }),
        ],
    );
    db.seal();
    for upper in [[shape, bound], [bound, shape]] {
        let gas = Gas::default();
        let mut solver = Solver::new(&db, &gas);
        let variable = solver.infer_kind(Kind::Schema, Rest::All);
        for ty in upper {
            solver.constrain(variable, solver.closed(ty), Provenance::default());
        }
        solver.solve();
        assert_eq!(solver.default(variable_id(variable)), Ok(expected));
        assert!(solver.solve().iter().all(|o| o.status == Status::Proven));
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn schema_upper_bounds_do_not_invent_opaque_shapes() {
    let mut db = Database::new();
    let int = int(&mut db);
    let repeated = items(
        &db,
        vec![item(Multiplicity::Repeated, Element::Positional(int))],
    );
    db.seal();
    for upper in [vec![repeated], vec![db.unknown_schema()]] {
        let gas = Gas::default();
        let mut solver = Solver::new(&db, &gas);
        let variable = solver.infer_kind(Kind::Schema, Rest::All);
        for ty in upper {
            solver.constrain(variable, solver.closed(ty), Provenance::default());
        }
        solver.solve();
        assert!(solver.default(variable_id(variable)).is_err());
        assert!(solver.reify(variable).is_err());
    }
}

/// Upper bounds that no schema is below take the schema a solution would have
/// to be, which their obligations then reject
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn refuted_schema_upper_bounds_fail_their_obligations() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let a = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("a"))));
    let b = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("b"))));
    let [keyed_a, keyed_b] = [a, b].map(|key| {
        items(
            &db,
            vec![item(
                Multiplicity::Required,
                Element::Keyed { key, value: int },
            )],
        )
    });
    let one = items(&db, vec![positional(Multiplicity::Required, int)]);
    let two = items(
        &db,
        vec![
            positional(Multiplicity::Required, int),
            positional(Multiplicity::Required, str),
        ],
    );
    db.seal();
    // `{a: Int}`'s key lands nowhere on `{b: Int}`, and `{Int}` lacks `{Int,
    // Str}`'s second position
    for (upper, expected) in [
        ([keyed_a, keyed_b], keyed_a),
        ([keyed_b, keyed_a], keyed_b),
        ([one, two], one),
    ] {
        let gas = Gas::default();
        let mut solver = Solver::new(&db, &gas);
        let variable = solver.infer_kind(Kind::Schema, Rest::All);
        for ty in upper {
            solver.constrain(variable, solver.closed(ty), Provenance::default());
        }
        solver.solve();
        assert_eq!(solver.default(variable_id(variable)), Ok(expected));
        assert!(
            solver
                .solve()
                .iter()
                .any(|o| o.status == Status::Contradicted)
        );
    }
}

/// A candidate whose meet fell back to the dynamic type is an approximation,
/// and its failure proves nothing
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn approximated_schema_upper_bounds_stay_undetermined() {
    let mut db = Database::new();
    let int = int(&mut db);
    let a = nominal(&mut db, "A", vec![], vec![]);
    let b = nominal(&mut db, "B", vec![], vec![]);
    let one = items(&db, vec![positional(Multiplicity::Required, a)]);
    let two = items(
        &db,
        vec![
            positional(Multiplicity::Required, b),
            positional(Multiplicity::Required, int),
        ],
    );
    db.seal();
    let gas = Gas::default();
    let mut solver = Solver::new(&db, &gas);
    let variable = solver.infer_kind(Kind::Schema, Rest::All);
    for ty in [one, two] {
        solver.constrain(variable, solver.closed(ty), Provenance::default());
    }
    solver.solve();
    assert_eq!(
        solver.default(variable_id(variable)),
        Err(Residual::Inference)
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn schema_lower_bounds_default_to_the_one_above_the_others() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let empty = items(&db, vec![]);
    let rest = items(
        &db,
        vec![item(
            Multiplicity::Repeated,
            Element::Keyed {
                key: str,
                value: str,
            },
        )],
    );
    let [a, b] = ["a", "b"].map(|name| {
        let key = db.intern(Type::Literal(Literal::Sym(db.intern_symbol(name))));
        items(
            &db,
            vec![item(
                Multiplicity::Required,
                Element::Keyed { key, value: int },
            )],
        )
    });
    db.seal();
    for lower in [[empty, rest], [rest, empty]] {
        let gas = Gas::default();
        let mut solver = Solver::new(&db, &gas);
        let variable = solver.infer_kind(Kind::Schema, Rest::All);
        for ty in lower {
            solver.constrain(solver.closed(ty), variable, Provenance::default());
        }
        solver.solve();
        assert_eq!(solver.default(variable_id(variable)), Ok(rest));
        assert!(solver.solve().iter().all(|o| o.status == Status::Proven));
    }
    // Incomparable schemas have no join
    let gas = Gas::default();
    let mut solver = Solver::new(&db, &gas);
    let variable = solver.infer_kind(Kind::Schema, Rest::All);
    for ty in [a, b] {
        solver.constrain(solver.closed(ty), variable, Provenance::default());
    }
    solver.solve();
    assert_eq!(
        solver.default(variable_id(variable)),
        Err(Residual::Unsupported("joining a variable's lower bounds"))
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn fresh_variables_take_the_least_choice_above_them() {
    let mut db = Database::new();
    let int = int(&mut db);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
    let open = apply(&db, array, &[reference(&db, 0, 0)]);
    let ints = apply(&db, array, &[int]);
    db.seal();
    for fresh in [true, false] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let element = match fresh {
            true => s.infer_fresh(Kind::Type, Rest::All),
            false => s.infer(),
        };
        let result = s.infer();
        let e = s.intern_environment(s.empty_environment(), vec![element]);
        s.constrain(s.view(open, e), result, Provenance::default());
        s.constrain(s.closed(ints), result, Provenance::default());
        s.solve();
        assert_eq!(s.holds_fresh(result), fresh);
        // Only an empty literal's element is left to what it's in
        match fresh {
            true => {
                assert_eq!(s.default(variable_id(result)), Ok(ints));
                assert_eq!(s.reify(element), Ok(int));
                assert!(s.solve().iter().all(|o| o.status == Status::Proven));
            }
            false => assert_eq!(s.default(variable_id(result)), Err(Residual::Inference)),
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn fresh_variables_take_the_least_choice_through_variables_between() {
    let mut db = Database::new();
    let int = int(&mut db);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
    let open = apply(&db, array, &[reference(&db, 0, 0)]);
    let ints = apply(&db, array, &[int]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    // A held literal: `Array[ε] ≤ held ≤ result`
    let element = s.infer_fresh(Kind::Type, Rest::All);
    let held = s.infer();
    let result = s.infer();
    let e = s.intern_environment(s.empty_environment(), vec![element]);
    s.constrain(s.view(open, e), held, Provenance::default());
    s.constrain(held, result, Provenance::default());
    s.constrain(s.closed(ints), result, Provenance::default());
    s.solve();
    assert_eq!(s.default(variable_id(result)), Ok(ints));
    assert_eq!(s.reify(held), Ok(ints));
    assert_eq!(s.reify(element), Ok(int));
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_empty_dicts_schema_is_checked_once_solved() {
    let mut db = Database::new();
    let int = int(&mut db);
    let dict = nominal(
        &mut db,
        "Dict",
        vec![bounded(Kind::Schema, Binding::Positional, None)],
        vec![],
    );
    let open = apply(
        &db,
        dict,
        &[db.intern(Type::Bound {
            reference: BoundRef::new(0, 0),
            kind: Kind::Schema,
        })],
    );
    let key = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("a"))));
    let [required, optional] = [Multiplicity::Required, Multiplicity::Optional]
        .map(|multiplicity| items(&db, vec![keyed(multiplicity, key, int)]));
    db.seal();
    for (schema, admitted) in [(required, false), (optional, true)] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let fresh = s.infer_fresh(Kind::Schema, Rest::All);
        let empty = s.constrain_empty(fresh, Provenance::default());
        let e = s.intern_environment(s.empty_environment(), vec![fresh]);
        let expected = s.closed(apply(&db, dict, &[schema]));
        s.constrain(s.view(open, e), expected, Provenance::default());
        let outcomes = default_all(&mut s);
        assert_eq!(s.reify(fresh), Ok(schema));
        let status = match admitted {
            true => Status::Proven,
            false => Status::Contradicted,
        };
        assert_eq!(outcomes[empty.index()].status, status);
    }
    // With only upper bounds, it isn't defaulted from them
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let fresh = s.infer_fresh(Kind::Schema, Rest::All);
    s.constrain(fresh, s.closed(optional), Provenance::default());
    s.solve();
    assert_eq!(s.default(variable_id(fresh)), Err(Residual::Inference));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_terms_leaves_are_walked_once_and_followed_through_assignments() {
    let mut db = Database::new();
    let r = reference(&db, 0, 0);
    let one = literal(&db, 1);
    let class = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let open = apply(&db, class, &[r]);
    let closed = apply(&db, class, &[one]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let e = s.intern_environment(s.empty_environment(), vec![v]);
    let Term::View(term) = s.view(open, e) else {
        unreachable!()
    };
    let Term::View(none) = s.closed(closed) else {
        unreachable!()
    };
    // A closed view is answered without a walk
    assert!(s.own_leaves(none).unwrap().is_empty());
    assert!(s.scratch.leaves.borrow().is_empty());
    let start = gas.used();
    let walked = s.own_leaves(term).unwrap();
    let first = gas.used() - start;
    assert_eq!(&*walked, &[v]);
    assert!(first > 0);
    assert!(Rc::ptr_eq(&walked, &s.own_leaves(term).unwrap()));
    assert_eq!(gas.used() - start, first);
    let unsolved = |s: &Solver<'_>| {
        let mut found = Vec::new();
        let _ = s
            .solved_leaves(Term::View(term), &mut |leaf| {
                found.push(leaf);
                Continue(())
            })
            .unwrap();
        found
    };
    assert_eq!(unsolved(&s), vec![v]);
    // A solver nested in it reads what it walked, and keeps its own
    {
        let child = s.fork(&gas);
        assert!(Rc::ptr_eq(&walked, &child.own_leaves(term).unwrap()));
        let inner = child.intern_environment(e, vec![v]);
        let Term::View(own) = child.view(open, inner) else {
            unreachable!()
        };
        assert_eq!(&*child.own_leaves(own).unwrap(), &[v]);
        assert_eq!(child.scratch.leaves.borrow().len(), 1);
    }
    assert_eq!(s.scratch.leaves.borrow().len(), 1);
    // What's remembered holds once the variable is solved
    s.constrain(s.closed(one), v, Provenance::default());
    s.constrain(v, s.closed(one), Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert!(unsolved(&s).is_empty());
    assert_eq!(s.scratch.leaves.borrow().len(), 1);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settling_retries_a_failed_default_only_once_its_bounds_change() {
    let mut db = Database::new();
    let one = literal(&db, 1);
    db.seal();
    // Each of `pairs` variables waits on one nothing is below, which takes
    // bottom only when no default is left, and as many more each have a
    // default. The first two kinds are tried first, and fail until then.
    let work = |pairs: usize| {
        let gas = Gas::new(10_000_000);
        let mut s = Solver::new(&db, &gas);
        s.ctx.owned = Some(0);
        for _ in 0..pairs {
            let (below, above) = (s.infer(), s.infer());
            s.constrain(below, above, Provenance::default());
        }
        for _ in 0..pairs {
            let v = s.infer();
            s.constrain(s.closed(one), v, Provenance::default());
        }
        assert!(s.solve().iter().all(|o| o.status == Status::Proven));
        // A variable that failed is tried again once the one below it is solved
        assert_eq!(s.unresolved().count(), 0);
        gas.used()
    };
    let (small, large) = (work(32), work(64));
    assert!(large < small * 3, "{small} units, then {large}");
}
