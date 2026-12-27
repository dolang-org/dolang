//! Call, range, and held-argument sub-rule checking.

use std::ops::ControlFlow;

use dolang_util::alias;

use super::{
    super::{Ambient, At, Eval, Flow, Role, Seen, Template, member::CallTarget},
    Held, Pending, Rule, actual, applied_term,
    collection::{Candidate, PreparedCollection, Shape, collection_constraint},
    default_own, default_where, expectation,
    fmt::{PreparedFmt, fmt_constraint},
    gather::{ItemAt, Placed, Value, Values, takes_expectation},
    outputs,
};
use crate::{
    diag::{INVALID_SPAN, Span},
    typeck::{
        cfg::{Collection, Expr, ExprKind, Func, FuncId, Item, Member, Pattern, PatternKey, VarId},
        elab::Designated,
        solver::{
            Call as SolverCall, CallArgument, Gas, InferVarId, Origin, OriginKind, Provenance, Term,
        },
        types::{
            BoundRef, Database, DeclId, Element, Function, Kind, Literal, Multiplicity, Rest,
            SymbolId, Type, TypeId, Variance,
        },
    },
};
/// An argument held back, evaluated as far as it can be before the call's
/// parameters give it an expectation. It's finished as a sub-rule of the
/// call's (see [`Flow::release`]).
pub(super) enum Prepared {
    /// A call of a function, and the instance it gives, if it's a constructor
    /// with unchecked arguments. A range calls its constructor.
    Call {
        call: PreparedCall,
        instance: Option<TypeId>,
    },
    Collection(PreparedCollection),
    Fmt(PreparedFmt),
}

impl Prepared {
    /// Its span, if its value is left to the rule it's held back in
    pub(super) fn span(&self) -> Option<Span> {
        match self {
            Prepared::Call { call, .. } => Some(call.span),
            Prepared::Collection(collection) => Some(collection.span),
            Prepared::Fmt(template) => Some(template.span),
        }
    }

    /// Where a constraint on the variable it's held back as comes from: it
    /// stands for the argument
    pub(super) fn provenance(&self) -> Provenance {
        let span = match self {
            Prepared::Call { call, .. } => call.span,
            Prepared::Collection(collection) => collection.span,
            Prepared::Fmt(template) => template.span,
        };
        Provenance {
            actual: Some(Origin::local(OriginKind::Held, span)),
            expected: None,
        }
    }

    /// Its type, if it's known before its expectation is
    pub(super) fn preview(&self) -> Option<TypeId> {
        match self {
            Prepared::Fmt(template) => Some(template.preview),
            Prepared::Call { .. } | Prepared::Collection(_) => None,
        }
    }
}
/// A call of `callee`, its arguments evaluated
pub(super) struct PreparedCall {
    callee: TypeId,
    values: Values,
    member: Option<Member>,
    span: Span,
    /// Whether it's written in source, so the final pass logs its callee
    logs: bool,
    /// Whether its callee runs without the caller's channels
    isolated: bool,
    /// The ambient channels it passes
    channels: (Option<TypeId>, Ambient),
}

impl PreparedCall {
    fn call(&self, expected: Option<TypeId>) -> Call<'static> {
        Call {
            expected,
            callee: self.member,
            logs: self.logs,
            isolated: self.isolated,
            ..Call::empty(self.span)
        }
    }
}
/// A `do` block passed to a rule, which types it: its function type, with a hole
/// at depth 0 for each item its signature leaves to the rule
pub(super) struct Lambda {
    pub(super) func: FuncId,
    pub(super) ty: TypeId,
    pub(super) holes: Vec<Hole>,
    /// Its type and holes with a hole for its result, once that's known
    pub(super) blinded: Option<(TypeId, Vec<Hole>)>,
}

#[derive(Clone)]
pub(super) enum Hole {
    /// A parameter's or channel's type, joined into its signature variable
    Passed(VarId),
    /// The block's result, until it's known, with its variable
    Result(VarId),
    /// Its output, once its writes infer its items: its template, applied to
    /// a variable for each item above what its writes gave it so far
    Written(Template, Vec<(TypeId, Vec<Span>)>),
}
/// A `do` block's declared type, with what `fill` gives each parameter and
/// channel its signature leaves to the calls it's passed to, in order. A rest's
/// element type isn't left to them. `None` if the declared type doesn't line up
/// with its parameters.
pub(in super::super) fn passed_signature(
    db: &Database,
    data: &Func,
    declared: &Function,
    mut fill: impl FnMut(VarId) -> TypeId,
) -> Option<Function> {
    let signature = data.signature.as_ref()?;
    // A function type its signature writes without a channel shares the block's,
    // so each channel is filled once, first
    let [input, output] = [signature.input, signature.output].map(|var| var.map(&mut fill));
    let own: Vec<TypeId> = [input, output].into_iter().flatten().collect();
    let declared = &super::super::instantiate_block(db, declared, &own);
    let (Pattern::Unpack { items: pattern, .. }, Type::Schema(items)) =
        (&data.params, db.ty(declared.params))
    else {
        return None;
    };
    // A rest can give several schema items, and every other parameter one
    let mut singles = pattern
        .iter()
        .zip(&signature.params)
        .filter(|(item, _)| !matches!(item.key, PatternKey::Rest(_)))
        .map(|(_, &var)| var);
    let mut schema = Vec::with_capacity(items.len());
    for item in items.iter() {
        let rest = item.multiplicity == Multiplicity::Repeated
            || matches!(item.element, Element::Include(_) | Element::Map(_));
        let passed = match rest {
            true => None,
            false => singles.next()?,
        };
        let element = match (passed, &item.element) {
            (None, element) => element.clone(),
            (Some(var), Element::Positional(_)) => Element::Positional(fill(var)),
            (Some(var), &Element::Keyed { key, .. }) => Element::Keyed {
                key,
                value: fill(var),
            },
            (Some(_), Element::Include(_) | Element::Map(_)) => unreachable!("not a rest"),
        };
        schema.push(super::item(item.multiplicity, element));
    }
    if singles.next().is_some() {
        return None;
    }
    Some(Function {
        params: db.intern(Type::Schema(schema.into())),
        input: input.or(declared.input),
        output: output.or(declared.output),
        ..declared.clone()
    })
}
/// A call's own arguments, what its result is expected to be, and where it is,
/// with the member it calls, if any, to name it by
#[derive(Clone, Copy)]
pub(in super::super) struct Call<'e> {
    pub(in super::super) args: &'e [Item],
    pub(in super::super) expected: Option<TypeId>,
    pub(in super::super) span: Span,
    pub(in super::super) callee: Option<Member>,
    /// Whether it's written in source, so the final pass logs its callee and
    /// the members it reaches
    pub(in super::super) logs: bool,
    /// Whether the callee runs without the caller's channels, as a getter or
    /// setter does, so it's passed `Value` for each
    pub(in super::super) isolated: bool,
}

