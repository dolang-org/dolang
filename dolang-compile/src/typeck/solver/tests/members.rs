use std::sync::Arc;

use super::*;
use crate::typeck::{
    solver::{
        conform::RequirementKind,
        member::{Found, FoundKind, Lookup},
    },
    r#type::{Member, MemberKey, Scope, SettledMember, Supertype},
};

/// A class whose members are added before it is populated
pub(super) struct Class {
    pub(super) id: DeclId,
    ty: TypeId,
    source: DeclSource,
    binders: Vec<Binder>,
    members: Vec<(MemberKey, Member)>,
}

impl Class {
    pub(super) fn new(db: &mut Database, name: &str, binders: Vec<Binder>) -> Self {
        let (id, ty, source) = reserve(db, DeclKind::Class, name);
        Self {
            id,
            ty,
            source,
            binders,
            members: Vec::new(),
        }
    }

    /// The class applied to its own group, as a method's receiver is
    pub(super) fn receiver(&self, db: &Database) -> TypeId {
        if self.binders.is_empty() {
            return self.ty;
        }
        let args: Vec<_> = self
            .binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                db.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: binder.kind,
                })
            })
            .collect();
        apply(db, self.ty, &args)
    }

    pub(super) fn field(&mut self, key: MemberKey, ty: TypeId, scope: Scope) {
        self.members.push((
            key,
            Member::Field {
                ty,
                scope,
                public: !key.private,
            },
        ));
    }

    /// A method's function, lifted over the class's binders and then its `own`. Its
    /// types refer to the class's binders first, and it takes the receiver first.
    pub(super) fn function(
        &self,
        db: &mut Database,
        own: Vec<Binder>,
        params: &[TypeId],
        result: TypeId,
    ) -> DeclId {
        let receiver = self.receiver(db);
        self.function_on(db, receiver, own, params, result)
    }

    /// [`Self::function`] taking no receiver, as a static method does
    pub(super) fn static_function(
        &self,
        db: &mut Database,
        own: Vec<Binder>,
        params: &[TypeId],
        result: TypeId,
    ) -> DeclId {
        self.function_with(db, None, own, params, result)
    }

    /// [`Self::function`] taking `receiver` first, as a class method takes its
    /// class's object
    fn function_on(
        &self,
        db: &mut Database,
        receiver: TypeId,
        own: Vec<Binder>,
        params: &[TypeId],
        result: TypeId,
    ) -> DeclId {
        self.function_with(db, Some(receiver), own, params, result)
    }

    fn function_with(
        &self,
        db: &mut Database,
        receiver: Option<TypeId>,
        own: Vec<Binder>,
        params: &[TypeId],
        result: TypeId,
    ) -> DeclId {
        let (id, _, source) = reserve(db, DeclKind::Function, "method");
        let params: Vec<_> = receiver.into_iter().chain(params.iter().copied()).collect();
        let binders = self.binders.iter().cloned().chain(own).collect();
        let ty = quantified(db, binders, function(db, &params, result));
        populate(db, id, source, ty, vec![]);
        id
    }

    pub(super) fn method(&mut self, key: MemberKey, decl: DeclId, scope: Scope) {
        self.members.push((
            key,
            Member::Method {
                decl,
                scope,
                public: !key.private,
            },
        ));
    }

    pub(super) fn property(
        &mut self,
        key: MemberKey,
        getter: Option<DeclId>,
        setter: Option<DeclId>,
    ) {
        self.members.push((
            key,
            Member::Property {
                getter,
                setter,
                scope: Scope::Instance,
                public: !key.private,
            },
        ));
    }

    pub(super) fn decorated(&mut self, key: MemberKey, decl: DeclId) {
        self.members.push((
            key,
            Member::Decorated {
                decl,
                scope: Scope::Instance,
                public: !key.private,
            },
        ));
    }

    /// Make it a protocol
    pub(super) fn protocol(mut self) -> Self {
        self.source.kind = DeclKind::Protocol;
        self
    }

    /// Make it a class the runtime forbids subclassing
    pub(super) fn final_class(mut self) -> Self {
        self.source.is_final = true;
        self
    }

    pub(super) fn finish(self, db: &mut Database, supers: Vec<TypeId>) -> TypeId {
        self.finish_with(db, inherited(supers).to_vec())
    }

    /// Populate it with supertypes that may be only claims
    fn finish_with(self, db: &mut Database, supers: Vec<Supertype>) -> TypeId {
        let binders = (0..self.binders.len())
            .map(|_| BinderSource {
                name: self.source.name.unwrap(),
                span: self.source.span,
                default: None,
                origin: BinderOrigin::Written,
            })
            .collect();
        let ty = quantified(db, self.binders, self.ty);
        db.populate(
            self.id,
            Declaration {
                source: self.source,
                ty,
                binders,
                supertypes: supers.into(),
                members: self.members.into(),
                cases: Default::default(),
            },
        );
        self.ty
    }
}

