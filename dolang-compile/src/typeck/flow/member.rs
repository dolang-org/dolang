//! Member use: reading, writing and calling a receiver's members, indexing,
//! operators, calls through `(call)`, ranges and constructors. Each finds its
//! member with the solver's lookup ([`Solver::member`]) and checks the use as the
//! runtime makes it: as a call through the member, passing the receiver first to a
//! method. A use of a union's member is made of each alternative, and gives
//! what they give. A strict unit's alternatives must all take it; a gradual
//! unit's need only one to, and the rest are dropped (see
//! [`Flow::each_alternative`]). A receiver the lookup can't decide is
//! an explicit residual. A call through an overloaded method is a call of its
//! overloads as a whole, which the solver chooses among (see
//! [`Type::Overloaded`]), and its value is those overloads, bound to the
//! receiver when read from one. A call of `(get)` or `(set)` reads or writes
//! the member it names, as the runtime does, rather than calling a member of
//! that name.
//!
//! [`Solver::member`]: crate::typeck::solver::Solver::member

use std::{cell::Cell, collections::VecDeque, iter, slice};

use super::{
    At, Detail, Eval, Flow, Role, Seen, State,
    problem::{MemberUse, Misfit, Problem},
    rule::Call,
};
use crate::{
    diag::Span,
    lex::Op,
    typeck::{
        cfg::{Expr, ExprKind, Item, Member},
        report::Report,
        solver::{
            Constructor, FoundKind, Gas, Issue, Lookup, Residual, Signature, Signatures,
            bound_method,
        },
        types::{
            Argument, Binder, Binding, BoundRef, Carried, DeclId, Element, FieldAccess, Function,
            Intrinsic, Kind, Literal, MemberKey, Multiplicity, SchemaItem, Scope, Type, TypeId,
            UnionMember, Variance,
        },
    },
};

/// How a call reaches a callee (see [`Flow::call_target`]): the signature it
/// calls, passing `receivers` before its own arguments
pub(super) struct CallTarget {
    pub(super) signature: Signature,
    pub(super) receivers: Vec<(TypeId, Span)>,
    /// The member it calls, if any
    pub(super) member: Option<Member>,
    /// The instance a constructor with unchecked arguments gives
    instance: Option<TypeId>,
    /// Whether the callee runs without the caller's channels, as a setter does
    pub(super) isolated: bool,
}

impl CallTarget {
    fn new(callee: Option<TypeId>) -> Self {
        Self {
            signature: Signature {
                overloads: Vec::new(),
                implementation: callee,
                function: None,
            },
            receivers: Vec::new(),
            member: None,
            instance: None,
            isolated: false,
        }
    }

    /// A dynamic callee, passed `leading` first
    fn dynamic(leading: &[(TypeId, Span)]) -> Self {
        Self {
            receivers: leading.to_vec(),
            ..Self::new(None)
        }
    }

    /// The instance it gives, if it's a constructor with unchecked arguments
    pub(super) fn instance(&self) -> Option<TypeId> {
        self.instance
    }

    /// What the call gives, from what calling its signature gave
    pub(super) fn gives(&self, given: TypeId, bottom: TypeId) -> TypeId {
        match self.instance {
            Some(instance) if given != bottom => instance,
            _ => given,
        }
    }
}

/// A single member access site on a concrete (non-union) receiver, or on one
/// alternative of a union `within`
#[derive(Clone, Copy)]
struct Access {
    receiver: (TypeId, Span),
    within: Option<TypeId>,
    member: Member,
    span: Span,
}

/// What reading a resolved member produces before a read vs. call distinguishes
/// bound methods from call targets
enum Read {
    /// A field value, or what a getter or `(get)` returned
    Value(TypeId),
    /// A method, with whether it is bound to the receiver
    Method(Signature, bool),
    /// Dynamic, missing, property without getter, or refused fallback (already
    /// reported)
    Dynamic,
}

/// A receiver's member, as a use sees it
enum Resolved {
    /// Nothing to check: the receiver is dynamic, or the lookup can't decide
    Dynamic,
    Missing,
    Field(TypeId),
    /// A method, and whether a call through the receiver passes it: an instance's
    /// instance method, or a class object's class method
    Method(Signature, bool),
    /// A property's accessors, and whether a call to them passes the receiver:
    /// unless they're already bound to it
    Property {
        getter: Option<Signature>,
        setter: Option<Signature>,
        passed: bool,
    },
    /// No member, but the instance's class has these for any ordinary name
    Fallback {
        get: Option<Signature>,
        set: Option<Signature>,
    },
}

impl Flow<'_, '_> {
    /// How calling `callee` reaches a signature: a function, or an overloaded
    /// one, directly, and a class object through its class-level `(call)` if it
    /// has one, and otherwise instantiation, which runs `(init)` and gives the
    /// instance. Any other callee is sent its `(call)` special method. An unknown
    /// or undecided callee is dynamic; a known one without `(call)` is reported
    /// at `span`.
    pub(super) fn call_target(&mut self, callee: (TypeId, Span), span: Span) -> CallTarget {
        let (ty, _) = callee;
        if self.callable(ty) || ty == self.db.bottom() {
            return CallTarget::new(Some(ty));
        }
        if let Some(object) = self.class_of(ty) {
            match self
                .solver(&Gas::default())
                .constructor(object.class, object.exact)
            {
                Constructor::Call => {}
                // A `Type[C]` may hold a subclass's object, whose `(init)` needn't
                // conform, so only its class-level `(call)` is called
                Constructor::Init(_) if !object.exact => {
                    self.missing(ty, None, self.special("call"), span, Vec::new(), true);
                    return CallTarget::new(None);
                }
                Constructor::Init(_) if self.is_abstract(object.class) => {
                    return self.abstract_target(object.class, object.instance, span);
                }
                Constructor::Init(signature) => {
                    let signature = signature.map(|signature| self.construction_at(ty, signature));
                    return self.init_target(signature, object.instance, span);
                }
                Constructor::Dynamic => return CallTarget::new(None),
            }
        }
        let member = self.special("call");
        match self.resolve(ty, member, span, false) {
            Resolved::Method(signature, bound) => CallTarget {
                signature,
                receivers: if bound { vec![callee] } else { Vec::new() },
                member: Some(member),
                instance: None,
                isolated: false,
            },
            Resolved::Missing => {
                self.missing(ty, None, member, span, Vec::new(), true);
                CallTarget::new(None)
            }
            Resolved::Dynamic => CallTarget::new(None),
            _ => {
                self.gap(span, "a `(call)` that isn't a method");
                CallTarget::new(None)
            }
        }
    }