impl<'e> Call<'e> {
    pub(in super::super) fn empty(span: Span) -> Self {
        Self::with_args(&[], span)
    }

    pub(in super::super) fn with_args(args: &'e [Item], span: Span) -> Self {
        Self {
            args,
            expected: None,
            span,
            callee: None,
            logs: false,
            isolated: false,
        }
    }

    pub(in super::super) fn for_target(self, target: &CallTarget) -> Self {
        Self {
            callee: target.member.or(self.callee),
            isolated: target.isolated,
            ..self
        }
    }
}

/// What a call can pass its arguments against, when the callee's parameters are
/// known from its signature alone
#[derive(Default)]
pub(super) struct Params {
    pub(super) positional: Vec<Option<TypeId>>,
    /// The type of every positional argument past `positional`
    pub(super) rest: Option<TypeId>,
    pub(super) keyed: Vec<(SymbolId, TypeId)>,
}
impl Flow<'_, '_> {
    /// The targets calling `callee` reaches, passing `leading` before the call's
    /// own arguments: one for each alternative of a union
    pub(in super::super) fn value_targets(
        &mut self,
        callee: (TypeId, Span),
        leading: &[(TypeId, Span)],
        span: Span,
    ) -> Vec<CallTarget> {
        let mut alternatives = Vec::new();
        let mut targets = if self.expand(callee.0, &mut alternatives) {
            self.each_alternative(alternatives, |flow, alternative| match alternative {
                Some(ty) => flow.call_target((ty, callee.1), span),
                None => {
                    flow.turns_on(span, callee);
                    flow.gap(span, "a projection in a union callee");
                    flow.call_target((flow.db.unknown(), callee.1), span)
                }
            })
        } else {
            vec![self.call_target(callee, span)]
        };
        for target in &mut targets {
            target.receivers.extend_from_slice(leading);
        }
        targets
    }

    /// Finish a call [`Eval::prepare_call`] made, expecting `expected` of its
    /// result
    pub(super) fn finish_prepared(
        &mut self,
        at: At,
        prepared: PreparedCall,
        expected: Option<TypeId>,
    ) -> TypeId {
        let call = prepared.call(expected);
        self.finish_call(at, prepared.callee, &prepared.values, call)
    }

    /// Finish a call of `callee` with its arguments evaluated, and check it. The
    /// arguments held back are released in its rule (see [`Flow::release`]).
    fn finish_call(
        &mut self,
        at: At,
        callee_type: TypeId,
        values: &Values,
        call: Call<'_>,
    ) -> TypeId {
        let Call { expected, span, .. } = call;
        let name = self.call_name(call.callee, callee_type);
        let bottom = self.db.bottom();
        let (input, output) = self.passed_channels(at, call.isolated);
        if callee_type == bottom || values.never {
            self.diverge(span, false);
            return bottom;
        }
        if !self.callable(callee_type) {
            self.unchecked(at, values, span);
            return self.db.unknown();
        }
        let spread = self.designated(Designated::Spread);
        let decision = self.decide(at, span, expected, &|_, rule| {
            let (result, obligation) = call_constraint(
                rule,
                values,
                spread,
                (span, name.clone(), call.logs),
                callee_type,
                input,
                output.clone(),
            );
            rule.state.root_call = Some(obligation);
            vec![result]
        });
        let given = decision.values[0];
        if given == bottom && (!decision.decided || decision.diverges) {
            self.diverge(span, decision.decided);
        }
        trace!(
            "{}: call of {} gives {}",
            self.tables.locate(self.unit, span),
            self.trace_type(callee_type),
            self.trace_type(given)
        );
        given
    }

    /// What a call's diagnostics name its callee: the member it calls, or the
    /// declaration
    fn call_name(&self, member: Option<Member>, callee: TypeId) -> Option<String> {
        match (member, self.db.ty(callee)) {
            (Some(member), _) => Some(self.member_name(member)),
            (None, Type::Decl(_)) => Some(self.shown(callee)),
            _ => None,
        }
    }

    /// Check what no rule will among values: instantiate each `do` block as
    /// anywhere else, and release the arguments held back without an expectation
    pub(super) fn unchecked(&mut self, at: At, values: &Values, span: Span) {
        self.untyped(at, values);
        if !values.held.is_empty() {
            self.conclude(at, span, None, |_, rule| {
                for prepared in &values.held {
                    rule.hold(prepared, false);
                }
                Vec::new()
            });
        }
    }

    /// Whether a callee is a function, or an overloaded one, or a union of them,
    /// as a variable assigned several closures holds
    pub(in super::super) fn callable(&self, callee: TypeId) -> bool {
        let function = |ty: TypeId| {
            if self.overloaded(ty) {
                return true;
            }
            let ty = match self.db.ty(ty) {
                Type::Quantified { body, .. } => *body,
                _ => ty,
            };
            matches!(self.db.ty(ty), Type::Function(_))
        };
        let mut alternatives = Vec::new();
        if self.expand(callee, &mut alternatives) {
            alternatives
                .into_iter()
                .all(|alternative| alternative.is_some_and(function))
        } else {
            function(callee)
        }
    }