pub(super) fn key(db: &Database, name: &str) -> MemberKey {
    MemberKey {
        name: db.intern_symbol(name),
        special: false,
        private: false,
    }
}

pub(super) fn private(db: &Database, name: &str) -> MemberKey {
    MemberKey {
        private: true,
        ..key(db, name)
    }
}

pub(super) fn special(db: &Database, name: &str) -> MemberKey {
    MemberKey {
        special: true,
        ..key(db, name)
    }
}

fn found(lookup: Result<Lookup, Issue>) -> Found {
    match lookup {
        Ok(Lookup::Found(found)) => found,
        other => panic!("not found: {other:?}"),
    }
}

fn missing(lookup: Result<Lookup, Issue>) -> bool {
    matches!(lookup, Ok(Lookup::Missing))
}

/// Whether a term is proved equivalent to a type
fn same_type(s: &mut Solver<'_>, a: Term, b: TypeId) -> bool {
    let b = s.closed(b);
    s.constrain(a, b, Provenance::default());
    s.constrain(b, a, Provenance::default());
    s.solve()
        .iter()
        .all(|outcome| outcome.status == Status::Proven)
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn members_are_found_in_mro_order_with_their_class_arguments() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let t = reference(&db, 0, 0);
    // class Base[T]: pub field value @ T; pub def get self -> T
    let mut base = Class::new(&mut db, "Base", vec![binder(Variance::Invariant)]);
    base.field(key(&db, "value"), t, Scope::Instance);
    let get = base.function(&mut db, vec![], &[], t);
    base.method(key(&db, "get"), get, Scope::Instance);
    let base = base.finish(&mut db, vec![]);
    // class Sub: Base[Int]
    let sub = Class::new(&mut db, "Sub", vec![]);
    let sub_id = sub.id;
    let base_int = apply(&db, base, &[int]);
    let sub = sub.finish(&mut db, vec![base_int]);
    // A diamond: Left and Right both declare `x`; Left's own ancestor comes first
    let mut top = Class::new(&mut db, "Top", vec![]);
    top.field(key(&db, "x"), int, Scope::Instance);
    let top = top.finish(&mut db, vec![]);
    let left = Class::new(&mut db, "Left", vec![]).finish(&mut db, vec![top]);
    let mut right = Class::new(&mut db, "Right", vec![]);
    right.field(key(&db, "x"), str, Scope::Instance);
    let right = right.finish(&mut db, vec![]);
    let diamond = Class::new(&mut db, "Diamond", vec![]).finish(&mut db, vec![left, right]);
    // An override in a subclass wins
    let mut over = Class::new(&mut db, "Over", vec![]);
    over.field(key(&db, "value"), int, Scope::Instance);
    let over_id = over.id;
    let over = over.finish(&mut db, vec![base_int]);
    db.seal();

    let gas = Gas::default();

    let mut s = Solver::new(&db, &gas);
    let value = found(s.member(s.closed(sub), key(&db, "value")));
    assert!(value.public);
    let FoundKind::Field(ty) = value.kind else {
        panic!("a field")
    };
    assert!(same_type(&mut s, ty, int));

    // The method is applied to `Int` and still takes its receiver
    let get = found(s.member(s.closed(sub), key(&db, "get")));
    let FoundKind::Method(signatures) = get.kind else {
        panic!("a method")
    };
    let (true, Some(signature)) = (signatures.overloads.is_empty(), signatures.implementation)
    else {
        panic!("one signature")
    };
    let expected = function(&db, &[base_int], int);
    assert!(same_type(&mut s, signature, expected));
    let r = s.infer();
    let args = [CallArgument::Positional(s.closed(sub))];
    constrain_call(&mut s, signature, &args, r, None);
    assert!(
        s.solve()
            .iter()
            .all(|outcome| outcome.status != Status::Contradicted)
    );
    let Term::Infer(r) = r else { unreachable!() };
    assert_eq!(s.default(r), Ok(int));

    let x = found(s.member(s.closed(diamond), key(&db, "x")));
    let FoundKind::Field(ty) = x.kind else {
        panic!("a field")
    };
    assert!(same_type(&mut s, ty, int));
    assert_ne!(x.class, sub_id);

    assert_eq!(
        found(s.member(s.closed(over), key(&db, "value"))).class,
        over_id
    );
    assert!(missing(s.member(s.closed(sub), key(&db, "absent"))));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn private_members_are_their_class_own() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    // class Config: field port @ Int; #[getter] pub def port self -> Str
    let mut config = Class::new(&mut db, "Config", vec![]);
    let config_id = config.id;
    config.field(private(&db, "port"), int, Scope::Instance);
    let getter = config.function(&mut db, vec![], &[], str);
    config.members.push((
        key(&db, "port"),
        Member::Property {
            getter: Some(getter),
            setter: None,
            scope: Scope::Instance,
            public: true,
        },
    ));
    let config = config.finish(&mut db, vec![]);
    let sub = Class::new(&mut db, "Sub", vec![]).finish(&mut db, vec![config]);
    let other = nominal(&mut db, "Other", vec![], vec![]);
    db.seal();

    let gas = Gas::default();

    let mut s = Solver::new(&db, &gas);
    let port = found(s.member(s.closed(sub), key(&db, "port")));
    let FoundKind::Property {
        getter: Some(getter),
        setter: None,
    } = port.kind
    else {
        panic!("a getter")
    };
    let expected = function(&db, &[config], str);
    assert!(same_type(
        &mut s,
        getter.implementation.expect("a getter"),
        expected
    ));

    let field = found(s.private_member(s.closed(sub), config_id, private(&db, "port")));
    assert!(!field.public);
    let FoundKind::Field(ty) = field.kind else {
        panic!("a field")
    };
    assert!(same_type(&mut s, ty, int));
    assert!(missing(s.private_member(
        s.closed(other),
        config_id,
        private(&db, "port")
    )));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn class_objects_have_class_and_static_members_and_impl_unbound_methods() {
    let mut db = Database::new();
    let int = int(&mut db);
    let ty = nominal(&mut db, "Type", vec![binder(Variance::Covariant)], vec![]);
    db.set_intrinsic(Intrinsic::Type, ty);
    let mut base = Class::new(&mut db, "Base", vec![]);
    base.field(key(&db, "count"), int, Scope::Class);
    base.field(key(&db, "made"), int, Scope::Static);
    base.field(private(&db, "secret"), int, Scope::Static);
    base.field(key(&db, "size"), int, Scope::Instance);
    let run = base.function(&mut db, vec![], &[], int);
    base.method(key(&db, "run"), run, Scope::Instance);
    let base_id = base.id;
    let base = base.finish(&mut db, vec![]);
    let sub = Class::new(&mut db, "Sub", vec![]);
    let sub_id = sub.id;
    let sub = sub.finish(&mut db, vec![base]);
    db.seal();

    let gas = Gas::default();

    let s = Solver::new(&db, &gas);
    let object = |class| s.closed(apply(&db, ty, &[class]));
    let meta = |class| s.closed(db.meta(class, vec![]));
    let implemented = |class| s.closed(db.implemented(class, vec![]));
    assert_eq!(
        found(s.member(object(sub), key(&db, "count"))).scope,
        Scope::Class
    );
    // A static member isn't inherited
    assert!(missing(s.member(meta(sub_id), key(&db, "made"))));
    assert_eq!(
        found(s.member(meta(base_id), key(&db, "made"))).scope,
        Scope::Static
    );
    // and is reached only through the class's own metatype, since a `Type[Base]`
    // may hold `Sub`'s object
    assert!(missing(s.member(object(base), key(&db, "made"))));
    let secret = private(&db, "secret");
    assert_eq!(
        found(s.private_member(meta(base_id), base_id, secret)).scope,
        Scope::Static
    );
    assert!(missing(s.private_member(object(base), base_id, secret)));
    // A class object reaches no instance member
    assert!(missing(s.member(object(sub), key(&db, "run"))));
    assert!(missing(s.member(object(sub), key(&db, "size"))));
    // `impl` reaches an instance method, unbound, and nothing else
    let run = found(s.member(implemented(sub_id), key(&db, "run")));
    assert!(matches!(run.kind, FoundKind::Method(_)));
    assert!(!run.bound);
    assert!(missing(s.member(implemented(sub_id), key(&db, "size"))));
    assert!(missing(s.member(implemented(sub_id), key(&db, "count"))));
    // Instances don't see the type object's members
    assert!(missing(s.member(s.closed(sub), key(&db, "count"))));
    // What a class object provides a protocol is what it's accessed with
    let provided = |object, name| s.inherited_member(object, key(&db, name), Scope::Instance, true);
    assert_eq!(found(provided(meta(base_id), "made")).scope, Scope::Static);
    assert_eq!(found(provided(object(sub), "count")).scope, Scope::Class);
    assert!(missing(provided(object(base), "made")));
    assert!(missing(provided(meta(sub_id), "run")));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn generic_class_objects_have_members_quantified_over_its_binders() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let array = nominal(&mut db, "Array", vec![binder(Variance::Covariant)], vec![]);
    let ty = nominal(&mut db, "Type", vec![binder(Variance::Covariant)], vec![]);
    db.set_intrinsic(Intrinsic::Type, ty);
    let t = reference(&db, 0, 0);
    let u = reference(&db, 0, 1);
    let class = binder(Variance::Invariant);
    let mut boxed = Class::new(&mut db, "Box", vec![class.clone()]);
    let box_t = boxed.receiver(&db);
    let object_t = apply(&db, ty, &[box_t]);
    // pub def get self -> T
    let get = boxed.function(&mut db, vec![], &[], t);
    boxed.method(key(&db, "get"), get, Scope::Instance);
    // pub def map[U] self f @ (T -> U) -> U
    let mapper = function(&db, &[t], u);
    let map = boxed.function(&mut db, vec![binder(Variance::Invariant)], &[mapper], u);
    boxed.method(key(&db, "map"), map, Scope::Instance);
    // #[class] pub def make cls x @ T -> Box[T]
    let make = boxed.function_on(&mut db, object_t, vec![], &[t], box_t);
    boxed.method(key(&db, "make"), make, Scope::Class);
    // #[class] #[getter] pub def first cls -> T
    let first = boxed.function_on(&mut db, object_t, vec![], &[], t);
    boxed.members.push((
        key(&db, "first"),
        Member::Property {
            getter: Some(first),
            setter: None,
            scope: Scope::Class,
            public: true,
        },
    ));
    // #[class] pub field count @ Int; #[static] pub field zero @ T
    boxed.field(key(&db, "count"), int, Scope::Class);
    boxed.field(key(&db, "zero"), t, Scope::Static);
    // #[class] pub field cache @ Array[T]
    let array_t = apply(&db, array, &[t]);
    boxed.field(key(&db, "cache"), array_t, Scope::Class);
    let boxed = boxed.finish(&mut db, vec![]);
    // class Sub[T]: Box[Array[T]]
    let sub = Class::new(&mut db, "Sub", vec![class.clone()]);
    let box_array_t = apply(&db, boxed, &[apply(&db, array, &[t])]);
    let sub = sub.finish(&mut db, vec![box_array_t]);
    db.seal();

    // The class objects, as flow gives them, with erased arguments
    let star = db.star(Kind::Type);
    let object = |class_ty| {
        let &Type::Decl(decl) = db.ty(class_ty) else {
            unreachable!("a class")
        };
        db.meta(decl, vec![Argument::Positional(star)])
    };
    let box_object = object(boxed);
    // What `impl` gives for them
    let implemented = |class_ty| {
        let &Type::Decl(decl) = db.ty(class_ty) else {
            unreachable!("a class")
        };
        db.implemented(decl, vec![Argument::Positional(star)])
    };
    let box_impl = implemented(boxed);
    let sub_impl = implemented(sub);
    let gas = Gas::default();
    let mut s = Solver::new(&db, &gas);
    let signature = |s: &Solver<'_>, found: Found| {
        let FoundKind::Method(signatures) = found.kind else {
            panic!("a method")
        };
        let (true, Some(signature)) = (signatures.overloads.is_empty(), signatures.implementation)
        else {
            panic!("one signature")
        };
        s.reify(signature).expect("a closed signature")
    };
    let generic = |binders, body| quantified(&db, binders, body);

    // A class object reaches no instance method
    assert!(missing(s.member(s.closed(box_object), key(&db, "get"))));
    assert!(missing(s.member(s.closed(object(sub)), key(&db, "get"))));
    // `impl` reaches it unbound, quantified over the class's binders
    let found_get = found(s.member(s.closed(box_impl), key(&db, "get")));
    assert!(!found_get.bound);
    assert_eq!(
        signature(&s, found_get),
        generic(vec![class.clone()], function(&db, &[box_t], t))
    );
    // The method's own binders follow the class's
    let found_map = found(s.member(s.closed(box_impl), key(&db, "map")));
    let expected = generic(
        vec![class.clone(), binder(Variance::Invariant)],
        function(&db, &[box_t, mapper], u),
    );
    assert_eq!(signature(&s, found_map.clone()), expected);
    // An inherited method has the class's arguments in terms of its binders
    let inherited = found(s.member(s.closed(sub_impl), key(&db, "get")));
    assert_eq!(
        signature(&s, inherited),
        generic(vec![class.clone()], function(&db, &[box_array_t], array_t))
    );
    // A class method and a class-level getter are bound to the object
    let found_make = found(s.member(s.closed(box_object), key(&db, "make")));
    assert!(found_make.bound);
    let make = signature(&s, found_make);
    assert_eq!(
        make,
        generic(vec![class.clone()], function(&db, &[t], box_t))
    );
    let found_first = found(s.member(s.closed(box_object), key(&db, "first")));
    assert!(found_first.bound);
    let FoundKind::Property {
        getter: Some(getter),
        setter: None,
    } = found_first.kind
    else {
        panic!("a getter")
    };
    assert_eq!(
        s.reify(getter.implementation.expect("a getter")),
        Ok(generic(vec![class.clone()], function(&db, &[], t)))
    );
    // A class-level field's type takes the class's binders as `Unknown` in a
    // gradual unit. A strict unit's can't read one that needs them.
    let field =
        |s: &Solver<'_>, name| match found(s.member(s.closed(box_object), key(&db, name))).kind {
            FoundKind::Field(ty) => s.reify(ty).expect("a closed field"),
            _ => panic!("a field"),
        };
    assert_eq!(field(&s, "count"), int);
    let gas = Gas::default();
    let mut gradual = Solver::new(&db, &gas);
    gradual.under(&GRADUAL);
    assert_eq!(field(&gradual, "zero"), db.unknown());
    let zero = s.member(s.closed(box_object), key(&db, "zero"));
    assert!(
        matches!(zero, Err(Issue::Residual(Residual::Unsupported(_)))),
        "{zero:?}"
    );
    // Nor do a class object's arguments witness what a class-level field holds,
    // since its one slot serves every instantiation: not a `Type[Box[Int]]`'s,
    // a subclass's for its superclass, or a class method's receiver's
    let array_unknown = apply(&db, array, &[db.unknown()]);
    let &Type::Decl(box_decl) = db.ty(boxed) else {
        unreachable!("a class")
    };
    let rigid_object = apply(&db, ty, &[apply(&db, boxed, &db.rigids(box_decl))]);
    let sub_str = apply(&db, sub, &[str]);
    for receiver in [
        apply(&db, ty, &[apply(&db, boxed, &[int])]),
        apply(&db, ty, &[sub_str]),
        rigid_object,
    ] {
        let field =
            |s: &Solver<'_>| match found(s.member(s.closed(receiver), key(&db, "cache"))).kind {
                FoundKind::Field(ty) => s.reify(ty).expect("a closed field"),
                _ => panic!("a field"),
            };
        assert_eq!(field(&gradual), array_unknown);
        let cache = s.member(s.closed(receiver), key(&db, "cache"));
        assert!(
            matches!(cache, Err(Issue::Residual(Residual::Unsupported(_)))),
            "{cache:?}"
        );
        // A field that doesn't need the binders is read as it's declared
        let count = found(s.member(s.closed(receiver), key(&db, "count")));
        let FoundKind::Field(count) = count.kind else {
            panic!("a field")
        };
        assert_eq!(s.reify(count), Ok(int));
    }

    // A call infers the class's binders from its arguments
    let r = s.infer();
    let show = function(&db, &[int], str);
    let box_int = apply(&db, boxed, &[int]);
    let args = [
        CallArgument::Positional(s.closed(box_int)),
        CallArgument::Positional(s.closed(show)),
    ];
    let expected = s.closed(expected);
    constrain_call(&mut s, expected, &args, r, None);
    let made = s.infer();
    let (args, make) = ([CallArgument::Positional(s.closed(int))], s.closed(make));
    constrain_call(&mut s, make, &args, made, None);
    s.solve();
    let outcomes = default_all(&mut s);
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.status == Status::Proven)
    );
    assert_eq!(s.solution(variable_id(r)), Some(str));
    assert_eq!(s.solution(variable_id(made)), Some(box_int));

    // Any quantified type object is undecided
    let other = quantified(&db, vec![class], apply(&db, ty, &[box_array_t]));
    assert_eq!(
        s.member(s.closed(other), key(&db, "get")).err(),
        Some(Issue::Residual(Residual::Unsupported(
            "a member of a quantified type"
        )))
    );
    // An instance with an erased argument, as a binder solved from a class
    // object has, says nothing of what its members take (#993)
    let box_star = apply(&db, boxed, &[star]);
    assert_eq!(
        s.member(s.closed(box_star), key(&db, "get")).err(),
        Some(Issue::Residual(Residual::Unsupported(
            "a member of an erased instance"
        )))
    );
    let object_star = apply(&db, ty, &[box_star]);
    assert_eq!(
        s.member(s.closed(object_star), key(&db, "make")).err(),
        Some(Issue::Residual(Residual::Unsupported(
            "a type object of an erased instance"
        )))
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_missing_member_falls_back_to_get_and_set() {
    let mut db = Database::new();
    let int = int(&mut db);
    let mut dynamic = Class::new(&mut db, "Dynamic", vec![]);
    let get = dynamic.function(&mut db, vec![], &[int], int);
    dynamic.method(special(&db, "get"), get, Scope::Instance);
    dynamic.field(key(&db, "real"), int, Scope::Instance);
    let dynamic = dynamic.finish(&mut db, vec![]);
    db.seal();

    let gas = Gas::default();

    let s = Solver::new(&db, &gas);
    assert!(matches!(
        s.member(s.closed(dynamic), key(&db, "real")),
        Ok(Lookup::Found(_))
    ));
    assert!(matches!(
        s.member(s.closed(dynamic), key(&db, "anything")),
        Ok(Lookup::Fallback {
            get: Some(_),
            set: None
        })
    ));
    // A special method has no fallback
    assert!(missing(s.member(s.closed(dynamic), special(&db, "iter"))));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn receivers_are_walked_to_a_class_or_left_undecided() {
    let mut db = Database::new();
    // A literal's members are its backing class's
    let mut int = Class::new(&mut db, "Int", vec![]);
    int.field(key(&db, "abs"), int.ty, Scope::Instance);
    let int = int.finish(&mut db, vec![]);
    db.set_intrinsic(Intrinsic::Int, int);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let mut shape = Class::new(&mut db, "Shape", vec![]);
    shape.field(key(&db, "area"), int, Scope::Instance);
    let shape = shape.finish(&mut db, vec![]);
    let one = literal(&db, 1);
    let unknown = db.unknown();
    let dynamic = Class::new(&mut db, "Dynamic", vec![]).finish(&mut db, vec![unknown]);
    let union = db.intern(Type::Union(
        vec![UnionMember::Type(shape), UnionMember::Type(str)].into(),
    ));
    // f[T @ Shape] x @ T
    let t = reference(&db, 0, 0);
    let body = function(&db, &[t], t);
    let f = generic(
        &mut db,
        vec![bounded(Kind::Type, Binding::Positional, Some(shape))],
        body,
    );
    db.seal();

    let gas = Gas::default();

    let mut s = Solver::new(&db, &gas);
    let area = key(&db, "area");
    let environment = s.rigid_environment(f);
    let rigid = s.view(t, environment);
    assert!(matches!(s.member(rigid, area), Ok(Lookup::Found(_))));
    let var = s.infer();
    assert_eq!(
        s.member(var, area).err(),
        Some(Issue::Residual(Residual::Inference))
    );
    assert!(matches!(
        s.member(s.closed(db.unknown()), area),
        Ok(Lookup::Dynamic)
    ));
    assert!(matches!(
        s.member(s.closed(dynamic), area),
        Ok(Lookup::Dynamic)
    ));
    assert!(missing(s.member(s.closed(db.top()), area)));
    assert_eq!(
        s.member(s.closed(union), area).err(),
        Some(Issue::Residual(Residual::Unsupported(
            "a member of a union receiver"
        )))
    );
    assert!(matches!(
        s.member(s.closed(one), key(&db, "abs")),
        Ok(Lookup::Found(_))
    ));
    assert!(missing(s.member(s.closed(one), area)));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn every_signature_of_an_overloaded_method_is_applied() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    let t = reference(&db, 0, 0);
    let mut boxed = Class::new(&mut db, "Box", vec![binder(Variance::Invariant)]);
    let pick = boxed.function(&mut db, vec![], &[int], t);
    let overload = boxed.function(&mut db, vec![], &[str], str);
    db.set_overloads(pick, vec![overload]);
    boxed.method(key(&db, "pick"), pick, Scope::Instance);
    // map[U] self f @ (T -> U) -> U
    let u = reference(&db, 0, 1);
    let mapper = function(&db, &[t], u);
    let map = boxed.function(&mut db, vec![binder(Variance::Invariant)], &[mapper], u);
    boxed.method(key(&db, "map"), map, Scope::Instance);
    let boxed = boxed.finish(&mut db, vec![]);
    let box_int = apply(&db, boxed, &[int]);
    let show = function(&db, &[int], str);
    db.seal();

    let gas = Gas::default();

    let mut s = Solver::new(&db, &gas);
    let pick = found(s.member(s.closed(box_int), key(&db, "pick")));
    let FoundKind::Method(signatures) = pick.kind else {
        panic!("a method")
    };
    let [overload] = signatures.overloads[..] else {
        panic!("one overload")
    };
    let implementation = signatures.implementation.expect("an implementation");
    let expected = function(&db, &[box_int, int], int);
    assert!(same_type(&mut s, implementation, expected));
    let expected = function(&db, &[box_int, str], str);
    assert!(same_type(&mut s, overload, expected));

    // The method's own binder is still instantiated at the call
    let map = found(s.member(s.closed(box_int), key(&db, "map")));
    let FoundKind::Method(signatures) = map.kind else {
        panic!("a method")
    };
    let r = s.infer();
    let args = [
        CallArgument::Positional(s.closed(box_int)),
        CallArgument::Positional(s.closed(show)),
    ];
    let map = signatures.implementation.expect("an implementation");
    constrain_call(&mut s, map, &args, r, None);
    s.solve();
    let outcomes = default_all(&mut s);
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.status == Status::Proven)
    );
    let Term::Infer(r) = r else { unreachable!() };
    assert_eq!(s.solution(r), Some(str));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn only_runtime_supertypes_provide_implementations() {
    let mut db = Database::new();
    let int = int(&mut db);
    let claim = |ty| Supertype { ty, runtime: false };
    let inherit = |ty| Supertype { ty, runtime: true };
    // class Base: pub field x @ Int; #[class] pub field made; #[static] pub field only
    let mut base = Class::new(&mut db, "Base", vec![]);
    base.field(key(&db, "x"), int, Scope::Instance);
    base.field(key(&db, "made"), int, Scope::Class);
    base.field(key(&db, "only"), int, Scope::Static);
    let base_id = base.id;
    let base = base.finish(&mut db, vec![]);
    // @class Proto: Base; pub field y @ Int
    let mut proto = Class::new(&mut db, "Proto", vec![]);
    proto.field(key(&db, "y"), int, Scope::Instance);
    let proto_id = proto.id;
    let proto = proto.finish_with(&mut db, vec![claim(base)]);
    // class Claim: @Proto
    let claims = Class::new(&mut db, "Claim", vec![]);
    let claims_id = claims.id;
    let claims = claims.finish_with(&mut db, vec![claim(proto)]);
    // class Real: Base @Proto
    let real =
        Class::new(&mut db, "Real", vec![]).finish_with(&mut db, vec![inherit(base), claim(proto)]);
    let ty = nominal(&mut db, "Type", vec![binder(Variance::Covariant)], vec![]);
    db.set_intrinsic(Intrinsic::Type, ty);
    let real_id = match db.ty(real) {
        &Type::Decl(decl) => decl,
        _ => unreachable!("a nongeneric class"),
    };
    db.seal();

    let gas = Gas::default();

    let s = Solver::new(&db, &gas);
    let lookup = |class, name, scope, runtime| {
        s.inherited_member(s.closed(class), key(&db, name), scope, runtime)
    };
    assert_eq!(
        found(lookup(claims, "y", Scope::Instance, false)).class,
        proto_id
    );
    assert!(missing(lookup(claims, "y", Scope::Instance, true)));
    assert_eq!(
        found(lookup(claims, "x", Scope::Instance, false)).class,
        base_id
    );
    assert!(missing(lookup(claims, "x", Scope::Instance, true)));
    assert_eq!(
        found(lookup(real, "x", Scope::Instance, true)).class,
        base_id
    );
    // A class member is inherited in its own namespace, and a static one isn't
    assert!(missing(lookup(real, "made", Scope::Instance, true)));
    assert_eq!(
        found(lookup(real, "made", Scope::Class, true)).scope,
        Scope::Class
    );
    assert!(missing(lookup(real, "only", Scope::Static, true)));
    assert_eq!(
        found(lookup(base, "only", Scope::Static, true)).class,
        base_id
    );
    // A class object's members are inherited the same way
    let object = |class| db.meta(class, vec![]);
    assert_eq!(
        found(lookup(object(claims_id), "made", Scope::Instance, false)).class,
        base_id
    );
    assert!(missing(lookup(
        object(claims_id),
        "made",
        Scope::Instance,
        true
    )));
    assert_eq!(
        found(lookup(object(real_id), "made", Scope::Instance, true)).class,
        base_id
    );

    assert_eq!(
        s.lineage(s.closed(claims)),
        Ok(vec![claims_id, proto_id, base_id])
    );
    // Claiming a protocol doesn't inherit the classes it names
    assert!(matches!(
        s.reach(s.closed(claims), base_id),
        Ok(Reach::Reached(_))
    ));
    assert!(matches!(
        s.inherits(s.closed(claims), base_id),
        Ok(Reach::Unreached)
    ));
    assert!(matches!(
        s.inherits(s.closed(real), base_id),
        Ok(Reach::Reached(_))
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_members_meet_requirements() {
    let mut db = Database::new();
    let int = int(&mut db);
    let str = nominal(&mut db, "Str", vec![], vec![]);
    // protocol Wrapping: pub field wrapped @ Int
    let mut wrapping = Class::new(&mut db, "Wrapping", vec![]).protocol();
    wrapping.field(key(&db, "wrapped"), int, Scope::Instance);
    let wrapping = wrapping.finish(&mut db, vec![]);
    // class Wrapper: @Wrapping, whose `wrapped` method is decorated
    let mut wrapper = Class::new(&mut db, "Wrapper", vec![]);
    let method = wrapper.function(&mut db, vec![], &[], int);
    wrapper.decorated(key(&db, "wrapped"), method);
    let wrapper = wrapper.finish(&mut db, vec![]);
    db.seal();
    let function = db.declaration(method).ty;
    let base = db.share();

    let requirements = |db: &Database| {
        let gas = Gas::default();
        let solver = Solver::new(db, &gas);
        solver
            .conformance(wrapper, solver.closed(wrapping), true, false)
            .unwrap()
    };
    let settled = |member| {
        let mut layer = Database::fork(&base);
        layer.settle(Arc::new(FxHashMap::from_iter([(method, member)])));
        requirements(&Database::fork(&layer.share()))
    };
    // Unsettled, or settled to what isn't a function, its value is unknown, which
    // meets anything
    assert!(requirements(&Database::fork(&base)).is_empty());
    assert!(settled(SettledMember::Value(str)).is_empty());
    // Settled to a function, it's a method, which isn't the field required
    let settled = settled(SettledMember::Method(function));
    let [requirement] = settled.as_slice() else {
        panic!("one requirement: {settled:?}")
    };
    assert!(
        !matches!(&requirement.kind, RequirementKind::Relate(_)),
        "{requirement:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn recursion_through_a_protocol_field_is_proven() {
    let mut db = Database::new();
    // protocol Linked: pub field next @ Linked, and Chained alike
    let mut protocols = ["Linked", "Chained"].map(|name| {
        let protocol = Class::new(&mut db, name, vec![]).protocol();
        let ty = protocol.ty;
        (protocol, ty)
    });
    for (protocol, ty) in &mut protocols {
        protocol.field(key(&db, "next"), *ty, Scope::Instance);
    }
    let [linked, chained] = protocols.map(|(protocol, _)| protocol.finish(&mut db, vec![]));
    db.seal();
    // Each comes back to itself through its field, both ways for a field
    for (actual, expected) in [(chained, linked), (linked, chained)] {
        let outcome = check(&db, actual, expected);
        assert_eq!(outcome.status, Status::Proven, "{outcome:?}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn a_class_with_open_arguments_is_below_the_classes_a_protocol_names() {
    let mut db = Database::new();
    let r = reference(&db, 0, 0);
    let a = nominal(&mut db, "A", vec![], vec![]);
    let contravariant = || vec![binder(Variance::Contravariant)];
    let sink = nominal(&mut db, "Sink", contravariant(), vec![]);
    let (written, any) = (apply(&db, sink, &[r]), apply(&db, sink, &[a]));
    // protocol Out: Sink[A], with pub field label @ A
    let mut out = Class::new(&mut db, "Out", vec![]).protocol();
    out.field(key(&db, "label"), a, Scope::Instance);
    let out = out.finish(&mut db, vec![any]);
    // class Sender[T]: Sink[T] has the field, and Mute[T]: Sink[T] lacks it
    let mut sender = Class::new(&mut db, "Sender", contravariant());
    sender.field(key(&db, "label"), a, Scope::Instance);
    let sender = sender.finish(&mut db, vec![written]);
    let mute = nominal(&mut db, "Mute", contravariant(), vec![written]);
    db.seal();
    for (class, status) in [(sender, Status::Proven), (mute, Status::Contradicted)] {
        let gas = Gas::default();
        let mut s = Solver::new(&db, &gas);
        let item = s.infer();
        let environment = s.intern_environment(s.empty_environment(), vec![item]);
        let open = s.view(apply(&db, class, &[r]), environment);
        s.constrain(open, s.closed(out), Provenance::default());
        // The members wait for the item, which the `Sink[A]` the protocol names
        // bounds meanwhile
        let outcomes = s.solve();
        assert_eq!(outcomes[0].status, Status::Unresolved, "{outcomes:?}");
        let lower: Vec<_> = s
            .bounds(variable_id(item))
            .lower()
            .map(|term| s.reify(term))
            .collect();
        assert_eq!(lower, [Ok(a)]);
        let outcomes = default_all(&mut s);
        assert_eq!(outcomes[0].status, status, "{outcomes:?}");
    }
}