    /// A construction's signatures, quantified over its class's binders, applied
    /// to the arguments a class object's type gives the class: `Meta[Box[Int]]`
    /// constructs a `Box[Int]`. An erased object is every application's, so its
    /// signatures stay quantified.
    fn construction_at(&self, object: TypeId, signature: Signature) -> Signature {
        let Some((_, args)) = self.db.meta_of(object) else {
            return signature;
        };
        let Some(args) = args
            .iter()
            .map(|arg| match *arg {
                Argument::Positional(ty) if !self.db.is_star(ty) => Some(ty),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
        else {
            return signature;
        };
        if args.is_empty() {
            return signature;
        }
        let apply = |ty| self.db.substitute(self.db.split(ty, args.len()), &args);
        Signature {
            overloads: signature.overloads.into_iter().map(apply).collect(),
            implementation: signature.implementation.map(apply),
            ..signature
        }
    }

    /// How instantiating a class reaches a signature: through its `(init)`'s, or
    /// with unchecked arguments when it doesn't reify and a concrete `instance`
    /// type is known
    fn init_target(
        &mut self,
        signature: Option<Signature>,
        instance: Option<TypeId>,
        span: Span,
    ) -> CallTarget {
        match signature {
            Some(signature) if signature.callee(self.db).is_some() => CallTarget {
                signature,
                member: Some(self.special("init")),
                ..CallTarget::new(None)
            },
            _ => match instance {
                Some(instance) => CallTarget {
                    instance: Some(instance),
                    ..CallTarget::new(None)
                },
                None => {
                    self.gap(span, "a constructor the checker can't type");
                    CallTarget::new(None)
                }
            },
        }
    }

    fn is_abstract(&self, class: DeclId) -> bool {
        self.db.declaration(class).source.is_abstract
    }

    /// Report instantiating an abstract class. Its arguments aren't checked, and the
    /// result is still `instance` when a concrete instance type is known.
    fn abstract_target(
        &mut self,
        class: DeclId,
        instance: Option<TypeId>,
        span: Span,
    ) -> CallTarget {
        self.step.failures += 1;
        if self.observing() {
            let class = self.shown(self.db.intern(Type::Decl(class)));
            self.problem(Problem::Abstract { span, class });
        }
        CallTarget {
            instance,
            ..CallTarget::new(None)
        }
    }

    /// Whether the running block is inside `class`'s body
    fn within(&self, class: DeclId) -> bool {
        let mut func = self.step.current;
        while let Some(id) = func {
            let data = self.ir.func(id);
            if let Some(decl) = data.kind.scope() {
                let mut at = Some(decl);
                while let Some(decl) = at {
                    if decl == class {
                        return true;
                    }
                    at = self.tables.decl(decl).outer.map(|(outer, _)| outer);
                }
            }
            func = data.parent;
        }
        false
    }

    /// A special member's key
    fn special(&self, name: &str) -> Member {
        Member {
            key: MemberKey {
                name: self.db.intern_symbol(name),
                special: true,
                private: false,
            },
            class: None,
        }
    }

    /// Look up a receiver's member. What the lookup can't decide is recorded at
    /// `span` as an unresolved check. A use written in source `logs` the
    /// member it reaches.
    fn resolve(&mut self, receiver: TypeId, member: Member, span: Span, logs: bool) -> Resolved {
        if matches!(self.db.ty(receiver), Type::Unknown(_)) {
            return Resolved::Dynamic;
        }
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let term = solver.closed(receiver);
        let lookup = solver.reach_member(term, member.class, member.key);
        let lookup = match lookup {
            Ok(lookup) => lookup,
            Err(issue) => {
                if let Issue::Residual(residual) = issue {
                    self.turns_on(span, (receiver, span));
                    self.undecided(span, residual);
                }
                return Resolved::Dynamic;
            }
        };
        // A member whose type or signatures don't all reify is dynamic, and a gap
        let unreified = Cell::new(false);
        let signature = |signatures: &Signatures| {
            solver.reified(signatures).unwrap_or_else(|| {
                unreified.set(true);
                Signature::default()
            })
        };
        let method = |kind: &FoundKind| match kind {
            FoundKind::Method(signatures) => signature(signatures),
            _ => {
                unreified.set(true);
                Signature::default()
            }
        };
        let signatures =
            |signatures: Option<Signatures>| signatures.map(|signatures| signature(&signatures));
        let reached = match &lookup {
            Lookup::Found(found) if logs => Some(found.class),
            _ => None,
        };
        let resolved = match lookup {
            Lookup::Found(found) => match found.kind {
                FoundKind::Field(ty) => solver.reify(ty).map_or_else(
                    |_| {
                        unreified.set(true);
                        Resolved::Dynamic
                    },
                    Resolved::Field,
                ),
                ref kind @ FoundKind::Method(_) => {
                    // `impl` reaches an instance method unbound
                    let implementation = self.implementation_of(receiver).is_some();
                    let bound = !found.bound
                        && match found.scope {
                            Scope::Instance => !implementation,
                            Scope::Class => true,
                            Scope::Static => false,
                        };
                    Resolved::Method(method(kind), bound)
                }
                FoundKind::Property { getter, setter } => {
                    for accessor in [&getter, &setter].into_iter().flatten() {
                        if let Some(function) = accessor.function {
                            self.placeholder(function);
                        }
                    }
                    Resolved::Property {
                        getter: signatures(getter),
                        setter: signatures(setter),
                        // A static property's accessors take no receiver
                        passed: !found.bound && found.scope != Scope::Static,
                    }
                }
                FoundKind::Unknown(decl) => {
                    self.placeholder(decl);
                    Resolved::Dynamic
                }
            },
            Lookup::Fallback { get, set } => Resolved::Fallback {
                get: get.map(|found| method(&found.kind)),
                set: set.map(|found| method(&found.kind)),
            },
            Lookup::Missing => Resolved::Missing,
            Lookup::Dynamic => Resolved::Dynamic,
        };
        if unreified.get() {
            self.gap(span, "a member the checker can't type");
        }
        if let Some(class) = reached {
            let mut seen = Seen::ty(self.db.intern(Type::Decl(class)));
            seen.detail = Detail::Member(member.key);
            self.log(span, Role::Member, seen);
        }
        resolved
    }

    /// A union receiver's alternatives, each of which a member use is made of,
    /// with a transparent declaration among them exposed and a projection
    /// widened toward its bound (see [`Solver::member_alternatives`]). One that
    /// can't be widened is undecided, recorded at `span`. `None` if the receiver
    /// isn't a union.
    ///
    /// [`Solver::member_alternatives`]: crate::typeck::solver::Solver::member_alternatives
    fn alternatives(&mut self, receiver: TypeId, span: Span) -> Option<Vec<Option<TypeId>>> {
        let alternatives = self.solver(&Gas::default()).member_alternatives(receiver)?;
        if alternatives.contains(&None) {
            self.turns_on(span, (receiver, span));
            self.undecided(
                span,
                Residual::Unsupported("a projection in a union receiver"),
            );
        }
        Some(alternatives)
    }

    /// Whether a receiver certainly lacks a special member, as a value with no
    /// `(unpack)` does. Reports nothing; a dynamic receiver doesn't lack it.
    pub(super) fn lacks_special(&mut self, receiver: TypeId, name: &str, span: Span) -> bool {
        let member = self.special(name);
        matches!(
            self.resolve(receiver, member, span, false),
            Resolved::Missing
        )
    }

    /// Report a missing member, of an alternative of the union `within` if given,
    /// with the reasons a fallback refused its name. The alternatives a use finds
    /// without it are reported together. Without `(spread)` or `(unpack)`, the
    /// value isn't spreadable or unpackable. A use not written in source, so that
    /// it doesn't `logs`, converts a part of an unquoted word with `(verbatim)`.
    fn missing(
        &mut self,
        receiver: TypeId,
        within: Option<TypeId>,
        member: Member,
        span: Span,
        reasons: Vec<String>,
        logs: bool,
    ) {
        self.step.failures += 1;
        if !self.observing() {
            return;
        }
        let misfit = match member.key {
            key if key == self.special("spread").key => Some(Misfit::Spreadable),
            key if key == self.special("unpack").key => Some(Misfit::Unpackable),
            key if !logs && key == self.special("verbatim").key => Some(Misfit::Verbatim),
            _ => None,
        };
        if let Some(misfit) = misfit {
            let problem = Problem::Misfit {
                span,
                found: self.subject(within.unwrap_or(receiver)),
                misfit,
            };
            self.problem(problem);
            return;
        }
        let receiver = self.subject(receiver);
        let within = within.map(|union| self.subject(union));
        let name = self.member_name(member);
        self.missing_problem(Problem::MissingMember {
            span,
            receivers: vec![receiver],
            within,
            name,
            reasons,
        });
    }

    fn misuse(&mut self, member: Member, span: Span, misuse: MemberUse) {
        self.step.failures += 1;
        if !self.observing() {
            return;
        }
        let name = self.member_name(member);
        self.problem(Problem::MemberUse { span, name, misuse });
    }

    pub(super) fn member_name(&self, member: Member) -> String {
        let name = self.db.symbol(member.key.name);
        match member.key.special {
            true => format!("({name})"),
            false => name.to_owned(),
        }
    }

    /// A member's name, as the `(get)` and `(set)` fallbacks are passed it
    fn name_literal(&self, member: Member) -> TypeId {
        self.db.intern(Type::Literal(Literal::Sym(member.key.name)))
    }

    /// Why a `(get)` fallback, or with `set` a `(set)` one, refuses a member's
    /// name, as notes: what calling it with the name reports, on a copy of the
    /// state, in either pass. A `(set)` is passed the dynamic type as its value,
    /// so only the name is judged. Empty if it takes the name.
    fn refusals(
        &mut self,
        at: At,
        state: &State,
        signature: &Signature,
        access: Access,
        set: bool,
    ) -> Vec<String> {
        let accessor = self.special(if set { "set" } else { "get" });
        let mut leading = vec![
            access.receiver,
            (self.name_literal(access.member), access.span),
        ];
        if set {
            leading.push((self.db.unknown(), access.span));
        }
        let call = Call {
            callee: Some(accessor),
            ..Call::empty(access.span)
        };
        let (_, probed) = self.probe_results(true, |flow| {
            let mut operands = VecDeque::new();
            let mut state = state.clone();
            flow.eval_ctx(at, &mut state, &mut operands)
                .call_signature(signature, &leading, call);
        });
        let probed = probed.unwrap_or_default();
        let accessor = self.member_name(accessor);
        probed
            .problems
            .iter()
            .flat_map(|problem| {
                let mut message = String::new();
                problem.message(&mut message).expect("writing to a string");
                let notes = problem.notes().into_iter().map(|(_, note)| note);
                iter::once(format!("`{accessor}`: {message}")).chain(notes)
            })
            .collect()
    }

    /// `x.(get)` or `x.(set)` read without a call: a function of the name it's
    /// called with that reads or writes the member it names, as a call of them
    /// does (see [`Self::computed_access`]), never the class's own `(get)` or
    /// `(set)`. Through `impl`, it takes the instance first.
    fn accessor(&mut self, receiver: TypeId, set: bool, span: Span) -> TypeId {
        if receiver == self.db.bottom() || matches!(self.db.ty(receiver), Type::Unknown(_)) {
            return receiver;
        }
        let (instance, unbound) = match self.unbound_instance(receiver) {
            Some(Some(instance)) => (instance, true),
            Some(None) => {
                return self.gap(
                    span,
                    "a generic class object's `(get)` or `(set)` read without a call",
                );
            }
            None => (receiver, false),
        };
        let Some(sym) = self.db.intrinsic(Intrinsic::Sym) else {
            return self.db.unknown();
        };
        // `@[K @ Sym] (K) -> IndexItem[Fields[T], K]`, or
        // `@[K @ Sym] (K, AssignItem[MutFields[T], K]) -> nil`
        let key = self.db.intern(Type::Bound {
            reference: BoundRef::new(0, 0),
            kind: Kind::Type,
        });
        let access = match set {
            false => FieldAccess::Read,
            true => FieldAccess::Write,
        };
        let fields = self.db.intern(Type::Fields {
            target: instance,
            access,
        });
        let item = match set {
            false => UnionMember::IndexItem(fields, key),
            true => UnionMember::AssignItem(fields, key),
        };
        let item = self.db.intern(Type::Union(vec![item].into()));
        let params = unbound
            .then_some(instance)
            .into_iter()
            .chain([key])
            .chain(set.then_some(item))
            .map(|ty| SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Positional(ty),
            })
            .collect();
        let body = self.db.intern(Type::Function(Function {
            params: self.db.intern(Type::Schema(params)),
            result: if set { self.nil() } else { item },
            input: None,
            output: None,
            diverges: false,
        }));
        self.db.intern(Type::Quantified {
            binders: vec![Binder {
                kind: Kind::Type,
                binding: Binding::Positional,
                bound: Some(sym),
                default: None,
                variance: Variance::Invariant,
                carried: Carried::None,
            }]
            .into(),
            body,
        })
    }

    /// The instance `impl` takes first when calling `(get)` or `(set)`, if
    /// `receiver` is one: `Some(None)` for `impl` of a generic class's object,
    /// whose instances aren't a single type
    fn unbound_instance(&self, receiver: TypeId) -> Option<Option<TypeId>> {
        let instance = self.implementation_of(receiver)?;
        let erased = match self.db.ty(instance) {
            Type::Apply { args, .. } => args
                .iter()
                .any(|arg| matches!(arg, Argument::Positional(ty) if self.db.is_star(*ty))),
            _ => false,
        };
        Some((!erased).then_some(instance))
    }

    /// The members a name of type `named` names: one for a symbol literal, and
    /// one for each alternative of a union of them. `None` for any other name.
    fn named_members(&self, named: TypeId) -> Option<Vec<Member>> {
        let symbol = |ty: TypeId| match self.db.literal(ty) {
            Some(&Literal::Sym(name)) => Some(name),
            _ => None,
        };
        let names = match symbol(named) {
            Some(name) => vec![name],
            None => {
                let alternatives = self.solver(&Gas::default()).closed_alternatives(named)?;
                alternatives
                    .into_iter()
                    .map(|alternative| alternative.and_then(symbol))
                    .collect::<Option<Vec<_>>>()?
            }
        };
        let member = |name| Member {
            key: MemberKey {
                name,
                special: false,
                private: false,
            },
            class: None,
        };
        Some(names.into_iter().map(member).collect())
    }

    /// The type of `nil`
    fn nil(&self) -> TypeId {
        self.db.intern(Type::Literal(Literal::Nil))
    }

    /// The type of the item a `for` takes, as the runtime gets it: the `(next)` of
    /// its iteratee's `(iter)`, or without an iteratee, of the function's ambient
    /// input. A function that doesn't declare its input reads it dynamically, and
    /// in a sound body as `Value`.
    pub(super) fn next(
        &mut self,
        at: At,
        state: &mut State,
        iteratee: Option<TypeId>,
        span: Span,
    ) -> TypeId {
        let iterator = match iteratee {
            Some(iteratee) => self.send_special(at, state, iteratee, "iter", span),
            None => match self.channels(at).0 {
                Some(input) => input,
                None if self.settings().sound_bodies() => return self.db.top(),
                None => return self.db.unknown(),
            },
        };
        self.send_special(at, state, iterator, "next", span)
    }

    /// Call a receiver's special member with no arguments
    pub(super) fn send_special(
        &mut self,
        at: At,
        state: &mut State,
        receiver: TypeId,
        name: &str,
        span: Span,
    ) -> TypeId {
        let call = Call::empty(span);
        let member = self.special(name);
        let mut operands = VecDeque::new();
        self.eval_ctx(at, state, &mut operands)
            .send((receiver, span), member, &[], call)
    }

    /// Call a special member of each of a union's alternatives with no arguments,
    /// giving each alternative with what it gives, in the order [`Self::expand`]
    /// finds them. `None` unless the receiver has at least two alternatives, none
    /// a projection.
    pub(super) fn send_special_each(
        &mut self,
        at: At,
        state: &mut State,
        receiver: TypeId,
        name: &str,
        span: Span,
    ) -> Option<Vec<(TypeId, TypeId)>> {
        let mut alternatives = Vec::new();
        if !self.expand(receiver, &mut alternatives)
            || alternatives.len() < 2
            || alternatives.contains(&None)
        {
            return None;
        }
        let call = Call::empty(span);
        let member = self.special(name);
        let given =
            self.each_alternative(alternatives.into_iter().flatten(), |flow, alternative| {
                let mut operands = VecDeque::new();
                let mut eval = flow.eval_ctx(at, state, &mut operands);
                let access = Access {
                    receiver: (alternative, span),
                    within: Some(receiver),
                    member,
                    span,
                };
                let targets = eval.reached(access, &[], false);
                let given = eval.call_targets(targets, call);
                (alternative, given)
            });
        Some(given)
    }

    /// Whether `ty` lacks an operator: each alternative, if it's a union
    fn lacks(&mut self, ty: TypeId, member: Member, span: Span) -> bool {
        match self.alternatives(ty, span) {
            Some(alternatives) => alternatives.into_iter().all(|alternative| {
                alternative.is_some_and(|ty| {
                    matches!(self.resolve(ty, member, span, false), Resolved::Missing)
                })
            }),
            None => matches!(self.resolve(ty, member, span, false), Resolved::Missing),
        }
    }
}

impl Eval<'_, '_, '_> {
    /// A call of `impl(Type).(call)`, which instantiates the class object it's
    /// passed first, with the rest of its arguments, whatever `(call)` the class
    /// has. It needs the class's own object, since a subclass's `(init)` needn't
    /// conform, and may bypass a class's `(call)` only inside the class.
    fn construct_with(&mut self, first: &Expr, call: Call<'_>) -> TypeId {
        let object = self.eval(first);
        let call = Call {
            args: &call.args[1..],
            ..call
        };
        let (bottom, unknown) = (self.flow.db.bottom(), self.flow.db.unknown());
        if object == bottom || matches!(self.flow.db.ty(object), Type::Unknown(_)) {
            let callee = if object == bottom { bottom } else { unknown };
            return self.call_with(callee, &[], call);
        }
        let target = match self.flow.class_of(object) {
            Some(obj) if obj.exact => {
                if matches!(
                    self.flow
                        .solver(&Gas::default())
                        .constructor(obj.class, true),
                    Constructor::Call
                ) && !self.flow.within(obj.class)
                    && self.flow.observing()
                {
                    let class = self.flow.shown(self.flow.db.intern(Type::Decl(obj.class)));
                    self.flow.problem(Problem::BypassedFactory {
                        span: first.span,
                        class,
                    });
                }
                match self
                    .flow
                    .solver(&Gas::default())
                    .default_construction(obj.class)
                {
                    _ if self.flow.is_abstract(obj.class) => {
                        self.flow
                            .abstract_target(obj.class, obj.instance, first.span)
                    }
                    Some(signature) => {
                        let signature =
                            signature.map(|signature| self.flow.construction_at(object, signature));
                        self.flow.init_target(signature, obj.instance, first.span)
                    }
                    None => CallTarget::new(None),
                }
            }
            // Only a class's own object constructs: a `Type[C]` may hold a
            // subclass's, whose `(init)` needn't conform
            _ => {
                let meta = self.flow.db.intrinsic(Intrinsic::Meta).map(|base| {
                    self.flow.db.intern(Type::Apply {
                        base,
                        args: vec![Argument::Positional(unknown)].into(),
                        kind: Kind::Type,
                    })
                });
                self.flow.fits(
                    self.at,
                    &[(object, first.span)],
                    meta,
                    Misfit::Class,
                    unknown,
                );
                CallTarget::new(None)
            }
        };
        self.call_targets(vec![target], call)
    }