    /// Whether a call held back can use what its context expects of it. It can
    /// if anything among its arguments is held back or is a `do` block its rule
    /// types, if an argument has a literal, which its context decides whether
    /// to decay, or if its callee's result names a binder that the arguments
    /// can't fix: one in a position that isn't covariant, which the context
    /// can raise, or one that no parameter names. Otherwise its result's least
    /// solution, which its arguments alone give, fits whatever the context
    /// expects that any solution does. The choice among overloads is made from
    /// the arguments alone, so a call of them can if one's signature can.
    fn context_sensitive(&self, call: &PreparedCall) -> bool {
        if !call.values.held.is_empty() || call.values.lambdas().next().is_some() {
            return true;
        }
        let literal = |ty: TypeId| self.db.decay(ty) != ty;
        let literals = call.values.values.iter().any(|placed| {
            let values = match &placed.value {
                Value::Alike(values, _) => &values[..],
                value => std::slice::from_ref(value),
            };
            values.iter().any(|value| match *value {
                Value::Pos(ty, _) | Value::Key(_, ty, _) | Value::Spread(ty, _) => literal(ty),
                Value::Pair(key, ty) => literal(key) || literal(ty),
                Value::Lambda(..) | Value::Held(..) | Value::Alike(..) => false,
            })
        });
        if literals {
            return true;
        }
        let signature = |ty: TypeId| {
            let (binders, body) = match self.db.ty(ty) {
                Type::Quantified { binders, body } => (binders.len(), *body),
                _ => (0, ty),
            };
            let Type::Function(function) = self.db.ty(body) else {
                return true;
            };
            (0..binders).any(|slot| {
                let slot = u16::try_from(slot).expect("a quantifier's binders fit a group");
                match self.db.slot_variance(function.result, slot) {
                    None => false,
                    Some(Variance::Covariant) => {
                        self.db.slot_variance(function.params, slot).is_none()
                    }
                    Some(Variance::Contravariant | Variance::Invariant) => true,
                }
            })
        };
        match self.overload_tys(call.callee) {
            Some(overloads) => overloads.into_iter().any(signature),
            None => signature(call.callee),
        }
    }

    /// A call held back, giving `instance` if it's a constructor with unchecked
    /// arguments, unless its rule won't check it or it can't use its context
    /// (see [`Flow::context_sensitive`]): then it's finished now, and passed
    /// closed
    fn held_call(
        &mut self,
        at: At,
        call: PreparedCall,
        instance: Option<TypeId>,
    ) -> Result<Prepared, TypeId> {
        let bottom = self.db.bottom();
        let checked = call.callee != bottom && !call.values.never && self.callable(call.callee);
        let sensitive = checked && self.context_sensitive(&call);
        if checked && !sensitive {
            trace!(
                "{}: {} can't use its context, so it's finished now",
                self.tables.locate(self.unit, call.span),
                self.trace_type(call.callee)
            );
        }
        if !sensitive {
            let (span, logs) = (call.span, call.logs);
            let given = self.finish_prepared(at, call, None);
            let given = match instance {
                Some(instance) if given != bottom => instance,
                _ => given,
            };
            // Its value is judged as an argument's that isn't held back is
            if checked && logs {
                self.log(span, Role::Value, Seen::ty(given));
            }
            return Err(given);
        }
        Ok(Prepared::Call { call, instance })
    }

