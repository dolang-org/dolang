//! Member lookup.
//!
//! A receiver's member is found as the runtime finds it: in the receiver's class
//! and then its ancestors in MRO order, left to right and depth first, the first
//! member of the name winning. A protocol the ancestry reaches as several
//! instances only adds to what its members require, so its member is each
//! instance's: a method's or accessor's signatures are all the instances',
//! in MRO order, as overloads, and a field must have one type in all of them. Instance members and type-object members are
//! separate namespaces. An instance falls back to its class's `(get)` and `(set)`
//! methods when it has no member of an ordinary name. A class object, whose type
//! is `Meta[C]` or `Type[C]`, has `C`'s class members, its static members only on
//! `C` itself, and then `Type[C]`'s instance members, as any instance of its
//! metatype has, which is also what it provides a protocol. What `impl(C)`
//! gives for `C`'s own object, `Impl[C]`, has `C`'s instance methods, unbound.
//! A `Type[C]` has no implementation, since it may hold a subclass's object,
//! whose methods needn't take every `C`.
//!
//! A found member is interpreted with the arguments its class is reached with. A
//! method is lifted over its class's binders, so those are split off its group
//! and applied, leaving it quantified over its own; its receiver parameter stays,
//! and a call passes the receiver as its first argument.
//!
//! A generic class's object, `[S] Type[C[S]]`, has the members of `C`'s object
//! applied to its rigids, quantified over `C`'s binders before their own. Since
//! the object is every application of `C`, a class-level method or property is
//! bound to it, dropping its receiver parameter, and a class-level field's type
//! takes `C`'s binders as `Unknown`. `impl` of it has `C`'s instance methods,
//! lifted over `C`'s binders the same way, each keeping its receiver parameter.

use super::{callable::drop_receiver, *};
use crate::typeck::r#type::{Member, MemberKey, Scope, SettledMember};

/// What a receiver's member is
#[derive(Clone, Debug)]
pub(crate) enum Lookup {
    Found(Found),
    /// No member, but an instance's class falls back to these for any ordinary name
    Fallback {
        get: Option<Found>,
        set: Option<Found>,
    },
    Missing,
    /// The receiver, or an ancestor searched before the member is found, is dynamic
    Dynamic,
}

#[derive(Clone, Debug)]
pub(crate) struct Found {
    /// The class that declares it
    pub(crate) class: DeclId,
    pub(crate) scope: Scope,
    /// Whether it is public. Only a public member can be replaced in a subclass,
    /// so only access to one may dispatch.
    #[cfg_attr(not(test), expect(dead_code, reason = "read by tests"))]
    pub(crate) public: bool,
    /// Whether its signatures are already bound to the receiver, without their
    /// receiver parameter, as a generic class object's class-level ones are
    pub(crate) bound: bool,
    pub(crate) kind: FoundKind,
}

#[derive(Clone, Debug)]
pub(crate) enum FoundKind {
    Field(Term),
    Method(Signatures),
    /// The signatures of a computed field's getter and setter
    Property {
        getter: Option<Signatures>,
        setter: Option<Signatures>,
    },
    /// A method, by its declaration, that its decorators replace with a value not
    /// settled to a type, which may be anything
    Unknown(DeclId),
}

/// A method's signatures, each with its receiver parameter
#[derive(Clone, Debug)]
pub(crate) struct Signatures {
    /// Its `@def` signatures, empty unless it's overloaded
    pub(crate) overloads: Vec<Term>,
    /// Its implementation's signature, unless it's overloaded without one
    pub(crate) implementation: Option<Term>,
    /// The method they're the signatures of, if any
    pub(crate) function: Option<DeclId>,
}

impl Signatures {
    /// The signatures it is called with, borrowed: its overloads, or its
    /// implementation's signature if it has none
    pub(super) fn interface_slice(&self) -> &[Term] {
        match self.overloads.is_empty() {
            true => self.implementation.as_slice(),
            false => &self.overloads,
        }
    }

    /// The signatures it is called with, owned
    pub(super) fn into_interface(self) -> Vec<Term> {
        match self.overloads.is_empty() {
            true => self.implementation.into_iter().collect(),
            false => self.overloads,
        }
    }

    /// The signatures it is called with: its overloads, or its implementation's
    /// signature if it has none
    pub(super) fn interface(&self) -> Vec<Term> {
        self.interface_slice().to_vec()
    }
}