    /// A call through a method's signatures, passing `receivers` first
    pub(super) fn call_signature(
        &mut self,
        signature: &Signature,
        receivers: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let callee = signature
            .callee(self.flow.db)
            .unwrap_or(self.flow.db.unknown());
        self.call_with(callee, receivers, call)
    }

    /// Reading a member: a field's value, a getter's or `(get)`'s result, or a
    /// method bound to the receiver
    pub(super) fn get(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        let ExprKind::Get { object, member } = &expr.kind else {
            unreachable!("a member read")
        };
        let receiver = self.eval(object);
        if member.class.is_none() {
            for (name, set) in [("get", false), ("set", true)] {
                if member.key == self.flow.special(name).key {
                    return self.flow.accessor(receiver, set, expr.span);
                }
            }
        }
        let call = Call {
            expected,
            ..Call::empty(expr.span)
        };
        self.read_member((receiver, object.span), *member, call)
    }

    /// Reading a member of a receiver already evaluated, as [`Self::get`] does,
    /// with `call` reaching a getter or `(get)`
    fn read_member(&mut self, receiver: (TypeId, Span), member: Member, call: Call<'_>) -> TypeId {
        let (receiver, object) = receiver;
        if receiver == self.flow.db.bottom() {
            return receiver;
        }
        let span = call.span;
        let Some(alternatives) = self.flow.alternatives(receiver, span) else {
            let access = Access {
                receiver: (receiver, object),
                within: None,
                member,
                span,
            };
            return self.got(access, call);
        };
        self.join_alternatives(alternatives, |eval, alternative| match alternative {
            Some(ty) => {
                let access = Access {
                    receiver: (ty, object),
                    within: Some(receiver),
                    member,
                    span,
                };
                eval.got(access, call)
            }
            None => eval.flow.db.unknown(),
        })
    }