    /// Release the arguments a rule holds back, in order, and then those held
    /// back in them, level by level, solving between levels so that each takes
    /// what's expected of it. A template is released directly, its values
    /// checked against what its expectation gives them (see [`fmt_constraint`]),
    /// and so is a collection whose expectation is solved and gives it one type
    /// (see [`Flow::direct`]). Any other is a
    /// sub-rule, made in a fork of the rule's solver that the rule then takes
    /// over: its checks and `do` blocks are the rule's, and what's solved so far
    /// gives its expectation, which leaves the binders it names open (see
    /// [`expectation`]), and it's bounded by that, as a fresh array is by the
    /// type that gives it. A template only takes the holes its expectation gives,
    /// once that's solved.
    pub(super) fn release<'p>(&self, rule: &mut Rule<'_, '_, 'p>) {
        let spread = self.designated(Designated::Spread);
        while !rule.held.is_empty() {
            let held = std::mem::take(&mut rule.held);
            let least = self.least_expectations(rule, &held);
            for (held, least) in held.into_iter().zip(least) {
                let expected = self.held_expectation(rule, held.term, least);
                if let Prepared::Fmt(template) = held.prepared {
                    let expected = expected.and_then(|expected| rule.solver.reify(expected).ok());
                    let value = self.fmt_value(expected).map(|value| rule.closed(value));
                    let schema = self.contextual_schema(template.schema, expected);
                    let (class, values) = (template.class, &template.values);
                    let term = fmt_constraint(rule, values, class, value, schema);
                    rule.constrain(term, held.term, held.prepared.provenance());
                    continue;
                }
                if let Some((collection, class, ty, shape)) = self.direct(rule, held, expected) {
                    // What a sub-rule would spend of a budget of its own
                    rule.gas.grant();
                    let given = rule.closed(ty);
                    rule.solver
                        .seed(given, held.term, held.prepared.provenance());
                    rule.constrain(held.term, given, held.prepared.provenance());
                    let repeated = std::mem::replace(&mut rule.repeated, held.repeated);
                    let values = &collection.values;
                    collection_constraint(rule, values, class, shape, spread, collection.span);
                    rule.repeated = repeated;
                    continue;
                }
                // A binder's bound can still give a fresh dict its shape
                let shape = match held.prepared {
                    Prepared::Collection(_) => {
                        expectation(rule.solver, held.term, |a, b| self.below(a, b), true)
                    }
                    _ => None,
                };
                self.sub_rule(rule, held, expected, shape);
            }
            // The next level's expectations
            if !rule.held.is_empty() {
                rule.solver.quiesce();
            }
        }
    }

    /// The type and shape of an argument held back that's released without a
    /// sub-rule, with its collection and class: a collection whose expectation
    /// is solved and gives it one type, an array's the one application of its
    /// class (see [`Flow::fresh_expected`]) and any other's the schema it
    /// chooses (see [`Flow::choose`]). It's that type whatever its items are, so
    /// its variable is bounded by it both ways and its items are checked against
    /// it in the rule's own solver, where those held back in it are released in
    /// turn.
    fn direct<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        held: Held<'p>,
        expected: Option<Term>,
    ) -> Option<(&'p PreparedCollection, DeclId, TypeId, Shape)> {
        if rule.soft {
            return None;
        }
        let Prepared::Collection(collection) = held.prepared else {
            return None;
        };
        let class = collection.class?;
        let expected = rule.solver.reify(expected?).ok()?;
        if collection.kind == Collection::Array {
            let (ty, element) = self.fresh_expected(class, Kind::Type, expected)?;
            let element = rule.closed(element);
            return Some((collection, class, ty, Shape::Array(Some(element))));
        }
        let candidates = self.candidates(rule, class, rule.closed(expected), false);
        let values = &collection.values;
        let Candidate::Closed(ty, schema) =
            self.choose(rule, class, &candidates, values, collection.span)?
        else {
            return None;
        };
        let shape = match collection.kind {
            Collection::Dict | Collection::Record => {
                Shape::Chosen(rule.closed(ty), rule.closed(schema))
            }
            _ => Shape::Fitted(rule.closed(ty)),
        };
        Some((collection, class, ty, shape))
    }

    /// What an argument held back is expected to be: what's solved so far gives
    /// (see [`expectation`]), unless that isn't solved and `least` is, what its
    /// level's least solutions gave (see [`Flow::least_expectations`]).
    fn held_expectation(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        held: Term,
        least: Option<TypeId>,
    ) -> Option<Term> {
        let below = |actual, expected| self.below(actual, expected);
        let open = expectation(rule.solver, held, below, false);
        if open.is_some_and(|expected| rule.solver.reify(expected).is_ok()) {
            return open;
        }
        least.map(|ty| rule.closed(ty)).or(open)
    }

    /// What each argument held back at a level, `held`, is expected to be once
    /// every variable that they can't raise takes its least solution (see
    /// [`Solver::raised`]), for each whose expectation isn't solved as the level
    /// starts. Such a variable, as a key's type an item's parameter selects by,
    /// would otherwise wait on defaulting, though the arguments held back can't
    /// change it. They're found once for the level, before any is released, and
    /// only what the arguments held back reach is defaulted (see
    /// [`Solver::reached`]): the rest, as what an argument released before them
    /// left unsolved, gives them nothing. A collection held back is already
    /// known to be of its class, which can rule out overloads of a call it's
    /// passed to, as `Int` is ruled out for a dict.
    fn least_expectations(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        held: &[Held<'_>],
    ) -> Vec<Option<TypeId>> {
        let held: Vec<(Term, Option<&PreparedCollection>)> = held
            .iter()
            .map(|held| match held.prepared {
                Prepared::Collection(collection) => (held.term, Some(collection)),
                _ => (held.term, None),
            })
            .collect();
        let terms: Vec<Term> = held.iter().map(|&(term, _)| term).collect();
        // In a run that defaults, a variable that the arguments held back reach
        // but can't raise, and that nothing bounds below, takes its binder's
        // default, as an absent optional item leaves it: nothing they make can
        // give it more. It's the rule's, so they're checked against it.
        if rule.defaulting
            && let (Ok(raised), Ok(reached)) =
                (rule.solver.raised(&terms), rule.solver.reached(&terms))
        {
            let settled = |id: &InferVarId| reached.contains(id) && !raised.contains(id);
            let bare: Vec<_> = rule.solver.unresolved().filter(settled).collect();
            let fell_back = bare
                .into_iter()
                .fold(false, |any, id| rule.solver.fall_back(id) | any);
            if fell_back {
                default_where(rule.solver, |id| settled(&id), None);
            }
        }
        let below = |actual, expected| self.below(actual, expected);
        let solver = &*rule.solver;
        let wanted: Vec<bool> = held
            .iter()
            .map(|&(term, _)| {
                let open = expectation(solver, term, below, false);
                !open.is_some_and(|expected| solver.reify(expected).is_ok())
            })
            .collect();
        if !wanted.contains(&true) {
            return vec![None; held.len()];
        }
        trace!(
            "fork for the least expectations of {} of {} held arguments",
            wanted.iter().filter(|&&wanted| wanted).count(),
            held.len()
        );
        let gas = Gas::default();
        let mut fork = rule.solver.fork(&gas);
        let raised = fork
            .raised(&terms)
            .unwrap_or_else(|_| fork.unresolved().collect());
        let reached = fork.reached(&terms).ok();
        // Its class's own variables are neither raised nor reached, so they're
        // left open
        for &(term, collection) in &held {
            let Some(PreparedCollection {
                kind,
                class: Some(class),
                ..
            }) = collection
            else {
                continue;
            };
            let (kind, rest) = match kind {
                Collection::Array => (Kind::Type, Rest::All),
                Collection::Tuple => (Kind::Schema, Rest::Positional),
                Collection::Dict | Collection::Record | Collection::Pack => {
                    (Kind::Schema, Rest::All)
                }
            };
            let (_, shape) = applied_term(&mut fork, self.db, *class, kind, rest);
            fork.constrain(shape, term, Provenance::probe());
        }
        let reached = |id| reached.as_ref().is_none_or(|reached| reached.contains(&id));
        default_where(&mut fork, |id| reached(id) && !raised.contains(&id), None);
        held.iter()
            .zip(wanted)
            .map(|(&(term, _), wanted)| {
                let expected = wanted.then(|| expectation(&fork, term, below, false))??;
                fork.reify(expected).ok()
            })
            .collect()
    }

    /// Make the sub-rule of an argument held back that isn't released directly
    /// (see [`Flow::direct`]), and have the rule take it over.
    fn sub_rule<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        held: Held<'p>,
        expected: Option<Term>,
        shape: Option<Term>,
    ) {
        // A budget of its own, so that what a held argument costs doesn't
        // leave less for the next. One it runs out of exhausts the rule's.
        let own = Gas::default();
        let (db, gas) = (rule.db, &own);
        let pending = rule.state.pending.len();
        trace!(
            "{}: sub-rule of a held argument",
            self.tables
                .locate(self.unit, held.prepared.span().unwrap_or(INVALID_SPAN))
        );
        let delta = {
            let mut fork = rule.solver.fork(gas);
            let mut sub = Rule {
                state: std::mem::take(&mut rule.state),
                logging: rule.logging,
                repeated: held.repeated,
                defaulting: rule.defaulting,
                blind: rule.blind,
                soft: rule.soft,
                ..Rule::new(&mut fork, db, gas)
            };
            let (given, seeded) = self.held_term(&mut sub, held.prepared, expected, shape);
            let provenance = || held.prepared.provenance();
            let mut seeds = Vec::new();
            if let Some(seeded) = seeded {
                seeds.push(sub.solver.seed(given, seeded, provenance()));
            }
            seeds.push(sub.solver.seed(given, held.term, provenance()));
            let seeds: Vec<_> = seeds
                .into_iter()
                .map(|id| sub.solver.obligation(id))
                .collect();
            sub.solver.quiesce();
            if !sub.held.is_empty() {
                self.release(&mut sub);
                sub.solver.quiesce();
            }
            sub.relate_written();
            // In a run that defaults, it's what its own defaults make it, as a
            // rule of its own would be. A `do` block's result that isn't known
            // yet is bottom, as a defaulting run takes it.
            if sub.defaulting {
                for index in pending..sub.state.pending.len() {
                    let (_, term) = sub.state.pending[index];
                    sub.constrain(sub.closed(db.bottom()), term, Provenance::infallible());
                }
                let roots = outputs(&[given], &[]);
                default_own(sub.solver, Some(&roots));
            }
            // A value that's solved, or that only solved types are below, as a
            // call's of a function that isn't generic is, is the argument
            // exactly, as if it were passed closed, so it chooses nothing more
            // than that would. One holding an empty literal's open part isn't:
            // what it's in decides that part.
            let exact = (!sub.solver.holds_fresh(given))
                .then(|| {
                    sub.solver.reify(given).ok().or_else(|| match given {
                        Term::Infer(id)
                            if sub
                                .solver
                                .bounds(id)
                                .lower()
                                .all(|lower| sub.solver.reify(lower).is_ok()) =>
                        {
                            sub.solver.reify_found(given).ok()
                        }
                        _ => None,
                    })
                })
                .flatten();
            if let Some(exact) = exact {
                sub.constrain(held.term, sub.closed(exact), provenance());
            }
            let mut state = sub.state;
            // The checks made in it, as one solved alone would make them,
            // don't take in what's expected of it
            for check in fork.root_obligations() {
                if !seeds.contains(&check) {
                    state.isolated.entry(check).or_default().extend(&seeds);
                }
            }
            rule.state = state;
            fork.commit()
        };
        trace!(
            "{}: sub-rule spent {} of {}: {}",
            self.tables
                .locate(self.unit, held.prepared.span().unwrap_or(INVALID_SPAN)),
            own.used(),
            own.limit(),
            own.counts()
        );
        if own.is_exhausted() {
            rule.gas.exhaust();
        }
        // The rule solves again over what it takes over
        rule.gas.extend(&own);
        rule.solver.absorb(delta);
    }

    /// The term of an argument held back, toward `expected`, and what it
    /// must be besides. A fresh dict takes its shape from `shape` when
    /// `expected` gives none (see [`Flow::collection_term`]).
    fn held_term<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        prepared: &'p Prepared,
        expected: Option<Term>,
        shape: Option<Term>,
    ) -> (Term, Option<Term>) {
        match prepared {
            Prepared::Call { call, instance } => {
                let spread = self.designated(Designated::Spread);
                let name = self.call_name(call.member, call.callee);
                let (input, output) = call.channels.clone();
                let (result, obligation) = call_constraint(
                    rule,
                    &call.values,
                    spread,
                    (call.span, name, call.logs),
                    call.callee,
                    input,
                    output,
                );
                rule.state
                    .calls
                    .push((result, obligation, call.span, rule.repeated));
                let given = instance.map_or(result, |instance| rule.closed(instance));
                (given, None)
            }
            Prepared::Collection(collection) => {
                self.collection_term(rule, collection, expected, shape)
            }
            Prepared::Fmt(..) => unreachable!("a template is released directly"),
        }
    }

    /// A `do` block as a call's argument: its declared function type, with a hole
    /// for each parameter and channel its signature leaves to the call, and for
    /// its result until that's known. A rest's element type isn't left to the
    /// call. `None` if the block has no signature, or its declared type doesn't
    /// line up with its parameters.
    pub(super) fn contextual(&mut self, at: At, func: FuncId) -> Option<Lambda> {
        let (db, ir) = (self.db, self.ir);
        let data = ir.func(func);
        let signature = data.signature.as_ref()?;
        let declared = self.declared[func.index()].clone()?;
        if !self.observing() {
            let key = (at.block, at.ctx);
            self.worklist.typed.insert(func, key);
            self.worklist.passes.entry(key).or_default().push(func);
        }
        // Its output, once its writes infer its items
        let output = signature.output.and_then(|var| {
            let template = self.template(var, at)?;
            Some((var, template, self.written_items(var, at)))
        });
        let mut holes = Vec::new();
        let hole = |holes: &mut Vec<Hole>, filled| {
            holes.push(filled);
            db.intern(Type::Bound {
                reference: BoundRef::new(0, holes.len() - 1),
                kind: Kind::Type,
            })
        };
        let Function {
            params,
            input,
            output,
            diverges,
            ..
        } = passed_signature(db, data, &declared, |var| match &output {
            Some((output, template, written)) if *output == var => {
                hole(&mut holes, Hole::Written(template.clone(), written.clone()))
            }
            _ => hole(&mut holes, Hole::Passed(var)),
        })?;
        let function = |result| {
            db.intern(Type::Function(Function {
                params,
                result,
                input,
                output,
                diverges,
            }))
        };
        let mut blinded = None;
        let result = match signature.result {
            // Its rule waits on a result that isn't known yet only where that
            // can change what it concludes (see [`Flow::decide`])
            Some(var) if self.peek(var) == db.bottom() => hole(&mut holes, Hole::Result(var)),
            Some(var) => {
                let ty = self.joined(var, at);
                let mut holes = holes.clone();
                let result = hole(&mut holes, Hole::Result(var));
                blinded = Some((function(result), holes));
                ty
            }
            None => declared.result,
        };
        let ty = self.generic_block(func, function(result));
        let blinded = blinded.map(|(ty, holes)| (self.generic_block(func, ty), holes));
        Some(Lambda {
            func,
            ty,
            holes,
            blinded,
        })
    }

    /// The parameter types a callee's signature alone gives, which don't mention its
    /// binders. Any other parameter's type is only known once the call is solved,
    /// so an argument that takes an expectation there is held back.
    pub(super) fn params(&self, callee: TypeId) -> Option<Params> {
        let ty = match self.db.ty(callee) {
            // Its binders stay references, so a parameter mentioning one isn't fixed
            Type::Quantified { body, .. } => *body,
            _ => callee,
        };
        let Type::Function(function) = self.db.ty(ty) else {
            return None;
        };
        let Type::Schema(items) = self.db.ty(function.params) else {
            return None;
        };
        let fixed = |ty: TypeId| {
            let bound = self.db.walk(ty, |node, depth| match *self.db.ty(node) {
                Type::Bound { reference, .. } if u32::from(reference.depth) >= depth => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            });
            bound.is_continue().then_some(ty)
        };
        let mut params = Params::default();
        let mut open = true;
        for item in items.iter() {
            match (item.multiplicity, &item.element) {
                (Multiplicity::Repeated, &Element::Positional(ty)) if open => {
                    params.rest = fixed(ty);
                    open = false;
                }
                (_, &Element::Positional(ty)) if open => params.positional.push(fixed(ty)),
                (_, Element::Positional(_) | Element::Include(_) | Element::Map(_)) => open = false,
                (_, &Element::Keyed { key, value }) => {
                    if let (&Type::Literal(Literal::Sym(key)), Some(value)) =
                        (self.db.ty(key), fixed(value))
                    {
                        params.keyed.push((key, value));
                    }
                }
            }
        }
        Some(params)
    }

    /// Instantiate each `do` block among values that no rule types
    pub(super) fn untyped(&mut self, at: At, values: &Values) {
        for lambda in values.lambdas() {
            self.lambda(at, lambda.func, INVALID_SPAN);
        }
    }

    /// A `do` block a type is expected of, which types it as a call types the
    /// block it's given. Whoever expected it reports a block that doesn't fit.
    /// Without an expectation, or a signature to line it up with, it's
    /// instantiated as it is anywhere else.
    pub(in super::super) fn expected_lambda(
        &mut self,
        at: At,
        func: FuncId,
        expected: Option<crate::typeck::cfg::Expect>,
        span: Span,
    ) -> TypeId {
        let Some((expected, lambda)) =
            expected.and_then(|expected| Some((expected, self.contextual(at, func)?)))
        else {
            return self.lambda(at, func, span);
        };
        self.conclude_expect(at, span, Some(expected), |_, rule| {
            vec![rule.lambda(&lambda, span)]
        })[0]
    }
}
impl Eval<'_, '_, '_> {
    /// A call: its callee's type below the function type its arguments call it as.
    /// A `do` block among them enters as its function type, with a fresh variable
    /// for each parameter and channel its signature leaves open. What the callee
    /// passes them joins into its signature, and its result, until the block's
    /// analysis gives it, is a variable that keeps the call undecided. An argument
    /// that takes an expectation its generic callee's signature alone doesn't give
    /// is held back, and released in the call's rule (see [`Flow::release`]).
    /// A comprehension's arguments are passed as often as it says: see
    /// [`Eval::gather`]. A callee that isn't a function is called as
    /// [`Eval::call_value`] says.
    pub(in super::super) fn call(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        let ExprKind::Call { callee, args, .. } = &expr.kind else {
            unreachable!("a call")
        };
        let callee_type = self.eval(callee);
        let call = Call {
            expected,
            logs: true,
            ..Call::with_args(args, expr.span)
        };
        self.call_value((callee_type, callee.span), &[], call)
    }

    /// A call of an evaluated callee, passing `leading` before the call's own
    /// arguments, as calling a member's value passes an operator's operands. How
    /// it reaches a signature is [`Flow::call_target`]'s. Each alternative of a
    /// union must take the call (see [`Eval::call_union`]).
    pub(in super::super) fn call_value(
        &mut self,
        callee: (TypeId, Span),
        leading: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let targets = self.flow.value_targets(callee, leading, call.span);
        self.call_targets(targets, call)
    }

    /// A call through each of `targets`, which must all take it. Several are
    /// called as [`Eval::call_union`] says.
    pub(in super::super) fn call_targets(
        &mut self,
        targets: Vec<CallTarget>,
        call: Call<'_>,
    ) -> TypeId {
        match <[CallTarget; 1]>::try_from(targets) {
            Ok([target]) => {
                let receivers = &target.receivers;
                let call = call.for_target(&target);
                let given = self.call_signature(&target.signature, receivers, call);
                target.gives(given, self.flow.db.bottom())
            }
            Err(targets) => self.call_union(&targets, call),
        }
    }

    /// A call of `callee`, passing `receivers` before the call's own arguments, as
    /// a method call passes its receiver
    pub(in super::super) fn call_with(
        &mut self,
        callee_type: TypeId,
        receivers: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let prepared = self.prepare_call(callee_type, receivers, call);
        self.flow.finish_prepared(self.at, prepared, call.expected)
    }

    /// A call of `callee` as [`Eval::call_with`] makes it, with its arguments
    /// evaluated and its expectation not yet given
    pub(super) fn prepare_call(
        &mut self,
        callee: TypeId,
        receivers: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> PreparedCall {
        for &receiver in receivers {
            self.flow.turns_on(call.span, receiver);
        }
        let mut params = self.flow.params(callee).unwrap_or_default();
        let skipped = receivers.len().min(params.positional.len());
        params.positional.drain(..skipped);
        let generic = matches!(self.flow.db.ty(callee), Type::Quantified { .. })
            || self.flow.overloaded(callee);
        let mut values = self.values(call.args, Some(&params), true, generic);
        received(&mut values, receivers, self.flow.db.bottom());
        PreparedCall {
            callee,
            values,
            member: call.callee,
            span: call.span,
            logs: call.logs,
            isolated: call.isolated,
            channels: self.flow.passed_channels(self.at, call.isolated),
        }
    }

    /// A call of a union's alternatives, its arguments evaluated once. Each is
    /// solved separately, with the arguments held back released in its own rule,
    /// so a diagnostic's argument indexes are its own receivers', and the call
    /// gives what they give.
    fn call_union(&mut self, targets: &[CallTarget], call: Call<'_>) -> TypeId {
        let (bottom, unknown) = (self.flow.db.bottom(), self.flow.db.unknown());
        let mut values = self.values(call.args, None, true, true);
        values.never |= targets
            .iter()
            .flat_map(|target| &target.receivers)
            .any(|&(ty, _)| ty == bottom);
        if values.never {
            self.flow.diverge(call.span, false);
            return bottom;
        }
        let at = self.at;
        self.flow.join_alternatives(targets, |flow, target| {
            received(&mut values, &target.receivers, bottom);
            let callee = target.signature.callee(flow.db).unwrap_or(unknown);
            let call = call.for_target(target);
            let given = flow.finish_call(at, callee, &values, call);
            values.values.drain(..target.receivers.len());
            let given = target.gives(given, bottom);
            trace!(
                "{}: alternative {} gives {}",
                flow.tables.locate(flow.unit, call.span),
                flow.trace_type(callee),
                flow.trace_type(given)
            );
            given
        })
    }

    /// Evaluate an item held back as far as it can be without its expectation.
    /// What's left to finish is held back; anything else is evaluated whole,
    /// giving its type: a call of a union's alternatives, one its rule won't
    /// check or one that can't use its context, and what's never produced.
    pub(super) fn prepare(&mut self, expr: &Expr) -> Result<Prepared, TypeId> {
        match &expr.kind {
            ExprKind::Call { callee, args, .. } => {
                let callee_type = self.eval(callee);
                let targets = self
                    .flow
                    .value_targets((callee_type, callee.span), &[], expr.span);
                let call = Call {
                    logs: true,
                    ..Call::with_args(args, expr.span)
                };
                match <[CallTarget; 1]>::try_from(targets) {
                    Ok([target]) => {
                        let callee = target
                            .signature
                            .callee(self.flow.db)
                            .unwrap_or(self.flow.db.unknown());
                        let call = call.for_target(&target);
                        let receivers = &target.receivers;
                        let call = self.prepare_call(callee, receivers, call);
                        self.flow.held_call(self.at, call, target.instance())
                    }
                    Err(targets) => Err(self.call_union(&targets, call)),
                }
            }
            ExprKind::Range { .. } => match self.prepare_range(expr) {
                Ok(call) => self.flow.held_call(self.at, call, None),
                Err(ty) => Err(ty),
            },
            ExprKind::Collection { .. } => {
                let collection = self.prepare_collection(expr, None);
                match self.flow.unchecked_collection(self.at, &collection) {
                    Some(ty) => Err(ty),
                    None => Ok(Prepared::Collection(collection)),
                }
            }
            ExprKind::Fmt(parts) => {
                let Some(class) = self.flow.designated(Designated::Fmt) else {
                    return Err(self.eval(expr));
                };
                let values = self.fmt_parts(parts, None);
                if values.never {
                    return Err(self.flow.db.bottom());
                }
                let schema = self.flow.fmt_holes(parts);
                let preview = self
                    .flow
                    .fmt_application(Designated::Fmt, vec![self.flow.db.bottom(), schema]);
                Ok(Prepared::Fmt(PreparedFmt {
                    class,
                    values,
                    schema,
                    preview,
                    span: expr.span,
                }))
            }
            _ => unreachable!("an item that takes an expectation"),
        }
    }

    /// A pattern item's default, joined with `present`, the item's type where
    /// it's present: a rule whose result lies above both, so that what the
    /// default leaves open takes the least choice, `present` if it fits there.
    /// Returns the default's own type, which joins `present` as the join does.
    pub(in super::super) fn default_above(&mut self, value: &Expr, present: TypeId) -> TypeId {
        let span = value.span;
        let mut values = Values::default();
        let placed = |value| Placed {
            value,
            multiplicity: Multiplicity::Required,
            group: None,
        };
        match self.eval_or_hold(
            &mut values,
            value,
            ItemAt::Positional,
            None,
            takes_expectation(value),
        ) {
            Ok(held) => values.values.push(placed(held)),
            Err(ty) if ty == self.flow.db.bottom() => return ty,
            Err(ty) => values.values.push(placed(Value::Pos(ty, span))),
        }
        let spread = self.flow.designated(Designated::Spread);
        self.flow.conclude(self.at, span, None, |_, rule| {
            let (arguments, _) = rule.arguments(&values, spread, span);
            let [(_, CallArgument::Positional(found))] = arguments[..] else {
                unreachable!("one positional argument");
            };
            let joined = rule.solver.infer();
            rule.constrain(found, joined, Provenance::relayed());
            rule.constrain(rule.closed(present), joined, Provenance::relayed());
            vec![joined, found]
        })[1]
    }

    /// A range: a `Range` constructed from its bounds, solved toward what's
    /// expected of it
    pub(in super::super) fn range(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        match self.prepare_range(expr) {
            Ok(call) => self.flow.finish_prepared(self.at, call, expected),
            Err(ty) => ty,
        }
    }

    /// A range's construction, its bounds evaluated: since both have the same
    /// type, the bounds present are passed first. Its type instead, if it
    /// constructs nothing.
    pub(super) fn prepare_range(&mut self, expr: &Expr) -> Result<PreparedCall, TypeId> {
        let ExprKind::Range { bounds } = &expr.kind else {
            unreachable!("a range")
        };
        let bottom = self.flow.db.bottom();
        let bounds: Vec<_> = bounds
            .iter()
            .flatten()
            .map(|bound| (self.eval(bound), bound.span))
            .collect();
        if bounds.iter().any(|&(ty, _)| ty == bottom) {
            return Err(bottom);
        }
        let Some(class) = self.flow.designated(Designated::Range) else {
            return Err(self.flow.db.unknown());
        };
        let call = Call::empty(expr.span);
        // The VM builds a range literal itself, without calling `Range`
        match self
            .flow
            .solver(&Gas::default())
            .default_construction(class)
        {
            Some(Some(signature)) if let Some(constructor) = signature.callee(self.flow.db) => {
                Ok(self.prepare_call(constructor, &bounds, call))
            }
            _ => Err(self.flow.gap(expr.span, "a range without a constructor")),
        }
    }
}
/// Pass `receivers` before a call's own arguments. A receiver that never has a
/// value means the call never happens.
fn received(values: &mut Values, receivers: &[(TypeId, Span)], bottom: TypeId) {
    values.never |= receivers.iter().any(|&(ty, _)| ty == bottom);
    values.values.splice(
        0..0,
        receivers.iter().map(|&(ty, span)| Placed {
            value: Value::Pos(ty, span),
            multiplicity: Multiplicity::Required,
            group: None,
        }),
    );
}

