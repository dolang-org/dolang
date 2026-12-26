use super::*;

fn residual(outcome: &Outcome, residual: Residual) -> bool {
    outcome.status == Status::Unresolved && has(outcome, residual.into())
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn schema_keyword_and_rest_binders_are_instantiated() {
    let mut db = Database::new();
    let int = int(&mut db);
    let [one, two] = [1, 2].map(|n| literal(&db, n));
    let rest = |binding| Binder {
        variance: Variance::Covariant,
        ..bounded(Kind::Schema, binding, None)
    };
    let tuple = nominal(
        &mut db,
        "Tuple",
        vec![rest(Binding::Rest(Rest::Positional))],
        vec![],
    );
    let keyword = db.intern_symbol("T");
    let named = nominal(
        &mut db,
        "Named",
        vec![Binder {
            binding: Binding::Keyword(keyword),
            ..binder(Variance::Covariant)
        }],
        vec![],
    );
    let s = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Schema,
    });
    let body = quantified(&db, vec![rest(Binding::Positional)], s);
    let (id, pack, mut source) = reserve(&mut db, DeclKind::Alias, "Pack");
    source.result_kind = Kind::Schema;
    populate(&mut db, id, source, body, vec![]);
    let ones = items(
        &db,
        vec![item(Multiplicity::Repeated, Element::Positional(one))],
    );
    let ints = items(
        &db,
        vec![item(Multiplicity::Repeated, Element::Positional(int))],
    );
    let schema_apply = |db: &Database, base, arg, kind| {
        db.intern(Type::Apply {
            base,
            args: vec![Argument::Positional(arg)].into(),
            kind,
        })
    };
    let tuple_ones = schema_apply(&db, tuple, ones, Kind::Type);
    let tuple_ints = schema_apply(&db, tuple, ints, Kind::Type);
    let packed = schema_apply(&db, pack, schema(&db, &[one, two]), Kind::Schema);
    let expanded = db.intern(Type::Apply {
        base: tuple,
        args: vec![Argument::Expand(ones)].into(),
        kind: Kind::Type,
    });
    let [named_one, named_two] = [one, two].map(|arg| apply(&db, named, &[arg]));
    db.seal();
    assert_eq!(check(&db, tuple_ones, tuple_ints).status, Status::Proven);
    assert_eq!(
        check(&db, tuple_ints, tuple_ones).status,
        Status::Contradicted
    );
    assert_eq!(check(&db, packed, ints).status, Status::Proven);
    assert_eq!(check(&db, named_one, named_one).status, Status::Proven);
    assert_eq!(
        check(&db, named_one, named_two).status,
        Status::Contradicted
    );
    assert!(has(
        &check(&db, expanded, tuple_ints),
        Residual::GenericArguments.into()
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "implicit binder applied")]
fn applying_an_implicit_binder_panics() {
    let mut db = Database::new();
    let ambient = nominal(
        &mut db,
        "Ambient",
        vec![bounded(Kind::Type, Binding::Implicit, None)],
        vec![],
    );
    let applied = apply(&db, ambient, &[db.top()]);
    db.seal();
    check(&db, applied, applied);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rest_shapes_admit_items_of_their_kinds() {
    let mut db = Database::new();
    let int = int(&mut db);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let [one, two] = [1, 2].map(|n| literal(&db, n));
    let top = db.top();
    let name = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("a"))));
    let text = db.intern(Type::Literal(Literal::Str("a".into())));
    let positional = |ty| item(Multiplicity::Repeated, Element::Positional(ty));
    let keyed = |key, value| item(Multiplicity::Repeated, Element::Keyed { key, value });
    let ints = items(&db, vec![positional(int)]);
    let options = items(&db, vec![keyed(sym, top)]);
    let anything = items(&db, vec![positional(top), keyed(sym, top)]);
    let empty = items(&db, vec![]);
    let pair = schema(&db, &[one, two]);
    let named = items(
        &db,
        vec![item(
            Multiplicity::Required,
            Element::Keyed {
                key: name,
                value: one,
            },
        )],
    );
    let texted = items(
        &db,
        vec![item(
            Multiplicity::Required,
            Element::Keyed {
                key: text,
                value: one,
            },
        )],
    );
    let maybe = items(
        &db,
        vec![item(Multiplicity::Optional, Element::Positional(one))],
    );
    let nested = items(
        &db,
        vec![
            item(
                Multiplicity::Required,
                Element::Include(schema(&db, &[one])),
            ),
            item(
                Multiplicity::Repeated,
                Element::Include(schema(&db, &[two])),
            ),
            positional(one),
        ],
    );
    db.seal();
    for (a, b) in [
        (pair, ints),
        (nested, ints),
        (named, options),
        (named, anything),
        (pair, anything),
        (empty, empty),
        (empty, ints),
    ] {
        assert_eq!(check(&db, a, b).status, Status::Proven);
    }
    let item = Issue::Contradiction(Contradiction::Excess(0));
    for (a, b) in [(pair, options), (named, ints), (maybe, empty)] {
        let result = check(&db, a, b);
        assert_eq!(result.status, Status::Contradicted);
        assert!(has(&result, item));
    }
    assert!(has(
        &check(&db, texted, anything),
        Issue::Contradiction(Contradiction::UnrelatedNominals)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rest_shape_inclusions_of_rigids_and_unknown() {
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let [s, ts] = [0, 1].map(|slot| {
        db.intern(Type::Bound {
            reference: BoundRef::new(0, slot),
            kind: Kind::Schema,
        })
    });
    let positional = |ty| item(Multiplicity::Repeated, Element::Positional(ty));
    let include = |ty| item(Multiplicity::Required, Element::Include(ty));
    let ints = items(&db, vec![positional(int)]);
    let nums = items(&db, vec![positional(num)]);
    let tops = items(&db, vec![positional(db.top())]);
    let keys = items(
        &db,
        vec![item(
            Multiplicity::Repeated,
            Element::Keyed {
                key: db.top(),
                value: db.top(),
            },
        )],
    );
    let of_s = items(&db, vec![include(s)]);
    let of_ts = items(&db, vec![include(ts)]);
    let of_unknown = items(&db, vec![include(db.unknown_schema())]);
    let one = schema(&db, &[literal(&db, 1)]);
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Positional, Some(ints)),
            bounded(Kind::Schema, Binding::Rest(Rest::Positional), None),
        ],
        body,
    );
    db.seal();
    assert_eq!(under(&db, f, of_s, nums).status, Status::Proven);
    assert_eq!(under(&db, f, of_ts, tops).status, Status::Proven);
    assert_eq!(under(&db, f, of_ts, keys).status, Status::Contradicted);
    assert_eq!(check(&db, of_unknown, ints).status, Status::Proven);
    assert_eq!(check(&db, one, db.unknown_schema()).status, Status::Proven);

    let gas = Gas::default();

    let mut solver = Solver::new(&db, &gas);
    let env = solver.rigid_environment(f);
    solver.constrain(
        solver.view(of_s, env),
        solver.view(nums, env),
        Provenance::default(),
    );
    assert_eq!(solver.solve()[0].status, Status::Proven);
    let root = solver.progress(solver.tables.roots[0].obligation);
    let (child, _) = root
        .active
        .borrow()
        .iter()
        .find(|(_, step)| *step == Step::Item(0))
        .cloned()
        .expect("the inclusion is derived");
    let child = solver.progress(child);
    assert!(
        child
            .active
            .borrow()
            .iter()
            .any(|(_, step)| *step == Step::RigidBound)
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_star_binders_rigid_takes_its_sigils_lanes() {
    let mut db = Database::new();
    let cmp = nominal(&mut db, "Cmp", vec![binder(Variance::Invariant)], vec![]);
    let pack = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Schema,
    });
    // Its bound maps over the binder itself, so its lanes can't be read from it
    let over_itself = db.mapped(Mapping {
        packs: vec![pack].into(),
        key: None,
        value: apply(&db, cmp, &[reference(&db, 0, 0)]),
    });
    let of_pack = items(&db, vec![include(Multiplicity::Required, pack)]);
    let body = function(&db, &[], db.top());
    let binder = bounded(
        Kind::Schema,
        Binding::Rest(Rest::Positional),
        Some(over_itself),
    );
    let f = generic(&mut db, vec![binder], body);
    db.seal();
    let values = db.rest_shape(Rest::Positional);
    assert_eq!(under(&db, f, of_pack, values).status, Status::Proven);
    assert_eq!(under(&db, f, over_itself, values).status, Status::Proven);
}