    /// Resolve and read a member of a concrete receiver (or an alternative of
    /// `access.within`), handling fields, getters, `(get)` fallbacks, and
    /// missing/misused members uniformly for both member reads (`got`) and
    /// calls through members (`reached`).
    fn read_resolved(&mut self, access: Access, call: Call<'_>, logs: bool) -> Read {
        let Access {
            receiver,
            within,
            member,
            span,
        } = access;
        match self.flow.resolve(receiver.0, member, span, logs) {
            Resolved::Dynamic => Read::Dynamic,
            Resolved::Missing | Resolved::Fallback { get: None, .. } => {
                self.flow
                    .missing(receiver.0, within, member, span, Vec::new(), logs);
                Read::Dynamic
            }
            Resolved::Field(ty) => Read::Value(ty),
            Resolved::Method(signature, bound) => Read::Method(signature, bound),
            Resolved::Property {
                getter: Some(getter),
                passed,
                ..
            } => {
                let leading = if passed { &[receiver][..] } else { &[] };
                let call = Call {
                    callee: Some(member),
                    isolated: true,
                    ..call
                };
                Read::Value(self.call_signature(&getter, leading, call))
            }
            Resolved::Property { getter: None, .. } => {
                self.flow.misuse(member, span, MemberUse::Read);
                Read::Dynamic
            }
            Resolved::Fallback { get: Some(get), .. } => {
                let reasons = self.flow.refusals(self.at, self.state, &get, access, false);
                if !reasons.is_empty() {
                    self.flow
                        .missing(receiver.0, within, member, span, reasons, logs);
                    return Read::Dynamic;
                }
                let name = (self.flow.name_literal(member), span);
                let call = Call {
                    callee: Some(self.flow.special("get")),
                    ..call
                };
                Read::Value(self.call_signature(&get, &[receiver, name], call))
            }
        }
    }

