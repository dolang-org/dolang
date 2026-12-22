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

use std::{cell::Cell, collections::VecDeque, iter, mem, slice};

use super::{
    At, Detail, Flow, Results, Role, Seen, State,
    problem::{MemberUse, Misfit, Problem},
    rule::{Call, PreparedCall},
};
use crate::{
    diag::Span,
    lex::Op,
    typeck::{
        cfg::{Expr, ExprKind, Item, Member},
        elab::Designated,
        report::Report,
        settings::Unions,
        solver::{
            Constructor, FoundKind, Gas, Issue, Lookup, Residual, Signature, Signatures,
            bound_method,
        },
        r#type::{
            Argument, Binder, Binding, BoundRef, DeclId, Element, FieldAccess, Function, Intrinsic,
            Kind, Literal, MemberKey, Multiplicity, SchemaItem, Scope, Type, TypeId, UnionMember,
            Variance,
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
        if let Some((class, exact)) = self.class_of(ty) {
            let generic = matches!(self.db.ty(ty), Type::Quantified { .. });
            return match self.solver(&Gas::default()).constructor(class, exact) {
                Constructor::Call {
                    callee: Some(signature),
                    bound,
                } if !generic => CallTarget {
                    receivers: if bound { vec![callee] } else { Vec::new() },
                    member: Some(self.special("call")),
                    ..CallTarget::new(Some(signature))
                },
                // A `Type[C]` may hold a subclass's object, whose `(init)` needn't
                // conform, so only its class-level `(call)` is called
                Constructor::Init(_) if !exact => {
                    self.missing(ty, None, self.special("call"), span, Vec::new(), true);
                    CallTarget::new(None)
                }
                Constructor::Init(_) if self.is_abstract(class) => {
                    self.abstract_target(class, generic, span)
                }
                Constructor::Init(signature) => {
                    let signature = signature.map(|signature| self.construction_at(ty, signature));
                    self.init_target(class, signature, generic, span)
                }
                _ => {
                    self.gap(span, "a constructor the checker can't type");
                    CallTarget::new(None)
                }
            };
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

    /// How instantiating `class` reaches a signature: through its `(init)`'s, or
    /// with unchecked arguments when it doesn't reify
    fn init_target(
        &mut self,
        class: DeclId,
        signature: Option<Signature>,
        generic: bool,
        span: Span,
    ) -> CallTarget {
        match signature {
            Some(signature) if signature.callee(self.db).is_some() => CallTarget {
                signature,
                member: Some(self.special("init")),
                ..CallTarget::new(None)
            },
            _ if !generic => CallTarget {
                instance: Some(self.db.intern(Type::Decl(class))),
                ..CallTarget::new(None)
            },
            _ => {
                self.gap(span, "a constructor the checker can't type");
                CallTarget::new(None)
            }
        }
    }

    fn is_abstract(&self, class: DeclId) -> bool {
        self.db.declaration(class).source.is_abstract
    }

    /// Report instantiating an abstract class. Its arguments aren't checked, and the
    /// result is still an instance.
    fn abstract_target(&mut self, class: DeclId, generic: bool, span: Span) -> CallTarget {
        self.failures += 1;
        let ty = self.db.intern(Type::Decl(class));
        if self.observing() {
            let class = self.shown(ty);
            self.problem(Problem::Abstract { span, class });
        }
        CallTarget {
            instance: (!generic).then_some(ty),
            ..CallTarget::new(None)
        }
    }

    /// A call of `impl(Type).(call)`, which instantiates the class object it's passed
    /// first, with the rest of its arguments, whatever `(call)` the class has. It
    /// needs the class's own object, since a subclass's `(init)` needn't conform,
    /// and may bypass a class's `(call)` only inside the class.
    fn construct_with(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        first: &Expr,
        call: Call<'_>,
    ) -> TypeId {
        let object = self.eval(at, state, operands, first);
        let call = Call {
            args: &call.args[1..],
            ..call
        };
        let (bottom, unknown) = (self.db.bottom(), self.db.unknown());
        if object == bottom || matches!(self.db.ty(object), Type::Unknown(_)) {
            let callee = if object == bottom { bottom } else { unknown };
            return self.call_with(at, state, operands, callee, &[], call);
        }
        let target = match self.class_of(object) {
            Some((class, true)) => {
                if matches!(
                    self.solver(&Gas::default()).constructor(class, true),
                    Constructor::Call { .. }
                ) && !self.within(class)
                    && self.observing()
                {
                    let class = self.shown(self.db.intern(Type::Decl(class)));
                    self.problem(Problem::BypassedFactory {
                        span: first.span,
                        class,
                    });
                }
                let generic = matches!(self.db.ty(object), Type::Quantified { .. });
                match self.solver(&Gas::default()).default_construction(class) {
                    _ if self.is_abstract(class) => {
                        self.abstract_target(class, generic, first.span)
                    }
                    Some(signature) => {
                        let signature =
                            signature.map(|signature| self.construction_at(object, signature));
                        self.init_target(class, signature, generic, first.span)
                    }
                    None => CallTarget::new(None),
                }
            }
            // Only a class's own object constructs: a `Type[C]` may hold a
            // subclass's, whose `(init)` needn't conform
            _ => {
                let meta = self.db.intrinsic(Intrinsic::Meta).map(|base| {
                    self.db.intern(Type::Apply {
                        base,
                        args: vec![Argument::Positional(unknown)].into(),
                        kind: Kind::Type,
                    })
                });
                self.fits(at, &[(object, first.span)], meta, Misfit::Class, unknown);
                CallTarget::new(None)
            }
        };
        self.call_targets(at, state, operands, vec![target], call)
    }

    /// Whether the running block is inside `class`'s body
    fn within(&self, class: DeclId) -> bool {
        let mut func = self.current;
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

    /// Make a use of each of a union's alternatives with `each`. A unit that
    /// needs every alternative to take it keeps them all. Otherwise, the
    /// alternatives whose use fails (see [`Flow::failures`]) are dropped, with
    /// what they report, unless every one fails. What a dropped alternative
    /// joined or changed of the state is kept: it only widens what's found.
    pub(super) fn each_alternative<I, T>(
        &mut self,
        items: impl IntoIterator<Item = I>,
        mut each: impl FnMut(&mut Self, I) -> T,
    ) -> Vec<T> {
        if self.settings().unions() == Unions::All {
            return items.into_iter().map(|item| each(self, item)).collect();
        }
        let before = self.failures;
        let mut tried = Vec::new();
        self.trying += 1;
        for item in items {
            let saved = self.results.as_mut().map(mem::take);
            let start = self.failures;
            let value = each(self, item);
            let failed = self.failures - start;
            let own = saved.map(|saved| {
                let results = self.results.as_mut().expect("still observing");
                mem::replace(results, saved)
            });
            tried.push((value, failed, own));
        }
        self.trying -= 1;
        let held = tried.iter().any(|&(_, failed, _)| failed == 0);
        self.failures = before;
        let mut kept = Vec::new();
        for (value, failed, own) in tried {
            if held && failed > 0 {
                continue;
            }
            self.failures += failed;
            if let Some(own) = own {
                let Results {
                    facts,
                    problems,
                    unresolved,
                    subjects,
                } = own;
                if let Some(results) = &mut self.results {
                    results.facts.extend(facts);
                    results.subjects.extend(subjects);
                }
                for problem in problems {
                    self.missing_problem(problem);
                }
                for (span, residual) in unresolved {
                    self.undecided(span, residual);
                }
            }
            kept.push(value);
        }
        kept
    }

    /// Add a union's alternatives to `alternatives`, as the solver exposes them
    /// (see [`Solver::closed_alternatives`]). Whether `ty` is a union.
    ///
    /// [`Solver::closed_alternatives`]: crate::typeck::solver::Solver::closed_alternatives
    pub(super) fn expand(&self, ty: TypeId, alternatives: &mut Vec<Option<TypeId>>) -> bool {
        let Some(found) = self.solver(&Gas::default()).closed_alternatives(ty) else {
            return false;
        };
        for alternative in found {
            if !alternatives.contains(&alternative) {
                alternatives.push(alternative);
            }
        }
        true
    }

    /// Whether a receiver certainly lacks a special member, as a value with no
    /// `(unpack)` does. Reports nothing; a dynamic receiver doesn't lack it.
    pub(super) fn lacks_special(&mut self, receiver: TypeId, name: &str, span: Span) -> bool {
        let member = self.special(name);
        matches!(
            self.resolve(receiver, member, span, false),
            Resolved::Missing | Resolved::Fallback { get: None, .. }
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
        self.failures += 1;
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
            if !(self.results.iter()).any(|results| results.problems.contains(&problem)) {
                self.problem(problem);
            }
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

    /// Report a missing member. The alternatives of a union a use finds
    /// without it are reported together, with every reason a fallback refused
    /// its name.
    fn missing_problem(&mut self, problem: Problem) {
        if let Problem::MissingMember {
            span,
            receivers: ref found,
            within: Some(ref within),
            ref name,
            reasons: ref refusals,
        } = problem
            && let Some(results) = &mut self.results
            && let Some((receivers, refused)) =
                results
                    .problems
                    .iter_mut()
                    .find_map(|problem| match problem {
                        Problem::MissingMember {
                            span: at,
                            receivers,
                            within: Some(union),
                            name: missing,
                            reasons,
                        } if (*at, &*union, &*missing) == (span, within, name) => {
                            Some((receivers, reasons))
                        }
                        _ => None,
                    })
        {
            for receiver in found {
                if let Err(at) = receivers.binary_search(receiver) {
                    receivers.insert(at, receiver.clone());
                }
            }
            for reason in refusals {
                if !refused.contains(reason) {
                    refused.push(reason.clone());
                }
            }
            return;
        }
        self.problem(problem);
    }

    fn misuse(&mut self, member: Member, span: Span, misuse: MemberUse) {
        self.failures += 1;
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
    #[expect(clippy::too_many_arguments, reason = "a fallback call's parts")]
    fn refusals(
        &mut self,
        at: At,
        state: &State,
        signature: &Signature,
        receiver: (TypeId, Span),
        member: Member,
        set: bool,
        span: Span,
    ) -> Vec<String> {
        let accessor = self.special(if set { "set" } else { "get" });
        let mut leading = vec![receiver, (self.name_literal(member), span)];
        if set {
            leading.push((self.db.unknown(), span));
        }
        let call = Call {
            args: &[],
            expected: None,
            span,
            callee: Some(accessor),
            logs: false,
            isolated: false,
        };
        let saved = self.results.replace(Results::default());
        let mut operands = VecDeque::new();
        let state = &mut state.clone();
        self.call_signature(at, state, &mut operands, signature, &leading, call);
        let probed = mem::replace(&mut self.results, saved).unwrap_or_default();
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

    /// A call through a method's signatures, passing `receivers` first
    pub(super) fn call_signature(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        signature: &Signature,
        receivers: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let callee = signature.callee(self.db).unwrap_or(self.db.unknown());
        self.call_with(at, state, operands, callee, receivers, call)
    }

    /// Reading a member: a field's value, a getter's or `(get)`'s result, or a
    /// method bound to the receiver
    pub(super) fn get(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let ExprKind::Get { object, member } = &expr.kind else {
            unreachable!("a member read")
        };
        let receiver = self.eval(at, state, operands, object);
        if member.class.is_none() {
            for (name, set) in [("get", false), ("set", true)] {
                if member.key == self.special(name).key {
                    return self.accessor(receiver, set, expr.span);
                }
            }
        }
        let call = Call {
            args: &[],
            expected,
            span: expr.span,
            callee: None,
            logs: false,
            isolated: false,
        };
        self.read_member(at, state, operands, (receiver, object.span), *member, call)
    }

    /// Reading a member of a receiver already evaluated, as [`Self::get`] does,
    /// with `call` reaching a getter or `(get)`
    fn read_member(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        member: Member,
        call: Call<'_>,
    ) -> TypeId {
        let (receiver, object) = receiver;
        if receiver == self.db.bottom() {
            return receiver;
        }
        let span = call.span;
        let Some(alternatives) = self.alternatives(receiver, span) else {
            return self.got(at, state, operands, (receiver, object), None, member, call);
        };
        // An alternative that never returns ends the path only if they all do
        let diverged = self.diverged;
        let given = self.each_alternative(alternatives, |flow, alternative| match alternative {
            Some(ty) => {
                let alternative = (ty, object);
                flow.got(
                    at,
                    state,
                    operands,
                    alternative,
                    Some(receiver),
                    member,
                    call,
                )
            }
            None => flow.db.unknown(),
        });
        let mut result = self.db.bottom();
        for given in given {
            result = self.solver(&Gas::default()).lub(result, given);
        }
        if result != self.db.bottom() {
            self.diverged = diverged;
        }
        result
    }

    /// Reading a member of a receiver that isn't a union, or of an alternative of
    /// the union `within`
    #[expect(clippy::too_many_arguments, reason = "a member read's parts")]
    fn got(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        within: Option<TypeId>,
        member: Member,
        call: Call<'_>,
    ) -> TypeId {
        let unknown = self.db.unknown();
        let span = call.span;
        let leading = [receiver];
        let receiver = receiver.0;
        match self.resolve(receiver, member, span, true) {
            Resolved::Dynamic => unknown,
            Resolved::Missing | Resolved::Fallback { get: None, .. } => {
                self.missing(receiver, within, member, span, Vec::new(), true);
                unknown
            }
            Resolved::Field(ty) => ty,
            Resolved::Method(signature, bound) => match (signature.single(), bound) {
                // A method that didn't reify is already a gap
                (None, _) if signature.callee(self.db).is_none() => unknown,
                (None, true) => match signature.bound_callee(self.db) {
                    Some(bound) => bound,
                    None => self.gap(span, "a method bound to a receiver it's generic in"),
                },
                (None, false) => signature.callee(self.db).unwrap_or(unknown),
                (Some(signature), true) => match bound_method(self.db, signature) {
                    Some(bound) => bound,
                    None => self.gap(span, "a method bound to a receiver it's generic in"),
                },
                (Some(signature), false) => signature,
            },
            Resolved::Property {
                getter: Some(getter),
                passed,
                ..
            } => {
                let leading = if passed { &leading[..] } else { &[] };
                let call = Call {
                    callee: Some(member),
                    isolated: true,
                    ..call
                };
                self.call_signature(at, state, operands, &getter, leading, call)
            }
            Resolved::Property { getter: None, .. } => {
                self.misuse(member, span, MemberUse::Read);
                unknown
            }
            Resolved::Fallback { get: Some(get), .. } => {
                let reasons = self.refusals(at, state, &get, leading[0], member, false, span);
                if !reasons.is_empty() {
                    self.missing(receiver, within, member, span, reasons, true);
                    return unknown;
                }
                let name = (self.name_literal(member), span);
                let call = Call {
                    callee: Some(self.special("get")),
                    ..call
                };
                self.call_signature(at, state, operands, &get, &[leading[0], name], call)
            }
        }
    }

    /// A method call: the member got from the receiver, called with the call's
    /// arguments. A method is passed the receiver first. A call of `(get)` or
    /// `(set)` is field access by name instead (see [`Self::computed_access`]).
    pub(super) fn invoke(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let ExprKind::Invoke {
            receiver: object,
            member,
            args,
        } = &expr.kind
        else {
            unreachable!("a method call")
        };
        let receiver = self.eval(at, state, operands, object);
        let call = Call {
            args,
            expected,
            span: expr.span,
            callee: None,
            logs: !expr.synthetic,
            isolated: false,
        };
        // `C.(call) ...` calls the class object, as `C ...` does, so it's typed
        // by the class's `(call)` or `(init)`, not `Type`'s placeholder
        if member.key == self.special("call").key
            && member.class.is_none()
            && self.class_of(receiver).is_some()
        {
            return self.call_value(at, state, operands, (receiver, object.span), &[], call);
        }
        // `impl(Type).(call) cls ...` constructs through `cls` as its default does
        if member.key == self.special("call").key
            && let Some(instance) = self.implementation_of(receiver)
            && let Some(class) = self.class_of_instance(instance)
            && self.db.intrinsic(Intrinsic::Type) == Some(self.db.intern(Type::Decl(class)))
            && let [Item::Pos(first), ..] = &args[..]
        {
            return self.construct_with(at, state, operands, first, call);
        }
        if member.class.is_none() {
            for (name, set) in [("get", false), ("set", true)] {
                if member.key == self.special(name).key {
                    let receiver = (receiver, object.span);
                    return self.computed_access(at, state, operands, receiver, set, call);
                }
            }
        }
        self.send(
            at,
            state,
            operands,
            (receiver, object.span),
            *member,
            &[],
            call,
        )
    }

    /// A call of `(get)` or `(set)`, which the runtime makes as field access by
    /// name: `x.(get) name` reads `x.name`, and `x.(set) name value` writes it,
    /// so a class's own `(get)` and `(set)` are reached only as the fallback for a
    /// name without a member. Through `impl`, `impl(C).(get) x name` takes the
    /// instance first, which must be one of `C`'s. A name that's a symbol literal,
    /// or a union of them, is the member or members it names; any other symbol is
    /// dynamic. A call of another shape is checked as a call of [`Self::accessor`].
    fn computed_access(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        set: bool,
        call: Call<'_>,
    ) -> TypeId {
        let (bottom, unknown) = (self.db.bottom(), self.db.unknown());
        if receiver.0 == bottom || matches!(self.db.ty(receiver.0), Type::Unknown(_)) {
            return self.call_with(at, state, operands, receiver.0, &[], call);
        }
        let unbound = self.unbound_instance(receiver.0);
        let arity = usize::from(unbound.is_some()) + 1 + usize::from(set);
        // A call of another shape is checked against the accessor read without
        // a call, which reports what it doesn't take or lacks
        if call.args.len() != arity || !call.args.iter().all(|item| matches!(item, Item::Pos(_))) {
            let accessor = self.accessor(receiver.0, set, call.span);
            return self.call_with(at, state, operands, accessor, &[], call);
        }
        let (receiver, rest) = match unbound {
            Some(instance) => {
                let first = call.args[0].pos();
                let object = self.eval(at, state, operands, first);
                // The class's members are looked up, as the runtime does
                let object = match instance {
                    Some(instance) if object != bottom => {
                        self.store(at, object, instance, first.span);
                        instance
                    }
                    _ => object,
                };
                ((object, first.span), &call.args[1..])
            }
            None => (receiver, call.args),
        };
        let name = rest[0].pos();
        let named = self.eval(at, state, operands, name);
        if receiver.0 == bottom || named == bottom {
            return bottom;
        }
        let Some(members) = self.named_members(named) else {
            if let Some(sym) = self.db.intrinsic(Intrinsic::Sym) {
                self.store(at, named, sym, name.span);
            }
            if !set {
                return unknown;
            }
            let value = self.eval(at, state, operands, rest[1].pos());
            return if value == bottom { bottom } else { self.nil() };
        };
        let span = call.span;
        if !set {
            let got = Call { args: &[], ..call };
            let mut result = bottom;
            for member in members {
                let given = self.read_member(at, state, operands, receiver, member, got);
                result = self.solver(&Gas::default()).lub(result, given);
            }
            return result;
        }
        let value = &rest[1];
        if let [member] = members[..] {
            self.write_member(at, state, operands, receiver, member, value, span);
        } else {
            // The value is written to each member, so none of them sets its
            // expectation
            let value = value.pos();
            let written = (self.eval(at, state, operands, value), value.span);
            if written.0 == bottom {
                return bottom;
            }
            let (within, alternatives) = match self.alternatives(receiver.0, span) {
                Some(alternatives) => (Some(receiver.0), alternatives),
                None => (None, vec![Some(receiver.0)]),
            };
            for member in members {
                let alternatives = alternatives.iter().flatten().copied();
                self.each_alternative(alternatives, |flow, ty| {
                    let resolved = flow.resolve(ty, member, span, true);
                    let alternative = (ty, receiver.1);
                    flow.written(
                        at,
                        state,
                        operands,
                        alternative,
                        within,
                        member,
                        resolved,
                        written,
                        span,
                    );
                });
            }
        }
        self.nil()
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
        }));
        self.db.intern(Type::Quantified {
            binders: vec![Binder {
                kind: Kind::Type,
                binding: Binding::Positional,
                bound: Some(sym),
                default: None,
                variance: Variance::Invariant,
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
        let call = Call {
            args: &[],
            expected: None,
            span,
            callee: None,
            logs: false,
            isolated: false,
        };
        let member = self.special(name);
        let mut operands = VecDeque::new();
        self.send(
            at,
            state,
            &mut operands,
            (receiver, span),
            member,
            &[],
            call,
        )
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
        let call = Call {
            args: &[],
            expected: None,
            span,
            callee: None,
            logs: false,
            isolated: false,
        };
        let member = self.special(name);
        let given =
            self.each_alternative(alternatives.into_iter().flatten(), |flow, alternative| {
                let mut operands = VecDeque::new();
                let targets = flow.reached(
                    at,
                    state,
                    &mut operands,
                    (alternative, span),
                    Some(receiver),
                    member,
                    &[],
                    span,
                    false,
                );
                let given = flow.call_targets(at, state, &mut operands, targets, call);
                (alternative, given)
            });
        Some(given)
    }

    /// Call a receiver's member with `leading` arguments, already evaluated, and
    /// then `call`'s own
    #[expect(clippy::too_many_arguments, reason = "a call through a member")]
    fn send(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        member: Member,
        leading: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let bottom = self.db.bottom();
        if receiver.0 == bottom {
            return self.call_with(at, state, operands, bottom, leading, call);
        }
        let targets = self.member_targets(
            at, state, operands, receiver, member, leading, call.span, call.logs,
        );
        self.call_targets(at, state, operands, targets, call)
    }

    /// The targets a call through a receiver's member reaches, passing `leading`
    /// before the call's own arguments: one for each alternative of a union, or of
    /// a member's value that is one. A getter or `(get)` is called here, with no
    /// arguments, for the value it gives. A use written in source `logs` the
    /// members it reaches.
    #[expect(clippy::too_many_arguments, reason = "a call through a member")]
    fn member_targets(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        member: Member,
        leading: &[(TypeId, Span)],
        span: Span,
        logs: bool,
    ) -> Vec<CallTarget> {
        let Some(alternatives) = self.alternatives(receiver.0, span) else {
            return self.reached(
                at, state, operands, receiver, None, member, leading, span, logs,
            );
        };
        let targets = self.each_alternative(alternatives, |flow, alternative| match alternative {
            Some(ty) => flow.reached(
                at,
                state,
                operands,
                (ty, receiver.1),
                Some(receiver.0),
                member,
                leading,
                span,
                logs,
            ),
            None => vec![CallTarget::dynamic(leading)],
        });
        targets.into_iter().flatten().collect()
    }

    /// [`Self::member_targets`] for a receiver that isn't a union, or an
    /// alternative of the union `within`
    #[expect(clippy::too_many_arguments, reason = "a call through a member")]
    fn reached(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        within: Option<TypeId>,
        member: Member,
        leading: &[(TypeId, Span)],
        span: Span,
        logs: bool,
    ) -> Vec<CallTarget> {
        // A getter's result, or `(get)`'s, called with the arguments
        let got = Call {
            args: &[],
            expected: None,
            span,
            callee: None,
            logs: false,
            isolated: false,
        };
        match self.resolve(receiver.0, member, span, logs) {
            Resolved::Dynamic => vec![CallTarget::dynamic(leading)],
            Resolved::Missing | Resolved::Fallback { get: None, .. } => {
                self.missing(receiver.0, within, member, span, Vec::new(), logs);
                vec![CallTarget::dynamic(leading)]
            }
            Resolved::Field(ty) => self.value_targets((ty, receiver.1), leading, span),
            Resolved::Method(signature, bound) => {
                let receivers = match bound {
                    true => [receiver].iter().chain(leading).copied().collect(),
                    false => leading.to_vec(),
                };
                vec![CallTarget {
                    signature,
                    receivers,
                    member: Some(member),
                    instance: None,
                    isolated: false,
                }]
            }
            Resolved::Property {
                getter: Some(getter),
                passed,
                ..
            } => {
                let receivers = if passed { &[receiver][..] } else { &[] };
                let got = Call {
                    callee: Some(member),
                    isolated: true,
                    ..got
                };
                let value = self.call_signature(at, state, operands, &getter, receivers, got);
                self.value_targets((value, receiver.1), leading, span)
            }
            Resolved::Property { getter: None, .. } => {
                self.misuse(member, span, MemberUse::Read);
                vec![CallTarget::dynamic(leading)]
            }
            Resolved::Fallback { get: Some(get), .. } => {
                let reasons = self.refusals(at, state, &get, receiver, member, false, span);
                if !reasons.is_empty() {
                    self.missing(receiver.0, within, member, span, reasons, logs);
                    return vec![CallTarget::dynamic(leading)];
                }
                let name = (self.name_literal(member), span);
                let got = Call {
                    callee: Some(self.special("get")),
                    ..got
                };
                let value = self.call_signature(at, state, operands, &get, &[receiver, name], got);
                self.value_targets((value, receiver.1), leading, span)
            }
        }
    }

    /// Writing a member: a field's type must admit the value, and a setter or
    /// `(set)` is called with it as its argument
    #[expect(clippy::too_many_arguments, reason = "a write's parts")]
    pub(super) fn set(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        object: &Expr,
        member: Member,
        value: &Item,
        span: Span,
    ) {
        let receiver = self.eval(at, state, operands, object);
        self.write_member(
            at,
            state,
            operands,
            (receiver, object.span),
            member,
            value,
            span,
        );
    }

    /// Writing a member of a receiver already evaluated, as [`Self::set`] does
    #[expect(clippy::too_many_arguments, reason = "a write's parts")]
    fn write_member(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        member: Member,
        value: &Item,
        span: Span,
    ) {
        let (receiver, object) = receiver;
        // Each alternative's member, as a union's alternatives are written
        let (within, alternatives) = match self.alternatives(receiver, span) {
            _ if receiver == self.db.bottom() => (None, Vec::new()),
            Some(alternatives) => (Some(receiver), alternatives),
            None => (None, vec![Some(receiver)]),
        };
        let resolved: Vec<_> = alternatives
            .into_iter()
            .flatten()
            .map(|ty| (ty, self.resolve(ty, member, span, true)))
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
            let targets = self.each_alternative(resolved, |flow, (receiver, resolved)| {
                let receiver = (receiver, object);
                flow.write_target(at, state, receiver, within, member, resolved, span)
                    .unwrap_or_else(|| CallTarget::dynamic(&[]))
            });
            let call = Call {
                args: slice::from_ref(value),
                expected: None,
                span,
                callee: None,
                logs: false,
                isolated: false,
            };
            self.call_targets(at, state, operands, targets, call);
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
        let written = self.expect(at, state, operands, value, expected);
        let written = (written, value.span);
        self.each_alternative(resolved, |flow, (receiver, resolved)| {
            let receiver = (receiver, object);
            flow.written(
                at, state, operands, receiver, within, member, resolved, written, span,
            );
        });
    }

    /// Writing `written`, already evaluated, to a resolved member of a receiver
    /// that isn't a union, or of an alternative of the union `within`
    #[expect(clippy::too_many_arguments, reason = "a write's parts")]
    fn written(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        receiver: (TypeId, Span),
        within: Option<TypeId>,
        member: Member,
        resolved: Resolved,
        written: (TypeId, Span),
        span: Span,
    ) {
        if let Resolved::Field(ty) = resolved {
            self.store(at, written.0, ty, written.1);
            return;
        }
        let Some(mut target) =
            self.write_target(at, state, receiver, within, member, resolved, span)
        else {
            return;
        };
        target.receivers.push(written);
        let call = Call {
            args: &[],
            expected: None,
            span,
            callee: None,
            logs: false,
            isolated: false,
        };
        self.call_targets(at, state, operands, vec![target], call);
    }

    /// What writing a resolved member that isn't a field calls, passing the value
    /// after its receivers: a setter, which runs without the caller's channels, or
    /// `(set)` passed the member's name first.
    /// `None` if the member is dynamic, or can't be written, which is reported.
    #[expect(clippy::too_many_arguments, reason = "a write's parts")]
    fn write_target(
        &mut self,
        at: At,
        state: &State,
        receiver: (TypeId, Span),
        within: Option<TypeId>,
        member: Member,
        resolved: Resolved,
        span: Span,
    ) -> Option<CallTarget> {
        let (signature, receivers, called, isolated) = match resolved {
            Resolved::Dynamic => return None,
            Resolved::Missing | Resolved::Fallback { set: None, .. } => {
                self.missing(receiver.0, within, member, span, Vec::new(), true);
                return None;
            }
            Resolved::Field(_) => unreachable!("a field is stored"),
            Resolved::Method(..) => {
                self.misuse(member, span, MemberUse::Method);
                return None;
            }
            Resolved::Property { setter: None, .. } => {
                self.misuse(member, span, MemberUse::Write);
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
                let reasons = self.refusals(at, state, &set, receiver, member, true, span);
                if !reasons.is_empty() {
                    self.missing(receiver.0, within, member, span, reasons, true);
                    return None;
                }
                let name = (self.name_literal(member), span);
                (set, vec![receiver, name], self.special("set"), false)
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
    pub(super) fn index(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let ExprKind::Index { object, index } = &expr.kind else {
            unreachable!("an index")
        };
        let receiver = self.eval(at, state, operands, object);
        let call = Call {
            args: slice::from_ref(&**index),
            expected,
            span: expr.span,
            callee: None,
            logs: false,
            isolated: false,
        };
        let member = self.special("index");
        let receiver = (receiver, object.span);
        self.send(at, state, operands, receiver, member, &[], call)
    }

    /// Assigning at an index: `(assign)` called with `args`, the index and the
    /// value
    pub(super) fn assign_index(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        object: &Expr,
        args: &[Item],
        span: Span,
    ) {
        let receiver = self.eval(at, state, operands, object);
        let call = Call {
            args,
            expected: None,
            span,
            callee: None,
            logs: false,
            isolated: false,
        };
        let member = self.special("assign");
        let receiver = (receiver, object.span);
        self.send(at, state, operands, receiver, member, &[], call);
    }

    /// A unary operator: `!` is a `Bool`, and the others call the operand's
    /// special method
    pub(super) fn unary(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
    ) -> TypeId {
        let ExprKind::Unary { op, operand } = &expr.kind else {
            unreachable!("a unary operator")
        };
        let operand = operand.pos();
        let value = self.eval(at, state, operands, operand);
        if value == self.db.bottom() {
            return value;
        }
        let name = match op {
            Op::Bang => return self.intrinsic(Intrinsic::Bool),
            Op::Minus => "neg",
            Op::Tilde => "bnot",
            _ => return self.gap(expr.span, "an operator without a rule"),
        };
        let call = Call {
            args: &[],
            expected: None,
            span: expr.span,
            callee: None,
            logs: false,
            isolated: false,
        };
        let member = self.special(name);
        let targets = self.member_targets(
            at,
            state,
            operands,
            (value, operand.span),
            member,
            &[],
            call.span,
            call.logs,
        );
        self.call_targets(at, state, operands, targets, call)
    }

    /// A binary operator: `==` and `!=` are `Bool`s, and the comparisons require
    /// `(lt)` and are `Bool`s. The others call their special methods. As the
    /// runtime does, an operator its left operand lacks is dispatched on its right:
    /// its reflected method, such as `(radd)` for `(add)`.
    pub(super) fn binary(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
    ) -> TypeId {
        let ExprKind::Binary { op, operands: pair } = &expr.kind else {
            unreachable!("a binary operator")
        };
        let bottom = self.db.bottom();
        let [left, right] = pair.each_ref().map(Item::pos);
        let lhs = self.eval(at, state, operands, left);
        let rhs = self.eval(at, state, operands, right);
        if lhs == bottom || rhs == bottom {
            return bottom;
        }
        let boolean = self.intrinsic(Intrinsic::Bool);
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
            _ => return self.gap(expr.span, "an operator without a rule"),
        };
        let call = Call {
            args: &[],
            expected: None,
            span: expr.span,
            callee: None,
            logs: false,
            isolated: false,
        };
        let (member, reflected) = (self.special(name), self.special(reflected));
        let (lhs, rhs) = ((lhs, left.span), (rhs, right.span));
        // Each alternative of the left operand dispatches on its own
        let (within, alternatives) = match self.alternatives(lhs.0, call.span) {
            Some(alternatives) => (Some(lhs.0), alternatives),
            None => (None, vec![Some(lhs.0)]),
        };
        let targets = self.each_alternative(alternatives, |flow, alternative| {
            let Some(ty) = alternative else {
                return vec![CallTarget::dynamic(&[])];
            };
            let alternative = (ty, lhs.1);
            let span = call.span;
            let reflected_member = if matches!(
                op,
                Op::Plus | Op::Star | Op::Amp | Op::Bar | Op::Caret | Op::EqEq | Op::BangEq
            ) && flow.lacks(rhs.0, reflected, span)
            {
                member
            } else {
                reflected
            };
            let reflect =
                flow.lacks(ty, member, span) && !flow.lacks(rhs.0, reflected_member, span);
            match reflect {
                true => flow.member_targets(
                    at,
                    state,
                    operands,
                    rhs,
                    reflected_member,
                    &[alternative],
                    span,
                    false,
                ),
                false => flow.reached(
                    at,
                    state,
                    operands,
                    alternative,
                    within,
                    member,
                    &[rhs],
                    span,
                    false,
                ),
            }
        });
        let targets = targets.into_iter().flatten().collect();
        let result = self.call_targets(at, state, operands, targets, call);
        match compared && result != bottom {
            true => boolean,
            false => result,
        }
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

    /// A range: a `Range` constructed from its bounds, solved toward what's
    /// expected of it
    pub(super) fn range(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        match self.prepare_range(at, state, operands, expr) {
            Ok(call) => self.finish_prepared(at, call, expected),
            Err(ty) => ty,
        }
    }

    /// A range's construction, its bounds evaluated: since both have the same
    /// type, the bounds present are passed first. Its type instead, if it
    /// constructs nothing.
    pub(super) fn prepare_range(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
    ) -> Result<PreparedCall, TypeId> {
        let ExprKind::Range { bounds } = &expr.kind else {
            unreachable!("a range")
        };
        let bottom = self.db.bottom();
        let bounds: Vec<_> = bounds
            .iter()
            .flatten()
            .map(|bound| (self.eval(at, state, operands, bound), bound.span))
            .collect();
        if bounds.iter().any(|&(ty, _)| ty == bottom) {
            return Err(bottom);
        }
        let Some(class) = self.designated(Designated::Range) else {
            return Err(self.db.unknown());
        };
        let call = Call {
            args: &[],
            expected: None,
            span: expr.span,
            callee: None,
            logs: false,
            isolated: false,
        };
        // The VM builds a range literal itself, without calling `Range`
        match self.solver(&Gas::default()).default_construction(class) {
            Some(Some(signature)) if let Some(constructor) = signature.callee(self.db) => {
                Ok(self.prepare_call(at, state, operands, constructor, &bounds, call))
            }
            _ => Err(self.gap(expr.span, "a range without a constructor")),
        }
    }
}
