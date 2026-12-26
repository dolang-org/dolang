use super::*;

/// Whether any obligation's current premises include `step`
fn uses(s: &Solver<'_>, step: &Step) -> bool {
    (0..s.obligation_count()).any(|id| {
        s.progress(ObligationId::new(id))
            .active
            .borrow()
            .iter()
            .any(|(_, found)| found == step)
    })
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolems_are_bounded_by_their_binders() {
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let unknown = db.unknown();
    let bottom = db.bottom();
    let t = reference(&db, 0, 0);
    // [T @ Num] (T) -> Int
    let bounded_t = quantified(
        &db,
        vec![bounded(Kind::Type, Binding::Positional, Some(num))],
        function(&db, &[t], int),
    );
    // [T] (T) -> T
    let identity = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], t),
    );
    let top = db.top();
    db.seal();
    for (actual, expected) in [
        (function(&db, &[num], int), bounded_t),
        (function(&db, &[top], bottom), identity),
        (function(&db, &[unknown], unknown), identity),
        (identity, identity),
    ] {
        let outcome = check(&db, actual, expected);
        assert_eq!(outcome.status, Status::Proven, "{actual:?} <: {expected:?}");
    }
    // The bound is all that is known of `T`
    let outcome = check(&db, function(&db, &[int], int), bounded_t);
    assert!(contradiction(&outcome, Contradiction::UnrelatedNominals));
    // Nothing but itself, bottom and `Unknown` is below `T`
    let outcome = check(&db, function(&db, &[top], int), identity);
    assert!(contradiction(&outcome, Contradiction::Rigid));
    // An unbounded `T` is below nothing but itself, top and `Unknown`
    let outcome = check(&db, function(&db, &[int], bottom), identity);
    assert!(contradiction(&outcome, Contradiction::Rigid));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolem_bounds_are_read_in_their_environment() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let boxed = nominal(&mut db, "Box", vec![binder(Variance::Covariant)], vec![]);
    let t = reference(&db, 0, 0);
    let box_t = apply(&db, boxed, &[t]);
    // [T @ Box[T]] (T) -> Int
    let expected = quantified(
        &db,
        vec![bounded(Kind::Type, Binding::Positional, Some(box_t))],
        function(&db, &[t], int),
    );
    let box_top = apply(&db, boxed, &[db.top()]);
    let box_int = apply(&db, boxed, &[int]);
    db.seal();
    let outcome = check(&db, function(&db, &[box_top], int), expected);
    assert_eq!(outcome.status, Status::Proven);
    // `T <: Box[T] <: Box[Int]` needs `T <: Int`, but `T` is only a `Box`
    let outcome = check(&db, function(&db, &[box_int], int), expected);
    assert!(contradiction(&outcome, Contradiction::UnrelatedNominals));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unbounded_skolems_are_below_unions_admitting_anything() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let t = reference(&db, 0, 0);
    let expected = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], int),
    );
    let union = |db: &Database, members: &[TypeId]| {
        db.intern(Type::Union(
            members.iter().copied().map(UnionMember::Type).collect(),
        ))
    };
    let with_top = union(&db, &[int, db.top()]);
    let with_unknown = union(&db, &[str, db.unknown()]);
    let neither = union(&db, &[int, str]);
    db.seal();
    for param in [with_top, with_unknown] {
        let outcome = check(&db, function(&db, &[param], int), expected);
        assert_eq!(outcome.status, Status::Proven);
    }
    let outcome = check(&db, function(&db, &[neither], int), expected);
    assert!(contradiction(&outcome, Contradiction::Rigid));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolem_bound_reductions_are_labeled() {
    let mut db = Database::new();
    let iter = nominal(&mut db, "Iter", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let t = reference(&db, 0, 0);
    let body = function(&db, &[t], int);
    db.seal();
    for (binding, step) in [
        (Binding::Positional, Step::SkolemBound),
        (Binding::Implicit, Step::ImplicitBound),
    ] {
        let expected = quantified(&db, vec![bounded(Kind::Type, binding, Some(iter))], body);
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let actual = function(&db, &[iter], int);
        s.constrain(s.closed(actual), s.closed(expected), Provenance::default());
        assert_eq!(s.solve()[0].status, Status::Proven);
        assert!(uses(&s, &Step::Skolemization));
        assert!(uses(&s, &step));
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rest_skolems_are_bounded_by_their_shapes() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let top = db.top();
    let rest = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Schema,
    });
    let params = |db: &Database, rest| items(db, vec![include(Multiplicity::Required, rest)]);
    let function_of = |db: &Database, params| {
        db.intern(Type::Function(Function {
            params,
            result: int,
            input: None,
            output: None,
            diverges: false,
        }))
    };
    // [*R] (...R) -> Int
    let expected = quantified(
        &db,
        vec![bounded(Kind::Schema, Binding::Rest(Rest::Positional), None)],
        function_of(&db, params(&db, rest)),
    );
    let any = function_of(
        &db,
        items(&db, vec![positional(Multiplicity::Repeated, top)]),
    );
    let one = function_of(
        &db,
        items(&db, vec![positional(Multiplicity::Required, top)]),
    );
    db.seal();
    assert_eq!(check(&db, any, expected).status, Status::Proven);
    // `R` may be empty, so it can't supply a required item
    assert_eq!(check(&db, one, expected).status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn quantified_actuals_are_instantiated_inside_the_skolems_scope() {
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let t = reference(&db, 0, 0);
    // [A] (A) -> Num
    let actual = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], num),
    );
    // [T] (T) -> Int
    let expected = quantified(
        &db,
        vec![binder(Variance::Contravariant)],
        function(&db, &[t], int),
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.constrain(s.closed(actual), s.closed(expected), Provenance::default());
    let outcome = s.solve().remove(0);
    assert!(contradiction(&outcome, Contradiction::UnrelatedNominals));
    assert_eq!((s.skolem_count(), s.variable_count()), (1, 1));
    let scope = s.skolem(SkolemId::new(0)).scope;
    assert_ne!(scope, ScopeId::new(0));
    assert_eq!(s.variable(InferVarId::new(0)).scope, scope);
    // `A` takes `T` from below
    let lower: Vec<_> = s
        .bounds(InferVarId::new(0))
        .lower()
        .map(|term| s.resolve(term).unwrap())
        .collect();
    assert_eq!(lower, [Term::Skolem(SkolemId::new(0))]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolemizing_is_repeatable() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let t = reference(&db, 0, 0);
    // [T, U] (T) -> Int
    let expected = quantified(
        &db,
        vec![binder(Variance::Invariant), binder(Variance::Invariant)],
        function(&db, &[t], int),
    );
    let top = db.top();
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    // (Value) -> ?v, reprocessed once `?v` is solved
    let actual = function_term(&s, &[s.closed(top)], v);
    s.constrain(actual, s.closed(expected), Provenance::default());
    assert_eq!(s.solve()[0].status, Status::Unresolved);
    s.constrain(v, s.closed(int), Provenance::default());
    s.constrain(s.closed(int), v, Provenance::default());
    assert!(s.solve().iter().all(|o| o.status == Status::Proven));
    assert_eq!(s.skolem_count(), 2);
    assert_eq!(s.memos.skolemizations.borrow().len(), 1);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolems_never_leave_their_judgment() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let t = reference(&db, 0, 0);
    let expected = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], int),
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.constrain(
        s.closed(function(&db, &[db.top()], int)),
        s.closed(expected),
        Provenance::default(),
    );
    assert_eq!(s.solve()[0].status, Status::Proven);
    assert_eq!(
        s.reify(Term::Skolem(SkolemId::new(0))),
        Err(Residual::Escape)
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn nominals_below_quantified_types_are_residual() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let t = reference(&db, 0, 0);
    let expected = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], int),
    );
    db.seal();
    let outcome = check(&db, int, expected);
    assert_eq!(outcome.status, Status::Unresolved);
}