    /// Reading a member of a receiver that isn't a union, or of an alternative of
    /// the union `access.within`
    fn got(&mut self, access: Access, call: Call<'_>) -> TypeId {
        let unknown = self.flow.db.unknown();
        match self.read_resolved(access, call, true) {
            Read::Dynamic => unknown,
            Read::Value(ty) => ty,
            Read::Method(signature, bound) => match (signature.single(), bound) {
                // A method that didn't reify is already a gap
                (None, _) if signature.callee(self.flow.db).is_none() => unknown,
                (None, true) => match signature.bound_callee(self.flow.db) {
                    Some(bound) => bound,
                    None => self
                        .flow
                        .gap(access.span, "a method bound to a receiver it's generic in"),
                },
                (None, false) => signature.callee(self.flow.db).unwrap_or(unknown),
                (Some(signature), true) => match bound_method(self.flow.db, signature) {
                    Some(bound) => bound,
                    None => self
                        .flow
                        .gap(access.span, "a method bound to a receiver it's generic in"),
                },
                (Some(signature), false) => signature,
            },
        }
    }

    /// A method call: the member got from the receiver, called with the call's
    /// arguments. A method is passed the receiver first. A call of `(get)` or
    /// `(set)` is field access by name instead (see [`Self::computed_access`]).
    pub(super) fn invoke(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        let ExprKind::Invoke {
            receiver: object,
            member,
            args,
        } = &expr.kind
        else {
            unreachable!("a method call")
        };
        let receiver = self.eval(object);
        let call = Call {
            expected,
            logs: !expr.synthetic,
            ..Call::with_args(args, expr.span)
        };
        // `C.(call) ...` calls the class object, as `C ...` does, so it's typed
        // by the class's `(call)` or `(init)`, not `Type`'s placeholder
        if member.key == self.flow.special("call").key
            && member.class.is_none()
            && self.flow.class_of(receiver).is_some()
        {
            return self.call_value((receiver, object.span), &[], call);
        }
        // `impl(Type).(call) cls ...` constructs through `cls` as its default does
        if member.key == self.flow.special("call").key
            && let Some(instance) = self.flow.implementation_of(receiver)
            && let Some(class) = self.flow.class_of_instance(instance)
            && self.flow.db.intrinsic(Intrinsic::Type)
                == Some(self.flow.db.intern(Type::Decl(class)))
            && let [Item::Pos(first), ..] = &args[..]
        {
            return self.construct_with(first, call);
        }
        if member.class.is_none() {
            for (name, set) in [("get", false), ("set", true)] {
                if member.key == self.flow.special(name).key {
                    let receiver = (receiver, object.span);
                    return self.computed_access(receiver, set, call);
                }
            }
        }
        self.send((receiver, object.span), *member, &[], call)
    }