/// The constraint of a call: its callee called with its arguments (see
/// [`Solver::constrain_call`]). Returns the variable standing for its result. An overloaded
/// callee's overloads are tried against what the arguments alone say, with each
/// `do` block's result hidden as it is from other alternatives (see
/// [`Solver::blind`]), and the result `Value`.
fn call_constraint<'p>(
    rule: &mut Rule<'_, '_, 'p>,
    values: &'p Values,
    spread: Option<DeclId>,
    (span, name, logs): (Span, Option<String>, bool),
    callee: TypeId,
    input: Option<TypeId>,
    output: Ambient,
) -> (Term, crate::typeck::solver::ObligationId) {
    let (arguments, spans) = rule.arguments(values, spread, span);
    let result = rule.solver.infer_result();
    let input = input.map(|ty| rule.closed(ty));
    let (output, open) = match (output, &rule.state.output) {
        (Ambient::Closed(output), _) => (output.map(|ty| rule.closed(ty)), false),
        (Ambient::Open(_), Some(shared)) => {
            let (body, items) = (shared.body, shared.items.clone());
            let environment = rule.solver.empty_environment();
            let environment = rule.solver.environment(environment, items);
            (Some(rule.solver.view(body, environment)), true)
        }
        // Made apart from a step of the block, so nothing it writes is inferred
        (Ambient::Open(template), None) => {
            let items = vec![rule.db.bottom(); template.kinds.len()];
            let output = rule.closed(rule.db.instantiate(template.body, &items));
            (Some(output), false)
        }
    };
    let blinded: Vec<(Multiplicity, CallArgument)> = arguments
        .iter()
        .map(|&(multiplicity, argument)| {
            let twin = |term| rule.solver.twin(term);
            let argument = match argument {
                CallArgument::Positional(term) => CallArgument::Positional(twin(term)),
                CallArgument::Keyword(key, term) => CallArgument::Keyword(key, twin(term)),
                CallArgument::Pair(key, term) => CallArgument::Pair(key, twin(term)),
                CallArgument::Spread(term) => CallArgument::Spread(term),
            };
            (multiplicity, argument)
        })
        .collect();
    let blinded = rule.solver.arguments_schema(&blinded);
    let arguments = rule.solver.arguments_schema(&arguments);
    rule.solver.blind(arguments, blinded);
    let call = SolverCall {
        callee: rule.closed(callee),
        arguments,
        result,
        input,
        output,
    };
    let kind = OriginKind::Call {
        arguments: spans.into(),
        callee: name.as_deref().map(alias::Box::new_str),
    };
    let constraint = rule.solver.constrain_call(call, actual(kind, span));
    let obligation = rule.solver.obligation(constraint);
    if open && let Some(shared) = &mut rule.state.output {
        shared.calls.push((obligation, span));
    }
    if rule.logging && logs {
        rule.state.logged.push(Pending::Callee(obligation, span));
    }
    (result, obligation)
}
