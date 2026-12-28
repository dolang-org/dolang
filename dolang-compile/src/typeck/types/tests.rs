use std::{ops::ControlFlow, sync::Arc};

use dolang_util::alias;
use rustc_hash::{FxHashMap, FxHashSet};

use super::*;
use crate::diag::Span;

fn assert_panics(f: impl FnOnce()) {
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err());
}

fn intern(db: &mut Database, ty: Type) -> TypeId {
    db.intern(ty)
}

fn walk_all(db: &Database, root: TypeId, mut visit: impl FnMut(TypeId, u32)) {
    let walked = db.walk(root, |id, depth| -> ControlFlow<()> {
        visit(id, depth);
        ControlFlow::Continue(())
    });
    assert!(walked.is_continue());
}

fn reference(db: &mut Database, depth: usize, slot: usize, kind: Kind) -> TypeId {
    intern(
        db,
        Type::Bound {
            reference: BoundRef::new(depth, slot),
            kind,
        },
    )
}

fn binder(kind: Kind) -> Binder {
    Binder {
        kind,
        binding: Binding::Positional,
        bound: None,
        default: None,
        variance: Variance::Invariant,
        carried: Carried::None,
    }
}

fn quantify(db: &mut Database, binders: Vec<Binder>, body: TypeId) -> TypeId {
    intern(
        db,
        Type::Quantified {
            binders: binders.into(),
            body,
        },
    )
}

fn schema(db: &mut Database, types: &[TypeId]) -> TypeId {
    intern(
        db,
        Type::Schema(
            types
                .iter()
                .map(|&ty| SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Positional(ty),
                })
                .collect(),
        ),
    )
}

fn function(db: &mut Database, types: &[TypeId], result: TypeId) -> TypeId {
    let params = schema(db, types);
    intern(
        db,
        Type::Function(Function {
            params,
            result,
            input: None,
            output: None,
            diverges: false,
        }),
    )
}

fn union(db: &mut Database, types: &[TypeId]) -> TypeId {
    intern(
        db,
        Type::Union(types.iter().copied().map(UnionMember::Type).collect()),
    )
}

fn source(db: &mut Database, kind: DeclKind, name: &str) -> DeclSource {
    let unit = db.allocate_unit();
    let name = Some(db.intern_symbol(name));
    DeclSource {
        kind,
        result_kind: Kind::Type,
        name,
        span: UnitSpan {
            unit,
            span: Span::new(0, 0, 10),
        },
        is_abstract: false,
        is_exhaustive: false,
        is_final: false,
        is_mixable: false,
        heirs: Heirs::default(),
        decorated: false,
    }
}

fn declare(db: &mut Database, kind: DeclKind, name: &str) -> (DeclId, TypeId, DeclSource) {
    let source = source(db, kind, name);
    let id = db.allocate();
    let ty = intern(db, Type::Decl(id));
    (id, ty, source)
}