    /// A call of `(get)` or `(set)`, which the runtime makes as field access by
    /// name: `x.(get) name` reads `x.name`, and `x.(set) name value` writes it,
    /// so a class's own `(get)` and `(set)` are reached only as the fallback for a
    /// name without a member. Through `impl`, `impl(C).(get) x name` takes the
    /// instance first, which must be one of `C`'s. A name that's a symbol literal,
    /// or a union of them, is the member or members it names; any other symbol is
    /// dynamic. A call of another shape is checked as a call of [`Flow::accessor`].
    fn computed_access(&mut self, receiver: (TypeId, Span), set: bool, call: Call<'_>) -> TypeId {
        let (bottom, unknown) = (self.flow.db.bottom(), self.flow.db.unknown());
        if receiver.0 == bottom || matches!(self.flow.db.ty(receiver.0), Type::Unknown(_)) {
            return self.call_with(receiver.0, &[], call);
        }
        let unbound = self.flow.unbound_instance(receiver.0);
        let arity = usize::from(unbound.is_some()) + 1 + usize::from(set);
        // A call of another shape is checked against the accessor read without
        // a call, which reports what it doesn't take or lacks
        if call.args.len() != arity || !call.args.iter().all(|item| matches!(item, Item::Pos(_))) {
            let accessor = self.flow.accessor(receiver.0, set, call.span);
            return self.call_with(accessor, &[], call);
        }
        let (receiver, rest) = match unbound {
            Some(instance) => {
                let first = call.args[0].pos();
                let object = self.eval(first);
                // The class's members are looked up, as the runtime does
                let object = match instance {
                    Some(instance) if object != bottom => {
                        self.flow.store(self.at, object, instance, first.span);
                        instance
                    }
                    _ => object,
                };
                ((object, first.span), &call.args[1..])
            }
            None => (receiver, call.args),
        };
        let name = rest[0].pos();
        let named = self.eval(name);
        if receiver.0 == bottom || named == bottom {
            return bottom;
        }
        let Some(members) = self.flow.named_members(named) else {
            if let Some(sym) = self.flow.db.intrinsic(Intrinsic::Sym) {
                self.flow.store(self.at, named, sym, name.span);
            }
            if !set {
                return unknown;
            }
            let value = self.eval(rest[1].pos());
            return if value == bottom {
                bottom
            } else {
                self.flow.nil()
            };
        };
        let span = call.span;
        if !set {
            let got = Call { args: &[], ..call };
            let given: Vec<TypeId> = members
                .into_iter()
                .map(|member| self.read_member(receiver, member, got))
                .collect();
            return self.flow.lub_all(given);
        }
        let value = &rest[1];
        if let [member] = members[..] {
            self.write_member(receiver, member, value, span);
        } else {
            // The value is written to each member, so none of them sets its
            // expectation
            let value = value.pos();
            let written = (self.eval(value), value.span);
            if written.0 == bottom {
                return bottom;
            }
            let (within, alternatives) = match self.flow.alternatives(receiver.0, span) {
                Some(alternatives) => (Some(receiver.0), alternatives),
                None => (None, vec![Some(receiver.0)]),
            };
            for member in members {
                let alternatives = alternatives.iter().flatten().copied();
                self.each_alternative(alternatives, |eval, ty| {
                    let resolved = eval.flow.resolve(ty, member, span, true);
                    let access = Access {
                        receiver: (ty, receiver.1),
                        within,
                        member,
                        span,
                    };
                    eval.written(access, resolved, written);
                });
            }
        }
        self.flow.nil()
    }