/// A class object a type stands for, classified as [`Solver::receiver`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClassObject {
    pub(crate) class: DeclId,
    /// Whether it is the class's own object (`Meta[C]`), rather than a `Type[C]`
    /// that may hold a subclass's
    pub(crate) exact: bool,
    /// The concrete instance type (`C` or `C[A]`), or `None` when arguments
    /// are erased (`Meta[C[*]]`) or do not reify
    pub(crate) instance: Option<TypeId>,
}

/// Where a receiver's members are looked up
pub(super) enum Receiver {
    Instance(Nominal),
    /// A class object, with its class, and whether it's exactly the class's own:
    /// its metatype, rather than a `Type[C]` that may hold a subclass's
    Object {
        class: Nominal,
        exact: bool,
    },
    /// A generic class's object, `<type C[*]>`, with its class
    Generic(DeclId),
    /// `impl(C)`, `<impl C>`, with `C`
    Impl(Nominal),
    /// `impl` of a generic class's object, with its class
    ImplGeneric(DeclId),
    Missing,
    Dynamic,
}

impl Solver<'_> {
    /// Classify `ty` as a class object, using [`Self::receiver`]. Returns
    /// `None` if `ty` isn't a class object.
    pub(crate) fn class_object(&self, ty: TypeId) -> Option<ClassObject> {
        match self.receiver(self.closed(ty)).ok()? {
            Receiver::Generic(class) => Some(ClassObject {
                class,
                exact: true,
                instance: None,
            }),
            Receiver::Object { class, exact } => {
                let instance = (!self.partly_erased(&class).unwrap_or(true))
                    .then(|| self.reified_instance(&class))
                    .flatten();
                Some(ClassObject {
                    class: class.declaration,
                    exact,
                    instance,
                })
            }
            Receiver::Instance(_)
            | Receiver::Impl(_)
            | Receiver::ImplGeneric(_)
            | Receiver::Missing
            | Receiver::Dynamic => None,
        }
    }

    fn reified_instance(&self, nominal: &Nominal) -> Option<TypeId> {
        let base = self.db.intern(Type::Decl(nominal.declaration));
        if nominal.arguments.is_empty() {
            return Some(base);
        }
        let args = nominal
            .arguments
            .iter()
            .map(|&arg| self.reify(arg).ok().map(Argument::Positional))
            .collect::<Option<Vec<_>>>()?;
        Some(self.db.intern(Type::Apply {
            base,
            args: args.into(),
            kind: Kind::Type,
        }))
    }

    /// Look up an ordinary or special member of `receiver`. A private member is
    /// found with [`Self::private_member`].
    pub(crate) fn member(&self, receiver: Term, key: MemberKey) -> Result<Lookup, Issue> {
        self.reach_member(receiver, None, key)
    }

    /// Look up a member of `receiver`, a private one of `private`
    pub(crate) fn reach_member(
        &self,
        receiver: Term,
        private: Option<DeclId>,
        key: MemberKey,
    ) -> Result<Lookup, Issue> {
        self.reach_member_in(receiver, private, key, false)
    }

    /// [`Self::reach_member`], searching a class object's class only along the
    /// supertypes the runtime inherits from when `runtime`
    fn reach_member_in(
        &self,
        receiver: Term,
        private: Option<DeclId>,
        key: MemberKey,
        runtime: bool,
    ) -> Result<Lookup, Issue> {
        if let Some(class) = private {
            return self.private_lookup(receiver, class, key);
        }
        assert!(!key.private, "a private member is its class's own");
        if let Some(found) = self.function_call(receiver, key)? {
            return Ok(Lookup::Found(found));
        }
        let generic = |class, implementation| GenericMember {
            class,
            private: None,
            key,
            implementation,
            runtime,
        };
        match self.receiver(receiver)? {
            Receiver::Instance(nominal) => self.instance_member(nominal, key),
            Receiver::Object { class, exact } => {
                let lookup = self.object_member(class.clone(), exact, key, runtime)?;
                self.or_metatype(lookup, &class, key)
            }
            // The lifted object's lookup falls back to `Type`'s itself
            Receiver::Generic(class) => self.generic_member(generic(class, false)),
            Receiver::Impl(class) => self.impl_member(class, key),
            Receiver::ImplGeneric(class) => self.generic_member(generic(class, true)),
            Receiver::Missing => Ok(Lookup::Missing),
            Receiver::Dynamic => Ok(Lookup::Dynamic),
        }
    }

    /// A function's `(call)`: the function itself, already bound, quantified or
    /// not. `Func`'s own `(call)` says nothing of its signature.
    fn function_call(&self, receiver: Term, key: MemberKey) -> Result<Option<Found>, Issue> {
        if !key.special || key.name != self.db.intern_symbol("call") {
            return Ok(None);
        }
        let Head::Structural(view) = self.head(receiver)? else {
            return Ok(None);
        };
        let Some(func) = self.db.func_class(view.ty) else {
            return Ok(None);
        };
        let &Type::Decl(class) = self.db.ty(func) else {
            return Err(Residual::MissingIntrinsic(Intrinsic::Func).into());
        };
        Ok(Some(Found {
            class,
            scope: Scope::Instance,
            public: true,
            bound: true,
            kind: FoundKind::Method(Signatures {
                overloads: Vec::new(),
                implementation: Some(Term::View(view)),
                function: None,
            }),
        }))
    }

    /// A class object's member when its class has none at class level:
    /// `Type[C]`'s instance member, as for any instance of its metatype
    fn or_metatype(
        &self,
        lookup: Lookup,
        class: &Nominal,
        key: MemberKey,
    ) -> Result<Lookup, Issue> {
        if !matches!(lookup, Lookup::Missing) {
            return Ok(lookup);
        }
        match self.head(self.metatype_reach(class)?)? {
            Head::Nominal(class_type) => self.instance_member(class_type, key),
            _ => Err(Residual::MissingIntrinsic(Intrinsic::Type).into()),
        }
    }

    /// Look up a private member of `class` through `receiver`. Private access is
    /// resolved lexically, so the receiver is walked to the class that names it.
    pub(crate) fn private_member(
        &self,
        receiver: Term,
        class: DeclId,
        key: MemberKey,
    ) -> Result<Lookup, Issue> {
        self.private_lookup(receiver, class, key)
    }

    fn private_lookup(
        &self,
        receiver: Term,
        class: DeclId,
        key: MemberKey,
    ) -> Result<Lookup, Issue> {
        assert!(key.private, "an ordinary member is looked up by name");
        let (nominal, object, exact) = match self.receiver(receiver)? {
            Receiver::Instance(nominal) => (nominal, false, false),
            Receiver::Object { class, exact } => (class, true, exact),
            Receiver::Generic(generic) => {
                return self.generic_member(GenericMember {
                    class: generic,
                    private: Some(class),
                    key,
                    implementation: false,
                    runtime: false,
                });
            }
            // A private member is named only where it's declared, through the
            // receiver, so `impl` reaches none
            Receiver::Impl(_) | Receiver::ImplGeneric(_) | Receiver::Missing => {
                return Ok(Lookup::Missing);
            }
            Receiver::Dynamic => return Ok(Lookup::Dynamic),
        };
        // A static member belongs to its class alone, so only the class's own
        // metatype reaches it
        let named = nominal.declaration;
        let Some(nominal) = self.ancestor(nominal, class, &mut FxHashSet::default(), 0)? else {
            return Ok(Lookup::Missing);
        };
        let member = |instance: bool| {
            self.members(&nominal)
                .find(|(found, member)| {
                    *found == key
                        && match member.scope() {
                            Scope::Instance => instance,
                            Scope::Class => !instance,
                            Scope::Static => !instance && exact && nominal.declaration == named,
                        }
                })
                .map(|(_, member)| member)
        };
        let lookup = match member(!object) {
            Some(member) => Lookup::Found(self.found(&nominal, member)),
            None => Lookup::Missing,
        };
        match object {
            true => self.object_field(lookup, key),
            false => Ok(lookup),
        }
    }

    /// The first member of `key` in `scope` along an instance's MRO, as a
    /// subclass inherits it: a class-scope member is its type object's, and a
    /// static member is only its own class's. With `runtime`, only what the
    /// runtime inherits is searched, so what a class claims to be is not an
    /// implementation. Nothing falls back to `(get)` or `(set)`. A class
    /// object's instance-scope member is the one it's accessed as: its class's
    /// class-level or static member, or `Type`'s.
    pub(crate) fn inherited_member(
        &self,
        instance: Term,
        key: MemberKey,
        scope: Scope,
        runtime: bool,
    ) -> Result<Lookup, Issue> {
        let nominal = match self.receiver(instance)? {
            Receiver::Instance(nominal) => nominal,
            Receiver::Object { .. } | Receiver::Generic(_) if scope == Scope::Instance => {
                return self.reach_member_in(instance, None, key, runtime);
            }
            Receiver::Object { .. } | Receiver::Generic(_) => {
                return Err(Residual::Unsupported("a class-level member of a class object").into());
            }
            Receiver::Impl(_) | Receiver::ImplGeneric(_) => {
                return Err(Residual::Unsupported("the members an implementation inherits").into());
            }
            Receiver::Missing => return Ok(Lookup::Missing),
            Receiver::Dynamic => return Ok(Lookup::Dynamic),
        };
        let class = nominal.declaration;
        self.search_in(nominal, key, runtime, |owner, member| {
            member.scope() == scope && (scope != Scope::Static || owner == class)
        })
    }

    /// The declarations along an instance's MRO, in order, each once. A supertype
    /// that isn't nominal contributes none.
    pub(crate) fn lineage(&self, instance: Term) -> Result<Vec<DeclId>, Issue> {
        let nominal = match self.receiver(instance)? {
            Receiver::Instance(nominal) => nominal,
            Receiver::Object { .. }
            | Receiver::Generic(_)
            | Receiver::Impl(_)
            | Receiver::ImplGeneric(_)
            | Receiver::Missing
            | Receiver::Dynamic => {
                return Ok(Vec::new());
            }
        };
        let mut lineage = Vec::new();
        self.preorder(nominal, &mut FxHashSet::default(), 0, &mut |visited| {
            if let Visited::Nominal(nominal) = visited
                && !lineage.contains(&nominal.declaration)
            {
                lineage.push(nominal.declaration);
            }
            Ok(None::<()>)
        })?;
        Ok(lineage)
    }

    /// Where a receiver's members are looked up, walking a rigid or skolem through
    /// its bound, top or an unbounded one to `Value`, and a literal or function to
    /// its intrinsic class
    pub(super) fn receiver(&self, mut term: Term) -> Result<Receiver, Issue> {
        for depth in 0.. {
            self.depth(depth)?;
            self.spend()?;
            let view = match self.head(term)? {
                Head::Infer(_) => return Err(Residual::Inference.into()),
                Head::Meta(class) => {
                    if self.erased_object(&class)?.is_some() {
                        return Ok(Receiver::Generic(class.declaration));
                    }
                    return Ok(Receiver::Object { class, exact: true });
                }
                Head::Impl(class) => {
                    if self.erased_object(&class)?.is_some() {
                        return Ok(Receiver::ImplGeneric(class.declaration));
                    }
                    return Ok(Receiver::Impl(class));
                }
                Head::Nominal(nominal)
                    if self.written_metatype(nominal.declaration) == Some(MetaForm::Meta) =>
                {
                    term = self.written_meta_reach(&nominal)?;
                    continue;
                }
                Head::Nominal(nominal) => {
                    // What an erased argument stands for isn't known (#993)
                    if self.partly_erased(&nominal)? {
                        return Err(Residual::Unsupported("a member of an erased instance").into());
                    }
                    if !self.is_intrinsic(nominal.declaration, Intrinsic::Type) {
                        return Ok(Receiver::Instance(nominal));
                    }
                    let [class] = nominal.arguments[..] else {
                        return Err(
                            Residual::Unsupported("a type object with several arguments").into(),
                        );
                    };
                    return match self.head(class)? {
                        Head::Infer(_) => Err(Residual::Inference.into()),
                        Head::Skolem(_) => {
                            Err(Residual::Unsupported("a type object of a skolem").into())
                        }
                        Head::Meta(_) | Head::Impl(_) => {
                            Err(Residual::Unsupported("a type object of a metatype").into())
                        }
                        Head::Nominal(class) if self.partly_erased(&class)? => {
                            Err(Residual::Unsupported("a type object of an erased instance").into())
                        }
                        Head::Nominal(class) => Ok(Receiver::Object {
                            class,
                            exact: false,
                        }),
                        Head::Structural(view)
                            if matches!(self.db.ty(view.ty), Type::Unknown(_)) =>
                        {
                            Ok(Receiver::Dynamic)
                        }
                        Head::Structural(_) => {
                            Err(Residual::Unsupported("a type object of a structural type").into())
                        }
                    };
                }
                Head::Skolem(id) => {
                    term = match self.abstract_bound(Abstract::Skolem(id)) {
                        Some((bound, _)) => bound,
                        // Unbounded, so below top
                        None => self.closed(self.db.top()),
                    };
                    continue;
                }
                Head::Structural(view) => view,
            };
            let mut ty = view.ty;
            while let Type::Quantified { body, .. } = self.db.ty(ty) {
                self.spend()?;
                ty = *body;
            }
            let intrinsic = match self.db.ty(ty) {
                Type::Unknown(_) => return Ok(Receiver::Dynamic),
                // `Value`'s members are every value's, and without std there are none
                Type::Top => match self.db.intrinsic(Intrinsic::Value) {
                    Some(value) => {
                        term = self.closed(value);
                        continue;
                    }
                    None => return Ok(Receiver::Missing),
                },
                // Bottom has no values, so any member is vacuously fine
                Type::Union(members) if members.is_empty() => return Ok(Receiver::Dynamic),
                Type::Rigid { .. } => {
                    self.rigid(view.ty)?;
                    // An unbounded rigid is below top
                    term = match self.abstract_bound(Abstract::Rigid(view.ty)) {
                        Some((bound, _)) => bound,
                        None => self.closed(self.db.top()),
                    };
                    continue;
                }
                Type::Function(_) => {
                    let class = self
                        .db
                        .func_class(view.ty)
                        .ok_or(Residual::MissingIntrinsic(Intrinsic::Func))?;
                    term = self.view(class, view.environment);
                    continue;
                }
                Type::Literal(literal) => literal.intrinsic(),
                // Flow makes a use of a union's member of each alternative
                Type::Union(_) => {
                    return Err(Residual::Unsupported("a member of a union receiver").into());
                }
                _ if ty != view.ty => {
                    return Err(Residual::Unsupported("a member of a quantified type").into());
                }
                _ => return Err(Residual::Unsupported("a member of a structural type").into()),
            };
            let Some(backing) = self.db.intrinsic(intrinsic) else {
                return Err(Residual::MissingIntrinsic(intrinsic).into());
            };
            term = self.closed(backing);
        }
        unreachable!()
    }

    /// A member of a generic class's object, or with `implementation`, of `impl`
    /// of it, or a private member of `private` through the object, looked up on
    /// the class's object or implementation applied to its rigids and quantified
    /// over its binders again
    fn generic_member(&self, member: GenericMember) -> Result<Lookup, Issue> {
        if let Some(lookup) = self.cached(|caches| &caches.generic_members, &member) {
            return lookup;
        }
        let lookup = self.lift_member(member);
        self.caches
            .generic_members
            .borrow_mut()
            .insert(member, lookup.clone());
        lookup
    }

    fn lift_member(&self, member: GenericMember) -> Result<Lookup, Issue> {
        let GenericMember {
            class,
            private,
            key,
            implementation,
            runtime,
        } = member;
        let db = self.db;
        let binders = self.decl_binders(class);
        assert!(!binders.is_empty(), "a generic class without binders");
        let args: Vec<_> = db
            .rigids(class)
            .into_iter()
            .map(Argument::Positional)
            .collect();
        let receiver = match implementation {
            true => db.implemented(class, args),
            false => db.meta(class, args),
        };
        let solver = self.side_query(class);
        let receiver = solver.closed(receiver);
        let found = solver.reach_member_in(receiver, private, key, runtime)?;
        let Lookup::Found(found) = found else {
            return Ok(found);
        };
        // What it is with the class's binders in place of its rigids
        let abstracted = |term| -> Result<TypeId, Issue> {
            let ty = solver.reify(term)?;
            Ok(db
                .abstract_rigids(ty, class)
                .map_err(|_| Residual::Escape)?)
        };
        let bound = found.scope == Scope::Class
            && matches!(
                found.kind,
                FoundKind::Method(_) | FoundKind::Property { .. }
            );
        let signature = |term| -> Result<Term, Issue> {
            let mut signature = abstracted(term)?;
            if bound {
                signature = unbind(db, signature).ok_or(Residual::Unsupported(
                    "a class-level method without a receiver",
                ))?;
            }
            Ok(self.closed(db.merge_groups(binders, signature)))
        };
        let signatures = |signatures: Signatures| -> Result<Signatures, Issue> {
            Ok(Signatures {
                overloads: signatures
                    .overloads
                    .into_iter()
                    .map(signature)
                    .collect::<Result<_, _>>()?,
                implementation: signatures.implementation.map(signature).transpose()?,
                function: signatures.function,
            })
        };
        let kind = match found.kind {
            // Erased as it's found through the class's object
            FoundKind::Field(ty) => FoundKind::Field(self.closed(solver.reify(ty)?)),
            FoundKind::Method(method) => FoundKind::Method(signatures(method)?),
            FoundKind::Property { getter, setter } => FoundKind::Property {
                getter: getter.map(signatures).transpose()?,
                setter: setter.map(signatures).transpose()?,
            },
            FoundKind::Unknown(decl) => FoundKind::Unknown(decl),
        };
        Ok(Lookup::Found(Found {
            bound,
            kind,
            ..found
        }))
    }

    /// An instance method of `nominal`, through `impl` of its class object,
    /// unbound. Whatever subclass a `Type[C]` holds, its override is below `C`'s.
    fn impl_member(&self, nominal: Nominal, key: MemberKey) -> Result<Lookup, Issue> {
        let found = self.search(nominal, key, |_, member| member.scope() == Scope::Instance)?;
        Ok(match found {
            Lookup::Found(found)
                if matches!(found.kind, FoundKind::Method(_) | FoundKind::Unknown(_)) =>
            {
                Lookup::Found(found)
            }
            Lookup::Dynamic => Lookup::Dynamic,
            Lookup::Found(_) | Lookup::Fallback { .. } | Lookup::Missing => Lookup::Missing,
        })
    }

    pub(super) fn is_intrinsic(&self, decl: DeclId, intrinsic: Intrinsic) -> bool {
        self.db
            .intrinsic(intrinsic)
            .is_some_and(|ty| *self.db.ty(ty) == Type::Decl(decl))
    }

    pub(super) fn instance_member(
        &self,
        nominal: Nominal,
        key: MemberKey,
    ) -> Result<Lookup, Issue> {
        let found = self.search(nominal.clone(), key, |_, member| {
            member.scope() == Scope::Instance
        })?;
        if !matches!(found, Lookup::Missing) || key.special {
            return Ok(found);
        }
        let fallback = |name| {
            let key = MemberKey::special(self.db, name);
            self.search(nominal.clone(), key, |_, member| {
                member.scope() == Scope::Instance
            })
        };
        Ok(match (fallback("get")?, fallback("set")?) {
            (Lookup::Dynamic, _) | (_, Lookup::Dynamic) => Lookup::Dynamic,
            (Lookup::Missing, Lookup::Missing) => Lookup::Missing,
            (get, set) => {
                let found = |lookup| match lookup {
                    Lookup::Found(found) => Some(found),
                    _ => None,
                };
                Lookup::Fallback {
                    get: found(get),
                    set: found(set),
                }
            }
        })
    }

    /// A class member of `nominal`'s class object. A static member is reached
    /// only through the `exact` object, the class's own. With `runtime`, only
    /// what the runtime inherits is searched.
    pub(super) fn object_member(
        &self,
        nominal: Nominal,
        exact: bool,
        key: MemberKey,
        runtime: bool,
    ) -> Result<Lookup, Issue> {
        // A static member belongs to its class alone
        let class = nominal.declaration;
        let lookup = self.search_in(nominal, key, runtime, |owner, member| {
            match member.scope() {
                Scope::Instance => false,
                Scope::Class => true,
                Scope::Static => exact && owner == class,
            }
        })?;
        self.object_field(lookup, key)
    }

    /// A class or static field found through a class object, with its class's
    /// binders erased to `*`. Its one slot serves every instantiation, so a
    /// class object's arguments, or a subclass's for its superclass, don't
    /// witness what it holds. What `*` stands for isn't known until it's opened
    /// (#993).
    fn object_field(&self, lookup: Lookup, key: MemberKey) -> Result<Lookup, Issue> {
        let Lookup::Found(found) = lookup else {
            return Ok(lookup);
        };
        let declaration = self.db.declaration(found.class);
        let (FoundKind::Field(_), Type::Quantified { binders, .. }) =
            (&found.kind, self.db.ty(declaration.ty))
        else {
            return Ok(Lookup::Found(found));
        };
        let Some(&Member::Field { ty, .. }) = declaration
            .members
            .iter()
            .find(|(found, member)| *found == key && member.scope() != Scope::Instance)
            .map(|(_, member)| member)
        else {
            unreachable!("a class-level field its class declares")
        };
        let erased: Vec<_> = binders
            .iter()
            .map(|binder| self.db.star(binder.kind))
            .collect();
        let field = self.db.substitute(ty, &erased);
        Ok(Lookup::Found(Found {
            kind: FoundKind::Field(self.closed(field)),
            ..found
        }))
    }

    /// The first member of `key` in MRO order that `admits`
    fn search(
        &self,
        nominal: Nominal,
        key: MemberKey,
        admits: impl Fn(DeclId, &Member) -> bool,
    ) -> Result<Lookup, Issue> {
        self.search_in(nominal, key, false, admits)
    }

    /// [`Self::search`], following only the supertypes the runtime inherits from
    /// when `runtime`
    fn search_in(
        &self,
        nominal: Nominal,
        key: MemberKey,
        runtime: bool,
        admits: impl Fn(DeclId, &Member) -> bool,
    ) -> Result<Lookup, Issue> {
        let class = nominal.declaration;
        let start = nominal.clone();
        let found = self.mro(
            nominal,
            Supertypes::from_runtime(runtime),
            &mut FxHashSet::default(),
            0,
            &mut |visited| {
                Ok(match visited {
                    Visited::Nominal(nominal) => self
                        .members(nominal)
                        .find(|&(found, member)| {
                            found == key && admits(nominal.declaration, member)
                        })
                        .map(|(_, member)| Lookup::Found(self.found(nominal, member))),
                    Visited::Structural => Some(Lookup::Dynamic),
                })
            },
        )?;
        if let Some(found) = found {
            return match found {
                Lookup::Found(found) if self.repeated(class, found.class) => {
                    self.merged(start, key, found).map(Lookup::Found)
                }
                found => Ok(found),
            };
        }
        // Every class inherits `Value`'s members last, as a lookup's tail rather
        // than a supertype, so ancestry and subtyping never see it
        let Some(value) = self.db.intrinsic(Intrinsic::Value) else {
            return Ok(Lookup::Missing);
        };
        let Head::Nominal(value) = self.head(self.closed(value))? else {
            unreachable!("`Value` is a class")
        };
        if value.declaration == class {
            return Ok(Lookup::Missing);
        }
        Ok(self
            .members(&value)
            .find(|&(found, member)| found == key && admits(value.declaration, member))
            .map_or(Lookup::Missing, |(_, member)| {
                Lookup::Found(self.found(&value, member))
            }))
    }

    /// A member `first` of a protocol that `start`'s ancestry reaches as several
    /// instances, as each instance has it: a method's or accessor's signatures
    /// merged as overloads, in MRO order. The merge has no one function whose
    /// overloads they are, and no implementation. A field must have the same
    /// type in every instance.
    fn merged(&self, start: Nominal, key: MemberKey, first: Found) -> Result<Found, Issue> {
        let instances = self.instances(start, first.class)?;
        let found = |nominal: &Nominal| {
            self.members(nominal)
                .find(|&(found, member)| found == key && member.scope() == first.scope)
                .map(|(_, member)| self.found(nominal, member))
                .expect("each instance of a class has its members")
        };
        let founds: Vec<Found> = instances.iter().map(found).collect();
        let merge = |signatures: Vec<&Signatures>| Signatures {
            overloads: signatures
                .into_iter()
                .flat_map(Signatures::interface)
                .collect(),
            implementation: None,
            function: None,
        };
        let accessor = |part: fn(&FoundKind) -> Option<&Signatures>| {
            founds
                .iter()
                .map(|found| part(&found.kind))
                .collect::<Option<Vec<_>>>()
                .map(merge)
        };
        let kind = match &first.kind {
            FoundKind::Method(_) => FoundKind::Method(merge(
                founds
                    .iter()
                    .filter_map(|found| match &found.kind {
                        FoundKind::Method(signatures) => Some(signatures),
                        _ => None,
                    })
                    .collect(),
            )),
            FoundKind::Property { .. } => FoundKind::Property {
                getter: accessor(|kind| match kind {
                    FoundKind::Property { getter, .. } => getter.as_ref(),
                    _ => None,
                }),
                setter: accessor(|kind| match kind {
                    FoundKind::Property { setter, .. } => setter.as_ref(),
                    _ => None,
                }),
            },
            &FoundKind::Field(ty) => {
                let ty = self.reify(ty)?;
                for found in &founds {
                    let FoundKind::Field(other) = found.kind else {
                        unreachable!("each instance's member is the same field")
                    };
                    if self.reify(other)? != ty {
                        return Err(Residual::Unsupported(
                            "a field of a protocol reached as several instances",
                        )
                        .into());
                    }
                }
                FoundKind::Field(self.closed(ty))
            }
            FoundKind::Unknown(_) => return Ok(first),
        };
        Ok(Found { kind, ..first })
    }

    pub(super) fn members(&self, nominal: &Nominal) -> impl Iterator<Item = (MemberKey, &Member)> {
        self.db
            .declaration(nominal.declaration)
            .members
            .iter()
            .map(|(key, member)| (*key, member))
    }

    /// A member of `nominal`'s class, interpreted with its arguments
    pub(super) fn found(&self, nominal: &Nominal, member: &Member) -> Found {
        let signatures = |decl| self.signatures(nominal, decl);
        let kind = match *member {
            Member::Field { ty, .. } => FoundKind::Field(self.view(ty, nominal.environment)),
            Member::Method { decl, .. } => FoundKind::Method(signatures(decl)),
            Member::Property { getter, setter, .. } => FoundKind::Property {
                getter: getter.map(|decl| self.accessor(nominal, decl)),
                setter: setter.map(|decl| self.accessor(nominal, decl)),
            },
            // Until settled, a decorated member's value is unknown, and so is one
            // that isn't a function, which is diagnosed
            Member::Decorated { decl, .. } => match self.db.settled(decl) {
                Some(SettledMember::Method(ty)) => {
                    FoundKind::Method(self.settled_signatures(nominal, decl, ty))
                }
                Some(SettledMember::Value(_) | SettledMember::Declared(_)) | None => {
                    FoundKind::Unknown(decl)
                }
            },
        };
        Found {
            class: nominal.declaration,
            scope: member.scope(),
            public: member.public(),
            bound: false,
            kind,
        }
    }

    /// The signatures of a computed field's getter or setter. A decorated one's
    /// function is what its decorators settled to, unknown until they do or if
    /// they give something else.
    fn accessor(&self, nominal: &Nominal, decl: DeclId) -> Signatures {
        if !self.db.declaration(decl).source.decorated {
            return self.signatures(nominal, decl);
        }
        let ty = match self.db.settled(decl) {
            Some(SettledMember::Method(ty)) => ty,
            Some(SettledMember::Value(_) | SettledMember::Declared(_)) | None => self.db.unknown(),
        };
        self.settled_signatures(nominal, decl, ty)
    }

    /// The signatures of a decorated method whose implementation settled to `ty`,
    /// interpreted where its class's binders are. Its `@def` signatures describe
    /// the implementation as decorated, so they stay its overloads.
    fn settled_signatures(&self, nominal: &Nominal, decl: DeclId, ty: TypeId) -> Signatures {
        Signatures {
            implementation: Some(self.view(ty, nominal.environment)),
            ..self.signatures(nominal, decl)
        }
    }

    /// The signatures of a method of `nominal`'s class, with the class's binders
    /// split off and applied
    fn signatures(&self, nominal: &Nominal, decl: DeclId) -> Signatures {
        let class = self.decl_binders(nominal.declaration).len();
        let signature = |decl: DeclId| {
            let ty = self.db.split(self.db.declaration(decl).ty, class);
            self.view(ty, nominal.environment)
        };
        Signatures {
            overloads: self
                .db
                .overloads(decl)
                .iter()
                .copied()
                .map(signature)
                .collect(),
            implementation: self.db.implementation(decl).map(signature),
            function: Some(decl),
        }
    }
}

/// A signature without its receiver parameter, keeping all its binders. Unlike
/// [`bound_method`], the receiver may mention them: a generic class's object,
/// which is every application of its class, is passed for it.
pub(super) fn unbind(db: &Database, signature: TypeId) -> Option<TypeId> {
    let (binders, body) = match db.ty(signature) {
        Type::Quantified { binders, body } => (Some(binders.clone()), *body),
        _ => (None, signature),
    };
    let (function, _) = drop_receiver(db, body)?;
    Some(match binders {
        Some(binders) => db.intern(Type::Quantified {
            binders,
            body: function,
        }),
        None => function,
    })
}