fn definition(source: DeclSource, ty: TypeId) -> Declaration {
    Declaration {
        source,
        ty,
        binders: alias::Box::default(),
        supertypes: alias::Box::default(),
        members: alias::Box::default(),
        cases: alias::Box::default(),
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn structural_identity_is_not_source_identity() {
    let mut db = Database::new();
    let src = source(&mut db, DeclKind::Alias, "x");
    let a = db.allocate();
    let b = db.allocate();
    assert_ne!(a, b);
    let literal = intern(&mut db, Type::Literal(Literal::Int(42)));
    assert_eq!(literal, intern(&mut db, Type::Literal(Literal::Int(42))));
    db.populate(a, definition(src.clone(), literal));
    db.populate(b, definition(src.clone(), literal));
    let ar = intern(&mut db, Type::Decl(a));
    let br = intern(&mut db, Type::Decl(b));
    assert_ne!(ar, br);
    assert_eq!(db.expose(ar).unwrap().ty, literal);
    assert_eq!(db.expose(br).unwrap().ty, literal);
    assert_ne!(union(&mut db, &[ar, br]), literal);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn literals_are_exact_values_not_builtin_types() {
    let mut db = Database::new();
    let sym = db.intern_symbol("ready");
    let values = [
        Literal::Nil,
        Literal::Bool(false),
        Literal::Bool(true),
        Literal::Int(0),
        Literal::Int(i128::MIN),
        Literal::Int(i128::MAX),
        Literal::Str("ready".into()),
        Literal::Sym(sym),
    ];
    let types: Vec<_> = values
        .iter()
        .map(|v| intern(&mut db, Type::Literal(v.clone())))
        .collect();
    assert_eq!(types.iter().collect::<FxHashSet<_>>().len(), values.len());
    for (literal, ty) in values.into_iter().zip(types) {
        assert_eq!(intern(&mut db, Type::Literal(literal)), ty);
    }
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source.clone(), int_ty));
    assert_eq!(db.expose(int_ty).unwrap().ty, int_ty);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_fresh_schema_key_is_interned_as_its_regular_twin() {
    let mut db = Database::new();
    let name = db.intern_symbol("name");
    let value = intern(&mut db, Type::Fresh(Literal::Int(1)));
    let keyed = |db: &mut Database, key| {
        let key = intern(db, key);
        intern(
            db,
            Type::Schema(
                vec![SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Keyed { key, value },
                }]
                .into(),
            ),
        )
    };
    let fresh = keyed(&mut db, Type::Fresh(Literal::Sym(name)));
    let regular = keyed(&mut db, Type::Literal(Literal::Sym(name)));
    assert_eq!(fresh, regular);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn decay_keeps_regular_literals_exact_keys_and_binder_bounds() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    db.set_intrinsic(Intrinsic::Int, int_ty);
    let key = db.intern_symbol("name");
    let key = intern(&mut db, Type::Literal(Literal::Sym(key)));
    let one = intern(&mut db, Type::Fresh(Literal::Int(1)));
    let two = intern(&mut db, Type::Fresh(Literal::Int(2)));
    let exact = intern(&mut db, Type::Literal(Literal::Int(1)));

    // Fresh literals decay through unions and function types
    let both = union(&mut db, &[one, two]);
    assert_eq!(db.decay(both), int_ty);
    let f = function(&mut db, &[one], two);
    let decayed = function(&mut db, &[int_ty], int_ty);
    assert_eq!(db.decay(f), decayed);

    // A regular literal was written in a type, as a parameter's annotation is
    assert_eq!(db.decay(exact), exact);
    let g = function(&mut db, &[exact], two);
    let decayed = function(&mut db, &[exact], int_ty);
    assert_eq!(db.decay(g), decayed);

    // An exact key keeps its literal
    let keyed = |db: &mut Database, value| {
        intern(
            db,
            Type::Schema(
                vec![SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Keyed { key, value },
                }]
                .into(),
            ),
        )
    };
    let record = keyed(&mut db, one);
    let decayed = keyed(&mut db, int_ty);
    assert_eq!(db.decay(record), decayed);

    // A binder's bound keeps its literal; the body decays
    let t = reference(&mut db, 0, 0, Kind::Type);
    let bounded = |db: &mut Database, result| {
        let body = function(db, &[t], result);
        quantify(
            db,
            vec![Binder {
                bound: Some(both),
                ..binder(Kind::Type)
            }],
            body,
        )
    };
    let generic = bounded(&mut db, one);
    let decayed = bounded(&mut db, int_ty);
    assert_eq!(db.decay(generic), decayed);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn decay_locked_keeps_only_covariant_literals() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    db.set_intrinsic(Intrinsic::Int, int_ty);
    let one = intern(&mut db, Type::Fresh(Literal::Int(1)));
    let two = intern(&mut db, Type::Fresh(Literal::Int(2)));
    let class = |db: &mut Database, name, variance| {
        let (id, ty, source) = declare(db, DeclKind::Class, name);
        let quantified = quantify(
            db,
            vec![Binder {
                variance,
                ..binder(Kind::Type)
            }],
            ty,
        );
        let metadata = BinderSource {
            name: source.name.unwrap(),
            bound: None,
            default: None,
            origin: BinderOrigin::Written,
        };
        db.populate(
            id,
            Declaration {
                binders: vec![metadata].into(),
                ..definition(source, quantified)
            },
        );
        move |db: &mut Database, arg| {
            intern(
                db,
                Type::Apply {
                    base: ty,
                    args: vec![Argument::Positional(arg)].into(),
                    kind: Kind::Type,
                },
            )
        }
    };
    let reader = class(&mut db, "Reader", Variance::Covariant);
    let cell = class(&mut db, "Cell", Variance::Invariant);

    // A scalar, a union's members and a schema's items are covariant
    assert_eq!(db.decay_locked(one), one);
    let both = union(&mut db, &[one, two]);
    assert_eq!(db.decay_locked(both), both);
    let items = schema(&mut db, &[one, two]);
    assert_eq!(db.decay_locked(items), items);

    // A covariant argument keeps its literal, and an invariant one decays,
    // however deep
    let kept = reader(&mut db, one);
    assert_eq!(db.decay_locked(kept), kept);
    let locked = cell(&mut db, one);
    let decayed = cell(&mut db, int_ty);
    assert_eq!(db.decay_locked(locked), decayed);
    let nested = reader(&mut db, locked);
    let decayed = reader(&mut db, decayed);
    assert_eq!(db.decay_locked(nested), decayed);

    // A function's parameters decay; its result is covariant
    let f = function(&mut db, &[one], two);
    let decayed = function(&mut db, &[int_ty], two);
    assert_eq!(db.decay_locked(f), decayed);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn fresh_literals_give_way_to_their_regular_twins() {
    let mut db = Database::new();
    let fresh = intern(&mut db, Type::Fresh(Literal::Int(1)));
    let regular = intern(&mut db, Type::Literal(Literal::Int(1)));
    let two = intern(&mut db, Type::Fresh(Literal::Int(2)));
    assert_ne!(fresh, regular);
    assert_eq!(db.literal(fresh), Some(&Literal::Int(1)));
    assert_eq!(db.literal(regular), Some(&Literal::Int(1)));
    assert_eq!(db.regular(fresh), regular);
    assert_eq!(db.regular(regular), regular);
    let top = db.top();
    assert_eq!(db.regular(top), top);
    // A union keeps the regular twin, whatever the order
    assert_eq!(union(&mut db, &[fresh, regular]), regular);
    assert_eq!(union(&mut db, &[regular, fresh]), regular);
    let kept = union(&mut db, &[regular, two]);
    assert_eq!(union(&mut db, &[fresh, two, regular]), kept);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn symbols_are_interned_independently_of_units() {
    let mut db = Database::new();
    let mut locals = Vec::new();
    for _ in 0..2 {
        let unit = db.allocate_unit();
        let merged = db.intern_symbol("key");
        let unique = db.fresh_symbol("key");
        assert_eq!(db.symbol(merged), "key");
        assert_eq!(db.symbol(unique), "key");
        assert_ne!(merged, unique);
        locals.push((unit, merged, unique));
    }
    assert_eq!(locals[0].1, locals[1].1);
    assert_ne!(locals[0].2, locals[1].2);
    let value = intern(&mut db, Type::Top);
    let mut types = Vec::new();
    for (unit, key, _) in locals {
        let key_ty = intern(&mut db, Type::Literal(Literal::Sym(key)));
        let ty = intern(
            &mut db,
            Type::Schema(
                vec![SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Keyed { key: key_ty, value },
                }]
                .into(),
            ),
        );
        let decl = db.allocate();
        let decl_source = DeclSource {
            kind: DeclKind::Alias,
            result_kind: Kind::Schema,
            name: Some(key),
            span: UnitSpan {
                unit,
                span: Span::new(0, 2, 5),
            },
            is_abstract: false,
            is_exhaustive: false,
            is_final: false,
            is_mixable: false,
            heirs: Heirs::default(),
            decorated: false,
        };
        db.populate(decl, definition(decl_source.clone(), ty));
        types.push((decl, ty));
    }
    assert_eq!(types[0].1, types[1].1);
    assert_ne!(
        db.declaration(types[0].0).source.span.unit,
        db.declaration(types[1].0).source.span.unit
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn declaration_lifecycle_and_post_seal_interning() {
    let mut db = Database::new();
    let src = source(&mut db, DeclKind::Alias, "A");
    let id = db.allocate();
    let r = intern(&mut db, Type::Decl(id));
    assert_panics(|| {
        let _ = db.expose(r);
    });
    assert_panics(|| {
        db.seal();
    });
    let top = db.top();
    db.populate(id, definition(src.clone(), top));
    assert_panics(|| {
        db.populate(id, definition(src.clone(), top));
    });
    db.seal();
    assert_panics(|| db.seal());
    assert_panics(|| {
        db.allocate();
    });
    assert_panics(|| {
        db.allocate_unit();
    });
    assert_panics(|| {
        db.populate(id, definition(src.clone(), top));
    });
    let later = db.intern_symbol("later");
    assert_eq!(db.symbol(later), "later");
    let bottom = db.bottom();
    assert_eq!(union(&mut db, &[top, bottom]), top);
    assert_eq!(
        db.expose(r).unwrap(),
        Exposure {
            ty: top,
            declarations: vec![id]
        }
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn exposure_retains_chains_and_reports_only_head_cycles() {
    let mut db = Database::new();
    let (a, ar, a_source) = declare(&mut db, DeclKind::Alias, "annotation");
    let (b, br, b_source) = declare(&mut db, DeclKind::Alias, "Alias");
    let (c, cr, c_source) = declare(&mut db, DeclKind::Class, "Class");
    db.populate(a, definition(a_source.clone(), br));
    db.populate(b, definition(b_source.clone(), cr));
    db.populate(c, definition(c_source.clone(), cr));
    assert_eq!(db.deref_one(ar), Some(br));
    assert_eq!(
        db.expose(ar).unwrap(),
        Exposure {
            ty: cr,
            declarations: vec![a, b]
        }
    );

    let (x, xr, x_source) = declare(&mut db, DeclKind::Alias, "X");
    let (y, yr, y_source) = declare(&mut db, DeclKind::Alias, "Y");
    db.populate(x, definition(x_source.clone(), yr));
    db.populate(y, definition(y_source.clone(), xr));
    assert_eq!(db.expose(xr), Err(ExposureCycle(vec![x, y, x])));

    let (recursive, rr, recursive_source) = declare(&mut db, DeclKind::Alias, "Recursive");
    let app = intern(
        &mut db,
        Type::Apply {
            base: cr,
            args: vec![Argument::Positional(rr)].into(),
            kind: Kind::Type,
        },
    );
    db.populate(recursive, definition(recursive_source.clone(), app));
    assert_eq!(db.expose(rr).unwrap().ty, app);
    db.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn generic_definitions_remain_quantified_and_metadata_is_parallel() {
    let mut db = Database::new();
    let a = reference(&mut db, 0, 0, Kind::Type);
    let body = function(&mut db, &[a], a);
    let poly = quantify(&mut db, vec![binder(Kind::Type)], body);
    let mut declarations = Vec::new();
    for (kind, name) in [(DeclKind::Function, "T"), (DeclKind::Closure, "U")] {
        let (id, ty, id_source) = declare(&mut db, kind, name);
        assert_panics(|| {
            db.populate(id, definition(id_source.clone(), poly));
        });
        let binder_name = db.intern_symbol(name);
        db.populate(
            id,
            Declaration {
                source: id_source,
                ty: poly,
                binders: vec![BinderSource {
                    name: binder_name,
                    bound: None,
                    default: None,
                    origin: BinderOrigin::Written,
                }]
                .into(),
                supertypes: alias::Box::default(),
                members: alias::Box::default(),
                cases: alias::Box::default(),
            },
        );
        assert_eq!(db.expose(ty).unwrap().ty, poly);
        declarations.push(id);
    }
    assert_ne!(
        db.declaration(declarations[0]).binders[0].name,
        db.declaration(declarations[1]).binders[0].name
    );
    let again = quantify(&mut db, vec![binder(Kind::Type)], body);
    assert_eq!(poly, again);
    assert_eq!(db.shift(poly, 0, 3).unwrap(), poly);
    let rank_two = function(&mut db, &[poly], a);
    let outer = quantify(&mut db, vec![binder(Kind::Type)], rank_two);
    let mut occurrences = FxHashSet::default();
    walk_all(&db, outer, |id, depth| {
        if id == a {
            occurrences.insert(depth);
        }
    });
    assert_eq!(occurrences, FxHashSet::from_iter([1, 2]));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn nominal_supertypes_use_the_structural_binder_scope() {
    let mut db = Database::new();
    let (parent, pr, parent_source) = declare(&mut db, DeclKind::Protocol, "Parent");
    let (child, cr, child_source) = declare(&mut db, DeclKind::Class, "Child");
    let a = reference(&mut db, 0, 0, Kind::Type);
    let supertype = intern(
        &mut db,
        Type::Apply {
            base: pr,
            args: vec![Argument::Positional(a)].into(),
            kind: Kind::Type,
        },
    );
    for (id, ty, src, supers) in [
        (parent, pr, parent_source, vec![]),
        (child, cr, child_source, vec![supertype]),
    ] {
        let mut b = binder(Kind::Type);
        b.variance = Variance::Covariant;
        let ty = quantify(&mut db, vec![b], ty);
        let metadata = BinderSource {
            name: src.name.unwrap(),
            bound: None,
            default: None,
            origin: BinderOrigin::Written,
        };
        db.populate(
            id,
            Declaration {
                source: src,
                ty,
                binders: vec![metadata].into(),
                supertypes: supers
                    .into_iter()
                    .map(|ty| Supertype { ty, runtime: true })
                    .collect::<Vec<_>>()
                    .into(),
                members: alias::Box::default(),
                cases: alias::Box::default(),
            },
        );
    }
    assert_eq!(
        db.declaration(child).supertypes.as_ref(),
        &[Supertype {
            ty: supertype,
            runtime: true
        }]
    );
    assert_eq!(db.expose(cr).unwrap().ty, cr);
    // A structural walk must not follow declarations into recursive definitions.
    let mut seen = Vec::new();
    walk_all(&db, cr, |id, _| seen.push(id));
    assert_eq!(seen, [cr]);
    db.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unions_normalize_without_exposing_or_expanding() {
    let mut db = Database::new();
    let a = intern(&mut db, Type::Literal(Literal::Int(1)));
    let b = intern(&mut db, Type::Literal(Literal::Int(2)));
    let bottom = db.bottom();
    let top = db.top();
    let ab = union(&mut db, &[a, b]);
    assert_eq!(union(&mut db, &[b, a, a, bottom]), ab);
    assert_eq!(union(&mut db, &[ab, b, a]), ab);
    assert_eq!(union(&mut db, &[]), bottom);
    assert!(matches!(db.ty(bottom), Type::Union(members) if members.is_empty()));
    assert_eq!(intern(&mut db, Type::Top), top);
    assert_eq!(union(&mut db, &[bottom, bottom]), bottom);
    assert_eq!(union(&mut db, &[a, bottom]), a);
    let pack = reference(&mut db, 0, 0, Kind::Schema);
    let expanded = intern(&mut db, Type::Union(vec![UnionMember::Expand(pack)].into()));
    assert_ne!(expanded, pack);
    assert_eq!(union(&mut db, &[expanded, expanded]), expanded);
    assert_eq!(union(&mut db, &[expanded, top]), top);
    assert_eq!(db.kind(expanded), Kind::Type);
    assert_panics(|| {
        db.intern(Type::Union(vec![UnionMember::Type(pack)].into()));
    });
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn union_applications_normalize_to_unions() {
    let mut db = Database::new();
    let (id, union_alias, source) = declare(&mut db, DeclKind::OpaqueAlias, "Union");
    db.set_intrinsic(Intrinsic::Union, union_alias);
    db.populate(id, definition(source, union_alias));
    let a = intern(&mut db, Type::Literal(Literal::Int(1)));
    let b = intern(&mut db, Type::Literal(Literal::Int(2)));
    let apply = |db: &mut Database, schema| {
        intern(
            db,
            Type::Apply {
                base: union_alias,
                args: vec![Argument::Positional(schema)].into(),
                kind: Kind::Type,
            },
        )
    };
    // Positional items, through inclusions, are the union's members
    let ab = schema(&mut db, &[a, b]);
    let included = intern(
        &mut db,
        Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Include(ab),
            }]
            .into(),
        ),
    );
    let expected = union(&mut db, &[a, b]);
    assert_eq!(apply(&mut db, ab), expected);
    assert_eq!(apply(&mut db, included), expected);
    let single = schema(&mut db, &[a]);
    assert_eq!(apply(&mut db, single), a);
    // A pack that isn't known yet stays expanded
    let pack = reference(&mut db, 0, 0, Kind::Schema);
    let expanded = intern(&mut db, Type::Union(vec![UnionMember::Expand(pack)].into()));
    assert_eq!(apply(&mut db, pack), expanded);
    // As does a schema with keyed items
    let key = intern(&mut db, Type::Literal(Literal::Int(3)));
    let keyed = intern(
        &mut db,
        Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Keyed { key, value: a },
            }]
            .into(),
        ),
    );
    let kept = apply(&mut db, keyed);
    assert!(matches!(
        db.ty(kept),
        Type::Union(members) if members[..] == [UnionMember::Expand(keyed)]
    ));
    db.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn projections_fold_what_their_schemas_are_known_to_hold() {
    let mut db = Database::new();
    let project = |db: &mut Database, intrinsic, name| {
        let (id, alias, source) = declare(db, DeclKind::OpaqueAlias, name);
        db.set_intrinsic(intrinsic, alias);
        db.populate(id, definition(source, alias));
        move |db: &mut Database, schema| {
            intern(
                db,
                Type::Apply {
                    base: alias,
                    args: vec![Argument::Positional(schema)].into(),
                    kind: Kind::Type,
                },
            )
        }
    };
    let keys = project(&mut db, Intrinsic::Keys, "Keys");
    let index_keys = project(&mut db, Intrinsic::IndexKeys, "IndexKeys");
    let values = project(&mut db, Intrinsic::Values, "Values");
    let entries = project(&mut db, Intrinsic::Entries, "Entries");
    let item = |multiplicity, element| SchemaItem {
        multiplicity,
        element,
    };
    let items = |db: &mut Database, items: Vec<SchemaItem>| intern(db, Type::Schema(items.into()));
    let sym = |db: &mut Database, name| {
        let name = db.intern_symbol(name);
        intern(db, Type::Literal(Literal::Sym(name)))
    };
    let (a, b) = (sym(&mut db, "a"), sym(&mut db, "b"));
    let [zero, one, two, three] =
        [0, 1, 2, 3].map(|i| intern(&mut db, Type::Literal(Literal::Int(i))));
    let (top, bottom, unknown) = (db.top(), db.bottom(), db.unknown());
    let keyed = |key, value| Element::Keyed { key, value };
    // `{a: 1, *(b): 2, 3}`, whose position has a fixed index
    let closed = items(
        &mut db,
        vec![
            item(Multiplicity::Required, keyed(a, one)),
            item(Multiplicity::Repeated, keyed(b, two)),
            item(Multiplicity::Required, Element::Positional(three)),
        ],
    );
    let keys_expected = union(&mut db, &[a, b, zero]);
    assert_eq!(keys(&mut db, closed), keys_expected);
    let values_expected = union(&mut db, &[one, two, three]);
    assert_eq!(values(&mut db, closed), values_expected);
    // Without a designated `Tuple`, entries stay whole
    let kept = entries(&mut db, closed);
    assert!(matches!(
        db.ty(kept),
        Type::Union(members) if members[..] == [UnionMember::Entries(closed)]
    ));
    // A position's key is its index, and an empty schema projects to nothing
    let positional = schema(&mut db, &[three]);
    assert_eq!(keys(&mut db, positional), zero);
    let empty = schema(&mut db, &[]);
    assert_eq!(values(&mut db, empty), bottom);
    assert_eq!(keys(&mut db, empty), bottom);
    assert_eq!(index_keys(&mut db, empty), bottom);
    // A position that may be missing varies, so its key is `Int`, which stays a
    // projection until `Int` is designated
    let varying = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(one)),
            item(Multiplicity::Optional, Element::Positional(two)),
        ],
    );
    let kept = keys(&mut db, varying);
    assert!(matches!(
        db.ty(kept),
        Type::Union(members) if members[..] == [UnionMember::Keys(varying)]
    ));
    // Indexing selects positions by `Int`, so their index key is `Int`, which
    // stays a projection until `Int` is designated, whether or not they vary
    for schema in [varying, closed, positional] {
        let kept = index_keys(&mut db, schema);
        assert!(matches!(
            db.ty(kept),
            Type::Union(members) if members[..] == [UnionMember::IndexKeys(schema)]
        ));
    }
    let (id, int, source) = declare(&mut db, DeclKind::Class, "Int");
    db.set_intrinsic(Intrinsic::Int, int);
    db.populate(id, definition(source, int));
    assert_eq!(keys(&mut db, varying), int);
    assert_eq!(index_keys(&mut db, varying), int);
    assert_eq!(index_keys(&mut db, positional), int);
    let index_expected = union(&mut db, &[a, b, int]);
    assert_eq!(index_keys(&mut db, closed), index_expected);
    // `{...}` has every key and value
    let open = items(
        &mut db,
        vec![
            item(Multiplicity::Repeated, Element::Positional(top)),
            item(Multiplicity::Repeated, keyed(top, top)),
        ],
    );
    assert_eq!(keys(&mut db, open), top);
    assert_eq!(values(&mut db, open), top);
    // The dynamic schema projects to the dynamic type
    let dynamic = db.unknown_schema();
    assert_eq!(keys(&mut db, dynamic), unknown);
    // An inclusion not known yet stays a projection of it, beside what is known
    let pack = reference(&mut db, 0, 0, Kind::Schema);
    let partial = items(
        &mut db,
        vec![
            item(Multiplicity::Required, keyed(a, one)),
            item(Multiplicity::Required, Element::Include(pack)),
        ],
    );
    let expected = intern(
        &mut db,
        Type::Union(vec![UnionMember::Type(a), UnionMember::Keys(pack)].into()),
    );
    assert_eq!(keys(&mut db, partial), expected);
    // Substituting the pack evaluates the rest
    let substituted = db.substitute(expected, &[positional]);
    let a_zero = union(&mut db, &[a, zero]);
    assert_eq!(substituted, a_zero);
    let index_expected = intern(
        &mut db,
        Type::Union(vec![UnionMember::Type(a), UnionMember::IndexKeys(pack)].into()),
    );
    assert_eq!(index_keys(&mut db, partial), index_expected);
    let substituted = db.substitute(index_expected, &[positional]);
    let a_int = union(&mut db, &[a, int]);
    assert_eq!(substituted, a_int);
    // Beside a position, its positions' indexes depend on it, so the whole
    // projection waits
    let after = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(one)),
            item(Multiplicity::Required, Element::Include(pack)),
        ],
    );
    let kept = keys(&mut db, after);
    assert!(matches!(
        db.ty(kept),
        Type::Union(members) if members[..] == [UnionMember::Keys(after)]
    ));
    // With `Tuple`, each keyed item and position is an entry
    let (id, tuple, source) = declare(&mut db, DeclKind::Class, "Tuple");
    db.set_intrinsic(Intrinsic::Tuple, tuple);
    db.populate(id, definition(source, tuple));
    let pair = |db: &mut Database, key, value| {
        let items = schema(db, &[key, value]);
        intern(
            db,
            Type::Apply {
                base: tuple,
                args: vec![Argument::Positional(items)].into(),
                kind: Kind::Type,
            },
        )
    };
    let pairs = [
        pair(&mut db, a, one),
        pair(&mut db, b, two),
        pair(&mut db, zero, three),
    ];
    let expected = union(&mut db, &pairs);
    assert_eq!(entries(&mut db, closed), expected);
    let pairs = [pair(&mut db, zero, one), pair(&mut db, int, two)];
    let expected = union(&mut db, &pairs);
    assert_eq!(entries(&mut db, varying), expected);
    db.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn keys_that_may_be_indexes_conflict_with_positions() {
    let mut db = Database::new();
    let (id, int, source) = declare(&mut db, DeclKind::Class, "Int");
    db.set_intrinsic(Intrinsic::Int, int);
    db.populate(id, definition(source, int));
    let (id, str, source) = declare(&mut db, DeclKind::Class, "Str");
    db.populate(id, definition(source, str));
    let item = |multiplicity, element| SchemaItem {
        multiplicity,
        element,
    };
    let items = |db: &mut Database, items: Vec<SchemaItem>| intern(db, Type::Schema(items.into()));
    let [minus_two, minus, zero, three] =
        [-2, -1, 0, 3].map(|i| intern(&mut db, Type::Literal(Literal::Int(i))));
    let top = db.top();
    let keyed = |key, value| Element::Keyed { key, value };
    let positional = |ty| item(Multiplicity::Required, Element::Positional(ty));
    let repeated = |ty| item(Multiplicity::Repeated, Element::Positional(ty));
    let promotion = |db: &mut Database, list| {
        let schema = items(db, list);
        db.promoted(schema)
    };
    let conflicts = [
        // `{Int, 0: Str}`
        vec![
            positional(int),
            item(Multiplicity::Required, keyed(zero, str)),
        ],
        // `{*Int, 3: Str}`, where position 3 may exist
        vec![
            repeated(int),
            item(Multiplicity::Required, keyed(three, str)),
        ],
        // `{*Int, *(Int): Str}`
        vec![repeated(int), item(Multiplicity::Repeated, keyed(int, str))],
        // `{Int, -1: Str}`: a negative index counts from the end
        vec![
            positional(int),
            item(Multiplicity::Required, keyed(minus, str)),
        ],
        // `{*Int, -1: Str}`, where position -1 may exist
        vec![
            repeated(int),
            item(Multiplicity::Required, keyed(minus, str)),
        ],
    ];
    for list in conflicts {
        assert_eq!(promotion(&mut db, list), Promotion::Conflict);
    }
    let fine = [
        // `{Int, 3: Str}`, where position 3 can't exist
        vec![
            positional(int),
            item(Multiplicity::Required, keyed(three, str)),
        ],
        // `{Int, -2: Str}`, where position -2 can't exist
        vec![
            positional(int),
            item(Multiplicity::Required, keyed(minus_two, str)),
        ],
        // `{...}`
        vec![repeated(top), item(Multiplicity::Repeated, keyed(top, top))],
        // `{0: Str}` has no positions
        vec![item(Multiplicity::Required, keyed(zero, str))],
    ];
    for list in fine {
        assert!(matches!(promotion(&mut db, list), Promotion::Promoted(_)));
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unknown_is_a_type_that_unions_do_not_absorb() {
    let mut db = Database::new();
    let unknown = db.unknown();
    assert_eq!(intern(&mut db, Type::Unknown(Kind::Type)), unknown);
    assert_ne!(unknown, db.top());
    assert_eq!(db.kind(unknown), Kind::Type);
    let a = intern(&mut db, Type::Literal(Literal::Int(1)));
    let au = union(&mut db, &[a, unknown]);
    assert!(matches!(db.ty(au), Type::Union(members) if members.len() == 2));
    assert_eq!(union(&mut db, &[unknown, unknown]), unknown);
    let top = db.top();
    assert_eq!(union(&mut db, &[unknown, top]), top);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn types_record_whether_they_contain_unknown() {
    let mut db = Database::new();
    db.allocate_unit();
    let unknown = db.unknown();
    let top = db.top();
    let one = int(&mut db, 1);
    let open = function(&mut db, &[one, unknown], top);
    let closed = function(&mut db, &[one], top);
    // A declaration's definition isn't part of the type naming it
    let (id, decl, source) = declare(&mut db, DeclKind::Alias, "Open");
    db.populate(id, definition(source, open));
    for (ty, expected) in [
        (unknown, true),
        (open, true),
        (closed, false),
        (decl, false),
    ] {
        assert_eq!(db.contains_unknown(ty), expected);
    }
    db.seal();
    // Layers and forks read the bits of what they're over
    let mut layer = Database::fork(&db.share());
    let wrapped = function(&mut layer, &[closed], open);
    let layer = Database::fork(&layer.share());
    assert!(layer.contains_unknown(open) && layer.contains_unknown(wrapped));
    let mut fork = Database::fork(&Database::share(layer));
    let unknown = fork.unknown();
    let rest = function(&mut fork, &[closed], unknown);
    assert!(fork.contains_unknown(rest) && !fork.contains_unknown(closed));
    let nested = union(&mut fork, &[rest, one]);
    assert!(fork.contains_unknown(nested) && fork.contains_unknown(wrapped));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn walks_stop_at_the_first_break() {
    let mut db = Database::new();
    let top = db.top();
    let one = int(&mut db, 1);
    let two = int(&mut db, 2);
    let root = function(&mut db, &[one, two], top);
    let mut visited = 0;
    let found = db.walk(root, |id, _| {
        visited += 1;
        match db.ty(id) {
            Type::Literal(_) => ControlFlow::Break(id),
            _ => ControlFlow::Continue(()),
        }
    });
    assert!(matches!(found, ControlFlow::Break(id) if id == one || id == two));
    // Of the function, its parameters, both literals and its result
    assert!(visited < 5);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn unknown_schema_is_a_distinct_schema() {
    let mut db = Database::new();
    let unknown = db.unknown_schema();
    assert_eq!(intern(&mut db, Type::Unknown(Kind::Schema)), unknown);
    assert_ne!(unknown, db.unknown());
    assert_eq!(db.kind(unknown), Kind::Schema);
    assert_eq!(db.unknown_of(Kind::Schema), unknown);
    assert_eq!(db.unknown_of(Kind::Type), db.unknown());
    // It stands where a schema must, as in a function's parameters
    let result = db.unknown();
    let func = Type::Function(Function {
        params: unknown,
        result,
        input: None,
        output: None,
        diverges: false,
    });
    intern(&mut db, func);
    assert_panics(|| {
        db.intern(Type::Union(vec![UnionMember::Type(unknown)].into()));
    });
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn substitution_replaces_the_outer_group_and_shifts_under_quantifiers() {
    let mut db = Database::new();
    let a = reference(&mut db, 0, 0, Kind::Type);
    let b = reference(&mut db, 0, 1, Kind::Type);
    let one = intern(&mut db, Type::Literal(Literal::Int(1)));
    // The arguments are themselves open, in the scope where the result is used
    let outer = reference(&mut db, 0, 3, Kind::Type);
    let body = function(&mut db, &[a], b);
    assert_eq!(
        db.substitute(body, &[one, outer]),
        function(&mut db, &[one], outer)
    );
    // Under a nested quantifier, local references stay and arguments shift
    let local = reference(&mut db, 0, 0, Kind::Type);
    let a_inner = reference(&mut db, 1, 0, Kind::Type);
    let inner = function(&mut db, &[local], a_inner);
    let nested = quantify(&mut db, vec![binder(Kind::Type)], inner);
    let outer_inner = reference(&mut db, 1, 3, Kind::Type);
    let expected = function(&mut db, &[local], outer_inner);
    let expected = quantify(&mut db, vec![binder(Kind::Type)], expected);
    assert_eq!(db.substitute(nested, &[outer, one]), expected);
    // A closed type has no reference beyond its group
    let beyond = reference(&mut db, 1, 0, Kind::Type);
    assert_panics(|| {
        db.substitute(beyond, &[one]);
    });
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn open_groups_count_the_groups_a_type_refers_into() {
    let mut db = Database::new();
    let one = intern(&mut db, Type::Literal(Literal::Int(1)));
    let a = reference(&mut db, 0, 0, Kind::Type);
    let outer = reference(&mut db, 2, 0, Kind::Type);
    assert_eq!(db.open_groups(one), 0);
    assert_eq!(db.open_groups(a), 1);
    let func = function(&mut db, &[one], outer);
    assert_eq!(db.open_groups(func), 3);
    // A quantifier's own references are local, and those past it one nearer
    let local = reference(&mut db, 0, 0, Kind::Type);
    let closed = quantify(&mut db, vec![binder(Kind::Type)], local);
    assert_eq!(db.open_groups(closed), 0);
    let past = reference(&mut db, 1, 0, Kind::Type);
    let inner = function(&mut db, &[local], past);
    let open = quantify(&mut db, vec![binder(Kind::Type)], inner);
    assert_eq!(db.open_groups(open), 1);
    // The deepest reference still counts exactly
    let deepest = reference(&mut db, usize::from(u16::MAX), 0, Kind::Type);
    assert_eq!(db.open_groups(deepest), u32::from(u16::MAX) + 1);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn replacing_a_closed_type_rebuilds_what_contains_it() {
    let mut db = Database::new();
    let one = intern(&mut db, Type::Literal(Literal::Int(1)));
    let two = intern(&mut db, Type::Literal(Literal::Int(2)));
    let three = intern(&mut db, Type::Literal(Literal::Int(3)));
    let body = function(&mut db, &[one, two], one);
    let expected = function(&mut db, &[three, two], three);
    assert_eq!(db.replace_closed(body, one, three), expected);
    // A type without it is itself
    assert_eq!(db.replace_closed(body, three, two), body);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn merging_groups_undoes_splitting() {
    let mut db = Database::new();
    let a = reference(&mut db, 0, 0, Kind::Type);
    let b = reference(&mut db, 0, 1, Kind::Type);
    let c = reference(&mut db, 0, 2, Kind::Type);
    // The last binder's bound mentions the first, and a nested quantifier refers
    // past its own group
    let bounded = Binder {
        bound: Some(a),
        ..binder(Kind::Type)
    };
    let local = reference(&mut db, 0, 0, Kind::Type);
    let b_inner = reference(&mut db, 1, 1, Kind::Type);
    let inner = function(&mut db, &[local], b_inner);
    let inner = quantify(&mut db, vec![binder(Kind::Type)], inner);
    let body = function(&mut db, &[a, b, inner], c);
    let binders = vec![binder(Kind::Type), binder(Kind::Type), bounded];
    let flat = quantify(&mut db, binders.clone(), body);
    for count in 0..=binders.len() {
        let split = db.split(flat, count);
        assert_eq!(db.merge_groups(&binders[..count], split), flat, "{count}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn members_and_overloads_are_checked() {
    let mut db = Database::new();
    let (class, class_ty, class_source) = declare(&mut db, DeclKind::Class, "Box");
    let (method, _, method_source) = declare(&mut db, DeclKind::Function, "get");
    let (overload, _, overload_source) = declare(&mut db, DeclKind::Function, "get");
    let name = db.intern_symbol("get");
    let field = db.intern_symbol("item");
    let schema = db.unknown_schema();
    let int = intern(&mut db, Type::Literal(Literal::Int(1)));
    let field_of = |ty| Member::Field {
        ty,
        scope: Scope::Instance,
        public: true,
    };
    // A field is a type, and only a class has members
    let mut bad = definition(class_source.clone(), class_ty);
    bad.members = vec![(
        MemberKey {
            name: field,
            special: false,
            private: false,
        },
        field_of(schema),
    )]
    .into();
    assert_panics(|| db.populate(class, bad.clone()));
    let mut not_class = definition(method_source.clone(), int);
    not_class.members = bad.members.clone();
    assert_panics(|| db.populate(method, not_class.clone()));

    let mut good = definition(class_source, class_ty);
    good.members = vec![
        (
            MemberKey {
                name: field,
                special: false,
                private: false,
            },
            field_of(int),
        ),
        (
            MemberKey {
                name,
                special: false,
                private: false,
            },
            Member::Method {
                decl: method,
                scope: Scope::Instance,
                public: true,
            },
        ),
    ]
    .into();
    db.populate(class, good);
    db.populate(method, definition(method_source, int));
    db.populate(overload, definition(overload_source, int));
    assert_panics(|| {
        let mut db = Database::new();
        let id = db.allocate();
        db.set_overloads(id, vec![]);
    });
    db.set_overloads(method, vec![overload]);
    db.seal();
    assert_eq!(db.overloads(method), [overload]);
    assert_eq!(db.implementation(method), Some(method));
    assert!(db.overloads(overload).is_empty());
    assert_eq!(db.declarations().count(), 3);
    assert_eq!(db.declaration(class).members.len(), 2);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "is not a function")]
fn a_method_member_must_be_a_function() {
    let mut db = Database::new();
    let (class, class_ty, class_source) = declare(&mut db, DeclKind::Class, "Box");
    let name = db.intern_symbol("get");
    let mut declaration = definition(class_source, class_ty);
    declaration.members = vec![(
        MemberKey {
            name,
            special: false,
            private: false,
        },
        Member::Method {
            decl: class,
            scope: Scope::Instance,
            public: true,
        },
    )]
    .into();
    db.populate(class, declaration);
    db.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn schema_order_multiplicity_and_argument_modes_are_structural() {
    let mut db = Database::new();
    let a = intern(&mut db, Type::Literal(Literal::Int(1)));
    let b = intern(&mut db, Type::Literal(Literal::Int(2)));
    let ab = schema(&mut db, &[a, b]);
    assert_ne!(ab, schema(&mut db, &[b, a]));
    let mut forms = FxHashSet::default();
    for multiplicity in [
        Multiplicity::Required,
        Multiplicity::Optional,
        Multiplicity::Repeated,
    ] {
        for element in [
            Element::Positional(a),
            Element::Keyed { key: a, value: b },
            Element::Include(ab),
        ] {
            forms.insert(intern(
                &mut db,
                Type::Schema(
                    vec![SchemaItem {
                        multiplicity,
                        element,
                    }]
                    .into(),
                ),
            ));
        }
    }
    assert_eq!(forms.len(), 9);
    let (_, pack, __source) = declare(&mut db, DeclKind::Class, "Pack");
    let key = db.intern_symbol("item");
    let mut apps = FxHashSet::default();
    for arg in [
        Argument::Positional(ab),
        Argument::Keyword(key, ab),
        Argument::Expand(ab),
    ] {
        apps.insert(intern(
            &mut db,
            Type::Apply {
                base: pack,
                args: vec![arg].into(),
                kind: Kind::Type,
            },
        ));
    }
    assert_eq!(apps.len(), 3);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn binder_semantics_participate_in_identity() {
    let mut db = Database::new();
    let top = db.top();
    let empty = schema(&mut db, &[]);
    let key = db.intern_symbol("K");
    let base = binder(Kind::Type);
    let plain = quantify(&mut db, vec![base.clone()], top);
    let variations = [
        Binder {
            binding: Binding::Keyword(key),
            ..base.clone()
        },
        Binder {
            bound: Some(top),
            ..base.clone()
        },
        Binder {
            default: Some(top),
            ..base.clone()
        },
        Binder {
            variance: Variance::Covariant,
            ..base.clone()
        },
        Binder {
            variance: Variance::Contravariant,
            ..base.clone()
        },
    ];
    let mut distinct = FxHashSet::from_iter([plain]);
    for b in variations {
        distinct.insert(quantify(&mut db, vec![b], top));
    }
    assert_eq!(distinct.len(), 6);
    let mut rest_types = FxHashSet::default();
    for rest in [Rest::All, Rest::Positional, Rest::Keyed] {
        for bound in [None, Some(empty)] {
            rest_types.insert(quantify(
                &mut db,
                vec![Binder {
                    kind: Kind::Schema,
                    binding: Binding::Rest(rest),
                    bound,
                    default: None,
                    variance: Variance::Invariant,
                    carried: Carried::None,
                }],
                top,
            ));
        }
    }
    assert_eq!(rest_types.len(), 6);
    assert_eq!(quantify(&mut db, vec![], top), top);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn local_kind_checks_reject_invalid_shapes() {
    let mut db = Database::new();
    let top = db.top();
    let empty = schema(&mut db, &[]);
    let bad = [
        Type::Function(Function {
            params: top,
            result: top,
            input: None,
            output: None,
            diverges: false,
        }),
        Type::Function(Function {
            params: empty,
            result: empty,
            input: None,
            output: None,
            diverges: false,
        }),
        Type::Function(Function {
            params: empty,
            result: top,
            input: Some(empty),
            output: None,
            diverges: false,
        }),
        Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Include(top),
            }]
            .into(),
        ),
        Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Keyed {
                    key: empty,
                    value: top,
                },
            }]
            .into(),
        ),
        Type::Apply {
            base: top,
            args: vec![Argument::Expand(top)].into(),
            kind: Kind::Type,
        },
        Type::Union(vec![UnionMember::Expand(top)].into()),
    ];
    for ty in bad {
        assert_panics(|| {
            db.intern(ty);
        });
    }
    let rest = Binder {
        binding: Binding::Rest(Rest::All),
        ..binder(Kind::Type)
    };
    assert_panics(|| {
        db.intern(Type::Quantified {
            binders: vec![rest].into(),
            body: top,
        });
    });
    for (kind, bound) in [(Kind::Type, empty), (Kind::Schema, top)] {
        let wrong_bound = Binder {
            bound: Some(bound),
            ..binder(kind)
        };
        assert_panics(|| {
            db.intern(Type::Quantified {
                binders: vec![wrong_bound].into(),
                body: top,
            });
        });
    }
    let wrong_default = Binder {
        default: Some(empty),
        ..binder(Kind::Type)
    };
    assert_panics(|| {
        db.intern(Type::Quantified {
            binders: vec![wrong_default].into(),
            body: top,
        });
    });
    let (a, _, a_source) = declare(&mut db, DeclKind::Alias, "A");
    assert_panics(|| {
        db.populate(a, definition(a_source.clone(), empty));
    });
    let mut def = definition(a_source, top);
    def.supertypes = vec![Supertype {
        ty: top,
        runtime: true,
    }]
    .into();
    assert_panics(|| {
        db.populate(a, def);
    });
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn shifting_respects_groups_slots_and_cutoffs() {
    let mut db = Database::new();
    let outer = reference(&mut db, 1, 3, Kind::Type);
    let local = reference(&mut db, 0, 0, Kind::Type);
    let params = schema(&mut db, &[local, outer]);
    let f = intern(
        &mut db,
        Type::Function(Function {
            params,
            result: outer,
            input: Some(outer),
            output: Some(local),
            diverges: false,
        }),
    );
    let b = Binder {
        bound: Some(outer),
        default: Some(local),
        ..binder(Kind::Type)
    };
    let root = quantify(&mut db, vec![b], f);
    let shifted = db.shift(root, 0, 2).unwrap();
    let expected_outer = reference(&mut db, 3, 3, Kind::Type);
    let mut nodes = FxHashSet::default();
    walk_all(&db, shifted, |id, _| {
        nodes.insert(id);
    });
    assert!(nodes.contains(&local));
    assert!(nodes.contains(&expected_outer));
    assert!(!nodes.contains(&outer));
    assert_eq!(db.shift(shifted, 0, -2).unwrap(), root);
    assert_eq!(db.shift(root, 1, 1).unwrap(), root);
    assert_eq!(
        db.shift(root, 0, -1),
        Err(RemovedBinder(BoundRef { depth: 1, slot: 3 }))
    );
    let free = reference(&mut db, 0, 0, Kind::Type);
    assert_eq!(
        db.shift(free, 0, -1),
        Err(RemovedBinder(BoundRef { depth: 0, slot: 0 }))
    );
    assert_eq!(db.shift(root, 0, 0).unwrap(), root);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn scope_sensitive_memoization_distinguishes_shared_occurrences() {
    let mut db = Database::new();
    let same = reference(&mut db, 0, 0, Kind::Type);
    let local_function = function(&mut db, &[same], same);
    let quantified = quantify(&mut db, vec![binder(Kind::Type)], local_function);
    let mixed = function(&mut db, &[quantified, same], same);
    let shifted = db.shift(mixed, 0, 1).unwrap();
    let free_shifted = reference(&mut db, 1, 0, Kind::Type);
    let mut seen = FxHashSet::default();
    walk_all(&db, shifted, |id, depth| {
        seen.insert((id, depth));
    });
    assert!(seen.contains(&(same, 1)));
    assert!(seen.contains(&(free_shifted, 0)));
    assert!(!seen.contains(&(same, 0)));
    assert!(seen.contains(&(quantified, 0)));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn all_structural_edges_are_walked_and_rebuilt() {
    let mut db = Database::new();
    let leaves: Vec<_> = (0..13)
        .map(|slot| reference(&mut db, 1, slot, Kind::Type))
        .collect();
    let pack = reference(&mut db, 1, 13, Kind::Schema);
    let key = db.intern_symbol("K");
    let app = intern(
        &mut db,
        Type::Apply {
            base: leaves[0],
            args: vec![
                Argument::Positional(leaves[1]),
                Argument::Keyword(key, leaves[2]),
                Argument::Expand(pack),
            ]
            .into(),
            kind: Kind::Type,
        },
    );
    let either = intern(
        &mut db,
        Type::Union(vec![UnionMember::Type(leaves[3]), UnionMember::Expand(pack)].into()),
    );
    let params = intern(
        &mut db,
        Type::Schema(
            vec![
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Positional(app),
                },
                SchemaItem {
                    multiplicity: Multiplicity::Optional,
                    element: Element::Keyed {
                        key: leaves[4],
                        value: leaves[5],
                    },
                },
                SchemaItem {
                    multiplicity: Multiplicity::Repeated,
                    element: Element::Include(pack),
                },
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Positional(either),
                },
            ]
            .into(),
        ),
    );
    let f = intern(
        &mut db,
        Type::Function(Function {
            params,
            result: leaves[6],
            input: Some(leaves[7]),
            output: Some(leaves[8]),
            diverges: false,
        }),
    );
    let rest_bound = intern(
        &mut db,
        Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Repeated,
                element: Element::Positional(leaves[11]),
            }]
            .into(),
        ),
    );
    let q = quantify(
        &mut db,
        vec![
            Binder {
                bound: Some(leaves[9]),
                default: Some(leaves[10]),
                ..binder(Kind::Type)
            },
            Binder {
                bound: Some(rest_bound),
                binding: Binding::Rest(Rest::All),
                default: Some(pack),
                ..binder(Kind::Schema)
            },
            Binder {
                bound: Some(pack),
                ..binder(Kind::Schema)
            },
            Binder {
                default: Some(leaves[12]),
                ..binder(Kind::Type)
            },
        ],
        f,
    );
    let mut seen = FxHashSet::default();
    walk_all(&db, q, |id, depth| {
        seen.insert((id, depth));
    });
    for leaf in leaves.iter().copied().chain([pack]) {
        assert!(seen.contains(&(leaf, 1)));
    }
    let shifted = db.shift(q, 0, 1).unwrap();
    let mut after = FxHashSet::default();
    walk_all(&db, shifted, |id, depth| {
        after.insert((id, depth));
    });
    for leaf in leaves.into_iter().chain([pack]) {
        assert!(!after.contains(&(leaf, 1)));
        let shifted_leaf = db.shift(leaf, 0, 1).unwrap();
        assert!(after.contains(&(shifted_leaf, 1)));
    }
    assert_eq!(db.shift(shifted, 0, -1).unwrap(), q);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn coordinate_limits_are_checked_without_truncation() {
    assert_panics(|| {
        BoundRef::new(65536, 0);
    });
    assert_panics(|| {
        BoundRef::new(0, 65536);
    });
    assert_eq!(
        BoundRef::new(65535, 65535),
        BoundRef {
            depth: 65535,
            slot: 65535
        }
    );
    let mut db = Database::new();
    let far = reference(&mut db, 65535, 0, Kind::Type);
    assert_panics(|| {
        let _ = db.shift(far, 0, 1);
    });
    assert_panics(|| {
        let _ = db.shift(far, 0, i32::MAX);
    });
    assert!(matches!(db.shift(far, 0, i32::MIN), Err(RemovedBinder(_))));
    let top = db.top();
    let too_many = Type::Quantified {
        binders: vec![binder(Kind::Type); 65537].into(),
        body: top,
    };
    assert_panics(|| {
        db.intern(too_many);
    });
    let maximum = Type::Quantified {
        binders: vec![binder(Kind::Type); 65536].into(),
        body: top,
    };
    db.intern(maximum);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn shared_interning_preserves_borrowed_types() {
    let mut db = Database::new();
    db.seal();
    let db = &db;
    let id = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Type,
    });
    let borrowed = db.ty(id);
    for value in 0..1024 {
        db.intern(Type::Literal(Literal::Int(value)));
    }
    let shifted = db.shift(id, 0, 1).unwrap();
    assert_ne!(shifted, id);
    assert_eq!(db.intern(borrowed.clone()), id);
    assert!(std::ptr::eq(borrowed, db.ty(id)));
    assert_eq!(db.shift(shifted, 0, -1).unwrap(), id);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "unallocated unit ID")]
fn declarations_require_allocated_units() {
    let mut db = Database::new();
    let mut src = source(&mut db, DeclKind::Alias, "A");
    src.span.unit = UnitId::from_index(1);
    let id = db.allocate();
    db.populate(id, definition(src, db.top()));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn forward_schema_kinds_are_checked_when_sealing() {
    let mut db = Database::new();
    let (id, reference, mut source) = declare(&mut db, DeclKind::Alias, "Schema");
    source.result_kind = Kind::Schema;
    let callable = db.intern(Type::Function(Function {
        params: reference,
        result: db.top(),
        input: None,
        output: None,
        diverges: false,
    }));
    let empty = db.intern(Type::Schema(alias::Box::default()));
    db.populate(id, definition(source, empty));
    db.seal();
    assert!(db.is_sealed());
    assert_eq!(db.kind(reference), Kind::Schema);
    assert_eq!(db.declaration(id).ty, empty);
    assert_eq!(db.intern(db.ty(callable).clone()), callable);
}

/// A shared database holding the literal `1`, a declaration of it, and the symbol `a`
fn shared() -> (Arc<Shared>, TypeId, DeclId, SymbolId) {
    let mut db = Database::new();
    db.allocate_unit();
    let one = int(&mut db, 1);
    let (id, _, source) = declare(&mut db, DeclKind::Alias, "One");
    db.populate(id, definition(source, one));
    let a = db.intern_symbol("a");
    db.seal();
    (db.share(), one, id, a)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn forks_read_their_base() {
    let (base, one, id, a) = shared();
    let mut fork = Database::fork(&base);
    assert!(fork.is_sealed());
    assert_eq!(int(&mut fork, 1), one);
    assert_eq!(fork.declaration(id).ty, one);
    assert_eq!(fork.intern_symbol("a"), a);
    assert_eq!(fork.symbol(a), "a");
    assert_eq!(fork.top(), base.fixed.top);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn layers_over_a_settling_layer_read_its_table() {
    let (base, one, id, _) = shared();
    assert_eq!(Database::fork(&base).settled(id), None);
    let mut fork = Database::fork(&base);
    let two = int(&mut fork, 2);
    fork.settle(Arc::new(FxHashMap::from_iter([(
        id,
        SettledMember::Value(two),
    )])));
    assert_eq!(fork.settled(id), Some(SettledMember::Value(two)));
    let mut layer = Database::fork(&fork.share());
    assert_ne!(int(&mut layer, 3), one);
    let fork = Database::fork(&layer.share());
    assert_eq!(fork.settled(id), Some(SettledMember::Value(two)));
    assert_panics(|| Database::new().settle(Arc::default()));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn forks_intern_after_their_base() {
    let (base, one, ..) = shared();
    let mut fork = Database::fork(&base);
    let two = int(&mut fork, 2);
    assert!(two.index() >= base.types.len());
    assert_eq!(int(&mut fork, 2), two);
    assert_eq!(fork.ty(two), &Type::Literal(Literal::Int(2)));
    let both = union(&mut fork, &[two, one]);
    assert_eq!(
        fork.ty(both),
        &Type::Union(alias::Box::from(vec![
            UnionMember::Type(one),
            UnionMember::Type(two),
        ]))
    );
    let b = fork.intern_symbol("b");
    assert!(b.index() >= base.symbols.len());
    assert_eq!(fork.symbol(b), "b");
    let fresh = fork.fresh_symbol("b");
    assert_ne!(fresh, b);
    assert_eq!(fork.symbol(fresh), "b");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn forks_are_independent() {
    let (base, ..) = shared();
    let mut first = Database::fork(&base);
    let mut second = Database::fork(&base);
    let two = int(&mut first, 2);
    let three = int(&mut second, 3);
    assert_eq!(two, three);
    assert_eq!(first.ty(two), &Type::Literal(Literal::Int(2)));
    assert_eq!(second.ty(three), &Type::Literal(Literal::Int(3)));
    assert_eq!(int(&mut second, 2).index(), three.index() + 1);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "declaration database is shared")]
fn forks_cannot_build() {
    let (base, ..) = shared();
    Database::fork(&base).allocate();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "only a sealed database")]
fn sharing_requires_sealing() {
    Database::new().share();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "type kind mismatch")]
fn sealing_checks_forward_kinds_even_after_normalization() {
    let mut db = Database::new();
    let (id, reference, mut source) = declare(&mut db, DeclKind::Alias, "Schema");
    source.result_kind = Kind::Schema;
    // Top absorbs the reference, but its kind must still be checked.
    let top = db.top();
    assert_eq!(union(&mut db, &[top, reference]), top);
    let empty = db.intern(Type::Schema(alias::Box::default()));
    db.populate(id, definition(source, empty));
    db.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn intrinsic_associations_are_optional_and_write_once() {
    let intrinsics = [
        Intrinsic::Union,
        Intrinsic::Func,
        Intrinsic::Int,
        Intrinsic::Bool,
        Intrinsic::Sym,
        Intrinsic::Nil,
        Intrinsic::Str,
        Intrinsic::Keys,
        Intrinsic::Values,
        Intrinsic::Entries,
        Intrinsic::Tuple,
    ];
    let mut db = Database::new();
    let mut registered = Vec::new();
    for intrinsic in intrinsics {
        assert_eq!(db.intrinsic(intrinsic), None);
        let (id, ty, source) = declare(&mut db, DeclKind::OpaqueAlias, "stub");
        // Registration supports forward declaration references.
        db.set_intrinsic(intrinsic, ty);
        db.populate(id, definition(source, ty));
        assert_panics(|| db.set_intrinsic(intrinsic, ty));
        assert_panics(|| db.set_intrinsic(intrinsic, db.top()));
        assert_eq!(db.intrinsic(intrinsic), Some(ty));
        registered.push((intrinsic, ty));
    }
    db.seal();
    for (intrinsic, ty) in registered {
        assert_eq!(db.intrinsic(intrinsic), Some(ty));
        assert_panics(|| db.set_intrinsic(intrinsic, ty));
    }

    let mut empty = Database::new();
    empty.seal();
    for intrinsic in intrinsics {
        assert_eq!(empty.intrinsic(intrinsic), None);
        assert_panics(|| empty.set_intrinsic(intrinsic, empty.top()));
        assert_eq!(empty.intrinsic(intrinsic), None);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn intrinsic_associations_require_type_kind() {
    let mut db = Database::new();
    let schema = db.intern(Type::Schema(alias::Box::default()));
    assert_panics(|| db.set_intrinsic(Intrinsic::Union, schema));
    assert_eq!(db.intrinsic(Intrinsic::Union), None);
    let (id, ty, mut source) = declare(&mut db, DeclKind::Alias, "Schema");
    db.set_intrinsic(Intrinsic::Int, ty);
    source.result_kind = Kind::Schema;
    db.populate(id, definition(source, schema));
    assert_panics(|| db.seal());
}

/// A generic declaration of `count` type binders
fn generic(db: &mut Database, name: &str, count: usize, body: TypeId) -> DeclId {
    let (id, _, source) = declare(db, DeclKind::Alias, name);
    let ty = quantify(db, vec![binder(Kind::Type); count], body);
    let binders = (0..count)
        .map(|_| BinderSource {
            name: source.name.unwrap(),
            bound: None,
            default: None,
            origin: BinderOrigin::Written,
        })
        .collect();
    db.populate(
        id,
        Declaration {
            binders,
            ..definition(source, ty)
        },
    );
    id
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rigids_abstract_back_to_their_group() {
    let mut db = Database::new();
    let t = reference(&mut db, 0, 0, Kind::Type);
    let u = reference(&mut db, 0, 1, Kind::Type);
    let outer = reference(&mut db, 1, 1, Kind::Type);
    let local = reference(&mut db, 0, 0, Kind::Type);
    let nested_body = union(&mut db, &[outer, local]);
    let nested = quantify(&mut db, vec![binder(Kind::Type)], nested_body);
    let body = function(&mut db, &[t, nested], u);
    let f = generic(&mut db, "f", 2, body);
    let g = generic(&mut db, "g", 1, t);

    let rigids = db.rigids(f);
    assert_eq!(rigids, db.rigids(f), "rigids are interned");
    assert_eq!(
        db.ty(rigids[1]),
        &Type::Rigid {
            decl: f,
            slot: 1,
            kind: Kind::Type
        }
    );
    let checked = db.substitute(body, &rigids);
    assert_ne!(checked, body);
    assert_eq!(db.abstract_rigids(checked, f), Ok(body));

    let foreign = db.rigids(g)[0];
    let escaped = union(&mut db, &[checked, foreign]);
    assert_eq!(db.abstract_rigids(escaped, f), Err(Escape(foreign)));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rigids_quantify_over_part_of_their_group() {
    let mut db = Database::new();
    let t = reference(&mut db, 0, 0, Kind::Type);
    let f = generic(&mut db, "f", 3, t);
    let g = generic(&mut db, "g", 1, t);
    let (rigids, enclosing) = (db.rigids(f), db.rigids(g)[0]);
    // What the type refers to outside itself, as a rule's hole is
    let hole = reference(&mut db, 0, 0, Kind::Type);
    let checked = function(&mut db, &[rigids[1], hole, enclosing, rigids[2]], rigids[1]);

    let own = reference(&mut db, 0, 0, Kind::Type);
    let outside = reference(&mut db, 1, 0, Kind::Type);
    let body = function(&mut db, &[own, outside, enclosing, rigids[2]], own);
    let expected = quantify(&mut db, vec![binder(Kind::Type)], body);
    assert_eq!(db.quantify_rigids(checked, f, &[enclosing], 1), expected);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic(expected = "rigid in a declaration")]
fn declarations_never_contain_rigids() {
    let mut db = Database::new();
    let t = reference(&mut db, 0, 0, Kind::Type);
    let f = generic(&mut db, "f", 1, t);
    let rigid = db.rigids(f)[0];
    let (id, _, source) = declare(&mut db, DeclKind::Alias, "leak");
    db.populate(id, definition(source, rigid));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn binder_bounds_substitute_arguments_or_take_rest_shapes() {
    let mut db = Database::new();
    let t = reference(&mut db, 0, 0, Kind::Type);
    let bounded = Binder {
        bound: Some(t),
        ..binder(Kind::Type)
    };
    let top = db.top();
    assert_eq!(db.binder_bound(&bounded, &[top]), Some(top));
    assert_eq!(db.binder_bound(&binder(Kind::Type), &[top]), None);
    // Without a designated `Sym`, keys are dynamic
    let (key, value) = (db.unknown(), db.top());
    let item = |element| SchemaItem {
        multiplicity: Multiplicity::Repeated,
        element,
    };
    let positional = item(Element::Positional(value));
    let keyed = item(Element::Keyed { key, value });
    for (rest, items) in [
        (Rest::Positional, vec![positional.clone()]),
        (Rest::Keyed, vec![keyed.clone()]),
        (Rest::All, vec![positional, keyed]),
    ] {
        let shape = intern(&mut db, Type::Schema(items.into()));
        let pack = Binder {
            binding: Binding::Rest(rest),
            ..binder(Kind::Schema)
        };
        assert_eq!(db.rest_shape(rest), shape);
        assert_eq!(db.binder_bound(&pack, &[]), Some(shape));
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn sealed_declarations_can_be_retyped_and_are_revalidated() {
    let mut db = Database::new();
    let t = reference(&mut db, 0, 0, Kind::Type);
    let f = generic(&mut db, "f", 1, t);
    let top = db.top();
    let constant = quantify(&mut db, vec![binder(Kind::Type)], top);
    db.seal();
    db.retype(f, constant);
    assert_eq!(db.declaration(f).ty, constant);
    let rigid = db.rigids(f)[0];
    let leak = quantify(&mut db, vec![binder(Kind::Type)], rigid);
    assert_panics(|| db.retype(f, leak));
    let unquantified = db.top();
    assert_panics(|| db.retype(f, unquantified));
}

fn item(multiplicity: Multiplicity, element: Element) -> SchemaItem {
    SchemaItem {
        multiplicity,
        element,
    }
}

fn items(db: &mut Database, items: Vec<SchemaItem>) -> TypeId {
    intern(db, Type::Schema(items.into()))
}

fn map(db: &mut Database, packs: &[TypeId], pattern: TypeId) -> TypeId {
    intern(db, mapping(packs, pattern))
}

/// The schema of a mapped inclusion alone, `{...P}`
fn mapping(packs: &[TypeId], pattern: TypeId) -> Type {
    Type::Schema(
        vec![SchemaItem {
            multiplicity: Multiplicity::Required,
            element: Element::Map(Mapping {
                packs: packs.iter().copied().collect(),
                key: None,
                value: pattern,
            }),
        }]
        .into(),
    )
}

fn int(db: &mut Database, value: i128) -> TypeId {
    intern(db, Type::Literal(Literal::Int(value)))
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_keyed_mapping_keys_each_item_by_its_key() {
    let mut db = Database::new();
    let [a, b] = ["a", "b"].map(|name| {
        let name = db.intern_symbol(name);
        intern(&mut db, Type::Literal(Literal::Sym(name)))
    });
    let [one, two] = [1, 2].map(|value| int(&mut db, value));
    let keys = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(a)),
            item(Multiplicity::Optional, Element::Positional(b)),
        ],
    );
    let values = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(one)),
            item(Multiplicity::Optional, Element::Positional(two)),
        ],
    );
    // `...(K): V` over the packs zipped, each item keeping their multiplicity
    let key = reference(&mut db, 0, 0, Kind::Type);
    let value = reference(&mut db, 0, 1, Kind::Type);
    let keyed = |packs: &[TypeId]| {
        Type::Schema(
            vec![item(
                Multiplicity::Required,
                Element::Map(Mapping {
                    packs: packs.iter().copied().collect(),
                    key: Some(key),
                    value,
                }),
            )]
            .into(),
        )
    };
    let expected = items(
        &mut db,
        vec![
            item(
                Multiplicity::Required,
                Element::Keyed { key: a, value: one },
            ),
            item(
                Multiplicity::Optional,
                Element::Keyed { key: b, value: two },
            ),
        ],
    );
    assert_eq!(intern(&mut db, keyed(&[keys, values])), expected);
    // The identity's key is still mapped, so it isn't the pack
    let pack = reference(&mut db, 0, 0, Kind::Schema);
    let identity = Type::Schema(
        vec![item(
            Multiplicity::Required,
            Element::Map(Mapping {
                packs: vec![pack].into(),
                key: Some(key),
                value: key,
            }),
        )]
        .into(),
    );
    let identity = intern(&mut db, identity);
    assert_ne!(identity, pack);
    assert!(db.mapping(identity).is_some());
    // Items of a pack not yet known stay mapped beside the others
    let rest = reference(&mut db, 0, 1, Kind::Schema);
    let mixed = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(one)),
            item(
                Multiplicity::Required,
                Element::Map(Mapping {
                    packs: vec![rest].into(),
                    key: Some(key),
                    value: key,
                }),
            ),
        ],
    );
    assert!(
        matches!(db.ty(mixed), Type::Schema(items) if matches!(items[1].element, Element::Map(_)))
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_over_a_mapping_not_yet_known_stays() {
    let mut db = Database::new();
    let pack = reference(&mut db, 0, 0, Kind::Schema);
    let pattern = reference(&mut db, 0, 0, Kind::Type);
    let (_, boxed, _) = declare(&mut db, DeclKind::Class, "Box");
    let boxed = intern(
        &mut db,
        Type::Apply {
            base: boxed,
            args: vec![Argument::Positional(pattern)].into(),
            kind: Kind::Type,
        },
    );
    let inner = map(&mut db, &[pack], boxed);
    let outer = map(&mut db, &[inner], boxed);
    assert_ne!(outer, inner);
    assert_eq!(
        db.mapping(outer).map(|mapping| &mapping.packs[..]),
        Some(&[inner][..])
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_over_a_known_pack_reduces_item_by_item() {
    let mut db = Database::new();
    // `(item) -> T`, where `T` is outside the mapping
    let local = reference(&mut db, 0, 0, Kind::Type);
    let outer = reference(&mut db, 1, 0, Kind::Type);
    let pattern = function(&mut db, &[local], outer);
    let t = reference(&mut db, 0, 0, Kind::Type);
    let applied = |db: &mut Database, item| function(db, &[item], t);
    let [one, two, three, four] = [1, 2, 3, 4].map(|value| int(&mut db, value));
    let key = db.intern_symbol("a");
    let key = intern(&mut db, Type::Literal(Literal::Sym(key)));
    let rest = reference(&mut db, 0, 1, Kind::Schema);
    let nested = items(
        &mut db,
        vec![item(Multiplicity::Optional, Element::Positional(four))],
    );
    let pack = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(one)),
            item(Multiplicity::Optional, Element::Positional(two)),
            item(Multiplicity::Repeated, Element::Keyed { key, value: three }),
            // A known schema is spliced, its items taking on the multiplicity
            item(Multiplicity::Repeated, Element::Include(nested)),
            // One not yet known is mapped in turn
            item(Multiplicity::Required, Element::Include(rest)),
        ],
    );
    let elements = [
        (
            Multiplicity::Required,
            Element::Positional(applied(&mut db, one)),
        ),
        (
            Multiplicity::Optional,
            Element::Positional(applied(&mut db, two)),
        ),
        (
            Multiplicity::Repeated,
            Element::Keyed {
                key,
                value: applied(&mut db, three),
            },
        ),
        (
            Multiplicity::Repeated,
            Element::Positional(applied(&mut db, four)),
        ),
        (
            Multiplicity::Required,
            Element::Map(Mapping {
                packs: vec![rest].into(),
                key: None,
                value: pattern,
            }),
        ),
    ];
    let expected = items(
        &mut db,
        elements
            .into_iter()
            .map(|(multiplicity, element)| item(multiplicity, element))
            .collect(),
    );
    assert_eq!(map(&mut db, &[pack], pattern), expected);
    // A pack not yet known keeps the mapping, which is a schema
    let mapped = map(&mut db, &[rest], pattern);
    assert!(db.mapping(mapped).is_some());
    assert_eq!(db.kind(mapped), Kind::Schema);
    // The dynamic pack maps to the dynamic schema
    let unknown = db.unknown_schema();
    assert_eq!(map(&mut db, &[unknown], pattern), unknown);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn several_packs_reduce_only_when_their_items_correspond() {
    let mut db = Database::new();
    let first = reference(&mut db, 0, 0, Kind::Type);
    let second = reference(&mut db, 0, 1, Kind::Type);
    let top = db.top();
    let pattern = function(&mut db, &[first, second], top);
    let [one, two, three, four] = [1, 2, 3, 4].map(|value| int(&mut db, value));
    let [a, b] = ["a", "b"].map(|name| {
        let sym = db.intern_symbol(name);
        intern(&mut db, Type::Literal(Literal::Sym(sym)))
    });
    let pack = |db: &mut Database, positional, multiplicity, key, value| {
        items(
            db,
            vec![
                item(Multiplicity::Required, Element::Positional(positional)),
                item(multiplicity, Element::Keyed { key, value }),
            ],
        )
    };
    let left = pack(&mut db, one, Multiplicity::Repeated, a, two);
    let right = pack(&mut db, three, Multiplicity::Repeated, a, four);
    let applied = |db: &mut Database, x, y| function(db, &[x, y], top);
    let expected = vec![
        item(
            Multiplicity::Required,
            Element::Positional(applied(&mut db, one, three)),
        ),
        item(
            Multiplicity::Repeated,
            Element::Keyed {
                key: a,
                value: applied(&mut db, two, four),
            },
        ),
    ];
    let expected = items(&mut db, expected);
    assert_eq!(map(&mut db, &[left, right], pattern), expected);
    // Items that don't correspond keep the mapping
    let short = schema(&mut db, &[one]);
    let optional = pack(&mut db, three, Multiplicity::Optional, a, four);
    let rekeyed = pack(&mut db, three, Multiplicity::Repeated, b, four);
    let rest = reference(&mut db, 0, 0, Kind::Schema);
    let opaque = items(
        &mut db,
        vec![
            item(Multiplicity::Required, Element::Positional(one)),
            item(Multiplicity::Required, Element::Include(rest)),
        ],
    );
    let unknown = db.unknown_schema();
    for other in [short, optional, rekeyed, opaque, unknown] {
        let mapped = map(&mut db, &[left, other], pattern);
        assert!(db.mapping(mapped).is_some());
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn the_identity_mapping_over_one_pack_is_the_pack() {
    let mut db = Database::new();
    let local = reference(&mut db, 0, 0, Kind::Type);
    let pack = reference(&mut db, 0, 0, Kind::Schema);
    assert_eq!(map(&mut db, &[pack], local), pack);
    // A known pack stays as it is, inclusions and all
    let one = int(&mut db, 1);
    let known = items(
        &mut db,
        vec![
            item(Multiplicity::Optional, Element::Positional(one)),
            item(Multiplicity::Required, Element::Include(pack)),
        ],
    );
    assert_eq!(map(&mut db, &[known], local), known);
    // Over several packs, the others must still correspond to the first
    let other = reference(&mut db, 0, 1, Kind::Schema);
    let mapped = map(&mut db, &[pack, other], local);
    assert!(db.mapping(mapped).is_some());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_is_its_own_group() {
    let mut db = Database::new();
    // `{...(item, T)}` over the pack `S`, both outside the mapping
    let local = reference(&mut db, 0, 0, Kind::Type);
    let outer = reference(&mut db, 1, 0, Kind::Type);
    let top = db.top();
    let pattern = function(&mut db, &[local, outer], top);
    let pack = reference(&mut db, 0, 1, Kind::Schema);
    let mapped = map(&mut db, &[pack], pattern);
    let mut seen = FxHashSet::default();
    walk_all(&db, mapped, |id, depth| {
        seen.insert((id, depth));
    });
    assert!(seen.contains(&(pack, 0)));
    assert!(seen.contains(&(pattern, 1)));
    // Shifting leaves the item's references and moves the others
    let shifted_pack = reference(&mut db, 1, 1, Kind::Schema);
    let shifted_outer = reference(&mut db, 2, 0, Kind::Type);
    let shifted_pattern = function(&mut db, &[local, shifted_outer], top);
    let shifted = map(&mut db, &[shifted_pack], shifted_pattern);
    assert_eq!(db.shift(mapped, 0, 1), Ok(shifted));
    // Substituting a known pack reduces it, with what the pattern refers to
    // outside it substituted too
    let one = int(&mut db, 1);
    let two = int(&mut db, 2);
    let known = schema(&mut db, &[one]);
    let applied = function(&mut db, &[one, two], top);
    let expected = schema(&mut db, &[applied]);
    assert_eq!(db.substitute(mapped, &[two, known]), expected);
    // Only the number of packs is shape
    let other = map(&mut db, &[shifted_pack], pattern);
    assert!(db.ty(mapped).same_shape(db.ty(other)));
    let pair = map(&mut db, &[pack, pack], pattern);
    assert!(!db.ty(mapped).same_shape(db.ty(pair)));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn instantiating_opens_the_innermost_group() {
    let mut db = Database::new();
    let local = reference(&mut db, 0, 0, Kind::Type);
    let outer = reference(&mut db, 1, 2, Kind::Type);
    let top = db.top();
    let pattern = function(&mut db, &[local, outer], top);
    let one = int(&mut db, 1);
    let nearer = reference(&mut db, 0, 2, Kind::Type);
    let expected = function(&mut db, &[one, nearer], top);
    assert_eq!(db.instantiate(pattern, &[one]), expected);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_mapping_has_packs_of_schemas_and_a_type_pattern() {
    let mut db = Database::new();
    let local = reference(&mut db, 0, 0, Kind::Type);
    let schema_pack = reference(&mut db, 0, 0, Kind::Schema);
    let type_pack = reference(&mut db, 0, 0, Kind::Type);
    map(&mut db, &[schema_pack], local);
    assert_panics(|| {
        db.intern(mapping(&[], local));
    });
    assert_panics(|| {
        db.intern(mapping(&[type_pack], local));
    });
    assert_panics(|| {
        db.intern(mapping(&[schema_pack], schema_pack));
    });
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn fields_lower_to_member_schemas() {
    let mut db = Database::new();
    let designate = |db: &mut Database, intrinsic, name| {
        let (id, alias, mut source) = declare(db, DeclKind::OpaqueAlias, name);
        source.result_kind = Kind::Schema;
        db.set_intrinsic(intrinsic, alias);
        db.populate(id, definition(source, alias));
        alias
    };
    let fields = designate(&mut db, Intrinsic::Fields, "Fields");
    let mut_fields = designate(&mut db, Intrinsic::MutFields, "MutFields");
    let t = reference(&mut db, 0, 0, Kind::Type);
    let apply = |db: &mut Database, base, target| {
        intern(
            db,
            Type::Apply {
                base,
                args: vec![Argument::Positional(target)].into(),
                kind: Kind::Schema,
            },
        )
    };
    for (base, access) in [
        (fields, FieldAccess::Read),
        (mut_fields, FieldAccess::Write),
    ] {
        let projected = apply(&mut db, base, t);
        assert_eq!(*db.ty(projected), Type::Fields { target: t, access });
        assert_eq!(db.kind(projected), Kind::Schema);
        // The dynamic type's members are the dynamic schema
        let unknown = db.unknown();
        assert_eq!(apply(&mut db, base, unknown), db.unknown_schema());
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn restrictions_lower_and_imply_key_bounds() {
    let mut db = Database::new();
    let designate = |db: &mut Database, intrinsic, name| {
        let (id, alias, mut source) = declare(db, DeclKind::OpaqueAlias, name);
        source.result_kind = Kind::Schema;
        db.set_intrinsic(intrinsic, alias);
        db.populate(id, definition(source, alias));
        alias
    };
    let deletable = designate(&mut db, Intrinsic::Deletable, "Deletable");
    let clearable = designate(&mut db, Intrinsic::Clearable, "Clearable");
    let int = intern(&mut db, Type::Literal(Literal::Int(1)));
    let s = schema(&mut db, &[int]);
    let k = reference(&mut db, 0, 0, Kind::Type);
    let apply = |db: &mut Database, base, args: Vec<TypeId>| {
        intern(
            db,
            Type::Apply {
                base,
                args: args.into_iter().map(Argument::Positional).collect(),
                kind: Kind::Schema,
            },
        )
    };
    let restricted = apply(&mut db, deletable, vec![s, k]);
    assert_eq!(
        *db.ty(restricted),
        Type::Restricted {
            schema: s,
            restriction: Restriction::Deletable(k),
        }
    );
    assert_eq!(db.kind(restricted), Kind::Schema);
    let cleared = apply(&mut db, clearable, vec![s]);
    assert_eq!(
        *db.ty(cleared),
        Type::Restricted {
            schema: s,
            restriction: Restriction::Clearable,
        }
    );
    // Removing items of the dynamic schema leaves it
    let unknown = db.unknown_schema();
    assert_eq!(apply(&mut db, clearable, vec![unknown]), unknown);
    assert_eq!(apply(&mut db, deletable, vec![unknown, k]), unknown);
    // [K] (K, ...Deletable[S, K]) -> 1
    let params = intern(
        &mut db,
        Type::Schema(
            vec![
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Positional(k),
                },
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Include(restricted),
                },
            ]
            .into(),
        ),
    );
    let body = intern(
        &mut db,
        Type::Function(Function {
            params,
            result: int,
            input: None,
            output: None,
            diverges: false,
        }),
    );
    let f = quantify(&mut db, vec![binder(Kind::Type)], body);
    let keys = intern(&mut db, Type::Union(vec![UnionMember::IndexKeys(s)].into()));
    db.seal();
    assert_eq!(db.item_keys(f), [0]);
    assert_eq!(db.implied_bounds(f), [(0, keys)]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn repeats_reduce_by_exact_count_and_keep_their_count_binder_exact() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    db.set_intrinsic(Intrinsic::Int, int_ty);
    let (id, repeat, mut source) = declare(&mut db, DeclKind::OpaqueAlias, "Repeat");
    source.result_kind = Kind::Schema;
    db.set_intrinsic(Intrinsic::Repeat, repeat);
    db.populate(id, definition(source, repeat));
    let a = db.intern_symbol("a");
    let item = intern(&mut db, Type::Literal(Literal::Sym(a)));
    let apply = |db: &mut Database, count| {
        intern(
            db,
            Type::Apply {
                base: repeat,
                args: vec![Argument::Positional(item), Argument::Positional(count)].into(),
                kind: Kind::Schema,
            },
        )
    };
    let positions = |db: &mut Database, multiplicity, n| {
        let position = SchemaItem {
            multiplicity,
            element: Element::Positional(item),
        };
        intern(db, Type::Schema(vec![position; n].into()))
    };
    let literal = |db: &mut Database, n| intern(db, Type::Literal(Literal::Int(n)));
    let fresh = |db: &mut Database, n| intern(db, Type::Fresh(Literal::Int(n)));

    // A constant count gives that many required positions
    for n in [0, 2, REPEAT_LIMIT] {
        let count = literal(&mut db, i128::try_from(n).unwrap());
        let expected = positions(&mut db, Multiplicity::Required, n);
        assert_eq!(apply(&mut db, count), expected);
    }
    let count = fresh(&mut db, 3);
    let expected = positions(&mut db, Multiplicity::Required, 3);
    assert_eq!(apply(&mut db, count), expected);
    let unknown = db.unknown();
    assert_eq!(apply(&mut db, unknown), db.unknown_schema());
    // Any other count stays, as a variable does
    let above = literal(&mut db, i128::try_from(REPEAT_LIMIT).unwrap() + 1);
    let below = literal(&mut db, -1);
    let two = literal(&mut db, 2);
    let three = literal(&mut db, 3);
    let either = union(&mut db, &[two, three]);
    let n = reference(&mut db, 0, 0, Kind::Type);
    for count in [above, below, int_ty, either, n] {
        let repeated = apply(&mut db, count);
        assert_eq!(*db.ty(repeated), Type::Repeat { item, count });
        assert_eq!(db.kind(repeated), Kind::Schema);
    }
    let repeated = apply(&mut db, n);

    // [N] (N, ...Repeat[:a:, N]) -> :a:: `N` is exact, with no bound implied
    let params = intern(
        &mut db,
        Type::Schema(
            vec![
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Positional(n),
                },
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Include(repeated),
                },
            ]
            .into(),
        ),
    );
    let body = intern(
        &mut db,
        Type::Function(Function {
            params,
            result: item,
            input: None,
            output: None,
            diverges: false,
        }),
    );
    let f = quantify(&mut db, vec![binder(Kind::Type)], body);
    db.seal();
    assert_eq!(db.item_keys(f), [0]);
    assert_eq!(db.implied_bounds(f), []);
}

/// Names a declaration by its source name
struct Named<'a>(&'a Database);

impl Names for Named<'_> {
    fn declaration(&self, id: DeclId) -> std::borrow::Cow<'_, str> {
        let name = self
            .0
            .declaration(id)
            .source
            .name
            .expect("a named declaration");
        self.0.symbol(name).into()
    }

    fn collection(&self, _id: DeclId) -> Option<Collection> {
        None
    }

    fn spelled(&self, id: DeclId) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.declaration(id))
    }
}

fn field(db: &mut Database, name: &str, ty: TypeId) -> (MemberKey, Member) {
    let key = MemberKey {
        name: db.intern_symbol(name),
        special: false,
        private: false,
    };
    let member = Member::Field {
        ty,
        scope: Scope::Instance,
        public: true,
    };
    (key, member)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn copies_remap_symbols_and_declarations() {
    let mut db = Database::new();
    // `A` and `B` refer to each other through their fields, and `A` has a method
    let (a, a_ty, a_source) = declare(&mut db, DeclKind::Class, "A");
    let (b, b_ty, b_source) = declare(&mut db, DeclKind::Class, "B");
    let (m, _, m_source) = declare(&mut db, DeclKind::Function, "m");
    let m_sig = function(&mut db, &[a_ty], b_ty);
    db.populate(m, definition(m_source, m_sig));
    let a_field = field(&mut db, "b", b_ty);
    let method = MemberKey {
        name: db.intern_symbol("m"),
        special: false,
        private: false,
    };
    let method = (
        method,
        Member::Method {
            decl: m,
            scope: Scope::Instance,
            public: true,
        },
    );
    let a_definition = Declaration {
        members: vec![a_field, method].into(),
        ..definition(a_source, a_ty)
    };
    db.populate(a, a_definition);
    let b_field = field(&mut db, "a", a_ty);
    let b_definition = Declaration {
        members: vec![b_field].into(),
        ..definition(b_source, b_ty)
    };
    db.populate(b, b_definition);
    // `f`, overloaded by `g` and `h`
    let [f, g, h] = ["f", "g", "h"].map(|name| {
        let (id, _, source) = declare(&mut db, DeclKind::Function, name);
        let one = int(&mut db, 1);
        let sig = function(&mut db, &[one], a_ty);
        db.populate(id, definition(source, sig));
        id
    });
    db.set_overloads(f, vec![g, h]);
    let f_ty = intern(&mut db, Type::Decl(f));
    let [g_sig, h_sig] = [g, h].map(|id| db.declaration(id).ty);
    let overloaded = intern(
        &mut db,
        Type::Overloaded {
            overloads: vec![g_sig, h_sig].into(),
            function: Some(f),
        },
    );
    let k = db.intern_symbol("k");
    let sym = intern(&mut db, Type::Literal(Literal::Sym(k)));
    let fresh = db.fresh_symbol("k");
    let fresh = intern(&mut db, Type::Fresh(Literal::Sym(fresh)));
    let one = int(&mut db, 1);
    let applied = intern(
        &mut db,
        Type::Apply {
            base: b_ty,
            args: vec![Argument::Keyword(k, one)].into(),
            kind: Kind::Type,
        },
    );
    let bound = reference(&mut db, 0, 0, Kind::Type);
    let body = function(&mut db, &[bound], bound);
    let quantified = intern(
        &mut db,
        Type::Quantified {
            binders: vec![Binder {
                binding: Binding::Keyword(k),
                ..binder(Kind::Type)
            }]
            .into(),
            body,
        },
    );
    let params = intern(
        &mut db,
        Type::Schema(
            vec![
                SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Keyed {
                        key: sym,
                        value: a_ty,
                    },
                },
                SchemaItem {
                    multiplicity: Multiplicity::Optional,
                    element: Element::Positional(fresh),
                },
            ]
            .into(),
        ),
    );
    let meta = intern(&mut db, Type::Meta(a));
    let star = intern(&mut db, Type::Star(Kind::Type));
    let erased = intern(
        &mut db,
        Type::Apply {
            base: a_ty,
            args: vec![Argument::Positional(star)].into(),
            kind: Kind::Type,
        },
    );
    let result = union(
        &mut db,
        &[applied, quantified, overloaded, meta, erased, sym],
    );
    let root = intern(
        &mut db,
        Type::Function(Function {
            params,
            result,
            input: None,
            output: None,
            diverges: false,
        }),
    );
    let rigid = intern(
        &mut db,
        Type::Rigid {
            decl: b,
            slot: 0,
            kind: Kind::Type,
        },
    );
    db.seal();

    // Seeded so that the copies' IDs differ from the originals'
    let mut into = Database::new();
    into.intern_symbol("seed");
    int(&mut into, 7);
    let mut copies = Copies::default();
    let mut copier = into.copier(&db, &mut copies);
    let [copy, rigid_copy, a_copy, f_copy] = [root, rigid, a_ty, f_ty].map(|ty| copier.ty(ty));
    drop(copier);
    assert_ne!(copy, root);
    assert_eq!(into.fixed.unit_count, db.fixed.unit_count);
    assert_eq!(
        into.render(copy, &Named(&into), Style::Full),
        db.render(root, &Named(&db), Style::Full),
    );
    // Every copied node is canonical in its new database
    walk_all(&into, copy, |ty, _| {
        assert_eq!(into.intern(into.ty(ty).clone()), ty)
    });
    // `A`'s field names `B`, whose field names `A` back
    let [Type::Decl(a_copy), Type::Decl(f_copy)] = [a_copy, f_copy].map(|ty| into.ty(ty).clone())
    else {
        panic!("declarations");
    };
    let b_copy = match into.declaration(a_copy).members[0].1 {
        Member::Field { ty, .. } => ty,
        _ => panic!("a field"),
    };
    let Type::Decl(b_copy) = *into.ty(b_copy) else {
        panic!("a declaration");
    };
    assert!(matches!(
        into.declaration(b_copy).members[0].1,
        Member::Field { ty, .. } if ty == into.intern(Type::Decl(a_copy))
    ));
    assert_eq!(
        into.ty(rigid_copy),
        &Type::Rigid {
            decl: b_copy,
            slot: 0,
            kind: Kind::Type,
        }
    );
    let names: Vec<_> = into
        .overloads(f_copy)
        .iter()
        .map(|&id| Named(&into).declaration(id).into_owned())
        .collect();
    assert_eq!(names, ["g", "h"]);
    // A fresh symbol stays apart from its text's
    let k_copy = into.intern_symbol("k");
    assert_ne!(k_copy, k);
    let Type::Function(Function { params, .. }) = into.ty(copy) else {
        panic!("a function");
    };
    let Type::Schema(items) = into.ty(*params) else {
        panic!("a schema");
    };
    let Element::Positional(fresh_copy) = items[1].element else {
        panic!("a position");
    };
    assert!(matches!(
        into.ty(fresh_copy),
        Type::Fresh(Literal::Sym(name)) if *name != k_copy && into.symbol(*name) == "k"
    ));
    into.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn copies_designate_intrinsics() {
    let mut db = Database::new();
    let (keys, keys_ty, source) = declare(&mut db, DeclKind::OpaqueAlias, "IndexKeys");
    db.set_intrinsic(Intrinsic::IndexKeys, keys_ty);
    db.populate(keys, definition(source, keys_ty));
    let (int_id, int_ty, source) = declare(&mut db, DeclKind::Class, "Int");
    db.set_intrinsic(Intrinsic::Int, int_ty);
    db.populate(int_id, definition(source, int_ty));
    let one = int(&mut db, 1);
    // `IndexKeys[(1,)]`
    let schema = schema(&mut db, &[one]);
    let apply = |db: &mut Database, base, schema| {
        intern(
            db,
            Type::Apply {
                base,
                args: vec![Argument::Positional(schema)].into(),
                kind: Kind::Type,
            },
        )
    };
    assert_eq!(apply(&mut db, keys_ty, schema), int_ty);
    db.seal();

    let mut into = Database::new();
    let mut copies = Copies::default();
    let mut copier = into.copier(&db, &mut copies);
    let [keys_copy, int_copy, schema_copy] = [keys_ty, int_ty, schema].map(|ty| copier.ty(ty));
    drop(copier);
    assert_eq!(into.intrinsic(Intrinsic::IndexKeys), Some(keys_copy));
    assert_eq!(into.intrinsic(Intrinsic::Int), Some(int_copy));
    assert_eq!(apply(&mut into, keys_copy, schema_copy), int_copy);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn copies_share_what_they_copied() {
    let mut db = Database::new();
    let (a, a_ty, source) = declare(&mut db, DeclKind::Class, "A");
    db.populate(a, definition(source, a_ty));
    let [one, two] = [1, 2].map(|i| int(&mut db, i));
    let both = union(&mut db, &[a_ty, one, two]);
    db.seal();

    // Seeded so that the copies sort in another order
    let mut into = Database::new();
    int(&mut into, 2);
    let mut copies = Copies::default();
    let mut copier = into.copier(&db, &mut copies);
    let a_copy = copier.ty(a_ty);
    let both_copy = copier.ty(both);
    drop(copier);
    let members = [a_copy, int(&mut into, 1), int(&mut into, 2)];
    assert_eq!(union(&mut into, &members), both_copy);
    let Type::Union(sorted) = into.ty(both_copy) else {
        panic!("a union");
    };
    assert!(sorted.is_sorted());
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn copies_between_forks_keep_their_base() {
    let (base, one, id, a) = shared();
    let mut from = Database::fork(&base);
    let decl = intern(&mut from, Type::Decl(id));
    let a_sym = intern(&mut from, Type::Literal(Literal::Sym(a)));
    let b = from.intern_symbol("b");
    let b_sym = intern(&mut from, Type::Literal(Literal::Sym(b)));
    let two = int(&mut from, 2);
    let local = union(&mut from, &[one, two, a_sym, b_sym, decl]);
    // Seeded so that its own IDs differ from `from`'s
    let mut into = Database::fork(&base);
    int(&mut into, 3);
    let mut copies = Copies::default();
    let mut copier = into.copier(&from, &mut copies);
    assert_eq!(copier.ty(one), one);
    assert_eq!(copier.ty(decl), decl);
    let copy = copier.ty(local);
    drop(copier);
    assert_ne!(copy, local);
    let a_sym = intern(&mut into, Type::Literal(Literal::Sym(a)));
    let b = into.intern_symbol("b");
    let b_sym = intern(&mut into, Type::Literal(Literal::Sym(b)));
    let two = int(&mut into, 2);
    assert_eq!(union(&mut into, &[one, two, a_sym, b_sym, decl]), copy);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn layers_read_through_their_base() {
    let (base, one, id, a) = shared();
    let mut fork = Database::fork(&base);
    let two = int(&mut fork, 2);
    let b = fork.intern_symbol("b");
    let c = fork.fresh_symbol("c");
    let layer = fork.share();
    assert_eq!(layer.type_count, base.type_count + 1);
    let mut fork = Database::fork(&layer);
    assert_eq!(int(&mut fork, 1), one);
    assert_eq!(int(&mut fork, 2), two);
    assert_eq!(fork.ty(two), &Type::Literal(Literal::Int(2)));
    assert_eq!(fork.intern_symbol("a"), a);
    assert_eq!(fork.intern_symbol("b"), b);
    assert_eq!(fork.symbol(b), "b");
    assert!(fork.is_fresh_symbol(c));
    assert_ne!(fork.intern_symbol("c"), c);
    assert_eq!(fork.declaration(id).ty, one);
    let three = int(&mut fork, 3);
    assert_eq!(three.index(), layer.type_count);
    assert_eq!(fork.top(), base.fixed.top);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn copies_between_layers_keep_what_they_share() {
    let (base, one, id, _) = shared();
    let layered = |local| {
        let mut fork = Database::fork(&base);
        let local = int(&mut fork, local);
        (fork.share(), local)
    };
    let (layer, two) = layered(2);
    let mut from = Database::fork(&layer);
    let three = int(&mut from, 3);
    let decl = intern(&mut from, Type::Decl(id));
    let local = union(&mut from, &[one, two, three, decl]);
    // Forks of one layer keep its IDs
    let mut into = Database::fork(&layer);
    int(&mut into, 4);
    let mut copies = Copies::default();
    let mut copier = into.copier(&from, &mut copies);
    assert_eq!(copier.ty(two), two);
    let copy = copier.ty(local);
    drop(copier);
    let three_copy = int(&mut into, 3);
    assert_ne!(three_copy, three);
    assert_eq!(union(&mut into, &[one, two, three_copy, decl]), copy);
    // Forks of layers over one base keep the base's
    let (other, _) = layered(5);
    let mut into = Database::fork(&other);
    let mut copies = Copies::default();
    let mut copier = into.copier(&from, &mut copies);
    assert_eq!(copier.ty(one), one);
    assert_eq!(copier.ty(decl), decl);
    let two_copy = copier.ty(two);
    let copy = copier.ty(local);
    drop(copier);
    assert_ne!(two_copy, two);
    let three_copy = int(&mut into, 3);
    assert_eq!(union(&mut into, &[one, two_copy, three_copy, decl]), copy);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn copies_remember_their_root() {
    let mut db = Database::new();
    let (int_id, int_ty, source) = declare(&mut db, DeclKind::Class, "Int");
    db.set_intrinsic(Intrinsic::Int, int_ty);
    db.populate(int_id, definition(source, int_ty));
    let one = int(&mut db, 1);
    db.seal();
    let base = db.share();
    let forks = [2, 3].map(|local| {
        let mut fork = Database::fork(&base);
        let local = int(&mut fork, local);
        let both = union(&mut fork, &[int_ty, one, local]);
        (fork, both)
    });
    let mut into = Database::new();
    int(&mut into, 3);
    let mut copies = Copies::default();
    let copied = forks.each_ref().map(|(fork, both)| {
        let mut copier = into.copier(fork, &mut copies);
        (copier.ty(int_ty), copier.ty(one), copier.ty(*both))
    });
    let [(int_a, one_a, _), (int_b, one_b, both_b)] = copied;
    // Declared once, and named by the original
    assert_eq!((int_a, one_a), (int_b, one_b));
    let Type::Decl(int_copy) = *into.ty(int_a) else {
        panic!("a declaration");
    };
    assert_eq!(copies.origin(int_copy), Some(int_id));
    assert_eq!(into.intrinsic(Intrinsic::Int), Some(int_a));
    let three = int(&mut into, 3);
    assert_eq!(union(&mut into, &[int_a, one_a, three]), both_b);
    into.seal();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn shorthands_render_by_the_keys_of_their_delimiter() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    let (sym, sym_ty, sym_source) = declare(&mut db, DeclKind::Class, "Sym");
    db.populate(sym, definition(sym_source, sym_ty));
    db.set_intrinsic(Intrinsic::Sym, sym_ty);
    let top = db.top();
    let repeated = |element| SchemaItem {
        multiplicity: Multiplicity::Repeated,
        element,
    };
    let keyed = |key, value| repeated(Element::Keyed { key, value });
    let any = repeated(Element::Positional(top));
    let cases = [
        (
            vec![keyed(top, int_ty)],
            "{**Int}",
            "(*(Value): Int) -> Value",
        ),
        (vec![keyed(top, top)], "{**}", "(*(Value): Value) -> Value"),
        (
            vec![any.clone(), keyed(top, top)],
            "{...}",
            "(*, *(Value): Value) -> Value",
        ),
        (vec![any.clone()], "{*}", "(*) -> Value"),
        (
            vec![keyed(sym_ty, int_ty)],
            "{*(Sym): Int}",
            "(**Int) -> Value",
        ),
        (vec![keyed(sym_ty, top)], "{*(Sym): Value}", "(**) -> Value"),
        (
            vec![any, keyed(sym_ty, top)],
            "{*, *(Sym): Value}",
            "(...) -> Value",
        ),
    ];
    let rendered: Vec<_> = cases
        .into_iter()
        .map(|(items, schema, function)| {
            let params = intern(&mut db, Type::Schema(items.into()));
            let func = intern(
                &mut db,
                Type::Function(Function {
                    params,
                    result: top,
                    input: None,
                    output: None,
                    diverges: false,
                }),
            );
            (params, func, schema, function)
        })
        .collect();
    db.seal();
    for (params, func, schema, function) in rendered {
        assert_eq!(db.render(params, &Named(&db), Style::Full), schema);
        assert_eq!(db.render(func, &Named(&db), Style::Full), function);
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn made_up_binder_names_follow_their_kind_and_show_bounds() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    // A bound may refer to an earlier binder of the same group
    let first = reference(&mut db, 0, 0, Kind::Type);
    let second = reference(&mut db, 0, 2, Kind::Type);
    let body = function(&mut db, &[first, second], first);
    let binders = vec![
        Binder {
            bound: Some(int_ty),
            ..binder(Kind::Type)
        },
        binder(Kind::Schema),
        Binder {
            bound: Some(first),
            ..binder(Kind::Type)
        },
    ];
    let quantified = quantify(&mut db, binders, body);
    db.seal();
    assert_eq!(
        db.render(quantified, &Named(&db), Style::Full),
        "@[T1 @ Int, S1, T2 @ T1] (T1, T2) -> T1"
    );
}

#[test]
fn erased_arguments_are_written_as_their_bounds_where_they_vary() {
    let mut db = Database::new();
    let class = |db: &mut Database, name, variance| {
        let (id, ty, source) = declare(db, DeclKind::Class, name);
        let quantified = quantify(
            db,
            vec![Binder {
                variance,
                ..binder(Kind::Type)
            }],
            ty,
        );
        let metadata = BinderSource {
            name: source.name.unwrap(),
            bound: None,
            default: None,
            origin: BinderOrigin::Written,
        };
        db.populate(
            id,
            Declaration {
                binders: vec![metadata].into(),
                ..definition(source, quantified)
            },
        );
        move |db: &mut Database, arg| {
            intern(
                db,
                Type::Apply {
                    base: ty,
                    args: vec![Argument::Positional(arg)].into(),
                    kind: Kind::Type,
                },
            )
        }
    };
    let reader = class(&mut db, "Reader", Variance::Covariant);
    let writer = class(&mut db, "Writer", Variance::Contravariant);
    let cell = class(&mut db, "Cell", Variance::Invariant);
    let star = db.star(Kind::Type);
    let nil = intern(&mut db, Type::Literal(Literal::Nil));
    let read = reader(&mut db, star);
    let write = writer(&mut db, star);
    let held = cell(&mut db, star);
    let taken = function(&mut db, &[read], nil);
    let both = writer(&mut db, write);
    let empty_params = intern(&mut db, Type::Schema(Vec::new().into()));
    let channels_read = intern(
        &mut db,
        Type::Function(Function {
            params: empty_params,
            result: nil,
            input: Some(read),
            output: Some(read),
            diverges: false,
        }),
    );
    let channels_write = intern(
        &mut db,
        Type::Function(Function {
            params: empty_params,
            result: nil,
            input: Some(write),
            output: Some(write),
            diverges: false,
        }),
    );
    let nested_channels = function(&mut db, &[channels_read], nil);
    db.seal();
    let written = |ty| db.written(ty, &[], &Named(&db));
    assert_eq!(written(read).as_deref(), Some("Reader[Value]"));
    assert_eq!(written(write).as_deref(), Some("Writer[Never]"));
    // A parameter's position is the reverse of the function's
    assert_eq!(written(taken).as_deref(), Some("Reader[Never] -> nil"));
    assert_eq!(written(both).as_deref(), Some("Writer[Writer[Value]]"));
    // Both ambient input and output channels are contravariant
    assert_eq!(
        written(channels_read).as_deref(),
        Some("(<Reader[Never], >Reader[Never]) -> nil")
    );
    assert_eq!(
        written(channels_write).as_deref(),
        Some("(<Writer[Value], >Writer[Value]) -> nil")
    );
    assert_eq!(
        written(nested_channels).as_deref(),
        Some("((<Reader[Value], >Reader[Value]) -> nil) -> nil")
    );
    // An invariant position has no bound to write
    assert_eq!(written(held), None);
    // Other styles show the erasure
    assert_eq!(db.render(held, &Named(&db), Style::Reader), "Cell[*]");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn decay_locked_memoizes_deep_shared_covariant_dag() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    db.set_intrinsic(Intrinsic::Int, int_ty);
    let (pair_id, pair_ty, pair_source) = declare(&mut db, DeclKind::Class, "Pair");
    let quantified = quantify(
        &mut db,
        vec![
            Binder {
                variance: Variance::Covariant,
                ..binder(Kind::Type)
            },
            Binder {
                variance: Variance::Covariant,
                ..binder(Kind::Type)
            },
        ],
        pair_ty,
    );
    let metadata = |db: &mut Database, name| BinderSource {
        name: db.intern_symbol(name),
        bound: None,
        default: None,
        origin: BinderOrigin::Written,
    };
    let binders = vec![metadata(&mut db, "A"), metadata(&mut db, "B")].into();
    db.populate(
        pair_id,
        Declaration {
            binders,
            ..definition(pair_source, quantified)
        },
    );
    let pair = |db: &mut Database, a, b| {
        intern(
            db,
            Type::Apply {
                base: pair_ty,
                args: vec![Argument::Positional(a), Argument::Positional(b)].into(),
                kind: Kind::Type,
            },
        )
    };
    let one = intern(&mut db, Type::Fresh(Literal::Int(1)));
    let mut kept = one;
    let one_schema = schema(&mut db, &[one]);
    let int_schema = schema(&mut db, &[int_ty]);
    let mut decayed_leaf = intern(
        &mut db,
        Type::Function(Function {
            params: one_schema,
            result: one,
            input: None,
            output: None,
            diverges: false,
        }),
    );
    let mut expected_leaf = intern(
        &mut db,
        Type::Function(Function {
            params: int_schema,
            result: one,
            input: None,
            output: None,
            diverges: false,
        }),
    );
    for _ in 0..40 {
        kept = pair(&mut db, kept, kept);
        decayed_leaf = pair(&mut db, decayed_leaf, decayed_leaf);
        expected_leaf = pair(&mut db, expected_leaf, expected_leaf);
    }
    assert_eq!(db.decay_locked(kept), kept);
    assert_eq!(db.decay_locked(decayed_leaf), expected_leaf);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn without_channels_memoizes_shared_dag_and_preserves_identity() {
    let mut db = Database::new();
    let input = reference(&mut db, 0, 0, Kind::Type);
    let explicit = reference(&mut db, 0, 1, Kind::Type);
    let empty_schema = schema(&mut db, &[]);
    let top = db.top();
    let mut unchanged = intern(
        &mut db,
        Type::Function(Function {
            params: empty_schema,
            result: top,
            input: Some(explicit),
            output: None,
            diverges: false,
        }),
    );
    let mut stripped = intern(
        &mut db,
        Type::Function(Function {
            params: empty_schema,
            result: top,
            input: Some(input),
            output: None,
            diverges: false,
        }),
    );
    let mut expected = intern(
        &mut db,
        Type::Function(Function {
            params: empty_schema,
            result: top,
            input: None,
            output: None,
            diverges: false,
        }),
    );
    let (pair_id, pair_ty, pair_source) = declare(&mut db, DeclKind::Class, "Pair");
    let quantified = quantify(
        &mut db,
        vec![binder(Kind::Type), binder(Kind::Type)],
        pair_ty,
    );
    let metadata = |db: &mut Database, name| BinderSource {
        name: db.intern_symbol(name),
        bound: None,
        default: None,
        origin: BinderOrigin::Written,
    };
    let binders = vec![metadata(&mut db, "A"), metadata(&mut db, "B")].into();
    db.populate(
        pair_id,
        Declaration {
            binders,
            ..definition(pair_source, quantified)
        },
    );
    let pair = |db: &mut Database, a, b| {
        intern(
            db,
            Type::Apply {
                base: pair_ty,
                args: vec![Argument::Positional(a), Argument::Positional(b)].into(),
                kind: Kind::Type,
            },
        )
    };
    for _ in 0..40 {
        unchanged = pair(&mut db, unchanged, unchanged);
        stripped = pair(&mut db, stripped, stripped);
        expected = pair(&mut db, expected, expected);
    }
    let implicit = |slot: u16| slot == 0;
    assert_eq!(db.without_channels(unchanged, &implicit, 0), unchanged);
    assert_eq!(db.without_channels(stripped, &implicit, 0), expected);
    // Depth past open_groups short-circuits and preserves identity
    assert_eq!(db.without_channels(stripped, &implicit, 1), stripped);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn open_groups_short_circuits_shift_substitute_and_merge() {
    let mut db = Database::new();
    let (int, int_ty, int_source) = declare(&mut db, DeclKind::Class, "Int");
    db.populate(int, definition(int_source, int_ty));
    let outer = reference(&mut db, 1, 0, Kind::Type);
    let inner = reference(&mut db, 0, 0, Kind::Type);
    let shifted_outer = reference(&mut db, 2, 0, Kind::Type);
    let closed = schema(&mut db, &[int_ty]);
    let mixed = schema(&mut db, &[int_ty, inner]);
    let nested = schema(&mut db, &[int_ty, outer]);

    // Closed subtree is unchanged by shift, substitute, and merge_groups
    assert_eq!(db.shift(closed, 0, 1), Ok(closed));
    assert_eq!(db.shift(closed, 0, -1), Ok(closed));
    assert_eq!(db.substitute(closed, &[int_ty]), closed);
    assert_eq!(db.instantiate(closed, &[int_ty]), closed);

    // Cutoff at or above open_groups leaves the node untouched
    assert_eq!(db.shift(mixed, 1, 1), Ok(mixed));
    assert_eq!(db.shift(mixed, 0, 0), Ok(mixed));
    assert_eq!(
        db.shift(nested, 1, 1),
        Ok(schema(&mut db, &[int_ty, shifted_outer]))
    );

    // merge_groups preserves closed children while shifting open ones
    let outer_binders = vec![binder(Kind::Type)];
    let q = quantify(&mut db, vec![binder(Kind::Type)], nested);
    let merged = db.merge_groups(&outer_binders, q);
    let merged_body = schema(&mut db, &[int_ty, inner]);
    let expected = quantify(
        &mut db,
        vec![binder(Kind::Type), binder(Kind::Type)],
        merged_body,
    );
    assert_eq!(merged, expected);
}