    /// Call a receiver's member with `leading` arguments, already evaluated, and
    /// then `call`'s own
    fn send(
        &mut self,
        receiver: (TypeId, Span),
        member: Member,
        leading: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let bottom = self.flow.db.bottom();
        if receiver.0 == bottom {
            return self.call_with(bottom, leading, call);
        }
        let targets = self.member_targets(receiver, member, leading, call.span, call.logs);
        self.call_targets(targets, call)
    }

    /// The targets a call through a receiver's member reaches, passing `leading`
    /// before the call's own arguments: one for each alternative of a union, or of
    /// a member's value that is one. A getter or `(get)` is called here, with no
    /// arguments, for the value it gives. A use written in source `logs` the
    /// members it reaches.
    fn member_targets(
        &mut self,
        receiver: (TypeId, Span),
        member: Member,
        leading: &[(TypeId, Span)],
        span: Span,
        logs: bool,
    ) -> Vec<CallTarget> {
        let Some(alternatives) = self.flow.alternatives(receiver.0, span) else {
            let access = Access {
                receiver,
                within: None,
                member,
                span,
            };
            return self.reached(access, leading, logs);
        };
        let targets = self.each_alternative(alternatives, |eval, alternative| match alternative {
            Some(ty) => {
                let access = Access {
                    receiver: (ty, receiver.1),
                    within: Some(receiver.0),
                    member,
                    span,
                };
                eval.reached(access, leading, logs)
            }
            None => vec![CallTarget::dynamic(leading)],
        });
        targets.into_iter().flatten().collect()
    }

    /// [`Self::member_targets`] for a receiver that isn't a union, or an
    /// alternative of the union `access.within`
    fn reached(
        &mut self,
        access: Access,
        leading: &[(TypeId, Span)],
        logs: bool,
    ) -> Vec<CallTarget> {
        match self.read_resolved(access, Call::empty(access.span), logs) {
            Read::Dynamic => vec![CallTarget::dynamic(leading)],
            Read::Value(ty) => {
                self.flow
                    .value_targets((ty, access.receiver.1), leading, access.span)
            }
            Read::Method(signature, bound) => {
                let receivers = match bound {
                    true => [access.receiver].iter().chain(leading).copied().collect(),
                    false => leading.to_vec(),
                };
                vec![CallTarget {
                    signature,
                    receivers,
                    member: Some(access.member),
                    instance: None,
                    isolated: false,
                }]
            }
        }
    }

    /// Writing a member: a field's type must admit the value, and a setter or
    /// `(set)` is called with it as its argument
    pub(super) fn set(&mut self, object: &Expr, member: Member, value: &Item, span: Span) {
        let receiver = self.eval(object);
        self.write_member((receiver, object.span), member, value, span);
    }

    /// Writing a member of a receiver already evaluated, as [`Self::set`] does
    fn write_member(&mut self, receiver: (TypeId, Span), member: Member, value: &Item, span: Span) {
        let (receiver, object) = receiver;
        // Each alternative's member, as a union's alternatives are written
        let (within, alternatives) = match self.flow.alternatives(receiver, span) {
            _ if receiver == self.flow.db.bottom() => (None, Vec::new()),
            Some(alternatives) => (Some(receiver), alternatives),
            None => (None, vec![Some(receiver)]),
        };
        let resolved: Vec<_> = alternatives
            .into_iter()
            .flatten()
            .map(|ty| (ty, self.flow.resolve(ty, member, span, true)))
            .collect();
        let field = |resolved: &Resolved| matches!(resolved, Resolved::Field(_));
        let accessor = |resolved: &Resolved| {
            matches!(
                resolved,
                Resolved::Property {
                    setter: Some(_),
                    ..
                } | Resolved::Fallback { set: Some(_), .. }
            )
        };
        // Without a field, the value is an argument of each setter or `(set)`
        if resolved.iter().any(|(_, resolved)| accessor(resolved))
            && !resolved.iter().any(|(_, resolved)| field(resolved))
        {
            let targets = self.each_alternative(resolved, |eval, (receiver, resolved)| {
                let access = Access {
                    receiver: (receiver, object),
                    within,
                    member,
                    span,
                };
                eval.write_target(access, resolved)
                    .unwrap_or_else(|| CallTarget::dynamic(&[]))
            });
            let call = Call::with_args(slice::from_ref(value), span);
            self.call_targets(targets, call);
            return;
        }
        // The value is expected to be what every field takes, if they agree
        let mut fields = resolved.iter().map(|(_, resolved)| match resolved {
            Resolved::Field(ty) => Some(*ty),
            _ => None,
        });
        let expected = fields
            .next()
            .flatten()
            .filter(|&ty| fields.all(|other| other == Some(ty)));
        let value = value.pos();
        let written = (
            self.expect(value, expected.map(crate::typeck::cfg::Expect::Exact)),
            value.span,
        );
        self.each_alternative(resolved, |eval, (receiver, resolved)| {
            let access = Access {
                receiver: (receiver, object),
                within,
                member,
                span,
            };
            eval.written(access, resolved, written);
        });
    }

    /// Writing `written`, already evaluated, to a resolved member of a receiver
    /// that isn't a union, or of an alternative of the union `access.within`
    fn written(&mut self, access: Access, resolved: Resolved, written: (TypeId, Span)) {
        if let Resolved::Field(ty) = resolved {
            self.flow.store(self.at, written.0, ty, written.1);
            return;
        }
        let Some(mut target) = self.write_target(access, resolved) else {
            return;
        };
        target.receivers.push(written);
        self.call_targets(vec![target], Call::empty(access.span));
    }

