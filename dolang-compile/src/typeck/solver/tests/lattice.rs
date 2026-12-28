use super::*;
use crate::typeck::solver::lattice::{WIDENING_LIMIT, Widening};

fn union(db: &Database, types: &[TypeId]) -> TypeId {
    db.intern(Type::Union(
        types.iter().copied().map(UnionMember::Type).collect(),
    ))
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn joins_drop_subsumed_members() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let base = nominal(&mut db, "Base", vec![], vec![]);
    let sub = nominal(&mut db, "Sub", vec![], vec![base]);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);
    let one = literal(&db, 1);
    db.seal();
    let gas = Gas::default();
    let s = Solver::new(&db, &gas);

    assert_eq!(s.lub(one, int), int);
    assert_eq!(s.lub(int, one), int);
    assert_eq!(s.lub(sub, base), base);
    let int_str = union(&db, &[int, str]);
    assert_eq!(s.lub(int, str), int_str);
    // Joining what is already there changes nothing
    assert_eq!(s.lub(int_str, int), int_str);
    assert_eq!(s.lub(int_str, one), int_str);
    // `Unknown` absorbs, and bottom is the identity
    assert_eq!(s.lub(int, db.unknown()), db.unknown());
    assert_eq!(s.lub(int_str, db.unknown()), db.unknown());
    assert_eq!(s.lub(db.bottom(), int), int);
    assert_eq!(s.lub(db.bottom(), db.bottom()), db.bottom());
    // Invariant applications aren't merged
    let array_int = apply(&db, array, &[int]);
    let array_str = apply(&db, array, &[str]);
    assert_eq!(
        s.lub(array_int, array_str),
        union(&db, &[array_int, array_str])
    );
    // A member containing `Unknown` neither subsumes nor is subsumed
    let array_unknown = apply(&db, array, &[db.unknown()]);
    assert_eq!(
        s.lub(array_unknown, array_int),
        union(&db, &[array_unknown, array_int])
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn common_supertypes_are_the_least_shared_ancestor() {
    let mut db = Database::new();
    let t = reference(&db, 0, 0);
    let comparable = nominal(&mut db, "Comparable", vec![], vec![]);
    let int = nominal(&mut db, "Int", vec![], vec![comparable]);
    db.set_intrinsic(Intrinsic::Int, int);
    let str = nominal(&mut db, "Str", vec![], vec![comparable]);
    db.set_intrinsic(Intrinsic::Str, str);
    let base = nominal(&mut db, "Base", vec![], vec![]);
    let a = nominal(&mut db, "A", vec![], vec![base]);
    let b = nominal(&mut db, "B", vec![], vec![base]);
    let sub = nominal(&mut db, "Sub", vec![], vec![a]);
    let iter = nominal(&mut db, "Iter", vec![binder(Variance::Covariant)], vec![]);
    let iter_t = apply(&db, iter, &[t]);
    let array = nominal(
        &mut db,
        "Array",
        vec![binder(Variance::Invariant)],
        vec![iter_t],
    );
    let sink = nominal(
        &mut db,
        "Sink",
        vec![binder(Variance::Contravariant)],
        vec![],
    );
    let sink_t = apply(&db, sink, &[t]);
    let writer = nominal(
        &mut db,
        "Writer",
        vec![binder(Variance::Invariant)],
        vec![sink_t],
    );
    let thing = nominal(&mut db, "Thing", vec![], vec![]);
    let holder = nominal(
        &mut db,
        "Holder",
        vec![binder(Variance::Invariant)],
        vec![thing],
    );
    let holder_t = apply(&db, holder, &[t]);
    let boxed = nominal(
        &mut db,
        "Box",
        vec![binder(Variance::Invariant)],
        vec![holder_t],
    );
    let top = nominal(&mut db, "Top", vec![], vec![]);
    let left = nominal(&mut db, "Left", vec![], vec![top]);
    let right = nominal(&mut db, "Right", vec![], vec![top]);
    let x = nominal(&mut db, "X", vec![], vec![left, right]);
    let y = nominal(&mut db, "Y", vec![], vec![right, left]);
    let lone = nominal(&mut db, "Lone", vec![], vec![]);
    let one = literal(&db, 1);
    let text = db.intern(Type::Literal(Literal::Str("a".into())));
    db.seal();
    let gas = Gas::default();
    let s = Solver::new(&db, &gas);
    let common = |types: &[TypeId]| s.common_supertype(union(&db, types));

    assert_eq!(common(&[a, b]), Some(base));
    assert_eq!(common(&[sub, b]), Some(base));
    assert_eq!(common(&[one, text]), Some(comparable));
    assert_eq!(common(&[one, int]), Some(int));
    // A covariant argument joins
    assert_eq!(
        common(&[apply(&db, array, &[a]), apply(&db, array, &[lone])]),
        Some(apply(&db, iter, &[union(&db, &[a, lone])]))
    );
    // A contravariant argument takes the lowest
    assert_eq!(
        common(&[apply(&db, writer, &[a]), apply(&db, writer, &[sub])]),
        Some(apply(&db, sink, &[sub]))
    );
    // An invariant mismatch skips the ancestor
    assert_eq!(
        common(&[apply(&db, boxed, &[a]), apply(&db, boxed, &[b])]),
        Some(thing)
    );
    // A diamond takes the first least ancestor in the first member's MRO
    assert_eq!(common(&[x, y]), Some(left));
    assert_eq!(common(&[y, x]), Some(left));
    // Sharing only `Value` gives nothing
    assert_eq!(common(&[a, lone]), None);
    // A type other than a union is its own
    assert_eq!(s.common_supertype(a), Some(a));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn widening_goes_to_a_common_supertype_then_unknown_or_value() {
    let mut db = Database::new();
    let t = reference(&db, 0, 0);
    let int = int(&mut db);
    let nil = nominal(&mut db, "Nil", vec![], vec![]);
    let iter = nominal(&mut db, "Iter", vec![binder(Variance::Covariant)], vec![]);
    let iter_t = apply(&db, iter, &[t]);
    let array = nominal(
        &mut db,
        "Array",
        vec![binder(Variance::Invariant)],
        vec![iter_t],
    );
    let one = literal(&db, 1);
    db.seal();
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.under(&GRADUAL);

    // `x = [x]` in a loop, from an array: every member is an `Iter`
    let mut widening = Widening::default();
    let mut state = apply(&db, array, &[nil]);
    for step in 1..=WIDENING_LIMIT {
        state = widening.join(&s, state, apply(&db, array, &[state]));
        assert!(matches!(db.ty(state), Type::Union(_)), "step {step}");
    }
    state = widening.join(&s, state, apply(&db, array, &[state]));
    assert!(
        matches!(db.ty(state), Type::Apply { base, .. } if *base == iter),
        "{:?}",
        db.ty(state)
    );
    for _ in 0..=WIDENING_LIMIT {
        state = widening.join(&s, state, apply(&db, array, &[state]));
    }
    assert_eq!(state, db.unknown());
    state = widening.join(&s, state, apply(&db, array, &[state]));
    assert_eq!(state, db.unknown());

    // From `nil`, the members share only `Value`
    let mut widening = Widening::default();
    let mut state = nil;
    for _ in 0..=WIDENING_LIMIT {
        state = widening.join(&s, state, apply(&db, array, &[state]));
    }
    assert_eq!(state, db.unknown());

    // A strict unit's solver widens to `Value` instead
    let gas = Gas::default();
    let strict = Solver::new(&db, &gas);
    let mut widening = Widening::default();
    let mut state = apply(&db, array, &[nil]);
    for _ in 0..=2 * WIDENING_LIMIT {
        state = widening.join(&strict, state, apply(&db, array, &[state]));
    }
    assert_eq!(state, db.top());
    let mut widening = Widening::default();
    let mut state = nil;
    for _ in 0..=WIDENING_LIMIT {
        state = widening.join(&strict, state, apply(&db, array, &[state]));
    }
    assert_eq!(state, db.top());

    // A join that stops growing never widens
    let mut widening = Widening::default();
    let mut state = one;
    for _ in 0..3 * WIDENING_LIMIT {
        state = widening.join(&s, state, int);
    }
    assert_eq!(state, int);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_fresh_literal_relates_as_its_regular_twin() {
    let mut db = Database::new();
    let int = int(&mut db);
    let (one, two) = (literal(&db, 1), literal(&db, 2));
    let one_two = union(&db, &[one, two]);
    db.seal();
    let (fresh_one, fresh_three) = (fresh(&db, 1), fresh(&db, 3));
    for (actual, expected) in [
        (fresh_one, one),
        (one, fresh_one),
        (fresh_one, int),
        (fresh_one, one_two),
    ] {
        assert_eq!(check(&db, actual, expected).status, Status::Proven);
    }
    assert!(contradiction(
        &check(&db, fresh_three, two),
        Contradiction::DistinctLiterals
    ));
    assert!(contradiction(
        &check(&db, fresh_three, one_two),
        Contradiction::Outside
    ));
    // A join keeps the regular twin, whatever the order
    let gas = Gas::default();
    let s = Solver::new(&db, &gas);
    assert_eq!(s.lub(fresh_one, one), one);
    assert_eq!(s.lub(one, fresh_one), one);
    assert_eq!(s.lub(fresh_one, fresh_one), fresh_one);
    // So does a join of several, which drops literals below a class joined
    // before or after them
    let join = |types: &[TypeId]| s.join_all(types.iter().copied());
    assert_eq!(join(&[fresh_one, two, one]), Some(one_two));
    assert_eq!(
        join(&[fresh_three, one, fresh_one, two]),
        Some(union(&db, &[fresh_three, one, two]))
    );
    assert_eq!(join(&[int, fresh_one, two]), Some(int));
    assert_eq!(join(&[fresh_one, fresh_three, int, two]), Some(int));
    assert_eq!(join(&[]), None);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn meet_disjoint_carried_type_binders() {
    let mut db = Database::new();
    let t = reference(&db, 0, 0);
    let int = disjoint_class(&mut db, "Int");
    let str_ty = disjoint_class(&mut db, "Str");
    let bool_ty = disjoint_class(&mut db, "Bool");

    let box_mut = nominal(
        &mut db,
        "Box",
        vec![carried_binder(Variance::Invariant, Carried::Mutable)],
        vec![],
    );
    let box_imm = nominal(
        &mut db,
        "ImmBox",
        vec![carried_binder(Variance::Covariant, Carried::Immutable)],
        vec![],
    );
    let box_mut_t = apply(&db, box_mut, &[t]);
    let sub_box = nominal(
        &mut db,
        "SubBox",
        vec![carried_binder(Variance::Invariant, Carried::Mutable)],
        vec![box_mut_t],
    );
    let sub_a = nominal(
        &mut db,
        "SubA",
        vec![carried_binder(Variance::Invariant, Carried::Mutable)],
        vec![box_mut_t],
    );
    let sub_b = nominal(
        &mut db,
        "SubB",
        vec![carried_binder(Variance::Invariant, Carried::Mutable)],
        vec![box_mut_t],
    );
    let array = nominal(&mut db, "Array", vec![binder(Variance::Invariant)], vec![]);

    // Generic function with bounded and unbounded rigids
    let mut bounded_binder = binder(Variance::Invariant);
    bounded_binder.bound = Some(union(&db, &[str_ty, bool_ty]));
    let func_decl = generic(
        &mut db,
        vec![bounded_binder, binder(Variance::Invariant)],
        int,
    );
    db.seal();

    let rigids = db.rigids(func_decl);
    let (r_bounded, r_unbounded) = (rigids[0], rigids[1]);

    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    s.assume_group(func_decl, rigids);

    let bottom = db.bottom();
    let meet_disjoint = |a, b| s.meet(a, b) == Ok(bottom);

    // Carried mutable and immutable binders separate disjoint arguments
    assert!(meet_disjoint(
        apply(&db, box_mut, &[int]),
        apply(&db, box_mut, &[str_ty])
    ));
    assert!(meet_disjoint(
        apply(&db, box_imm, &[int]),
        apply(&db, box_imm, &[str_ty])
    ));
    // Nested carried binders
    assert!(meet_disjoint(
        apply(&db, box_mut, &[apply(&db, box_mut, &[int])]),
        apply(&db, box_mut, &[apply(&db, box_mut, &[str_ty])])
    ));
    // Non-carried binder stays overlapping (strict solver returns Err, not Never)
    assert!(!meet_disjoint(
        apply(&db, array, &[int]),
        apply(&db, array, &[str_ty])
    ));
    assert!(!s.disjoint_types(apply(&db, array, &[int]), apply(&db, array, &[str_ty])));
    // Subclass vs. base class (both orders) and two mixable subclasses sharing a carried base
    assert!(meet_disjoint(
        apply(&db, sub_box, &[int]),
        apply(&db, box_mut, &[str_ty])
    ));
    assert!(meet_disjoint(
        apply(&db, box_mut, &[str_ty]),
        apply(&db, sub_box, &[int])
    ));
    assert!(meet_disjoint(
        apply(&db, sub_a, &[int]),
        apply(&db, sub_b, &[str_ty])
    ));
    // Unions: disjoint union members separate; overlapping invariant union does not
    assert!(meet_disjoint(
        apply(&db, box_mut, &[union(&db, &[int, bool_ty])]),
        apply(&db, box_mut, &[str_ty])
    ));
    assert!(!meet_disjoint(
        apply(&db, box_mut, &[int]),
        apply(&db, box_mut, &[union(&db, &[int, str_ty])])
    ));
    // Rigid bounds: bounded rigid (even with union bound) separates; unbounded does not
    assert!(meet_disjoint(
        apply(&db, box_mut, &[int]),
        apply(&db, box_mut, &[r_bounded])
    ));
    assert!(!meet_disjoint(
        apply(&db, box_mut, &[int]),
        apply(&db, box_mut, &[r_unbounded])
    ));
    // Dynamic argument never separates
    assert!(!meet_disjoint(
        apply(&db, box_mut, &[int]),
        apply(&db, box_mut, &[db.unknown()])
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn meet_disjoint_carried_schema_binders() {
    let mut db = Database::new();
    let s_ref = schema_reference(&db, 0, 0);
    let int = disjoint_class(&mut db, "Int");
    let str_ty = disjoint_class(&mut db, "Str");
    let sym_class = final_class(&mut db, "Sym", vec![]);
    db.set_intrinsic(Intrinsic::Sym, sym_class);
    db.set_intrinsic(Intrinsic::Str, str_ty);
    db.set_intrinsic(Intrinsic::Int, int);

    let box_mut = nominal(
        &mut db,
        "Box",
        vec![carried_binder(Variance::Invariant, Carried::Mutable)],
        vec![],
    );
    let base_dict = nominal(
        &mut db,
        "BaseDict",
        vec![schema_binder(Variance::Covariant, Carried::Mutable)],
        vec![],
    );
    let base_dict_s = apply(&db, base_dict, &[s_ref]);
    let dict = nominal(
        &mut db,
        "Dict",
        vec![schema_binder(Variance::Invariant, Carried::Mutable)],
        vec![base_dict_s],
    );
    let tuple = nominal(
        &mut db,
        "Tuple",
        vec![schema_binder(Variance::Covariant, Carried::Immutable)],
        vec![],
    );
    let a_key = sym(&db, "a");
    let b_key = sym(&db, "b");
    let foo_key = sym(&db, "foo");
    db.seal();

    let mk_schema = |items: Vec<SchemaItem>| db.intern(Type::Schema(items.into()));
    let keyed = |multiplicity, key, value| SchemaItem {
        multiplicity,
        element: Element::Keyed { key, value },
    };
    let pos = |multiplicity, ty| SchemaItem {
        multiplicity,
        element: Element::Positional(ty),
    };
    let rest_all = || SchemaItem {
        multiplicity: Multiplicity::Required,
        element: Element::Include(db.rest_shape(Rest::All)),
    };

    let gas = Gas::default();
    let s = Solver::new(&db, &gas);
    let bottom = db.bottom();
    let meet_disjoint = |x, y| s.meet(x, y) == Ok(bottom);

    // Missing required key: closed dicts and Dict vs. BaseDict
    let s_a_int = mk_schema(vec![keyed(Multiplicity::Required, a_key, int)]);
    let s_b_int = mk_schema(vec![keyed(Multiplicity::Required, b_key, int)]);
    let s_a_str = mk_schema(vec![keyed(Multiplicity::Required, a_key, str_ty)]);
    assert!(meet_disjoint(
        apply(&db, dict, &[s_a_int]),
        apply(&db, dict, &[s_b_int])
    ));
    assert!(meet_disjoint(
        apply(&db, dict, &[s_a_int]),
        apply(&db, base_dict, &[s_b_int])
    ));
    assert!(meet_disjoint(
        apply(&db, base_dict, &[s_b_int]),
        apply(&db, dict, &[s_a_int])
    ));

    // Shared required key with disjoint value types (closed and open)
    assert!(meet_disjoint(
        apply(&db, dict, &[s_a_int]),
        apply(&db, dict, &[s_a_str])
    ));
    let s_a_int_open = mk_schema(vec![keyed(Multiplicity::Required, a_key, int), rest_all()]);
    let s_a_str_open = mk_schema(vec![
        keyed(Multiplicity::Required, a_key, str_ty),
        rest_all(),
    ]);
    let s_b_str_open = mk_schema(vec![
        keyed(Multiplicity::Required, b_key, str_ty),
        rest_all(),
    ]);
    assert!(meet_disjoint(
        apply(&db, base_dict, &[s_a_int_open]),
        apply(&db, base_dict, &[s_a_str_open])
    ));
    // Open schemas with different required keys can both be satisfied
    assert!(!meet_disjoint(
        apply(&db, base_dict, &[s_a_int_open]),
        apply(&db, base_dict, &[s_b_str_open])
    ));

    // Optional keys overlap (empty dict fits both)
    let s_opt_a = mk_schema(vec![keyed(Multiplicity::Optional, a_key, int)]);
    let s_opt_b = mk_schema(vec![keyed(Multiplicity::Optional, b_key, str_ty)]);
    assert!(!meet_disjoint(
        apply(&db, dict, &[s_opt_a]),
        apply(&db, dict, &[s_opt_b])
    ));

    // Narrowest domain ownership: `foo: Str` lands on `*(Sym): Int`, not `*(Value): Value`
    let s_foo_str = mk_schema(vec![keyed(Multiplicity::Required, foo_key, str_ty)]);
    let s_sym_int_open = mk_schema(vec![
        keyed(Multiplicity::Repeated, sym_class, int),
        keyed(Multiplicity::Repeated, db.top(), db.top()),
    ]);
    assert!(meet_disjoint(
        apply(&db, dict, &[s_foo_str]),
        apply(&db, base_dict, &[s_sym_int_open])
    ));

    // Required domain keys
    let s_req_sym = mk_schema(vec![keyed(Multiplicity::Required, sym_class, int)]);
    let s_req_str = mk_schema(vec![keyed(Multiplicity::Required, str_ty, int)]);
    let s_empty = mk_schema(vec![]);
    assert!(meet_disjoint(
        apply(&db, dict, &[s_req_sym]),
        apply(&db, dict, &[s_req_str])
    ));
    assert!(meet_disjoint(
        apply(&db, dict, &[s_req_sym]),
        apply(&db, dict, &[s_empty])
    ));

    // Positional schemas (`Tuple`)
    let t_int = mk_schema(vec![pos(Multiplicity::Required, int)]);
    let t_str = mk_schema(vec![pos(Multiplicity::Required, str_ty)]);
    let t_int_str = mk_schema(vec![
        pos(Multiplicity::Required, int),
        pos(Multiplicity::Required, str_ty),
    ]);
    let t_int_opt_str = mk_schema(vec![
        pos(Multiplicity::Required, int),
        pos(Multiplicity::Optional, str_ty),
    ]);
    let t_rep_int = mk_schema(vec![pos(Multiplicity::Repeated, int)]);
    let t_rep_str = mk_schema(vec![pos(Multiplicity::Repeated, str_ty)]);
    assert!(meet_disjoint(
        apply(&db, tuple, &[t_int]),
        apply(&db, tuple, &[t_str])
    ));
    assert!(meet_disjoint(
        apply(&db, tuple, &[t_int_str]),
        apply(&db, tuple, &[t_int])
    ));
    assert!(!meet_disjoint(
        apply(&db, tuple, &[t_int_opt_str]),
        apply(&db, tuple, &[t_int])
    ));
    assert!(!meet_disjoint(
        apply(&db, tuple, &[t_rep_int]),
        apply(&db, tuple, &[t_rep_str])
    ));

    // Nested carried generic inside a carried schema
    let s_box_int = mk_schema(vec![keyed(
        Multiplicity::Required,
        a_key,
        apply(&db, box_mut, &[int]),
    )]);
    let s_box_str = mk_schema(vec![keyed(
        Multiplicity::Required,
        a_key,
        apply(&db, box_mut, &[str_ty]),
    )]);
    assert!(meet_disjoint(
        apply(&db, dict, &[s_box_int]),
        apply(&db, dict, &[s_box_str])
    ));
}