/// A function whose one binder, a schema with `binding`, is bounded by a
/// mapping of `Lt`, contravariant, over itself: the declaration, `{...S}`, the
/// bound, and `Ord`, which is below `Lt[Ord]`
fn bounded_over_itself(binding: Binding) -> (Database, DeclId, TypeId, TypeId, TypeId) {
    let mut db = Database::new();
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let lt = nominal(&mut db, "Lt", vec![binder(Variance::Contravariant)], vec![]);
    let (id, ord, source) = reserve(&mut db, DeclKind::Class, "Ord");
    let supers = vec![apply(&db, lt, &[ord])];
    populate(&mut db, id, source, ord, supers);
    let pack = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Schema,
    });
    let bound = db.mapped(Mapping {
        packs: vec![pack].into(),
        key: None,
        value: apply(&db, lt, &[reference(&db, 0, 0)]),
    });
    let of_pack = items(&db, vec![include(Multiplicity::Required, pack)]);
    let body = db.intern(Type::Function(Function {
        params: of_pack,
        result: db.top(),
        input: None,
        output: None,
        diverges: false,
    }));
    let f = generic(
        &mut db,
        vec![bounded(Kind::Schema, binding, Some(bound))],
        body,
    );
    (db, f, of_pack, bound, ord)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rest_binder_bounded_over_itself_stays_within_its_sigil() {
    for rest in [Rest::Positional, Rest::Keyed, Rest::All] {
        let (mut db, f, of_pack, bound, _) = bounded_over_itself(Binding::Rest(rest));
        db.seal();
        let shape = db.rest_shape(rest);
        assert_eq!(under(&db, f, of_pack, shape).status, Status::Proven);
        assert_eq!(under(&db, f, bound, shape).status, Status::Proven);
        assert_eq!(under(&db, f, of_pack, bound).status, Status::Proven);
    }
    let (mut db, f, of_pack, ..) = bounded_over_itself(Binding::Rest(Rest::Positional));
    db.seal();
    let keyed = db.rest_shape(Rest::Keyed);
    assert_eq!(under(&db, f, of_pack, keyed).status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_schema_binder_bounded_over_itself_has_any_keys() {
    let (mut db, f, of_pack, bound, _) = bounded_over_itself(Binding::Positional);
    db.seal();
    // Whether its keys are symbols rests on its bound, whose keys are its own
    let outcome = under(&db, f, of_pack, db.rest_shape(Rest::All));
    assert_eq!(outcome.status, Status::Contradicted);
    assert!(contradiction(&outcome, Contradiction::Rigid));
    assert_eq!(under(&db, f, of_pack, bound).status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_bound_over_its_binder_leaves_the_sigil_to_instantiation() {
    let (mut db, f, _, _, ord) = bounded_over_itself(Binding::Rest(Rest::Keyed));
    let sym = db.intrinsic(Intrinsic::Sym).unwrap();
    let taking = |key| {
        let params = items(&db, vec![keyed(Multiplicity::Repeated, key, ord)]);
        db.intern(Type::Function(Function {
            params,
            result: db.top(),
            input: None,
            output: None,
            diverges: false,
        }))
    };
    let (symbols, others) = (taking(sym), taking(ord));
    let generic = db.declaration(f).ty;
    db.seal();
    assert_eq!(check(&db, generic, generic).status, Status::Proven);
    assert_eq!(check(&db, generic, symbols).status, Status::Proven);
    // `Ord` keys satisfy the bound, which maps over them, but not `**`
    assert_eq!(check(&db, generic, others).status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn schema_contents_can_skip_optional_atoms() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let tuple = nominal(
        &mut db,
        "Tuple",
        vec![Binder {
            variance: Variance::Covariant,
            ..bounded(Kind::Schema, Binding::Positional, None)
        }],
        vec![],
    );
    let expected = items(
        &db,
        vec![
            positional(Multiplicity::Optional, int),
            positional(Multiplicity::Repeated, str),
            positional(Multiplicity::Optional, int),
        ],
    );
    let expected = apply(&db, tuple, &[expected]);
    let actuals: Vec<_> = [vec![], vec![str], vec![str, str], vec![str, int]]
        .into_iter()
        .map(|types| apply(&db, tuple, &[schema(&db, &types)]))
        .collect();
    let impossible = apply(&db, tuple, &[schema(&db, &[str, int, str])]);
    db.seal();
    // Counting assigns the first string to the leading optional Int, but a
    // proven automaton path skips it, loops on Str, and reaches the terminal.
    for actual in actuals {
        let outcome = check(&db, actual, expected);
        assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    }
    assert_eq!(
        check(&db, impossible, expected).status,
        Status::Contradicted
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn actual_items_that_can_only_be_absent_drop_out() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = int(&mut db);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    let tuple = nominal(
        &mut db,
        "Tuple",
        vec![Binder {
            variance: Variance::Covariant,
            ..bounded(Kind::Schema, Binding::Rest(Rest::All), None)
        }],
        vec![],
    );
    let never = db.bottom();
    let of = |db: &Database, items_: Vec<SchemaItem>| apply(db, tuple, &[items(db, items_)]);
    let empty = of(&db, vec![]);
    let maybe_int = of(&db, vec![positional(Opt, int)]);
    let one_int = of(&db, vec![positional(Req, int)]);
    let vacuous = [
        of(&db, vec![positional(Rep, never)]),
        of(&db, vec![positional(Opt, never)]),
        of(&db, vec![keyed(Rep, sym, never)]),
        of(&db, vec![keyed(Rep, never, int)]),
        of(
            &db,
            vec![include(Opt, items(&db, vec![positional(Rep, never)]))],
        ),
    ];
    let beside = of(&db, vec![positional(Rep, never), positional(Req, int)]);
    let required = of(&db, vec![positional(Req, never)]);
    db.seal();
    for actual in vacuous {
        for expected in [empty, maybe_int] {
            let outcome = check(&db, actual, expected);
            assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
        }
    }
    assert_eq!(check(&db, beside, one_int).status, Status::Proven);
    // A required item of the bottom type is still an item
    assert_eq!(check(&db, required, empty).status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_item_of_a_variable_is_not_dropped_as_absent() {
    let mut db = Database::new();
    let tuple = nominal(
        &mut db,
        "Tuple",
        vec![Binder {
            variance: Variance::Covariant,
            ..bounded(Kind::Schema, Binding::Rest(Rest::All), None)
        }],
        vec![],
    );
    let t = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Type,
    });
    let actual = apply(
        &db,
        tuple,
        &[items(&db, vec![positional(Multiplicity::Repeated, t)])],
    );
    let expected = apply(&db, tuple, &[items(&db, vec![])]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let t = s.infer();
    let env = s.intern_environment(s.empty_environment(), vec![t]);
    s.constrain(
        s.view(actual, env),
        s.view(expected, env),
        Provenance::default(),
    );
    let outcomes = s.solve();
    assert_ne!(outcomes[0].status, Status::Proven, "{outcomes:?}");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn positional_items_are_distributed_by_count() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let s = |db: &Database, items: Vec<SchemaItem>| self::items(db, items);
    let ints = |db: &Database, ms: &[Multiplicity]| {
        s(db, ms.iter().map(|&m| positional(m, int)).collect())
    };
    let one = ints(&db, &[Req]);
    let two = ints(&db, &[Req, Req]);
    let three = ints(&db, &[Req, Req, Req]);
    let empty = ints(&db, &[]);
    let any = ints(&db, &[Rep]);
    let maybe = ints(&db, &[Opt]);
    let prefix = ints(&db, &[Req, Opt]);
    let signature = s(
        &db,
        vec![
            positional(Req, num),
            positional(Opt, num),
            positional(Rep, str),
        ],
    );
    let spill = s(&db, vec![positional(Req, int), positional(Rep, str)]);
    let optional_rest = s(&db, vec![positional(Opt, num), positional(Rep, num)]);
    let optional_str = s(&db, vec![positional(Opt, int), positional(Rep, str)]);
    let twice = ints(&db, &[Rep, Rep]);
    let nested = s(&db, vec![positional(Req, int), include(Req, two)]);
    db.seal();
    for (a, b) in [
        (one, signature),
        (two, signature),
        (prefix, prefix),
        (prefix, signature),
        (any, optional_rest),
        (empty, maybe),
        (three, ints(&db, &[Req, Opt, Rep])),
        (nested, three),
    ] {
        assert_eq!(check(&db, a, b).status, Status::Proven, "{a:?} <: {b:?}");
    }
    // The second item goes to the optional parameter, as the runtime binds it
    assert!(contradiction(
        &check(&db, three, signature),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, two, spill),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, any, optional_str),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, empty, one),
        Contradiction::Missing(0)
    ));
    assert!(contradiction(
        &check(&db, maybe, one),
        Contradiction::Missing(0)
    ));
    assert!(contradiction(
        &check(&db, three, prefix),
        Contradiction::Excess(2)
    ));
    assert!(contradiction(
        &check(&db, any, maybe),
        Contradiction::Excess(0)
    ));
    // The excess item is the inclusion it came from
    assert!(contradiction(
        &check(&db, nested, two),
        Contradiction::Excess(1)
    ));
    // Arguments bind from the left, so the item lands on the first repeated
    // parameter
    assert_eq!(check(&db, one, twice).status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn literal_keys_own_their_items_and_others_go_to_the_domain() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let [a, b] = ["a", "b"].map(|k| db.intern(Type::Literal(Literal::Sym(db.intern_symbol(k)))));
    let text = db.intern(Type::Literal(Literal::Str("b".into())));
    let s = |db: &Database, items: Vec<SchemaItem>| self::items(db, items);
    let named = |db: &Database, keys: &[(Multiplicity, TypeId)]| {
        s(db, keys.iter().map(|&(m, k)| keyed(m, k, int)).collect())
    };
    let a_once = named(&db, &[(Req, a)]);
    let a_twice = named(&db, &[(Req, a), (Req, a)]);
    let a_maybe = named(&db, &[(Opt, a)]);
    let a_many = named(&db, &[(Rep, a)]);
    let a_b = named(&db, &[(Req, a), (Req, b)]);
    let b_once = named(&db, &[(Req, b)]);
    let texted = s(&db, vec![keyed(Req, text, int)]);
    let empty = named(&db, &[]);
    let options = named(&db, &[(Rep, sym)]);
    let with_options = |db: &Database, m| s(db, vec![keyed(m, a, int), keyed(Rep, sym, int)]);
    let required = with_options(&db, Req);
    let optional = with_options(&db, Opt);
    let repeated = with_options(&db, Rep);
    let a_str = s(&db, vec![keyed(Req, a, str)]);
    db.seal();
    for (x, y) in [
        (a_once, a_once),
        (a_once, a_maybe),
        (empty, a_maybe),
        (a_b, required),
        (b_once, optional),
        (options, repeated),
        (a_twice, a_many),
    ] {
        assert_eq!(check(&db, x, y).status, Status::Proven, "{x:?} <: {y:?}");
    }
    assert!(contradiction(
        &check(&db, empty, a_once),
        Contradiction::Missing(0)
    ));
    // Items of a literal key past its count go to a remainder that admits it
    let outcome = check(&db, a_twice, required);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    assert!(contradiction(
        &check(&db, a_many, a_maybe),
        Contradiction::Excess(0)
    ));
    assert!(contradiction(
        &check(&db, b_once, a_maybe),
        Contradiction::Excess(0)
    ));
    // A domain might hold the literal key any number of times, which only a
    // remainder admitting it can take
    let outcome = check(&db, options, optional);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    assert!(contradiction(
        &check(&db, options, a_maybe),
        Contradiction::Excess(0)
    ));
    assert!(contradiction(
        &check(&db, options, required),
        Contradiction::Missing(0)
    ));
    assert!(contradiction(
        &check(&db, texted, optional),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, a_once, a_str),
        Contradiction::UnrelatedNominals
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn domains_count_their_items_as_literal_keys_do() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let [a, b] = ["a", "b"].map(|k| db.intern(Type::Literal(Literal::Sym(db.intern_symbol(k)))));
    let [text_a, text_b] = ["a", "b"].map(|k| db.intern(Type::Literal(Literal::Str(k.into()))));
    let s = |db: &Database, keys: &[(Multiplicity, TypeId)]| {
        items(db, keys.iter().map(|&(m, k)| keyed(m, k, int)).collect())
    };
    let empty = s(&db, &[]);
    let one_text = s(&db, &[(Req, text_a)]);
    let two_texts = s(&db, &[(Req, text_a), (Req, text_b)]);
    let one_str = s(&db, &[(Req, str)]);
    let maybe_str = s(&db, &[(Opt, str)]);
    let many_str = s(&db, &[(Rep, str)]);
    let maybe_a_text = s(&db, &[(Opt, text_a)]);
    let a_text = s(&db, &[(Req, text_a)]);
    let mixed = s(&db, &[(Req, a), (Req, text_a)]);
    let a_b = s(&db, &[(Req, a), (Req, b)]);
    let a_once = s(&db, &[(Req, a)]);
    let a_maybe = s(&db, &[(Opt, a)]);
    let sym_str = s(&db, &[(Req, sym), (Req, str)]);
    let a_sym = s(&db, &[(Req, a), (Req, sym)]);
    let options = s(&db, &[(Rep, str)]);
    db.seal();
    for (x, y) in [
        (one_text, one_str),
        (empty, maybe_str),
        (one_text, maybe_str),
        (one_str, many_str),
        (one_str, one_str),
        (maybe_str, maybe_str),
        (mixed, sym_str),
    ] {
        let outcome = check(&db, x, y);
        assert_eq!(
            outcome.status,
            Status::Proven,
            "{x:?} <: {y:?}: {outcome:?}"
        );
    }
    for (x, y, expected) in [
        (two_texts, one_str, Contradiction::Excess(1)),
        (two_texts, maybe_str, Contradiction::Excess(1)),
        (empty, one_str, Contradiction::Missing(0)),
        (many_str, one_str, Contradiction::Excess(0)),
        (maybe_str, one_str, Contradiction::Missing(0)),
        // The domain's key may not be the literal's
        (one_str, a_text, Contradiction::Missing(0)),
        (one_str, maybe_a_text, Contradiction::Excess(0)),
        (a_b, sym_str, Contradiction::Excess(1)),
        (a_once, sym_str, Contradiction::Missing(1)),
        // A repeated domain may hold the key any number of times
        (options, maybe_a_text, Contradiction::Excess(0)),
    ] {
        let outcome = check(&db, x, y);
        assert!(
            contradiction(&outcome, expected),
            "{x:?} <: {y:?}: {outcome:?}"
        );
    }
    // The literal takes the key's first item, which the domain may then have
    // or not
    let outcome = check(&db, a_maybe, a_sym);
    assert!(
        residual(
            &outcome,
            Residual::Unsupported("a bounded key domain beside a literal it admits")
        ),
        "{outcome:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn domains_own_what_they_admit_narrowest_first() {
    use Multiplicity::{Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let top = db.top();
    let [a, b, c] =
        ["a", "b", "c"].map(|k| db.intern(Type::Literal(Literal::Sym(db.intern_symbol(k)))));
    let text = db.intern(Type::Literal(Literal::Str("x".into())));
    // A lookup of `key`'s values as `value`: `{*(key): value, ...}`
    let lookup =
        |db: &Database, key, value| items(db, vec![keyed(Rep, key, value), keyed(Rep, top, top)]);
    let a_b = items(&db, vec![keyed(Req, a, int), keyed(Req, b, str)]);
    let a_once = items(&db, vec![keyed(Req, a, int)]);
    let syms = items(&db, vec![keyed(Rep, sym, int)]);
    let mixed = items(&db, vec![keyed(Req, a, int), keyed(Req, text, str)]);
    let open = items(&db, vec![keyed(Rep, top, top)]);
    let [a_int, a_str, c_int, sym_int, sym_str] =
        [(a, int), (a, str), (c, int), (sym, int), (sym, str)]
            .map(|(key, value)| lookup(&db, key, value));
    let k = reference(&db, 0, 0);
    let v = reference(&db, 0, 1);
    let variable = lookup(&db, k, v);
    db.seal();
    for (x, y) in [
        (a_b, a_int),
        (syms, a_int),
        // The key no domain but the widest admits goes there
        (mixed, sym_int),
        // Nothing has the key
        (a_once, c_int),
    ] {
        let outcome = check(&db, x, y);
        assert_eq!(
            outcome.status,
            Status::Proven,
            "{x:?} <: {y:?}: {outcome:?}"
        );
    }
    for (x, y) in [
        (a_b, a_str),
        // `Sym` owns the items, though the widest domain would take them
        (syms, sym_str),
    ] {
        assert!(
            contradiction(&check(&db, x, y), Contradiction::UnrelatedNominals),
            "{x:?} <: {y:?}"
        );
    }
    // Items of an open schema may have keys `Sym` owns, whose values top is
    // outside
    let outcome = check(&db, open, sym_int);
    assert!(
        contradiction(&outcome, Contradiction::Outside),
        "{outcome:?}"
    );

    // An unsolved key waits for its solution
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let (key, value) = (s.infer(), s.infer());
    let e = s.intern_environment(s.empty_environment(), vec![key, value]);
    s.constrain(s.closed(a_b), s.view(variable, e), Provenance::default());
    assert!(residual(&s.solve()[0], Residual::Inference));
    s.constrain(s.closed(a), key, Provenance::default());
    s.solve();
    assert_eq!(s.default_with(variable_id(key), false), Ok(a));
    s.solve();
    // The key's item gives the value
    assert_eq!(s.default(variable_id(value)), Ok(int));
    assert_eq!(s.solve()[0].status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn inclusions_splice_or_take_on_their_multiplicity() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let one = items(&db, vec![positional(Req, int)]);
    let two = items(&db, vec![positional(Req, int), positional(Req, int)]);
    let spliced = items(&db, vec![include(Req, two)]);
    let maybe = items(&db, vec![include(Opt, one)]);
    let many = items(&db, vec![include(Rep, one)]);
    let pairs = items(&db, vec![include(Rep, two)]);
    let expected_maybe = items(&db, vec![positional(Opt, int)]);
    let prefix = items(&db, vec![positional(Req, int), positional(Opt, int)]);
    db.seal();
    assert_eq!(check(&db, spliced, two).status, Status::Proven);
    assert_eq!(check(&db, maybe, expected_maybe).status, Status::Proven);
    assert!(contradiction(
        &check(&db, many, one),
        Contradiction::Missing(0)
    ));
    let outcome = check(&db, pairs, prefix);
    assert!(
        residual(
            &outcome,
            Residual::Unsupported("a repeated inclusion of several items")
        ),
        "{outcome:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn opaque_rigids_pair_up_or_stand_for_their_bounds() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let [s, ts] = [0, 1].map(|slot| {
        db.intern(Type::Bound {
            reference: BoundRef::new(0, slot),
            kind: Kind::Schema,
        })
    });
    let ints = items(&db, vec![positional(Rep, int)]);
    let of_s = items(&db, vec![include(Req, s)]);
    let led = items(&db, vec![positional(Req, int), include(Req, ts)]);
    let led_maybe = items(&db, vec![positional(Opt, int), include(Req, ts)]);
    let trailed = items(&db, vec![include(Req, ts), positional(Req, int)]);
    let trailed_num = items(&db, vec![include(Req, ts), positional(Req, num)]);
    let nums = items(&db, vec![positional(Opt, num), positional(Rep, num)]);
    let one = items(&db, vec![positional(Req, int)]);
    let of_ts = items(&db, vec![include(Req, ts)]);
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Positional, Some(ints)),
            bounded(Kind::Schema, Binding::Rest(Rest::Positional), None),
        ],
        body,
    );
    db.seal();
    for (a, b) in [(led, led), (trailed, trailed_num), (of_s, nums)] {
        assert_eq!(under(&db, f, a, b).status, Status::Proven, "{a:?} <: {b:?}");
    }
    let result = under(&db, f, one, of_ts);
    assert!(contradiction(&result, Contradiction::Rigid));
    // The leading item fills the optional one, as arguments bind from the left
    assert_eq!(under(&db, f, led, led_maybe).status, Status::Proven);
    // A pack stands for its bound, which may be empty
    assert!(contradiction(
        &under(&db, f, of_ts, one),
        Contradiction::Missing(0)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rigid_packs_in_another_order_contradict() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let [xs, ys] = [0, 1].map(|slot| {
        db.intern(Type::Bound {
            reference: BoundRef::new(0, slot),
            kind: Kind::Schema,
        })
    });
    let xy = items(&db, vec![include(Req, xs), include(Req, ys)]);
    let yx = items(&db, vec![include(Req, ys), include(Req, xs)]);
    let int_xy = items(
        &db,
        vec![positional(Req, int), include(Req, xs), include(Req, ys)],
    );
    let int_yx = items(
        &db,
        vec![positional(Req, int), include(Req, ys), include(Req, xs)],
    );
    let body = function(&db, &[], db.top());
    let pack = || bounded(Kind::Schema, Binding::Rest(Rest::Positional), None);
    let f = generic(&mut db, vec![pack(), pack()], body);
    db.seal();
    assert_eq!(under(&db, f, xy, xy).status, Status::Proven);
    assert!(contradiction(
        &under(&db, f, xy, yx),
        Contradiction::Reordered(0, 1)
    ));
    assert!(contradiction(
        &under(&db, f, int_xy, int_yx),
        Contradiction::Reordered(1, 2)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn the_dynamic_schema_leaves_its_lanes_unchecked() {
    use Multiplicity::{Optional as Opt, Required as Req};
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let [a, b] = ["a", "b"].map(|k| db.intern(Type::Literal(Literal::Sym(db.intern_symbol(k)))));
    let unknown = include(Req, db.unknown_schema());
    let open_maybe_int = items(&db, vec![positional(Opt, int), unknown.clone()]);
    let strs = items(&db, vec![positional(Req, str)]);
    let open_a_str = items(&db, vec![keyed(Req, a, str), unknown.clone()]);
    let open_a_twice = items(
        &db,
        vec![keyed(Req, a, int), keyed(Req, a, int), unknown.clone()],
    );
    let open = items(&db, vec![unknown.clone()]);
    let a_int = items(&db, vec![keyed(Req, a, int)]);
    let a_str_b = items(&db, vec![keyed(Req, a, str), keyed(Req, b, int)]);
    let b_int = items(&db, vec![keyed(Req, b, int)]);
    let open_a_int = items(&db, vec![keyed(Req, a, int), unknown.clone()]);
    let open_maybe_a = items(&db, vec![keyed(Opt, a, int), unknown]);
    db.seal();
    for (x, y) in [(open_maybe_int, strs), (open, a_int), (b_int, open_maybe_a)] {
        assert_eq!(check(&db, x, y).status, Status::Proven, "{x:?} <: {y:?}");
    }
    // Explicit keyed items are still what they say
    assert!(contradiction(
        &check(&db, open_a_str, a_int),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, a_str_b, open_a_int),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, open_a_twice, a_int),
        Contradiction::Excess(1)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn required_items_before_the_dynamic_schema_are_checked() {
    use Multiplicity::{Optional as Opt, Required as Req};
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let unknown = include(Req, db.unknown_schema());
    let open_int = items(&db, vec![positional(Req, int), unknown.clone()]);
    let open_strs = items(
        &db,
        vec![positional(Req, str), positional(Req, str), unknown.clone()],
    );
    let ints = items(&db, vec![positional(Req, int)]);
    let int_str = items(&db, vec![positional(Req, int), positional(Req, str)]);
    let strs = items(&db, vec![positional(Req, str)]);
    let maybe_str = items(&db, vec![positional(Opt, str)]);
    let empty = items(&db, vec![]);
    db.seal();
    for (x, y) in [(int_str, open_int), (ints, open_int), (open_int, ints)] {
        assert_eq!(check(&db, x, y).status, Status::Proven, "{x:?} <: {y:?}");
    }
    assert!(contradiction(
        &check(&db, strs, open_int),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, open_int, strs),
        Contradiction::UnrelatedNominals
    ));
    assert!(contradiction(
        &check(&db, empty, open_int),
        Contradiction::Missing(0)
    ));
    assert!(contradiction(
        &check(&db, open_strs, maybe_str),
        Contradiction::Excess(1)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn positional_items_are_not_int_keyed_items() {
    use Multiplicity::{Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = int(&mut db);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    let one = items(&db, vec![positional(Req, int)]);
    let by_int = items(&db, vec![keyed(Rep, int, int)]);
    let by_sym = items(&db, vec![keyed(Rep, sym, int)]);
    let a = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("a"))));
    let named_by_int = items(&db, vec![keyed(Req, a, int), keyed(Rep, int, int)]);
    db.seal();
    // Schema subtyping doesn't promote positions; only item projections do
    for expected in [by_int, named_by_int, by_sym] {
        let outcome = check(&db, one, expected);
        assert_eq!(outcome.status, Status::Contradicted, "{outcome:?}");
    }
    assert!(contradiction(
        &check(&db, one, by_int),
        Contradiction::Excess(0)
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_remainder_admitting_a_literal_key_takes_its_further_items() {
    use Multiplicity::{Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let int = int(&mut db);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let base = nominal(&mut db, "A", vec![], vec![]);
    let derived = nominal(&mut db, "B", vec![], vec![base]);
    let from = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("from"))));
    // A method's `(self, :from, ...args)`: the rest may hold another `from`,
    // which the other's rest admits
    let method = |receiver| {
        let params = items(
            &db,
            vec![
                positional(Req, receiver),
                keyed(Req, from, str),
                positional(Rep, int),
                keyed(Rep, sym, int),
            ],
        );
        db.intern(Type::Function(Function {
            params,
            result: int,
            input: None,
            output: None,
            diverges: false,
        }))
    };
    let on_base = method(base);
    let on_derived = method(derived);
    let with_rest = items(&db, vec![keyed(Req, from, str), keyed(Rep, sym, int)]);
    let only = items(&db, vec![keyed(Req, from, str)]);
    let twice = items(&db, vec![keyed(Req, from, str), keyed(Req, from, str)]);
    db.seal();
    let outcome = check(&db, on_base, on_derived);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    // The rest's other keys still need somewhere to go
    assert!(contradiction(
        &check(&db, with_rest, only),
        Contradiction::Excess(1)
    ));
    // Without a remainder there is nowhere for another `from` to go
    assert!(contradiction(
        &check(&db, twice, only),
        Contradiction::Excess(1)
    ));
    // Either `from` may be the one the remainder takes, so both must fit it
    assert!(contradiction(
        &check(&db, twice, with_rest),
        Contradiction::UnrelatedNominals
    ));
}

/// A schema reference to slot `slot` of the innermost group
fn pack(db: &Database, slot: usize) -> TypeId {
    db.intern(Type::Bound {
        reference: BoundRef::new(0, slot),
        kind: Kind::Schema,
    })
}

fn map(db: &Database, packs: &[TypeId], pattern: TypeId) -> TypeId {
    db.mapped(Mapping {
        packs: packs.iter().copied().collect(),
        key: None,
        value: pattern,
    })
}

/// A schema alias over schema binders whose body is `body`, applied to `args`,
/// so a mapping in it is viewed with its packs substituted
fn applied(db: &mut Database, name: &str, body: TypeId, args: &[TypeId]) -> TypeId {
    let binders = args
        .iter()
        .map(|_| bounded(Kind::Schema, Binding::Positional, None))
        .collect();
    let body = quantified(db, binders, body);
    let (id, alias, mut source) = reserve(db, DeclKind::Alias, name);
    source.result_kind = Kind::Schema;
    populate(db, id, source, body, vec![]);
    db.intern(Type::Apply {
        base: alias,
        args: args.iter().copied().map(Argument::Positional).collect(),
        kind: Kind::Schema,
    })
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_over_known_packs_relates_item_by_item() {
    use Multiplicity::{Optional as Opt, Required as Req};
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let pair = nominal(
        &mut db,
        "Pair",
        vec![binder(Variance::Covariant), binder(Variance::Covariant)],
        vec![],
    );
    let key = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("k"))));
    let item = reference(&db, 0, 0);
    let boxes = map(&db, &[pack(&db, 0)], apply(&db, boxed, &[item]));
    let pairs = map(
        &db,
        &[pack(&db, 0), pack(&db, 1)],
        apply(&db, pair, &[item, reference(&db, 0, 1)]),
    );
    let ints = items(&db, vec![positional(Req, int), positional(Opt, int)]);
    let keyed_int = items(&db, vec![keyed(Req, key, int)]);
    let one = schema(&db, &[int]);
    let two = schema(&db, &[int, int]);
    let unknown = db.unknown_schema();
    let mapped = |db: &mut Database, name, body, args: &[TypeId]| {
        let applied = applied(db, name, body, args);
        items(db, vec![include(Req, applied)])
    };
    let boxed_ints = mapped(&mut db, "BoxedInts", boxes, &[ints]);
    let boxed_key = mapped(&mut db, "BoxedKey", boxes, &[keyed_int]);
    let boxed_unknown = mapped(&mut db, "BoxedUnknown", boxes, &[unknown]);
    let paired = mapped(&mut db, "Paired", pairs, &[one, one]);
    let misaligned = mapped(&mut db, "Misaligned", pairs, &[one, two]);
    let box_num = apply(&db, boxed, &[num]);
    let box_nums = items(
        &db,
        vec![positional(Req, box_num), positional(Opt, box_num)],
    );
    let key_box_num = items(&db, vec![keyed(Req, key, box_num)]);
    let pair_ints = schema(&db, &[apply(&db, pair, &[int, int])]);
    let box_one = schema(&db, &[box_num]);
    db.seal();
    for (a, b) in [
        (boxed_ints, box_nums),
        (boxed_key, key_box_num),
        (boxed_unknown, box_one),
        (paired, pair_ints),
    ] {
        assert_eq!(check(&db, a, b).status, Status::Proven, "{a:?} <: {b:?}");
    }
    assert!(contradiction(
        &check(&db, boxed_ints, box_one),
        Contradiction::Excess(0)
    ));
    assert!(contradiction(
        &check(&db, misaligned, pair_ints),
        Contradiction::MappedPacks
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_over_a_rigid_pairs_up_or_stands_for_its_bound() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let cell = nominal(&mut db, "Cell", vec![binder(Variance::Invariant)], vec![]);
    let item = reference(&db, 0, 0);
    let ints = items(&db, vec![positional(Multiplicity::Repeated, int)]);
    let mapped = |db: &Database, base| {
        let mapping = map(db, &[pack(db, 0)], apply(db, base, &[item]));
        items(db, vec![include(Req, mapping)])
    };
    let boxes = mapped(&db, boxed);
    let cells = mapped(&db, cell);
    let rest = |db: &Database, base, of| {
        items(
            db,
            vec![positional(Multiplicity::Repeated, apply(db, base, &[of]))],
        )
    };
    let box_nums = rest(&db, boxed, num);
    let cell_ints = rest(&db, cell, int);
    let box_int = schema(&db, &[apply(&db, boxed, &[int])]);
    let anything = items(&db, vec![positional(Multiplicity::Repeated, db.top())]);
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![bounded(
            Kind::Schema,
            Binding::Rest(Rest::Positional),
            Some(ints),
        )],
        body,
    );
    db.seal();
    assert_eq!(under(&db, f, boxes, boxes).status, Status::Proven);
    // A covariant pattern maps the pack's bound to a bound of the mapping
    assert_eq!(under(&db, f, boxes, box_nums).status, Status::Proven);
    assert!(residual(
        &under(&db, f, cells, cell_ints),
        Residual::Unsupported(
            "a mapping over a rigid that its pattern doesn't preserve the order of"
        )
    ));
    // Unless the expected side takes any item in the mapping's lanes
    assert_eq!(under(&db, f, cells, anything).status, Status::Proven);
    // Nothing but itself is known to be below the mapping
    assert!(contradiction(
        &under(&db, f, box_int, boxes),
        Contradiction::Rigid
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_over_several_rigids_pairs_up_or_stands_for_their_bounds() {
    use Multiplicity::{Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    let covariant = || binder(Variance::Covariant);
    let pair = nominal(&mut db, "Pair", vec![covariant(), covariant()], vec![]);
    let boxed = nominal(&mut db, "Box", vec![covariant()], vec![]);
    let (us, vs) = (reference(&db, 0, 0), reference(&db, 0, 1));
    let packs = [pack(&db, 0), pack(&db, 1)];
    // {...Pair[Us, Vs]} and {...(Ks): Box[Vs]}
    let pairs = items(
        &db,
        vec![include(Req, map(&db, &packs, apply(&db, pair, &[us, vs])))],
    );
    let keyed_mapping = db.mapped(Mapping {
        packs: packs.iter().copied().collect(),
        key: Some(us),
        value: apply(&db, boxed, &[vs]),
    });
    let boxes = items(&db, vec![include(Req, keyed_mapping)]);
    let ints = items(&db, vec![positional(Rep, int)]);
    let pair_nums = items(&db, vec![positional(Rep, apply(&db, pair, &[num, num]))]);
    let body = function(&db, &[], db.top());
    let bound = |rest| bounded(Kind::Schema, Binding::Rest(rest), Some(ints));
    let positional_f = generic(
        &mut db,
        vec![bound(Rest::Positional), bound(Rest::Positional)],
        body,
    );
    let syms = items(&db, vec![positional(Rep, sym)]);
    let keyed_f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Positional), Some(syms)),
            bound(Rest::Positional),
        ],
        body,
    );
    db.seal();
    // Without a counterpart, the mapping stands for the mapping over the bounds
    assert_eq!(
        under(&db, positional_f, pairs, pair_nums).status,
        Status::Proven
    );
    // Against the same pattern over packs being inferred, each pack is the
    // rigid it pairs with
    for (decl, schema) in [(positional_f, pairs), (keyed_f, boxes)] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let rigids = s.rigid_environment(decl);
        let mut pack_variable = || s.infer_kind(Kind::Schema, Rest::Positional);
        let variables = [pack_variable(), pack_variable()];
        let inferred = s.intern_environment(s.empty_environment(), variables.to_vec());
        let (actual, expected) = (s.view(schema, rigids), s.view(schema, inferred));
        s.constrain(actual, expected, Provenance::default());
        s.solve();
        let outcomes = default_all(&mut s);
        assert!(
            outcomes.iter().all(|o| o.status == Status::Proven),
            "{outcomes:?}"
        );
        for (slot, variable) in variables.into_iter().enumerate() {
            let rigid = s.view(pack(&db, slot), rigids);
            assert_eq!(s.resolve(variable), s.resolve(rigid));
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_over_a_pack_being_inferred_chooses_it_from_the_items() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let mapping = map(
        &db,
        &[pack(&db, 0)],
        apply(&db, boxed, &[reference(&db, 0, 0)]),
    );
    let params = items(&db, vec![include(Multiplicity::Required, mapping)]);
    let takes = |db: &Database, params| {
        db.intern(Type::Function(Function {
            params,
            result: db.top(),
            input: None,
            output: None,
            diverges: false,
        }))
    };
    // [*Us] (...Box[Us]) -> Value
    let generic = quantified(
        &db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Positional), None)],
        takes(&db, params),
    );
    let concrete = takes(&db, schema(&db, &[apply(&db, boxed, &[int])]));
    db.seal();
    assert_eq!(check(&db, generic, generic).status, Status::Proven);
    assert_ne!(check(&db, generic, concrete).status, Status::Contradicted);
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        generic,
        &[CallArg::Positional(apply(&db, boxed, &[int]))],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(packs, vec![Ok(schema(&db, &[int]))]);
}

/// An argument of [`invert_call`]
enum CallArg {
    Positional(TypeId),
    Keyword(SymbolId, TypeId),
    Spread(TypeId),
}

/// Call `callee` with `args`, giving `result` if any, and default what is
/// left, those without lower bounds to their upper bounds as a flow driver's
/// last rounds do. Returns the solver, each schema variable's solution in creation
/// order, which puts an instantiation's packs first, and the outcomes.
fn invert_call<'db>(
    db: &'db Database,
    gas: &'db Gas,
    callee: TypeId,
    args: &[CallArg],
    result: Option<TypeId>,
) -> (Solver<'db>, Vec<Result<TypeId, Residual>>, Vec<Outcome>) {
    let mut s = Solver::new(db, gas);
    let result = match result {
        Some(ty) => s.closed(ty),
        None => s.infer(),
    };
    let args: Vec<_> = args
        .iter()
        .map(|arg| match *arg {
            CallArg::Positional(ty) => CallArgument::Positional(s.closed(ty)),
            CallArg::Keyword(key, ty) => CallArgument::Keyword(key, s.closed(ty)),
            CallArg::Spread(ty) => CallArgument::Spread(s.closed(ty)),
        })
        .collect();
    let callee = s.closed(callee);
    constrain_call(&mut s, callee, &args, result, None);
    s.solve();
    let mut outcomes = default_all(&mut s);
    loop {
        let bare: Vec<_> = s.unresolved().filter(|&id| s.ungrounded(id)).collect();
        let progress = bare
            .into_iter()
            .filter(|&id| s.default_upper(id).is_ok())
            .count();
        if progress == 0 {
            break;
        }
        outcomes = default_all(&mut s);
    }
    let packs = (0..s.variable_count())
        .map(InferVarId::new)
        .filter(|&id| s.variable(id).kind == Kind::Schema)
        .map(|id| s.reify(Term::Infer(id)))
        .collect();
    (s, packs, outcomes)
}

/// `[*Us] (...pattern) -> result` over one pack, or two with `two`
fn mapping_callee(db: &Database, rest: Rest, two: bool, pattern: TypeId, result: TypeId) -> TypeId {
    let packs: Vec<_> = (0..if two { 2 } else { 1 })
        .map(|slot| pack(db, slot))
        .collect();
    let params = items(
        db,
        vec![include(Multiplicity::Required, map(db, &packs, pattern))],
    );
    quantified(
        db,
        packs
            .iter()
            .map(|_| bounded(Kind::Schema, Binding::Rest(rest), None))
            .collect(),
        db.intern(Type::Function(Function {
            params,
            result,
            input: None,
            output: None,
            diverges: false,
        })),
    )
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn several_packs_take_one_item_each_per_position() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let covariant = || binder(Variance::Covariant);
    let pair = nominal(&mut db, "Pair", vec![covariant(), covariant()], vec![]);
    let pattern = apply(&db, pair, &[reference(&db, 0, 0), reference(&db, 0, 1)]);
    // [*Us, *Vs] (...Pair[Us, Vs]) -> Value
    let callee = mapping_callee(&db, Rest::Positional, true, pattern, db.top());
    let args = [
        CallArg::Positional(apply(&db, pair, &[int, str])),
        CallArg::Positional(apply(&db, pair, &[str, int])),
    ];
    db.seal();
    let (_, packs, outcomes) = invert_call(&db, &Gas::default(), callee, &args, None);
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(
        packs,
        vec![Ok(schema(&db, &[int, str])), Ok(schema(&db, &[str, int]))]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_pack_item_keeps_its_items_key_and_multiplicity() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let pattern = apply(&db, boxed, &[reference(&db, 0, 0)]);
    let keyed_callee = mapping_callee(&db, Rest::Keyed, false, pattern, db.top());
    let positional_callee = mapping_callee(&db, Rest::Positional, false, pattern, db.top());
    let a = db.intern_symbol("a");
    let a_key = db.intern(Type::Literal(Literal::Sym(a)));
    let spread = items(
        &db,
        vec![
            positional(Multiplicity::Required, apply(&db, boxed, &[int])),
            positional(Multiplicity::Repeated, apply(&db, boxed, &[str])),
        ],
    );
    let maybe = items(
        &db,
        vec![positional(
            Multiplicity::Optional,
            apply(&db, boxed, &[int]),
        )],
    );
    db.seal();
    // [**Ks] (...Box[Ks]) -> Value, called with a: Box[Int]
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        keyed_callee,
        &[CallArg::Keyword(a, apply(&db, boxed, &[int]))],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(
        packs,
        vec![Ok(items(
            &db,
            vec![keyed(Multiplicity::Required, a_key, int)]
        ))]
    );
    // Called with ...(Box[Int], *Box[Str])
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        positional_callee,
        &[CallArg::Spread(spread)],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(
        packs,
        vec![Ok(items(
            &db,
            vec![
                positional(Multiplicity::Required, int),
                positional(Multiplicity::Repeated, str),
            ]
        ))]
    );
    // Called with ...(?Box[Int])
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        positional_callee,
        &[CallArg::Spread(maybe)],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(
        packs,
        vec![Ok(items(
            &db,
            vec![positional(Multiplicity::Optional, int)]
        ))]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_pack_item_the_pattern_doesnt_use_falls_back_to_its_bound() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let box_int = apply(&db, boxed, &[int]);
    // [*Us] (...Box[Int]) -> Value
    let callee = mapping_callee(&db, Rest::Positional, false, box_int, db.top());
    db.seal();
    let args = [CallArg::Positional(box_int), CallArg::Positional(box_int)];
    let (_, packs, outcomes) = invert_call(&db, &Gas::default(), callee, &args, None);
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(packs, vec![Ok(schema(&db, &[db.top(), db.top()]))]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_inverted_pack_is_exactly_its_items() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let pattern = apply(&db, boxed, &[reference(&db, 0, 0)]);
    // [*Us] (...Box[Us]) -> (...Us) -> Value
    let takes = db.intern(Type::Function(Function {
        params: items(&db, vec![include(Multiplicity::Required, pack(&db, 0))]),
        result: db.top(),
        input: None,
        output: None,
        diverges: false,
    }));
    let callee = mapping_callee(&db, Rest::Positional, false, pattern, takes);
    let expected = function(&db, &[int, int], db.top());
    db.seal();
    // A result taking two items would need a pack of two
    let (_, _, outcomes) = invert_call(
        &db,
        &Gas::default(),
        callee,
        &[CallArg::Positional(apply(&db, boxed, &[int]))],
        Some(expected),
    );
    assert!(
        outcomes.iter().any(|o| o.status == Status::Contradicted),
        "{outcomes:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_dynamic_item_gives_a_dynamic_pack() {
    let mut db = Database::new();
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let pattern = apply(&db, boxed, &[reference(&db, 0, 0)]);
    let callee = mapping_callee(&db, Rest::Positional, false, pattern, db.top());
    db.seal();
    let unknown = db.unknown_schema();
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        callee,
        &[CallArg::Spread(unknown)],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(
        packs,
        vec![Ok(items(
            &db,
            vec![include(Multiplicity::Required, unknown)]
        ))]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_actual_mapping_over_a_pack_being_inferred_waits_for_it() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let mapping = map(
        &db,
        &[pack(&db, 0)],
        apply(&db, boxed, &[reference(&db, 0, 0)]),
    );
    // [*Us] f@((...Box[Us]) -> Value) -> Value
    let callback = db.intern(Type::Function(Function {
        params: items(&db, vec![include(Multiplicity::Required, mapping)]),
        result: db.top(),
        input: None,
        output: None,
        diverges: false,
    }));
    let callee = quantified(
        &db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Positional), None)],
        function(&db, &[callback], db.top()),
    );
    let arg = function(&db, &[apply(&db, boxed, &[int])], db.top());
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let result = s.infer();
    let callee = s.closed(callee);
    let arg = CallArgument::Positional(s.closed(arg));
    constrain_call(&mut s, callee, &[arg], result, None);
    let outcome = s.solve().remove(0);
    assert!(residual(&outcome, Residual::Inference), "{outcome:?}");
}

/// `(...params) -> Value`
fn takes(db: &Database, params: Vec<SchemaItem>) -> TypeId {
    db.intern(Type::Function(Function {
        params: items(db, params),
        result: db.top(),
        input: None,
        output: None,
        diverges: false,
    }))
}

/// The statuses of calling `callee` with each list of arguments
fn statuses(db: &Database, callee: TypeId, calls: &[&[CallArg]]) -> Vec<Status> {
    calls
        .iter()
        .map(|args| {
            let (_, _, outcomes) = invert_call(db, &Gas::default(), callee, args, None);
            outcomes
                .iter()
                .map(|o| o.status)
                .find(|&status| status != Status::Proven)
                .unwrap_or(Status::Proven)
        })
        .collect()
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rest_holds_the_items_left_over_as_values() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let rest = items(
        &db,
        vec![
            positional(Multiplicity::Optional, int),
            positional(Multiplicity::Repeated, str),
        ],
    );
    let strs = items(&db, vec![positional(Multiplicity::Repeated, str)]);
    let ints = items(&db, vec![positional(Multiplicity::Repeated, int)]);
    // (...{?Int, *Str}), (Int, ...{?Int, *Str}) and (Int, ?Int, ...{?Int, *Str})
    let f = takes(&db, vec![include(Multiplicity::Required, rest)]);
    let g = takes(
        &db,
        vec![
            positional(Multiplicity::Required, int),
            include(Multiplicity::Required, rest),
        ],
    );
    let h = takes(
        &db,
        vec![
            positional(Multiplicity::Required, int),
            positional(Multiplicity::Optional, int),
            include(Multiplicity::Required, rest),
        ],
    );
    db.seal();
    use CallArg::{Positional as P, Spread as S};
    let proven = |n| vec![Status::Proven; n];
    assert_eq!(
        statuses(
            &db,
            f,
            &[&[P(str)], &[S(strs)], &[P(int), P(str), P(str)], &[]]
        ),
        proven(4)
    );
    assert_eq!(
        statuses(&db, f, &[&[P(int), P(int)]]),
        [Status::Contradicted]
    );
    assert_eq!(
        statuses(&db, g, &[&[P(int), S(strs)], &[P(int), P(str)], &[P(int)]]),
        proven(3)
    );
    assert_eq!(statuses(&db, g, &[&[P(str)]]), [Status::Contradicted]);
    // The optional parameter takes the second item, if there is one
    assert_eq!(
        statuses(
            &db,
            h,
            &[
                &[P(int), P(int), P(int), P(str)],
                &[P(int), S(strs)],
                &[P(int), P(int), S(strs)],
            ]
        ),
        [Status::Proven, Status::Contradicted, Status::Proven]
    );
    // ...(*Int) leaves `{*Int}`, which `{?Int, *Str}` doesn't hold
    assert_eq!(
        statuses(&db, h, &[&[P(int), S(ints)]]),
        [Status::Contradicted]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_keyed_rest_takes_the_keys_parameters_dont() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let [image, headers, add, typo] = ["image", "headers", "add", "typo"].map(|name| {
        let symbol = db.intern_symbol(name);
        (symbol, db.intern(Type::Literal(Literal::Sym(symbol))))
    });
    let options = items(
        &db,
        vec![
            keyed(Multiplicity::Optional, headers.1, int),
            keyed(Multiplicity::Repeated, add.1, str),
        ],
    );
    let images = items(&db, vec![keyed(Multiplicity::Repeated, image.1, int)]);
    // (?image: Str, ...{?headers: Int, *add: Str}) and
    // (?image: Str, ...{*image: Int})
    let f = takes(
        &db,
        vec![
            keyed(Multiplicity::Optional, image.1, str),
            include(Multiplicity::Required, options),
        ],
    );
    let g = takes(
        &db,
        vec![
            keyed(Multiplicity::Optional, image.1, str),
            include(Multiplicity::Required, images),
        ],
    );
    db.seal();
    use CallArg::Keyword as K;
    assert_eq!(
        statuses(
            &db,
            f,
            &[
                &[
                    K(image.0, str),
                    K(headers.0, int),
                    K(add.0, str),
                    K(add.0, str)
                ],
                &[K(headers.0, str)],
                &[K(typo.0, int)],
            ]
        ),
        [Status::Proven, Status::Contradicted, Status::Contradicted]
    );
    // The parameter takes the first item of its key, and the rest the others
    assert_eq!(
        statuses(
            &db,
            g,
            &[
                &[K(image.0, str), K(image.0, int), K(image.0, int)],
                &[K(image.0, int)],
            ]
        ),
        [Status::Proven, Status::Contradicted]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_pack_being_inferred_and_a_keyed_rest_take_their_own_lanes() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let a = db.intern_symbol("a");
    let a_key = db.intern(Type::Literal(Literal::Sym(a)));
    let options = items(&db, vec![keyed(Multiplicity::Optional, a_key, int)]);
    // [*Ts] (...Ts, ...{?a: Int}) -> Value
    let callee = quantified(
        &db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Positional), None)],
        takes(
            &db,
            vec![
                include(Multiplicity::Required, pack(&db, 0)),
                include(Multiplicity::Required, options),
            ],
        ),
    );
    db.seal();
    use CallArg::{Keyword as K, Positional as P};
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        callee,
        &[P(int), P(str), K(a, int)],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(packs, vec![Ok(schema(&db, &[int, str]))]);
    assert_eq!(
        statuses(&db, callee, &[&[P(int), K(a, str)]]),
        [Status::Contradicted]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rest_with_a_rigid_in_it_is_spliced() {
    let mut db = Database::new();
    let int = int(&mut db);
    let ts = pack(&db, 0);
    // {Int, ...{Int, ...Ts}} below itself, as parameters, where `Ts` is rigid
    let rest = items(
        &db,
        vec![
            positional(Multiplicity::Required, int),
            include(Multiplicity::Required, ts),
        ],
    );
    let params = items(
        &db,
        vec![
            positional(Multiplicity::Required, int),
            include(Multiplicity::Required, rest),
        ],
    );
    let args = items(
        &db,
        vec![
            positional(Multiplicity::Required, int),
            positional(Multiplicity::Required, int),
            include(Multiplicity::Required, ts),
        ],
    );
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Positional), None)],
        body,
    );
    db.seal();
    assert_eq!(under(&db, f, args, params).status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_positional_and_a_keyed_mapping_invert_apart() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let a = db.intern_symbol("a");
    let a_key = db.intern(Type::Literal(Literal::Sym(a)));
    let pattern = apply(&db, boxed, &[reference(&db, 0, 0)]);
    // [*Us, **Ks] (...Box[Us], ...Box[Ks]) -> Value
    let callee = quantified(
        &db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Positional), None),
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
        ],
        takes(
            &db,
            vec![
                include(Multiplicity::Required, map(&db, &[pack(&db, 0)], pattern)),
                include(Multiplicity::Required, map(&db, &[pack(&db, 1)], pattern)),
            ],
        ),
    );
    db.seal();
    use CallArg::{Keyword as K, Positional as P};
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        callee,
        &[
            P(apply(&db, boxed, &[int])),
            P(apply(&db, boxed, &[str])),
            K(a, apply(&db, boxed, &[str])),
        ],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(
        packs,
        vec![
            Ok(schema(&db, &[int, str])),
            Ok(items(&db, vec![keyed(Multiplicity::Required, a_key, str)])),
        ]
    );
}

/// `[*Ss] ((...inner) -> Value) -> Value`, over `packs` packs of `rest`'s
/// lanes
fn applies(db: &Database, rest: Rest, packs: usize, inner: Vec<SchemaItem>) -> TypeId {
    quantified(
        db,
        (0..packs)
            .map(|_| bounded(Kind::Schema, Binding::Rest(rest), None))
            .collect(),
        takes(
            db,
            vec![positional(Multiplicity::Required, takes(db, inner))],
        ),
    )
}

/// The outcomes of calling `callee` with `passed`, before anything is defaulted
fn undefaulted(db: &Database, callee: TypeId, passed: TypeId) -> Vec<Outcome> {
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    let callee = s.closed(callee);
    let args = [CallArgument::Positional(s.closed(passed))];
    let result = s.infer();
    constrain_call(&mut s, callee, &args, result, None);
    s.solve()
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_actual_pack_is_left_the_positional_items_around_the_others() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let s = || include(Multiplicity::Required, pack(&db, 0));
    let required = |ty| positional(Multiplicity::Required, ty);
    // [*S] ((Int, ...S) -> Value) -> Value, (...S, Int), and (Int, ...S, Int)
    let leading = applies(&db, Rest::Positional, 1, vec![required(int), s()]);
    let trailing = applies(&db, Rest::Positional, 1, vec![s(), required(int)]);
    let both = applies(
        &db,
        Rest::Positional,
        1,
        vec![required(int), s(), required(int)],
    );
    let int_str = takes(&db, vec![required(int), required(str)]);
    let str_int = takes(&db, vec![required(str), required(int)]);
    let int_opt = takes(
        &db,
        vec![required(int), positional(Multiplicity::Optional, str)],
    );
    let surrounded = takes(&db, vec![required(int), required(str), required(int)]);
    let optional = items(&db, vec![positional(Multiplicity::Optional, str)]);
    db.seal();
    for (callee, passed, left) in [
        (leading, int_str, schema(&db, &[str])),
        (trailing, str_int, schema(&db, &[str])),
        (leading, int_opt, optional),
        (both, surrounded, schema(&db, &[str])),
    ] {
        let (_, packs, outcomes) = invert_call(
            &db,
            &Gas::default(),
            callee,
            &[CallArg::Positional(passed)],
            None,
        );
        assert!(
            outcomes.iter().all(|o| o.status == Status::Proven),
            "{outcomes:?}"
        );
        assert_eq!(packs, vec![Ok(left)]);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_actual_pack_is_left_the_keys_the_others_dont_name() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let [a, b] = ["a", "b"].map(|name| {
        let symbol = db.intern_symbol(name);
        db.intern(Type::Literal(Literal::Sym(symbol)))
    });
    let required = |key, value| keyed(Multiplicity::Required, key, value);
    // [**S] ((a: Int, ...S) -> Value) -> Value
    let callee = applies(
        &db,
        Rest::Keyed,
        1,
        vec![
            required(a, int),
            include(Multiplicity::Required, pack(&db, 0)),
        ],
    );
    let passed = takes(&db, vec![required(b, str), required(a, int)]);
    // With `a` twice, the first binds the named parameter and the pack is
    // left the second
    let twice = takes(&db, vec![required(a, int), required(a, int)]);
    let left = items(&db, vec![required(b, str)]);
    let second = items(&db, vec![required(a, int)]);
    db.seal();
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        callee,
        &[CallArg::Positional(passed)],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(packs, vec![Ok(left)]);
    let (_, packs, outcomes) = invert_call(
        &db,
        &Gas::default(),
        callee,
        &[CallArg::Positional(twice)],
        None,
    );
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    assert_eq!(packs, vec![Ok(second)]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn several_actual_packs_wait_and_a_short_expected_lane_contradicts() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let required = |ty| positional(Multiplicity::Required, ty);
    // [*P, *S] ((...P, ...S) -> Value) -> Value
    let split = applies(
        &db,
        Rest::Positional,
        2,
        vec![
            include(Multiplicity::Required, pack(&db, 0)),
            include(Multiplicity::Required, pack(&db, 1)),
        ],
    );
    // [*S] ((Int, Str, ...S) -> Value) -> Value
    let long = applies(
        &db,
        Rest::Positional,
        1,
        vec![
            required(int),
            required(str),
            include(Multiplicity::Required, pack(&db, 0)),
        ],
    );
    let int_str = takes(&db, vec![required(int), required(str)]);
    let only_int = takes(&db, vec![required(int)]);
    db.seal();
    let outcomes = undefaulted(&db, split, int_str);
    assert!(
        outcomes.iter().any(|o| residual(o, Residual::Inference)),
        "{outcomes:?}"
    );
    assert_eq!(
        statuses(&db, long, &[&[CallArg::Positional(only_int)]]),
        [Status::Contradicted]
    );
}

/// `(...params) -> Value` with `packs` as the innermost group, which
/// [`pack`] refers to
fn takes_packs(s: &Solver<'_>, params: Vec<SchemaItem>, packs: &[Term]) -> Term {
    let ty = takes(s.db, params);
    let environment = s.intern_environment(s.empty_environment(), packs.to_vec());
    s.view(ty, environment)
}

/// The outcomes, before and after defaulting, of relating `(...actual) ->
/// Value` to `(...expected) -> Value`
/// over schema variables `S` and `T`, slots 0 of each, with `{k: low}` below
/// `S` and `T` below `{k: high}`. The parameter lists relate contravariantly,
/// so `expected`'s items are the actual side of the schema obligation.
fn through(
    db: &Database,
    actual: Vec<SchemaItem>,
    expected: Vec<SchemaItem>,
    low: TypeId,
    high: TypeId,
) -> (Vec<Outcome>, Vec<Outcome>) {
    let k = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("k"))));
    let only = |value| items(db, vec![keyed(Multiplicity::Required, k, value)]);
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    let [t, u] = [(); 2].map(|_| s.infer_kind(Kind::Schema, Rest::Keyed));
    let a = takes_packs(&s, actual, &[u]);
    let b = takes_packs(&s, expected, &[t]);
    s.constrain(a, b, Provenance::default());
    s.constrain(s.closed(only(low)), t, Provenance::default());
    s.constrain(u, s.closed(only(high)), Provenance::default());
    let solved = s.solve();
    (solved, default_all(&mut s))
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn forced_items_peel_and_lone_variables_relate() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let sym = nominal(&mut db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let j = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("j"))));
    db.seal();
    let s = || include(Req, pack(&db, 0));
    // {Int, **S} <: {Num, **T} gives Int <: Num and S <: T
    let actual = || vec![positional(Req, num), s()];
    let expected = || vec![positional(Req, int), s()];
    let (_, outcomes) = through(&db, actual(), expected(), int, num);
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    let (_, outcomes) = through(&db, actual(), expected(), num, int);
    assert!(
        outcomes.iter().any(|o| o.status == Status::Contradicted),
        "{outcomes:?}"
    );
    // The same key peels wherever it is: {j: Int, **S} <: {**T, j: Num}
    let actual = || vec![s(), keyed(Req, j, num)];
    let expected = || vec![keyed(Req, j, int), s()];
    let (_, outcomes) = through(&db, actual(), expected(), int, num);
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    let (_, outcomes) = through(&db, actual(), expected(), num, int);
    assert!(
        outcomes.iter().any(|o| o.status == Status::Contradicted),
        "{outcomes:?}"
    );
    // After an actual variable, which may hold the key first, it doesn't, and
    // waits for the variable: {**S, j: Int} <: {j: Num, **T}
    let actual = vec![keyed(Req, j, num), s()];
    let expected = vec![s(), keyed(Req, j, int)];
    let (outcomes, _) = through(&db, actual, expected, int, num);
    assert!(residual(&outcomes[0], Residual::Inference), "{outcomes:?}");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn an_optional_head_takes_a_required_item_only_where_nothing_required_follows() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let s = |db: &Database, items: Vec<SchemaItem>| self::items(db, items);
    let one_str = s(&db, vec![positional(Req, str)]);
    let one_int = s(&db, vec![positional(Req, int)]);
    // (?Int, Str) isn't a `def`'s order, but an overload may have it; by
    // count, a lone item is Str
    let skipped = s(&db, vec![positional(Opt, int), positional(Req, str)]);
    let optional = s(&db, vec![positional(Opt, num), positional(Rep, str)]);
    db.seal();
    assert_eq!(check(&db, one_str, skipped).status, Status::Proven);
    assert_eq!(check(&db, one_int, optional).status, Status::Proven);
    assert!(contradiction(
        &check(&db, one_str, optional),
        Contradiction::UnrelatedNominals
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_lone_variable_relates_to_a_rigid_beside_peels_and_pairs() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let body = function(&db, &[], db.top());
    // Keyed packs K and R, as a rank-2 `curry` forwards
    let f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
        ],
        body,
    );
    // Slots 0 and 1 are K and R, slot 2 a variable T of both lanes
    let led = items(&db, vec![positional(Req, int), include(Req, pack(&db, 1))]);
    let led_t = items(&db, vec![positional(Req, num), include(Req, pack(&db, 2))]);
    let k_t = items(
        &db,
        vec![include(Req, pack(&db, 0)), include(Req, pack(&db, 2))],
    );
    let k_r = items(
        &db,
        vec![include(Req, pack(&db, 0)), include(Req, pack(&db, 1))],
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let rigids = s.rigid_environment(f);
    let mut group = s.frame(rigids).group.clone();
    let r = group[1];
    let t = s.infer_kind(Kind::Schema, Rest::All);
    group.push(t);
    let env = s.intern_environment(s.empty_environment(), group);
    // {Int, **R} <: {Num, **T}: R stands as itself, not as its bound
    s.constrain(s.view(led, env), s.view(led_t, env), Provenance::default());
    // {**K, **T} <: {**K, **R}: T relates to R beside the paired K
    s.constrain(s.view(k_t, env), s.view(k_r, env), Provenance::default());
    let outcomes = s.solve();
    assert!(
        outcomes.iter().all(|o| o.status == Status::Proven),
        "{outcomes:?}"
    );
    let Term::Infer(id) = t else { unreachable!() };
    assert_eq!(s.assignment(id), Some(r));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_variable_across_from_an_unpaired_rigid_splits_around_it() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let extra = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("extra"))));
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None)],
        body,
    );
    // Slot 0 is S, slots 1 and 2 keyed variables X and Y
    let extra_str = items(&db, vec![keyed(Req, extra, str)]);
    let extra_x = vec![keyed(Req, extra, str), include(Req, pack(&db, 1))];
    let y_s = vec![include(Req, pack(&db, 2)), include(Req, pack(&db, 0))];
    // Parameter lists relate contravariantly, so `(...xs) -> _` below
    // `(...ys) -> _` relates `ys` to `xs`
    let (takes_extra_x, takes_y_s) = (takes(&db, extra_x), takes(&db, y_s));
    db.seal();
    // Relate `actual`'s parameters to `expected`'s, with S below X as a
    // fixture's forwarded arguments put it, and default. Gives the outcomes,
    // what X and Y are, and what they should be.
    let relate = |actual, expected| {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let rigids = s.rigid_environment(f);
        let mut group = s.frame(rigids).group.clone();
        let rigid = group[0];
        let x = s.infer_kind(Kind::Schema, Rest::Keyed);
        let y = s.infer_kind(Kind::Schema, Rest::Keyed);
        group.extend([x, y]);
        let env = s.intern_environment(s.empty_environment(), group);
        s.constrain(
            s.view(expected, env),
            s.view(actual, env),
            Provenance::default(),
        );
        s.constrain(rigid, x, Provenance::default());
        s.solve();
        let outcomes = default_all(&mut s);
        let (Term::Infer(x), Term::Infer(y)) = (x, y) else {
            unreachable!()
        };
        let solved = (s.assignment(x), s.assignment(y));
        (outcomes, solved, (rigid, s.closed(extra_str)))
    };
    // {extra: Str, ...X} <: {...Y, ...S}: X is S beside a remainder, and Y
    // takes `extra` beside it, as an injecting fixture's do. Then
    // {...Y, ...S} <: {extra: Str, ...X}: the same, with Y below `extra`, as a
    // consuming fixture's do. Each remainder holds nothing.
    for (actual, expected) in [(takes_extra_x, takes_y_s), (takes_y_s, takes_extra_x)] {
        let (outcomes, (x, y), (rigid, extra_str)) = relate(actual, expected);
        assert!(
            outcomes.iter().all(|o| o.status == Status::Proven),
            "{outcomes:?}"
        );
        assert_eq!((x, y), (Some(rigid), Some(extra_str)));
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rigid_pairs_with_itself_beside_a_variable_on_either_side() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None)],
        body,
    );
    // Slot 0 is K, slots 1 and 2 keyed variables T and U
    let k = pack(&db, 0);
    let k_only = items(&db, vec![include(Req, k)]);
    let k_t = items(&db, vec![include(Req, k), include(Req, pack(&db, 1))]);
    let k_u = items(&db, vec![include(Req, k), include(Req, pack(&db, 2))]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let rigids = s.rigid_environment(f);
    let mut group = s.frame(rigids).group.clone();
    let t = s.infer_kind(Kind::Schema, Rest::Keyed);
    let u = s.infer_kind(Kind::Schema, Rest::Keyed);
    group.extend([t, u]);
    let env = s.intern_environment(s.empty_environment(), group);
    // {...K, ...T} <: {...K}: K pairs, rather than the expected side
    // collapsing to K, and T holds nothing
    s.constrain(s.view(k_t, env), s.view(k_only, env), Provenance::default());
    // K <: {...K, ...U}: K pairs as itself, not as its bound
    s.constrain(s.view(k, env), s.view(k_u, env), Provenance::default());
    // Neither contradicts; each waits only on its variable
    let outcomes = s.solve();
    for outcome in &outcomes {
        assert_eq!(outcome.status, Status::Unresolved, "{outcomes:?}");
        assert!(
            outcome
                .diagnostics
                .iter()
                .all(|d| d.issue == Issue::Residual(Residual::Inference)),
            "{outcomes:?}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_bare_rigid_beside_a_schema_relates_through_its_bound() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let a = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("a"))));
    let body = function(&db, &[], db.top());
    // T, S @ T, and K @ {a: Int}
    let a_int = items(&db, vec![keyed(Req, a, int)]);
    let (t, s_, k) = (pack(&db, 0), pack(&db, 1), pack(&db, 2));
    let f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
            bounded(Kind::Schema, Binding::Positional, Some(t)),
            bounded(Kind::Schema, Binding::Positional, Some(a_int)),
        ],
        body,
    );
    let s_only = items(&db, vec![include(Req, s_)]);
    let t_only = items(&db, vec![include(Req, t)]);
    let a_num_u = items(&db, vec![keyed(Req, a, num), include(Req, pack(&db, 3))]);
    let a_str_u = items(&db, vec![keyed(Req, a, str), include(Req, pack(&db, 3))]);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let rigids = s.rigid_environment(f);
    let mut group = s.frame(rigids).group.clone();
    let u = s.infer_kind(Kind::Schema, Rest::Keyed);
    group.push(u);
    let env = s.intern_environment(s.empty_environment(), group);
    // {...S} <: T: S relates as itself, then through its bound T
    s.constrain(s.view(s_only, env), s.view(t, env), Provenance::default());
    // {...T} <: S: nothing but S is known below S
    s.constrain(s.view(t_only, env), s.view(s_, env), Provenance::default());
    // K <: {a: Num, ...U}: K's bound {a: Int} relates, leaving U to wait for
    // what it holds
    s.constrain(s.view(k, env), s.view(a_num_u, env), Provenance::default());
    // K <: {a: Str, ...U}: its bound's `a` isn't a `Str`
    s.constrain(s.view(k, env), s.view(a_str_u, env), Provenance::default());
    let outcomes = s.solve();
    assert_eq!(outcomes[0].status, Status::Proven, "{outcomes:?}");
    assert!(
        contradiction(&outcomes[1], Contradiction::Rigid),
        "{outcomes:?}"
    );
    assert!(residual(&outcomes[2], Residual::Inference), "{outcomes:?}");
    assert!(
        contradiction(&outcomes[3], Contradiction::UnrelatedNominals),
        "{outcomes:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_lone_actual_variable_relates_to_the_whole_expected_schema() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let body = function(&db, &[], db.top());
    // Keyed packs K and R, as a rank-2 fixture's test function takes
    let f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
        ],
        body,
    );
    // Slots 0 and 1 are K and R, slot 2 a variable T of both lanes
    let t_only = items(&db, vec![include(Req, pack(&db, 2))]);
    let k_r = items(
        &db,
        vec![include(Req, pack(&db, 0)), include(Req, pack(&db, 1))],
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let rigids = s.rigid_environment(f);
    let mut group = s.frame(rigids).group.clone();
    let t = s.infer_kind(Kind::Schema, Rest::All);
    group.push(t);
    let env = s.intern_environment(s.empty_environment(), group);
    // {...T} <: {...K, ...R}: T is bounded by the whole schema, not paired with K
    s.constrain(s.view(t_only, env), s.view(k_r, env), Provenance::default());
    // Only bounded above, T waits for a default
    let outcomes = s.solve();
    assert!(residual(&outcomes[0], Residual::Inference), "{outcomes:?}");
    let Term::Infer(id) = t else { unreachable!() };
    let upper: Vec<Term> = s.bounds(id).upper().collect();
    assert_eq!(upper, vec![s.view(k_r, env)]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_lone_expected_variable_takes_the_whole_actual_schema() {
    use Multiplicity::Required as Req;
    let mut db = Database::new();
    let body = function(&db, &[], db.top());
    let f = generic(
        &mut db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
            bounded(Kind::Schema, Binding::Rest(Rest::Keyed), None),
        ],
        body,
    );
    let t_only = items(&db, vec![include(Req, pack(&db, 2))]);
    let k_r = items(
        &db,
        vec![include(Req, pack(&db, 0)), include(Req, pack(&db, 1))],
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let rigids = s.rigid_environment(f);
    let mut group = s.frame(rigids).group.clone();
    let t = s.infer_kind(Kind::Schema, Rest::All);
    group.push(t);
    let env = s.intern_environment(s.empty_environment(), group);
    // {...K, ...R} <: {...T}: T takes the whole schema
    s.constrain(s.view(k_r, env), s.view(t_only, env), Provenance::default());
    // Only bounded below, T waits for a default
    let outcomes = s.solve();
    assert!(residual(&outcomes[0], Residual::Inference), "{outcomes:?}");
    let Term::Infer(id) = t else { unreachable!() };
    let lower: Vec<Term> = s.bounds(id).lower().collect();
    assert_eq!(lower, vec![s.view(k_r, env)]);
}