/// `[A] (A) -> A`, with `A`'s variance given
fn identity(db: &Database, variance: Variance) -> TypeId {
    let t = reference(db, 0, 0);
    quantified(db, vec![binder(variance)], function(db, &[t], t))
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn quantified_types_subsume_through_instantiation() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let nil = db.intern(Type::Literal(Literal::Nil));
    let t = reference(&db, 0, 0);
    let t_or_nil = db.intern(Type::Union(
        vec![UnionMember::Type(t), UnionMember::Type(nil)].into(),
    ));
    let one = |db: &Database, result| {
        quantified(
            db,
            vec![binder(Variance::Invariant)],
            function(db, &[t], result),
        )
    };
    // [T] (T) -> T | nil
    let widened = one(&db, t_or_nil);
    // [T] (T) -> Int
    let to_int = one(&db, int);
    // [T] () -> T
    let produce = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[], t),
    );
    db.seal();
    let actual = identity(&db, Variance::Invariant);
    for expected in [widened, identity(&db, Variance::Covariant), actual] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        s.constrain(s.closed(actual), s.closed(expected), Provenance::default());
        assert_eq!(s.solve()[0].status, Status::Proven, "{expected:?}");
        // `A` took `T`, which has no canonical form
        if s.variable_count() > 0 {
            assert!(s.assignment(InferVarId::new(0)).is_some());
            assert_eq!(s.solution(InferVarId::new(0)), None);
            assert_eq!(
                s.reify(Term::Infer(InferVarId::new(0))),
                Err(Residual::Escape)
            );
        }
    }
    // `A` must be `T`, which isn't `Int`
    let outcome = check(&db, actual, to_int);
    assert!(contradiction(&outcome, Contradiction::Rigid));
    // Nothing is below `A`, so it takes bottom
    assert_eq!(check(&db, produce, produce).status, Status::Proven);
    let produce_a = quantified(
        &db,
        vec![binder(Variance::Covariant)],
        function(&db, &[], t),
    );
    assert_eq!(check(&db, produce_a, produce).status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn implicit_channels_are_settled_by_their_skolems() {
    let mut db = Database::new();
    let num = nominal(&mut db, "Num", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![num]);
    let iter = nominal(&mut db, "Iter", vec![], vec![]);
    let input = reference(&db, 0, 0);
    let method = |db: &Database, param, result| {
        let body = db.intern(Type::Function(Function {
            params: schema(db, &[param]),
            result,
            input: Some(input),
            output: None,
            diverges: false,
        }));
        quantified(
            db,
            vec![bounded(Kind::Type, Binding::Implicit, Some(iter))],
            body,
        )
    };
    // An override may take more and give less
    let base = method(&db, int, num);
    let derived = method(&db, num, int);
    db.seal();
    assert_eq!(check(&db, derived, base).status, Status::Proven);
    assert_eq!(check(&db, base, derived).status, Status::Contradicted);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn probes_prove_quantified_union_members() {
    let mut db = Database::new();
    let nil = db.intern(Type::Literal(Literal::Nil));
    let t = reference(&db, 0, 0);
    let t_or_nil = db.intern(Type::Union(
        vec![UnionMember::Type(t), UnionMember::Type(nil)].into(),
    ));
    let widened = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], t_or_nil),
    );
    let member = db.intern(Type::Union(
        vec![UnionMember::Type(widened), UnionMember::Type(nil)].into(),
    ));
    db.seal();
    let outcome = check(&db, identity(&db, Variance::Invariant), member);
    assert_eq!(outcome.status, Status::Proven);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn nested_quantifiers_nest_their_scopes() {
    let mut db = Database::new();
    let outer = reference(&db, 1, 0);
    let inner = reference(&db, 0, 0);
    // [A] (A) -> [B] (B) -> A, with the given variances
    let curried = |db: &Database, variance| {
        let body = quantified(db, vec![binder(variance)], function(db, &[inner], outer));
        quantified(
            db,
            vec![binder(variance)],
            function(db, &[reference(db, 0, 0)], body),
        )
    };
    let actual = curried(&db, Variance::Invariant);
    let expected = curried(&db, Variance::Covariant);
    // [A] (A) -> [B] (B) -> B
    let wrong = quantified(
        &db,
        vec![binder(Variance::Covariant)],
        function(
            &db,
            &[reference(&db, 0, 0)],
            quantified(
                &db,
                vec![binder(Variance::Covariant)],
                function(&db, &[inner], inner),
            ),
        ),
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.constrain(s.closed(actual), s.closed(expected), Provenance::default());
    assert_eq!(s.solve()[0].status, Status::Proven);
    let depths: Vec<_> = (0..s.skolem_count())
        .map(|i| s.extent(s.skolem(SkolemId::new(i)).scope).depth)
        .collect();
    assert_eq!(depths, [1, 2]);
    let outcome = check(&db, actual, wrong);
    assert!(contradiction(&outcome, Contradiction::Rigid), "{outcome:?}");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn quantifiers_under_parameters_are_checked() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let nil = db.intern(Type::Literal(Literal::Nil));
    let t = reference(&db, 0, 0);
    let t_or_nil = db.intern(Type::Union(
        vec![UnionMember::Type(t), UnionMember::Type(nil)].into(),
    ));
    let widened = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[t], t_or_nil),
    );
    let exact = identity(&db, Variance::Invariant);
    // A function taking a generic callback
    let taking = |db: &Database, callback| function(db, &[callback], int);
    db.seal();
    // A callback that must be at least as general as `[V] (V) -> V | nil` can be
    // given the identity
    let outcome = check(&db, taking(&db, widened), taking(&db, exact));
    assert_eq!(outcome.status, Status::Proven);
    let outcome = check(&db, taking(&db, exact), taking(&db, widened));
    assert!(contradiction(&outcome, Contradiction::Rigid));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn escaping_skolems_are_promoted_to_their_bounds() {
    let mut db = Database::new();
    let int = nominal(&mut db, "Int", vec![], vec![]);
    let t = reference(&db, 0, 0);
    // [T @ Int] (T) -> Int
    let expected = quantified(
        &db,
        vec![bounded(Kind::Type, Binding::Positional, Some(int))],
        function(&db, &[t], int),
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    // (?v) -> Int: `?v` is outside `T`'s scope, so it takes `T`'s bound
    let actual = function_term(&s, &[v], s.closed(int));
    s.constrain(actual, s.closed(expected), Provenance::default());
    s.solve();
    assert!(uses(&s, &Step::Promotion));
    assert!(
        default_all(&mut s)
            .iter()
            .all(|o| o.status == Status::Proven)
    );
    assert_eq!(s.solution(variable_id(v)), Some(int));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolems_never_escape_through_variables() {
    let mut db = Database::new();
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    // (?v) -> ?v <: [T] (T) -> T: `?v` would have to be `T`
    let actual = function_term(&s, &[v], v);
    let expected = identity(&db, Variance::Invariant);
    s.constrain(actual, s.closed(expected), Provenance::default());
    let outcome = s.solve().remove(0);
    assert_eq!(outcome.status, Status::Unresolved);
    assert!(has(&outcome, Residual::Escape.into()));
    assert!(s.bounds(variable_id(v)).upper().next().is_none());
    // Its bound from below is `T`'s, `Value`, which isn't below `T`
    let outcome = default_all(&mut s).remove(0);
    assert!(
        contradiction(&outcome, Contradiction::Rigid),
        "{outcome:?} {:?}",
        s.solution(variable_id(v))
    );
    assert_eq!(s.solution(variable_id(v)), Some(db.top()));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn variables_below_quantified_types_are_residual() {
    let mut db = Database::new();
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let expected = identity(&db, Variance::Invariant);
    s.constrain(v, s.closed(expected), Provenance::default());
    let outcome = s.solve().remove(0);
    assert!(has(
        &outcome,
        Residual::Unsupported("a variable below a quantified type").into()
    ));
    assert!(s.bounds(variable_id(v)).upper().next().is_none());
    assert_eq!(s.skolem_count(), 0);
}

/// `{*(K): V, ...}`
fn domains(db: &Database, pairs: &[(TypeId, TypeId)]) -> TypeId {
    let pairs = pairs
        .iter()
        .map(|&(key, value)| keyed(Multiplicity::Repeated, key, value));
    items(db, pairs.collect())
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn item_projections_imply_key_bounds() {
    let mut db = Database::new();
    let int = int(&mut db);
    let range = nominal(&mut db, "Range", vec![], vec![]);
    let bin = nominal(&mut db, "Bin", vec![], vec![]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let nil = db.intern(Type::Literal(Literal::Nil));
    let k = reference(&db, 0, 0);
    let by_range = domains(&db, &[(range, bin)]);
    let by_int = domains(&db, &[(int, bin)]);
    let generic = |db: &Database, params: &[TypeId], result| {
        quantified(
            db,
            vec![binder(Variance::Invariant)],
            function(db, params, result),
        )
    };
    // [K] (K) -> IndexItem[{*(Range): Bin}, K]
    let read = generic(&db, &[k], selecting(&db, false, by_range, k));
    // [K] (K) -> IndexItem[{*(Int): Bin}, K]
    let read_int = generic(&db, &[k], selecting(&db, false, by_int, k));
    // [K] (K, AssignItem[{*(Range): Bin}, K]) -> nil
    let write = generic(&db, &[k, selecting(&db, true, by_range, k)], nil);
    db.seal();
    // `K` is bounded by `Keys[S]`, so the plain form conforms
    for (actual, expected) in [
        (function(&db, &[range], bin), read),
        (function(&db, &[range, bin], nil), write),
    ] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        s.constrain(s.closed(actual), s.closed(expected), Provenance::default());
        let outcome = s.solve().remove(0);
        assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
        assert!(uses(&s, &Step::ImpliedBound));
    }
    // A key type that isn't among the schema's keys
    let outcome = check(&db, function(&db, &[range], bin), read_int);
    assert!(
        contradiction(&outcome, Contradiction::UnrelatedNominals),
        "{outcome:?}"
    );
    // The key selects only `Bin`
    let outcome = check(&db, function(&db, &[range], str), read);
    assert!(
        contradiction(&outcome, Contradiction::UnrelatedNominals),
        "{outcome:?}"
    );
    let outcome = check(&db, function(&db, &[range, str], nil), write);
    assert!(
        contradiction(&outcome, Contradiction::UnrelatedNominals),
        "{outcome:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolem_keys_select_by_their_bounds() {
    let mut db = Database::new();
    let int = int(&mut db);
    let range = nominal(&mut db, "Range", vec![], vec![]);
    let bin = nominal(&mut db, "Bin", vec![], vec![]);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let k = reference(&db, 0, 0);
    let both = domains(&db, &[(range, bin), (str, int)]);
    let range_str = db.intern(Type::Union(
        vec![UnionMember::Type(range), UnionMember::Type(str)].into(),
    ));
    let bin_int = db.intern(Type::Union(
        vec![UnionMember::Type(bin), UnionMember::Type(int)].into(),
    ));
    let body = function(&db, &[k], selecting(&db, false, both, k));
    // [K @ Range] (K) -> IndexItem[{*(Range): Bin, *(Str): Int}, K]
    let declared = quantified(
        &db,
        vec![bounded(Kind::Type, Binding::Positional, Some(range))],
        body,
    );
    // [K] (K) -> IndexItem[{*(Range): Bin, *(Str): Int}, K]
    let implied = quantified(&db, vec![binder(Variance::Invariant)], body);
    db.seal();
    // A bound within one domain selects its value. `K` is also bounded by the
    // implied `Range | Str`, and is below `Range` through its declared bound.
    let outcome = check(&db, function(&db, &[range], bin), declared);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    // A bound over domains with different values selects neither
    let outcome = check(&db, function(&db, &[range_str], bin_int), implied);
    assert_eq!(outcome.status, Status::Unresolved, "{outcome:?}");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn nested_projections_imply_no_key_bounds() {
    let mut db = Database::new();
    let range = nominal(&mut db, "Range", vec![], vec![]);
    let bin = nominal(&mut db, "Bin", vec![], vec![]);
    let s = domains(&db, &[(range, bin)]);
    // [K] (K) -> [J] (J) -> IndexItem[S, K]
    let inner = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(
            &db,
            &[reference(&db, 0, 0)],
            selecting(&db, false, s, reference(&db, 1, 0)),
        ),
    );
    let outer = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[reference(&db, 0, 0)], inner),
    );
    db.seal();
    assert_eq!(db.item_keys(outer), [0]);
    assert_eq!(db.implied_bounds(outer), []);
}

/// `[K @ Int] (IndexItem[S, K]) -> Value` against `(?v) -> Value`, solved and
/// defaulted: `?v` is outside `K`'s scope, so it can't take the projection
fn below_skolem_item(db: &Database, schema: TypeId) -> (Outcome, Option<TypeId>, bool) {
    let int = db.intrinsic(Intrinsic::Int).unwrap();
    let top = db.top();
    let k = reference(db, 0, 0);
    let expected = quantified(
        db,
        vec![bounded(Kind::Type, Binding::Positional, Some(int))],
        function(db, &[selecting(db, false, schema, k)], top),
    );
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    let v = s.infer();
    let actual = function_term(&s, &[v], s.closed(top));
    s.constrain(actual, s.closed(expected), Provenance::default());
    s.solve();
    let outcome = default_all(&mut s).remove(0);
    let widened = uses(&s, &Step::SkolemBound);
    (outcome, s.solution(variable_id(v)), widened)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn escaping_skolem_items_are_evaluated_by_shape() {
    let mut db = Database::new();
    let _ = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    // `{*Str}` has `Str` at every index
    let repeated = items(&db, vec![positional(Multiplicity::Repeated, str)]);
    db.seal();
    let (outcome, solution, _) = below_skolem_item(&db, repeated);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    assert_eq!(solution, Some(str));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn escaping_skolem_items_widen_to_their_keys_bounds() {
    let mut db = Database::new();
    let _ = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let bin = nominal(&mut db, "Bin", vec![], vec![]);
    // `K @ Int` selects either position of `{Str, Bin}`
    let pair = schema(&db, &[str, bin]);
    let either = db.intern(Type::Union(
        vec![UnionMember::Type(str), UnionMember::Type(bin)].into(),
    ));
    db.seal();
    let (outcome, solution, widened) = below_skolem_item(&db, pair);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    assert_eq!(solution, Some(either));
    assert!(widened, "the widening isn't a step below `?v`");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn skolems_never_escape_through_solved_keys() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let bin = nominal(&mut db, "Bin", vec![], vec![]);
    let pair = schema(&db, &[str, bin]);
    let either = db.intern(Type::Union(
        vec![UnionMember::Type(str), UnionMember::Type(bin)].into(),
    ));
    let a = reference(&db, 0, 0);
    // [A] (A) -> IndexItem[{Str, Bin}, A]
    let actual = quantified(
        &db,
        vec![binder(Variance::Invariant)],
        function(&db, &[a], selecting(&db, false, pair, a)),
    );
    // [K @ Int] (K) -> ?v, with `?v` outside `K`'s scope
    let outer = db.intern(Type::Bound {
        reference: BoundRef::new(1, 0),
        kind: Kind::Type,
    });
    let expected = quantified(
        &db,
        vec![bounded(Kind::Type, Binding::Positional, Some(int))],
        function(&db, &[a], outer),
    );
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let v = s.infer();
    let environment = s.intern_environment(s.empty_environment(), vec![v]);
    let expected = s.view(expected, environment);
    s.constrain(s.closed(actual), expected, Provenance::default());
    s.solve();
    // `?a` takes `K`, so `?v`'s bound `IndexItem[{Str, Bin}, ?a]` would reach
    // it: `?v` is refused that, and takes what `K`'s bound selects instead
    let outcome = default_all(&mut s).remove(0);
    assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    assert_eq!(s.solution(variable_id(v)), Some(either));
}
