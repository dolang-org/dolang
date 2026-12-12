use super::*;

fn sym(db: &Database, name: &str) -> TypeId {
    db.intern(Type::Literal(Literal::Sym(db.intern_symbol(name))))
}

fn union(db: &Database, types: &[TypeId]) -> TypeId {
    db.intern(Type::Union(
        types.iter().copied().map(UnionMember::Type).collect(),
    ))
}

/// A union of one projection of `schema`
fn projection(db: &Database, member: fn(TypeId) -> UnionMember, schema: TypeId) -> TypeId {
    db.intern(Type::Union(vec![member(schema)].into()))
}

fn schema_reference(db: &Database, slot: usize) -> TypeId {
    db.intern(Type::Bound {
        reference: BoundRef::new(0, slot),
        kind: Kind::Schema,
    })
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn projections_wait_for_their_schema() {
    let db = &mut Database::new();
    let (a, b, c) = (sym(db, "a"), sym(db, "b"), sym(db, "c"));
    let (one, two) = (literal(db, 1), literal(db, 2));
    let closed = items(
        db,
        vec![
            keyed(Multiplicity::Required, a, one),
            keyed(Multiplicity::Required, b, two),
        ],
    );
    let keys = projection(db, UnionMember::Keys, schema_reference(db, 0));
    db.seal();
    for (key, status) in [(a, Status::Proven), (c, Status::Contradicted)] {
        let gas = Gas::default();
        let mut s = Solver::new(db, &gas);
        let u = s.infer_kind(Kind::Schema, Rest::All);
        let env = s.environment(s.empty_environment(), vec![u]);
        s.constrain(s.closed(key), s.view(keys, env), Provenance::default());
        let waiting = s.solve().remove(0);
        assert_eq!(waiting.status, Status::Unresolved);
        assert!(has(&waiting, Residual::Inference.into()));
        s.constrain(s.closed(closed), u, Provenance::default());
        s.constrain(u, s.closed(closed), Provenance::default());
        let outcome = s.solve().remove(0);
        assert_eq!(outcome.status, status, "{key:?}");
        if status == Status::Contradicted {
            assert!(contradiction(&outcome, Contradiction::Outside));
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_projection_of_a_rigid_is_below_that_of_its_bound() {
    let db = &mut Database::new();
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    let (one, two) = (literal(db, 1), literal(db, 2));
    let bound = items(
        db,
        vec![
            keyed(Multiplicity::Required, a, one),
            keyed(Multiplicity::Optional, b, two),
        ],
    );
    let keys = projection(db, UnionMember::Keys, schema_reference(db, 0));
    let index_keys = projection(db, UnionMember::IndexKeys, schema_reference(db, 0));
    let values = projection(db, UnionMember::Values, schema_reference(db, 0));
    let ab = union(db, &[a, b]);
    let one_two = union(db, &[one, two]);
    let decl = generic(
        db,
        vec![bounded(Kind::Schema, Binding::Positional, Some(bound))],
        db.top(),
    );
    db.seal();
    assert_eq!(under(db, decl, keys, ab).status, Status::Proven);
    assert_eq!(under(db, decl, values, one_two).status, Status::Proven);
    // `S` may have both keys, so its keys aren't only `:a:`
    assert!(contradiction(
        &under(db, decl, keys, a),
        Contradiction::DistinctLiterals
    ));
    // A projection is only ever itself above
    assert_eq!(under(db, decl, keys, keys).status, Status::Proven);
    // Indexing accepts every key `S` has
    assert_eq!(under(db, decl, keys, index_keys).status, Status::Proven);
    // Every schema below the bound admits its required key, but may omit the
    // optional one
    assert_eq!(under(db, decl, a, keys).status, Status::Proven);
    assert_eq!(under(db, decl, b, keys).status, Status::Unresolved);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_value_outside_every_member_is_outside_the_union() {
    let db = &mut Database::new();
    let int = int(db);
    let sym_class = nominal(db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym_class);
    let str_class = nominal(db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str_class);
    let bool_class = nominal(db, "Bool", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Bool, bool_class);
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    let (one, two, three) = (literal(db, 1), literal(db, 2), literal(db, 3));
    let ab = union(db, &[a, b]);
    let one_two = union(db, &[one, two]);
    let one_or_str = union(db, &[one, str_class]);
    let (yes, no) = (
        db.intern(Type::Literal(Literal::Bool(true))),
        db.intern(Type::Literal(Literal::Bool(false))),
    );
    let bools = union(db, &[yes, no]);
    db.seal();
    for (actual, expected) in [
        (three, one_two),
        (sym_class, ab),
        (int, one_or_str),
        (str_class, one_two),
    ] {
        assert!(
            contradiction(&check(db, actual, expected), Contradiction::Outside),
            "{actual:?} <: {expected:?}"
        );
    }
    assert_eq!(check(db, one, one_or_str).status, Status::Proven);
    // `Bool` has only its two literals, so they may cover it
    assert_eq!(check(db, bool_class, bools).status, Status::Unresolved);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_union_expansion_is_evaluated_once_substituted() {
    let db = &mut Database::new();
    let (one, two, three) = (literal(db, 1), literal(db, 2), literal(db, 3));
    let pack = schema(db, &[one, two]);
    let expanded = projection(db, UnionMember::Expand, schema_reference(db, 0));
    let one_two = union(db, &[one, two]);
    db.seal();
    for (expected, status) in [(one_two, Status::Proven), (three, Status::Contradicted)] {
        let gas = Gas::default();
        let mut s = Solver::new(db, &gas);
        let env = s.environment(s.empty_environment(), vec![s.closed(pack)]);
        s.constrain(
            s.view(expanded, env),
            s.closed(expected),
            Provenance::default(),
        );
        assert_eq!(s.solve().remove(0).status, status);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn entries_not_evaluated_exclude_what_is_no_tuple() {
    let db = &mut Database::new();
    let tuple = nominal(db, "Tuple", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Tuple, tuple);
    let pair = nominal(db, "Pair", vec![], vec![tuple]);
    let other = nominal(db, "Other", vec![], vec![]);
    let call = function(db, &[other], other);
    // An alias of a function is one
    let named = alias(db, "Call", call);
    let one = literal(db, 1);
    // The entries of a rigid schema, which nothing evaluates
    let entries = projection(db, UnionMember::Entries, schema_reference(db, 0));
    let values = projection(db, UnionMember::Values, schema_reference(db, 0));
    let body = function(db, &[], db.top());
    let pack = bounded(Kind::Schema, Binding::Rest(Rest::All), None);
    let f = generic(db, vec![pack], body);
    db.seal();
    for actual in [other, call, named, one, db.top()] {
        assert!(
            contradiction(&under(db, f, actual, entries), Contradiction::Outside),
            "{actual:?}"
        );
        // Its values may be anything
        assert_eq!(under(db, f, actual, values).status, Status::Unresolved);
    }
    // A tuple may be one of them
    for actual in [tuple, pair] {
        assert_eq!(under(db, f, actual, entries).status, Status::Unresolved);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_projection_is_outside_a_union_as_what_it_evaluates_to() {
    let db = &mut Database::new();
    let int = int(db);
    let str_class = nominal(db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str_class);
    let scalars = union(db, &[int, str_class]);
    // A rigid schema's values are its bound's: anything
    let values = projection(db, UnionMember::Values, schema_reference(db, 0));
    let expanded = projection(db, UnionMember::Expand, schema_reference(db, 0));
    let body = function(db, &[], db.top());
    let pack = bounded(Kind::Schema, Binding::Rest(Rest::All), None);
    let f = generic(db, vec![pack], body);
    db.seal();
    for expected in [int, scalars] {
        assert!(
            contradiction(&under(db, f, values, expected), Contradiction::Outside),
            "{expected:?}"
        );
        // Its expansion is left residual against either
        assert_eq!(under(db, f, expanded, expected).status, Status::Unresolved);
    }
}

/// What an item projection evaluates to, or the issue evaluating it raises, for
/// a gradual unit
fn evaluated(db: &Database, projection: TypeId) -> Result<TypeId, Issue> {
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    s.under(&GRADUAL);
    Ok(s.evaluate_items(projection)?.expect("an item projection"))
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_key_selects_items_positions_by_their_indexes() {
    let db = &mut Database::new();
    let int = int(db);
    let str = nominal(db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let sym = nominal(db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let (a, b, c) = (self::sym(db, "a"), self::sym(db, "b"), self::sym(db, "c"));
    let (zero, five) = (literal(db, 0), literal(db, 5));
    let (minus_one, minus_two) = (literal(db, -1), literal(db, -2));
    // `{Str, a: Int, b: Str}`
    let fixed = items(
        db,
        vec![
            positional(Multiplicity::Required, str),
            keyed(Multiplicity::Required, a, int),
            keyed(Multiplicity::Required, b, str),
        ],
    );
    // `{Str, *Int}`
    let varying = items(
        db,
        vec![
            positional(Multiplicity::Required, str),
            positional(Multiplicity::Repeated, int),
        ],
    );
    // `{*(Sym): Int, ...}`
    let open = items(
        db,
        vec![
            keyed(Multiplicity::Repeated, sym, int),
            keyed(Multiplicity::Repeated, db.top(), db.top()),
        ],
    );
    // `{Str, *(Value): Int}`, where a key may be a position's index
    let conflicting = items(
        db,
        vec![
            positional(Multiplicity::Required, str),
            keyed(Multiplicity::Repeated, db.top(), int),
        ],
    );
    let ab = union(db, &[a, b]);
    let int_str = union(db, &[int, str]);
    let fresh_zero = fresh(db, 0);
    db.seal();
    let cases = [
        (false, fixed, a, Ok(int)),
        (false, fixed, zero, Ok(str)),
        // A fresh literal key selects as its regular twin
        (false, fixed, fresh_zero, Ok(str)),
        (false, fixed, ab, Ok(int_str)),
        (true, fixed, a, Ok(int)),
        // A subclass of both `Int` and `Str` is in each, which takes an
        // intersection
        (true, fixed, ab, Ok(db.unknown())),
        (false, fixed, c, Err(Contradiction::Unadmitted(c))),
        (false, fixed, five, Err(Contradiction::Unadmitted(five))),
        // An `Int` may be any fixed position, but no keyed item
        (false, fixed, int, Ok(str)),
        (true, fixed, int, Ok(str)),
        (false, fixed, sym, Err(Contradiction::Unadmitted(sym))),
        // Positions from the first repeated one on are an `Int` domain
        (false, varying, five, Ok(int)),
        (false, varying, int, Ok(int_str)),
        // The narrowest domain owns a key
        (false, open, c, Ok(int)),
        (false, open, zero, Ok(db.top())),
        // A negative index counts from the end of the positions, and may be
        // any fixed one as far back as it counts before varying ones
        (false, fixed, minus_one, Ok(str)),
        (
            false,
            fixed,
            minus_two,
            Err(Contradiction::Unadmitted(minus_two)),
        ),
        (false, varying, minus_one, Ok(int_str)),
        (true, varying, minus_one, Ok(db.unknown())),
        // Without positions, it's a key
        (false, open, minus_one, Ok(db.top())),
        // A domain alongside positions that may hold an index conflicts
        (false, conflicting, zero, Err(Contradiction::Conflict)),
        (true, conflicting, a, Err(Contradiction::Conflict)),
    ];
    for (meet, schema, key, expected) in cases {
        let projection = selecting(db, meet, schema, key);
        let expected = expected.map_err(Issue::Contradiction);
        assert_eq!(
            evaluated(db, projection),
            expected,
            "{meet} {schema:?} {key:?}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn mutators_check_their_items_multiplicities() {
    let db = &mut Database::new();
    let int = int(db);
    let sym = nominal(db, "Sym", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym);
    let (x, y) = (self::sym(db, "x"), self::sym(db, "y"));
    let (zero, one, three) = (literal(db, 0), literal(db, 1), literal(db, 3));
    let str = nominal(db, "Str", vec![], vec![]);
    let required = items(db, vec![keyed(Multiplicity::Required, x, int)]);
    let optional = items(db, vec![keyed(Multiplicity::Optional, x, int)]);
    let repeated = items(db, vec![keyed(Multiplicity::Repeated, sym, int)]);
    // `{Int, *Int}` and `{*Int}`
    let fixed = items(
        db,
        vec![
            positional(Multiplicity::Required, int),
            positional(Multiplicity::Repeated, int),
        ],
    );
    let varying = items(db, vec![positional(Multiplicity::Repeated, int)]);
    // `{Int, ?Int}`, `{?Int, *Str}` and `{?Int, Int}`
    let bounded = items(
        db,
        vec![
            positional(Multiplicity::Required, int),
            positional(Multiplicity::Optional, int),
        ],
    );
    let mixed = items(
        db,
        vec![
            positional(Multiplicity::Optional, int),
            positional(Multiplicity::Repeated, str),
        ],
    );
    let trailing = items(
        db,
        vec![
            positional(Multiplicity::Optional, int),
            positional(Multiplicity::Required, int),
        ],
    );
    // `{x: Int, ...Unknown{}}`
    let unknown = items(
        db,
        vec![
            keyed(Multiplicity::Required, x, int),
            include(Multiplicity::Required, db.unknown_schema()),
        ],
    );
    let inserting = |db: &Database, schema, key| {
        db.intern(Type::Union(
            vec![UnionMember::InsertItem(schema, key)].into(),
        ))
    };
    let insertions: Vec<_> = [
        (required, x),
        (optional, x),
        (repeated, x),
        (fixed, zero),
        (fixed, one),
        (varying, three),
        (bounded, one),
        (mixed, one),
        (trailing, zero),
        (unknown, y),
        (required, y),
    ]
    .into_iter()
    .map(|(schema, key)| (schema, key, inserting(db, schema, key)))
    .collect();
    db.seal();
    use Contradiction::{Required, Shifted, Unadmitted, Unrepeatable};
    // `InsertItem`, `Deletable` and `Clearable` of each
    let expected = [
        (Err(Unrepeatable(x)), Err(Required(x)), Err(Required(x))),
        (Err(Unrepeatable(x)), Ok(()), Ok(())),
        (Ok(int), Ok(()), Ok(())),
        // A fixed position is required, and inserting before it shifts it
        (Err(Shifted(zero)), Err(Required(zero)), Err(Required(zero))),
        // Past the fixed positions, a shift moves rest positions into each
        // other
        (Ok(int), Ok(()), Err(Required(zero))),
        (Ok(int), Ok(()), Ok(())),
        // Without a rest, an insertion may push the last position past the end
        (Err(Shifted(one)), Ok(()), Err(Required(zero))),
        // A shift moves a `Str` where an `Int` goes, or a required position
        // into an optional one
        (Err(Shifted(one)), Err(Shifted(one)), Ok(())),
        (Err(Shifted(zero)), Err(Shifted(zero)), Ok(())),
        // An included unknown schema may hold anything, but not instead of
        // a required item. What fits its items, as what fits `AssignItem`'s,
        // is anything.
        (Ok(db.top()), Ok(()), Err(Required(x))),
        (Err(Unadmitted(y)), Err(Unadmitted(y)), Err(Required(x))),
    ];
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    s.under(&GRADUAL);
    for ((schema, key, insertion), (insert, delete, clear)) in insertions.into_iter().zip(expected)
    {
        let inserted = s.evaluate_items(insertion).map(Option::unwrap);
        assert_eq!(
            inserted,
            insert.map_err(Issue::Contradiction),
            "{schema:?} {key:?}"
        );
        let restricted = |restriction| s.restricted(schema, restriction).map(|_| ());
        assert_eq!(
            restricted(Restriction::Deletable(key)),
            delete.map_err(Issue::Contradiction),
            "{schema:?} {key:?}"
        );
        assert_eq!(
            restricted(Restriction::Clearable),
            clear.map_err(Issue::Contradiction),
            "{schema:?}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_push_fits_every_position_past_the_fixed_ones() {
    let db = &mut Database::new();
    let int = int(db);
    let str = nominal(db, "Str", vec![], vec![]);
    let child = nominal(db, "Child", vec![], vec![int]);
    let schema = |db: &Database, positions: &[(Multiplicity, TypeId)]| {
        let positions = positions
            .iter()
            .map(|&(multiplicity, ty)| positional(multiplicity, ty))
            .collect();
        let schema = items(db, positions);
        db.intern(Type::Union(vec![UnionMember::PushItem(schema)].into()))
    };
    use Multiplicity::{Optional, Repeated, Required};
    let cases = [
        // `{Str, *Int}` appends an `Int`, past the fixed `Str`
        (schema(db, &[(Required, str), (Repeated, int)]), Ok(int)),
        // `{Str, ?Int, *Child}` may fill the optional position too
        (
            schema(db, &[(Required, str), (Optional, int), (Repeated, child)]),
            Ok(child),
        ),
        // Without a rest, there's nowhere to append
        (
            schema(db, &[(Required, str), (Optional, int)]),
            Err(Contradiction::Unextendable),
        ),
        (
            schema(db, &[(Required, str)]),
            Err(Contradiction::Unextendable),
        ),
    ];
    db.seal();
    for (projection, expected) in cases {
        assert_eq!(
            evaluated(db, projection),
            expected.map_err(Issue::Contradiction)
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_rigid_key_deletes_where_its_bound_does() {
    let db = &mut Database::new();
    let int = int(db);
    let (a, b, c) = (sym(db, "a"), sym(db, "b"), sym(db, "c"));
    // `{?a: Int, *b: Int, c: Int}`
    let schema = items(
        db,
        vec![
            keyed(Multiplicity::Optional, a, int),
            keyed(Multiplicity::Repeated, b, int),
            keyed(Multiplicity::Required, c, int),
        ],
    );
    let key = reference(db, 0, 0);
    let deletable = db.intern(Type::Restricted {
        schema,
        restriction: Restriction::Deletable(key),
    });
    let ab = union(db, &[a, b]);
    let ac = union(db, &[a, c]);
    let binder = |bound| bounded(Kind::Type, Binding::Positional, Some(bound));
    let admitted = generic(db, vec![binder(ab)], db.top());
    let required = generic(db, vec![binder(ac)], db.top());
    db.seal();
    assert_eq!(
        under(db, admitted, schema, deletable).status,
        Status::Proven
    );
    let outcome = under(db, required, schema, deletable);
    assert!(
        contradiction(&outcome, Contradiction::Required(c)),
        "{outcome:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn item_projections_meet_without_intersections() {
    let db = &mut Database::new();
    let int = int(db);
    let [p, q] = ["P", "Q"].map(|name| {
        let (id, ty, source) = reserve(db, DeclKind::Protocol, name);
        populate(db, id, source, ty, vec![]);
        ty
    });
    let [c, d] = ["C", "D"].map(|name| nominal(db, name, vec![], vec![]));
    let sealed = final_class(db, "Sealed", vec![]);
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    let (one, two) = (literal(db, 1), literal(db, 2));
    let ab = union(db, &[a, b]);
    let one_two = union(db, &[one, two]);
    let schema = |db: &Database, x, y| {
        items(
            db,
            vec![
                keyed(Multiplicity::Required, a, x),
                keyed(Multiplicity::Required, b, y),
            ],
        )
    };
    let ordered = schema(db, int, one_two);
    let literals = schema(db, one, two);
    let protocols = schema(db, p, q);
    let classes = schema(db, c, d);
    let disjoint = schema(db, sealed, d);
    db.seal();
    for (schema, expected) in [
        (ordered, one_two),
        (literals, db.bottom()),
        // Protocols may share a value, which takes an intersection
        (protocols, db.unknown()),
        // So may classes, through a subclass of both
        (classes, db.unknown()),
        // Unless one is final and doesn't reach the other
        (disjoint, db.bottom()),
    ] {
        let projection = selecting(db, true, schema, ab);
        assert_eq!(evaluated(db, projection), Ok(expected), "{schema:?}");
    }
    // A strict unit's solver leaves that intersection unresolved
    for schema in [protocols, classes] {
        let projection = selecting(db, true, schema, ab);
        let strict = Solver::new(db, &Gas::default()).evaluate_items(projection);
        assert!(
            matches!(strict, Err(Issue::Residual(Residual::Unsupported(_)))),
            "{strict:?}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn writes_fit_each_item_their_key_selects() {
    let db = &mut Database::new();
    let [c, d] = ["C", "D"].map(|name| nominal(db, name, vec![], vec![]));
    let both = nominal(db, "Both", vec![], vec![c, d]);
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    let schema = items(
        db,
        vec![
            keyed(Multiplicity::Required, a, c),
            keyed(Multiplicity::Required, b, d),
        ],
    );
    let projection = selecting(db, true, schema, union(db, &[a, b]));
    db.seal();
    assert_eq!(check(db, both, projection).status, Status::Proven);
    let outcome = check(db, c, projection);
    assert_eq!(outcome.status, Status::Contradicted, "{outcome:?}");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn item_projections_wait_for_their_key_and_report_on_exposure() {
    let db = &mut Database::new();
    let int = int(db);
    let (a, c) = (sym(db, "a"), sym(db, "c"));
    let schema = items(db, vec![keyed(Multiplicity::Required, a, int)]);
    let key = reference(db, 0, 0);
    let projection = selecting(db, false, schema, key);
    // `{Int, 0: Int}`, whose position and key collide
    let zero = literal(db, 0);
    let colliding = items(
        db,
        vec![
            positional(Multiplicity::Required, int),
            keyed(Multiplicity::Required, zero, int),
        ],
    );
    let conflicted = selecting(db, false, colliding, zero);
    db.seal();
    for (given, status) in [(a, Status::Proven), (c, Status::Contradicted)] {
        let gas = Gas::default();
        let mut s = Solver::new(db, &gas);
        let k = s.infer();
        let env = s.environment(s.empty_environment(), vec![k]);
        let bottom = s.closed(db.bottom());
        s.constrain(bottom, s.view(projection, env), Provenance::default());
        let waiting = s.solve().remove(0);
        assert!(has(&waiting, Residual::Inference.into()), "{waiting:?}");
        s.constrain(s.closed(given), k, Provenance::default());
        s.solve();
        let outcome = default_all(&mut s).remove(0);
        assert_eq!(outcome.status, status, "{given:?} {outcome:?}");
        if status == Status::Contradicted {
            assert!(contradiction(&outcome, Contradiction::Unadmitted(c)));
        }
    }
    let outcome = check(db, db.bottom(), conflicted);
    assert!(
        contradiction(&outcome, Contradiction::Conflict),
        "{outcome:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn item_projections_relate_before_they_can_be_evaluated() {
    let db = &mut Database::new();
    let int = int(db);
    let str = nominal(db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    let ab = union(db, &[a, b]);
    let int_str = union(db, &[int, str]);
    // `S @ {a: Int, ?b: (Int | Str)}` and `K @ (:a: | :b:)`, where `AssignItem` by
    // the bound's keys is `Int`, not `Bottom`
    let bound = items(
        db,
        vec![
            keyed(Multiplicity::Required, a, int),
            keyed(Multiplicity::Optional, b, int_str),
        ],
    );
    let decl = generic(
        db,
        vec![
            bounded(Kind::Schema, Binding::Positional, Some(bound)),
            bounded(Kind::Type, Binding::Positional, Some(ab)),
        ],
        db.top(),
    );
    let (s, k) = (schema_reference(db, 0), reference(db, 0, 1));
    let same = items(
        db,
        vec![
            keyed(Multiplicity::Required, a, int),
            keyed(Multiplicity::Required, b, int),
        ],
    );
    let [read, read_a, read_ab] = [k, a, ab].map(|key| selecting(db, false, s, key));
    let [write_a, write_ab] = [a, ab].map(|key| selecting(db, true, s, key));
    let read_same = selecting(db, false, same, k);
    let write_same = selecting(db, true, same, k);
    let read_mixed = selecting(db, false, bound, k);
    db.seal();
    for (x, y) in [
        (read, read),
        // A rigid schema's projection is below that of its bound
        (read_a, int),
        (read_ab, int_str),
        // `IndexItem` is monotone in its key, and `AssignItem` antitone
        (read_a, read_ab),
        (write_ab, write_a),
        // Where every item a rigid key's bound selects has the same value, the
        // key selects it
        (read_same, int),
        (int, write_same),
    ] {
        let outcome = under(db, decl, x, y);
        assert_eq!(
            outcome.status,
            Status::Proven,
            "{x:?} <: {y:?}: {outcome:?}"
        );
    }
    // Otherwise a rigid key's projection is below that by its bound
    let outcome = under(db, decl, read_mixed, int_str);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    let outcome = under(db, decl, read_mixed, int);
    assert_eq!(outcome.status, Status::Contradicted, "{outcome:?}");
    // A key selecting more is not below one selecting less
    let outcome = under(db, decl, read_ab, read_a);
    assert_ne!(outcome.status, Status::Proven, "{outcome:?}");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn index_items_widen_to_the_keys_of_a_rigid_schemas_bound() {
    let db = &mut Database::new();
    let int = int(db);
    let str = nominal(db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    let int_str = union(db, &[int, str]);
    // `S @ {a: Int, b: Str}` and `K @ Keys[S]`
    let bound = items(
        db,
        vec![
            keyed(Multiplicity::Required, a, int),
            keyed(Multiplicity::Required, b, str),
        ],
    );
    let s = schema_reference(db, 0);
    let keys = projection(db, UnionMember::Keys, s);
    let decl = generic(
        db,
        vec![
            bounded(Kind::Schema, Binding::Positional, Some(bound)),
            bounded(Kind::Type, Binding::Positional, Some(keys)),
        ],
        db.top(),
    );
    let read = selecting(db, false, s, reference(db, 0, 1));
    db.seal();
    // `IndexItem[S, K]` widens to `IndexItem[B, K]`, then `IndexItem[B, Keys[S]]`,
    // then `IndexItem[B, Keys[B]]`
    let outcome = under(db, decl, read, int_str);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    for narrower in [int, str] {
        let outcome = under(db, decl, read, narrower);
        assert_eq!(outcome.status, Status::Contradicted, "{outcome:?}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn index_items_of_a_wider_schema_are_above() {
    use Multiplicity::{Optional as Opt, Repeated as Rep, Required as Req};
    let db = &mut Database::new();
    let int = int(db);
    let str = nominal(db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let (a, b) = (sym(db, "a"), sym(db, "b"));
    // `*S` and `K`, neither of whose bounds says enough
    let decl = generic(
        db,
        vec![
            bounded(Kind::Schema, Binding::Rest(Rest::Positional), None),
            bounded(Kind::Type, Binding::Positional, None),
        ],
        db.top(),
    );
    let (s, k) = (schema_reference(db, 0), reference(db, 0, 1));
    // `{*Union[...S]}`, which `S`'s positions fit, whether as `S` or `{...S}`
    let unioned = projection(db, UnionMember::Expand, s);
    let joined = items(db, vec![positional(Rep, unioned)]);
    let spelled = items(db, vec![include(Req, s)]);
    let only_a = items(db, vec![keyed(Req, a, int)]);
    let maybe_b = items(db, vec![keyed(Req, a, int), keyed(Opt, b, str)]);
    let [read_s, read_spelled, read_joined, read_a, read_b] =
        [s, spelled, joined, only_a, maybe_b].map(|schema| selecting(db, false, schema, k));
    let [write_a, write_b] = [only_a, maybe_b].map(|schema| selecting(db, true, schema, k));
    db.seal();
    // `IndexItem` is covariant in its schema
    for (x, y) in [
        (read_s, read_joined),
        (read_spelled, read_joined),
        (read_a, read_b),
    ] {
        let outcome = under(db, decl, x, y);
        assert_eq!(
            outcome.status,
            Status::Proven,
            "{x:?} <: {y:?}: {outcome:?}"
        );
    }
    // A narrower schema isn't above, and `AssignItem` is invariant in its schema
    for (x, y) in [(read_b, read_a), (write_a, write_b), (write_b, write_a)] {
        let outcome = under(db, decl, x, y);
        assert_ne!(
            outcome.status,
            Status::Proven,
            "{x:?} <: {y:?}: {outcome:?}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_class_outside_scalar_members_is_outside_the_union() {
    let mut db = Database::new();
    let int = int(&mut db);
    let nil_class = nominal(&mut db, "Nil", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Nil, nil_class);
    let nil = db.intern(Type::Literal(Literal::Nil));
    let other = nominal(&mut db, "Other", vec![], vec![]);
    let scalars = union(&db, &[nil, int]);
    db.seal();
    assert!(contradiction(
        &check(&db, other, scalars),
        Contradiction::Outside
    ));
    assert_eq!(check(&db, nil, scalars).status, Status::Proven);
    assert_eq!(check(&db, nil_class, scalars).status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_sole_reached_generic_alternative_refutes() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Str, str);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
    let actual = apply(&db, array, &[int]);
    let alternative = apply(&db, array, &[str]);
    let expected = union(&db, &[int, alternative]);
    db.seal();
    assert_eq!(check(&db, actual, expected).status, Status::Contradicted);
}

/// A lone projection of a schema of the given positions, each a fresh
/// variable. The schema is substituted, as interning would evaluate a
/// projection of one written out.
fn projected(
    s: &mut Solver<'_>,
    positions: &[Multiplicity],
    member: impl Fn(TypeId) -> UnionMember,
) -> (TypeView, Vec<Term>) {
    let slots: Vec<Term> = positions.iter().map(|_| s.infer()).collect();
    let items = positions
        .iter()
        .enumerate()
        .map(|(i, &multiplicity)| positional(multiplicity, reference(s.db, 0, i)))
        .collect();
    let schema = s.db.intern(Type::Schema(items));
    let inner = s.intern_environment(s.empty_environment(), slots.clone());
    let schema = s.view(schema, inner);
    let held = s.db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Schema,
    });
    let ty = s.db.intern(Type::Union(vec![member(held)].into()));
    let environment = s.intern_environment(s.empty_environment(), vec![schema]);
    (TypeView { ty, environment }, slots)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn projections_evaluate_by_shape_or_get_stuck() {
    let mut db = Database::new();
    let int = int(&mut db);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let fixed = [Multiplicity::Required, Multiplicity::Required];
    // `IndexKeys` of positions alone is `Int`, whatever their types
    let (view, _) = projected(&mut s, &fixed, UnionMember::IndexKeys);
    match s.evaluate(view, Approximation::Exact) {
        Ok(Evaluation::Exact(term)) => assert_eq!(s.reify(term), Ok(int)),
        other => panic!("{other:?}"),
    }
    // An index of one repeated position selects it
    let (view, slots) = projected(&mut s, &[Multiplicity::Repeated], |schema| {
        UnionMember::IndexItem(schema, int)
    });
    match s.evaluate(view, Approximation::Exact) {
        Ok(Evaluation::Exact(term)) => assert!(s.same(term, slots[0]).unwrap()),
        other => panic!("{other:?}"),
    }
    // An index of either of two positions waits on their types, and has
    // nothing to widen to
    let (view, _) = projected(&mut s, &fixed, |schema| UnionMember::IndexItem(schema, int));
    for approximation in [Approximation::Exact, Approximation::Upper] {
        assert!(matches!(
            s.evaluate(view, approximation),
            Ok(Evaluation::Stuck { waiting: true })
        ));
    }
}