    /// What writing a resolved member that isn't a field calls, passing the value
    /// after its receivers: a setter, which runs without the caller's channels, or
    /// `(set)` passed the member's name first.
    /// `None` if the member is dynamic, or can't be written, which is reported.
    fn write_target(&mut self, access: Access, resolved: Resolved) -> Option<CallTarget> {
        let Access {
            receiver,
            within,
            member,
            span,
        } = access;
        let (signature, receivers, called, isolated) = match resolved {
            Resolved::Dynamic => return None,
            Resolved::Missing | Resolved::Fallback { set: None, .. } => {
                self.flow
                    .missing(receiver.0, within, member, span, Vec::new(), true);
                return None;
            }
            Resolved::Field(_) => unreachable!("a field is stored"),
            Resolved::Method(..) => {
                self.flow.misuse(member, span, MemberUse::Method);
                return None;
            }
            Resolved::Property { setter: None, .. } => {
                self.flow.misuse(member, span, MemberUse::Write);
                return None;
            }
            Resolved::Property {
                setter: Some(setter),
                passed,
                ..
            } => {
                let receivers = if passed { vec![receiver] } else { vec![] };
                (setter, receivers, member, true)
            }
            Resolved::Fallback { set: Some(set), .. } => {
                let reasons = self.flow.refusals(self.at, self.state, &set, access, true);
                if !reasons.is_empty() {
                    self.flow
                        .missing(receiver.0, within, member, span, reasons, true);
                    return None;
                }
                let name = (self.flow.name_literal(member), span);
                (set, vec![receiver, name], self.flow.special("set"), false)
            }
        };
        Some(CallTarget {
            signature,
            receivers,
            member: Some(called),
            instance: None,
            isolated,
        })
    }

    /// Indexing: `(index)` called with the index
    pub(super) fn index(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        let ExprKind::Index { object, index } = &expr.kind else {
            unreachable!("an index")
        };
        let receiver = self.eval(object);
        let call = Call {
            expected,
            ..Call::with_args(slice::from_ref(&**index), expr.span)
        };
        let member = self.flow.special("index");
        self.send((receiver, object.span), member, &[], call)
    }

    /// Assigning at an index: `(assign)` called with `args`, the index and the
    /// value
    pub(super) fn assign_index(&mut self, object: &Expr, args: &[Item], span: Span) {
        let receiver = self.eval(object);
        let call = Call::with_args(args, span);
        let member = self.flow.special("assign");
        self.send((receiver, object.span), member, &[], call);
    }

    /// A unary operator: `!` is a `Bool`, and the others call the operand's
    /// special method
    pub(super) fn unary(&mut self, expr: &Expr) -> TypeId {
        let ExprKind::Unary { op, operand } = &expr.kind else {
            unreachable!("a unary operator")
        };
        let operand = operand.pos();
        let value = self.eval(operand);
        if value == self.flow.db.bottom() {
            return value;
        }
        let name = match op {
            Op::Bang => return self.flow.intrinsic(Intrinsic::Bool),
            Op::Minus => "neg",
            Op::Tilde => "bnot",
            _ => return self.flow.gap(expr.span, "an operator without a rule"),
        };
        let call = Call::empty(expr.span);
        let member = self.flow.special(name);
        self.send((value, operand.span), member, &[], call)
    }

    /// A binary operator: `==` and `!=` are `Bool`s, and the comparisons require
    /// `(lt)` and are `Bool`s. The others call their special methods. As the
    /// runtime does, an operator its left operand lacks is dispatched on its right:
    /// its reflected method, such as `(radd)` for `(add)`.
    pub(super) fn binary(&mut self, expr: &Expr) -> TypeId {
        let ExprKind::Binary { op, operands: pair } = &expr.kind else {
            unreachable!("a binary operator")
        };
        let bottom = self.flow.db.bottom();
        let [left, right] = pair.each_ref().map(Item::pos);
        let lhs = self.eval(left);
        let rhs = self.eval(right);
        if lhs == bottom || rhs == bottom {
            return bottom;
        }
        let boolean = self.flow.intrinsic(Intrinsic::Bool);
        // The method, the one the right operand is dispatched to, and whether it's a
        // comparison
        let (name, reflected, compared) = match op {
            Op::EqEq => ("eq", "req", true),
            Op::BangEq => ("ne", "rne", true),
            Op::Lt | Op::LtEq | Op::Gt | Op::GtEq => ("lt", "lt", true),
            Op::Plus => ("add", "radd", false),
            Op::Minus => ("sub", "rsub", false),
            Op::Star => ("mul", "rmul", false),
            Op::Slash => ("div", "rdiv", false),
            Op::SlashSlash => ("ediv", "rediv", false),
            Op::Percent => ("mod", "rmod", false),
            Op::Amp => ("band", "rband", false),
            Op::Bar => ("bor", "rbor", false),
            Op::Caret => ("bxor", "rbxor", false),
            Op::LtLt => ("shl", "rshl", false),
            Op::GtGt => ("shr", "rshr", false),
            _ => return self.flow.gap(expr.span, "an operator without a rule"),
        };
        let call = Call::empty(expr.span);
        let (member, reflected) = (self.flow.special(name), self.flow.special(reflected));
        let (lhs, rhs) = ((lhs, left.span), (rhs, right.span));
        // Each alternative of the left operand dispatches on its own
        let (within, alternatives) = match self.flow.alternatives(lhs.0, call.span) {
            Some(alternatives) => (Some(lhs.0), alternatives),
            None => (None, vec![Some(lhs.0)]),
        };
        let targets = self.each_alternative(alternatives, |eval, alternative| {
            let Some(ty) = alternative else {
                return vec![CallTarget::dynamic(&[])];
            };
            let alternative = (ty, lhs.1);
            let span = call.span;
            let reflected_member = if matches!(
                op,
                Op::Plus | Op::Star | Op::Amp | Op::Bar | Op::Caret | Op::EqEq | Op::BangEq
            ) && eval.flow.lacks(rhs.0, reflected, span)
            {
                member
            } else {
                reflected
            };
            let reflect = eval.flow.lacks(ty, member, span)
                && !eval.flow.lacks(rhs.0, reflected_member, span);
            match reflect {
                true => eval.member_targets(rhs, reflected_member, &[alternative], span, false),
                false => {
                    let access = Access {
                        receiver: alternative,
                        within,
                        member,
                        span,
                    };
                    eval.reached(access, &[rhs], false)
                }
            }
        });
        let targets = targets.into_iter().flatten().collect();
        let result = self.call_targets(targets, call);
        match compared && result != bottom {
            true => boolean,
            false => result,
        }
    }
}
