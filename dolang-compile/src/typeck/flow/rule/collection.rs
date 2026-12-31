//! Collection literal rules: arrays, dicts, records, tuples, and packs.

use super::{
    super::{At, Eval, Flow, problem::Misfit},
    Holes, Rule, actual, applied_term,
    call::Params,
    checked_item, default_where, expectation,
    gather::{Atom, ItemAt, Value, Values, atoms, spread_into},
    item,
};
use crate::{
    diag::Span,
    typeck::{
        cfg::{Collection, Expect, Expr, ExprKind},
        elab::Designated,
        solver::{CallArgument, Gas, OriginKind, Provenance, Status, Term},
        types::{
            Argument, DeclId, Element, Intrinsic, Kind, Literal, Multiplicity, Rest, Type, TypeId,
        },
    },
};
/// A collection literal, its items evaluated
pub(super) struct PreparedCollection {
    pub(super) kind: Collection,
    pub(super) class: Option<DeclId>,
    pub(super) values: Values,
    pub(super) span: Span,
}

/// What's expected of a fresh collection, and what that lets it be
pub(super) struct Fresh {
    expected: Option<TypeId>,
    /// An array's type and element type (see [`Flow::fresh_expected`])
    array: Option<(TypeId, TypeId)>,
    /// A dict's, tuple's or `Pack`'s candidates (see [`Flow::fresh_candidates`])
    candidates: Vec<(TypeId, TypeId)>,
}

/// A schema a fresh dict can take: closed, as an application of its class and
/// the argument, or an alternative of its expectation open in what isn't solved
/// yet
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Candidate {
    Closed(TypeId, TypeId),
    /// An alternative, and whether a binder's bound in it gives the shape (see
    /// [`expectation`])
    Open(Term, bool),
}

/// What a collection's rule builds
#[derive(Clone, Copy)]
pub(super) enum Shape {
    /// An array, with the element type expected of it, if one is, which may be
    /// open in the rule's variables
    Array(Option<Term>),
    /// A dict whose schema is chosen: its type, and the schema
    Chosen(Term, Term),
    /// A dict whose schema is guided by a soft pattern hint: its type, and its
    /// schema variable, constrained without blaming items
    SoftChosen(Term, Term),
    /// A tuple or `Pack` whose schema is chosen: its type
    Fitted(Term),
    /// A dict or record with the lanes its items can fill, positional then keyed
    Dict {
        positional: bool,
        keyed: bool,
        record: bool,
    },
    /// An empty dict, whose schema is left to what it's in, so long as it admits
    /// no items
    Empty,
    /// A tuple or `Pack`, with the lanes its spreads can fill
    Items(Rest),
}
impl Flow<'_, '_> {
    /// What a fresh collection of `class` can be to be `expected`. Only a fresh
    /// array can widen its invariant element type to an expected supertype, such
    /// as `BaseArray[E]` or `Iterable[E]`: it types its items with `E`, and
    /// solves as `Array[E]`. A dict expected to be a supertype of `Dict[S]`,
    /// such as `BaseDict[S]`, is a `Dict[S]`, which only a fresh dict can be. A
    /// tuple's or `Pack`'s candidates are found as a dict's are.
    fn fresh(&self, kind: Collection, class: Option<DeclId>, expected: Option<TypeId>) -> Fresh {
        let (array, candidates) = match (kind, class, expected) {
            (Collection::Array, Some(class), Some(expected)) => {
                (self.fresh_expected(class, Kind::Type, expected), Vec::new())
            }
            (_, Some(class), Some(expected)) => {
                (None, self.fresh_candidates(class, Kind::Schema, expected))
            }
            _ => (None, Vec::new()),
        };
        Fresh {
            expected,
            array,
            candidates,
        }
    }

    /// The type of a collection that no rule checks, if it's one: one that's
    /// never produced, a tuple or `Pack` with a comprehension, or one without
    /// its class
    pub(super) fn unchecked_collection(
        &mut self,
        at: At,
        prepared: &PreparedCollection,
    ) -> Option<TypeId> {
        let PreparedCollection {
            kind,
            class,
            ref values,
            span,
        } = *prepared;
        if values.never {
            return Some(self.db.bottom());
        }
        if values.comprehension
            && !matches!(
                kind,
                Collection::Array | Collection::Dict | Collection::Record
            )
            && class.is_some()
        {
            self.unchecked(at, values, span);
            return Some(self.gap(span, "a comprehension in a tuple or `Pack`"));
        }
        if class.is_none() {
            self.unchecked(at, values, span);
            return Some(self.db.unknown());
        }
        None
    }

    /// The term of a collection with its items evaluated, toward `expected`, and
    /// what it must be besides when it's held back: the type a fresh array
    /// solves as (see [`Flow::fresh`]). A dict, tuple or `Pack` with candidates
    /// takes the one [`Flow::choose`] does, and its items held back are released
    /// toward what that schema expects of them. Without one from `expected`, a
    /// nonempty dict
    /// takes its shape from a binder's bound that `shape` or `expected` reaches,
    /// with its own schema below the bound's, so its items still decay as far as
    /// the bound admits (#1680). Otherwise it's built from the lanes its items
    /// can fill.
    pub(super) fn collection_term<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        prepared: &'p PreparedCollection,
        expected: Option<Term>,
        shape: Option<Term>,
    ) -> (Term, Option<Term>) {
        let PreparedCollection {
            kind,
            class,
            ref values,
            span,
        } = *prepared;
        let class = class.expect("a collection of a designated class");
        let spread = self.designated(Designated::Spread);
        let mut seed = None;
        let shape = match kind {
            // An expectation that isn't solved may still give the element, open
            // in the binders it names, as an alternative it has gives a dict's
            // schema. A soft hint leaves the array's element inferred from its
            // items so misfits aren't blamed and items aren't widened.
            Collection::Array if rule.soft => Shape::Array(None),
            Collection::Array => {
                let fresh = expected
                    .and_then(|expected| rule.solver.reify(expected).ok())
                    .and_then(|expected| self.fresh_expected(class, Kind::Type, expected));
                seed = fresh.map(|(ty, _)| rule.closed(ty));
                let element = match fresh {
                    Some((_, element)) => Some(rule.closed(element)),
                    None => {
                        let candidates = expected
                            .map(|expected| self.candidates(rule, class, expected, false))
                            .unwrap_or_default();
                        match candidates[..] {
                            [candidate @ Candidate::Open(alternative, _)]
                                if self.structured(rule, class, alternative) =>
                            {
                                Some(self.candidate(rule, class, candidate).1)
                            }
                            _ => None,
                        }
                    }
                };
                Shape::Array(element)
            }
            Collection::Dict | Collection::Record => {
                let mut candidates = expected
                    .map(|expected| self.candidates(rule, class, expected, false))
                    .unwrap_or_default();
                if rule.soft {
                    candidates.retain(|&candidate| self.shaped(rule, class, candidate));
                }
                // Else a binder's bound with items of its own gives the shape,
                // but not the items' types: the dict's schema is below the
                // bound's, as its items decay. One that only repeats lanes, as
                // a constructor's does, leaves the dict as it would be without
                // the call.
                let bounded = !rule.soft && candidates.is_empty() && !values.values.is_empty();
                if bounded {
                    candidates = shape
                        .or(expected)
                        .map(|expected| self.candidates(rule, class, expected, true))
                        .unwrap_or_default();
                    candidates.retain(|&candidate| self.shaped(rule, class, candidate));
                }
                match self.choose(rule, class, &candidates, values, span) {
                    Some(candidate) if rule.soft && !values.values.is_empty() => {
                        let bound = self
                            .candidate_schema(rule, class, candidate)
                            .expect("a shaped candidate's schema");
                        let schema = rule.solver.infer_kind(Kind::Schema, Rest::All);
                        rule.expect(schema, rule.closed(bound), span);
                        let ty = rule.term(|holes| {
                            let schema = holes.hole(schema, Kind::Schema);
                            holes.apply(class, vec![schema])
                        });
                        Shape::SoftChosen(ty, schema)
                    }
                    Some(candidate) if bounded => {
                        // One that's shaped has a solved schema
                        let bound = self
                            .candidate_schema(rule, class, candidate)
                            .expect("a shaped candidate's schema");
                        let schema = rule.solver.infer_kind(Kind::Schema, Rest::All);
                        rule.constrain(schema, rule.closed(bound), Provenance::relayed());
                        let ty = rule.term(|holes| {
                            let schema = holes.hole(schema, Kind::Schema);
                            holes.apply(class, vec![schema])
                        });
                        Shape::Chosen(ty, schema)
                    }
                    Some(candidate) if !rule.soft => {
                        let (ty, schema) = self.candidate(rule, class, candidate);
                        Shape::Chosen(ty, schema)
                    }
                    _ if values.values.is_empty() => Shape::Empty,
                    // A lane is present where an item can fill it, and an empty
                    // dict has the keyed lane
                    _ => {
                        let (mut has_positional, mut has_keyed) = (false, false);
                        for placed in &values.values {
                            let (positional, keyed) = match placed.value {
                                Value::Pos(..)
                                | Value::Lambda(ItemAt::Positional, ..)
                                | Value::Held(ItemAt::Positional, ..)
                                | Value::Alike(..) => (true, false),
                                Value::Key(..)
                                | Value::Pair(..)
                                | Value::Lambda(..)
                                | Value::Held(..) => (false, true),
                                Value::Spread(ty, _) => self.spread_lanes(spread, ty),
                            };
                            has_positional |= positional;
                            has_keyed |= keyed;
                        }
                        // A dict holds only keyed items, so what a spread
                        // gives positionally is refused, not a lane
                        if kind == Collection::Dict {
                            has_positional = false;
                        }
                        has_keyed |= !has_positional;
                        Shape::Dict {
                            positional: has_positional,
                            keyed: has_keyed,
                            record: kind == Collection::Record,
                        }
                    }
                }
            }
            // A tuple or `Pack` whose expectation chooses its schema is checked
            // against it, as a dict is. Under a soft hint, items keep their own
            // inferred types and a chosen union arm is added as an expectation.
            Collection::Tuple | Collection::Pack if rule.soft => {
                let shape = match kind {
                    Collection::Tuple => Shape::Items(Rest::Positional),
                    _ => Shape::Items(Rest::All),
                };
                let term = collection_constraint(rule, values, class, shape, spread, span);
                if let Some(expected) = expected {
                    let candidates = self.candidates(rule, class, expected, false);
                    if candidates.len() > 1
                        && let Some(candidate) = self.choose(rule, class, &candidates, values, span)
                    {
                        let (ty, _) = self.candidate(rule, class, candidate);
                        rule.expect(term, ty, span);
                    }
                }
                return (term, None);
            }
            Collection::Tuple | Collection::Pack => {
                let candidates = expected
                    .map(|expected| self.candidates(rule, class, expected, false))
                    .unwrap_or_default();
                match self.choose(rule, class, &candidates, values, span) {
                    Some(candidate) => Shape::Fitted(self.candidate(rule, class, candidate).0),
                    None if kind == Collection::Tuple => Shape::Items(Rest::Positional),
                    None => Shape::Items(Rest::All),
                }
            }
        };
        let term = collection_constraint(rule, values, class, shape, spread, span);
        (term, seed)
    }

    /// The kind of the one argument of a collection's class: an array's element
    /// type, or any other's schema
    pub(super) fn argument_kind(&self, class: DeclId) -> Kind {
        match self.designated(Designated::Array) == Some(class) {
            true => Kind::Type,
            false => Kind::Schema,
        }
    }

    /// The candidates of a fresh collection of `class` expected to be
    /// `expected`: those of [`Flow::fresh_candidates`] if it's solved, and
    /// otherwise one for each alternative of it the class reaches with an
    /// argument that's expected of it, open in the binders the alternative names
    pub(super) fn candidates(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        expected: Term,
        bounds: bool,
    ) -> Vec<Candidate> {
        let kind = self.argument_kind(class);
        let closed = |ty: TypeId| {
            self.fresh_candidates(class, kind, ty)
                .into_iter()
                .map(|(ty, schema)| Candidate::Closed(ty, schema))
        };
        if let Ok(ty) = rule.solver.reify(expected) {
            return closed(ty).collect();
        }
        // A variable says nothing of what the dict is
        let expected = rule.solver.resolve(expected).unwrap_or(expected);
        if let Term::Infer(_) = expected {
            return Vec::new();
        }
        let alternatives = rule
            .solver
            .alternatives(expected)
            .unwrap_or_else(|| vec![expected]);
        let mut candidates = Vec::new();
        for alternative in alternatives {
            let found: Vec<Candidate> = match rule.solver.reify(alternative) {
                Ok(ty) => closed(ty).collect(),
                Err(_) if self.reaches(rule, class, alternative, bounds) => {
                    vec![Candidate::Open(alternative, bounds)]
                }
                Err(_) => Vec::new(),
            };
            for candidate in found {
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        }
        candidates
    }

    /// Whether a fresh collection of `class` can be an open alternative, with an
    /// argument that's expected of it. One that's only a variable, as a binder
    /// bounded only by its bound is (see [`expectation`]), says nothing of it.
    pub(super) fn reaches(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        alternative: Term,
        bounds: bool,
    ) -> bool {
        let gas = Gas::default();
        let mut fork = rule.solver.fork(&gas);
        let kind = self.argument_kind(class);
        let (argument, ty) = applied_term(&mut fork, rule.db, class, kind, Rest::All);
        fork.constrain(ty, alternative, Provenance::probe());
        if fork
            .solve()
            .iter()
            .any(|outcome| outcome.status == Status::Contradicted)
        {
            return false;
        }
        let Some(argument) = expectation(&fork, argument, |a, b| self.below(a, b), bounds) else {
            return false;
        };
        // A variable, as a binder bounded only by its bound is, says nothing of it
        let argument = fork.resolve(argument).unwrap_or(argument);
        if let Term::Infer(_) = argument {
            return false;
        }
        let Ok(argument) = fork.reify(argument) else {
            return true;
        };
        !matches!(self.db.ty(argument), Type::Unknown(_))
    }

    /// The candidate a fresh dict with `values` is: the only one, or else the one
    /// its shape fits (see [`Flow::shape_fits`]). A choice its values don't fit
    /// is then reported against it.
    pub(super) fn choose<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        class: DeclId,
        candidates: &[Candidate],
        values: &'p Values,
        span: Span,
    ) -> Option<Candidate> {
        if let &[candidate] = candidates {
            return Some(candidate);
        }
        if candidates.is_empty() || values.never {
            return None;
        }
        let _ = span;
        // Two survivors are as many as it takes to choose none
        let mut chosen = Vec::new();
        for &candidate in candidates {
            if self.shape_fits(rule, class, candidate, values) {
                chosen.push(candidate);
                if chosen.len() == 2 {
                    break;
                }
            }
        }
        trace!(
            "{}: {} candidates, {}",
            self.tables.locate(self.unit, &span),
            candidates.len(),
            match chosen[..] {
                [] => "none fits the dict".to_owned(),
                [Candidate::Closed(ty, _)] => format!("chose {}", self.trace_type(ty)),
                [Candidate::Open(..)] => "chose an open candidate".to_owned(),
                _ => "several fit the dict".to_owned(),
            }
        );
        match chosen[..] {
            [candidate] => Some(candidate),
            _ => None,
        }
    }

    /// Whether a fresh dict's shape, from `values`, fits a candidate, in a fork
    /// of the rule's solver that's discarded, with a budget of its own. Each
    /// item's value is a fresh variable, so what its values are inferred to be
    /// doesn't choose: only its keys, and its constants that tell candidates
    /// apart. A constant does where the candidate expects a type of its class,
    /// as a literal field such as `kind: :FLAG:` is, and it isn't that type. One
    /// expected to be another class, as `"two"` of `Int`, is left to be reported
    /// against the candidate.
    pub(super) fn shape_fits<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        class: DeclId,
        candidate: Candidate,
        values: &'p Values,
    ) -> bool {
        let spread = self.designated(Designated::Spread);
        let (db, gas) = (rule.db, &Gas::default());
        let mut fork = rule.solver.fork(gas);
        let mut probe = Rule::new(&mut fork, db, gas);
        let (_, schema) = self.candidate(&mut probe, class, candidate);
        let (mut arguments, _) = probe.arguments(values, spread);
        let mut constants = Vec::new();
        for (_, argument) in &mut arguments {
            match argument {
                CallArgument::Positional(value)
                | CallArgument::Keyword(_, value)
                | CallArgument::Pair(_, value) => {
                    let constant = probe
                        .solver
                        .reify(*value)
                        .ok()
                        .filter(|&ty| db.literal(ty).is_some());
                    *value = probe.solver.infer();
                    if let Some(constant) = constant {
                        constants.push((*value, constant));
                    }
                }
                CallArgument::Spread(_) => {}
            }
        }
        let exact = probe.solver.arguments_schema(&arguments);
        probe.constrain(exact, schema, Provenance::probe());
        let solver = probe.solver;
        if solver
            .solve()
            .iter()
            .any(|outcome| outcome.status == Status::Contradicted)
        {
            return false;
        }
        let below = |actual, expected| self.below(actual, expected);
        constants.into_iter().all(|(value, constant)| {
            let class = db
                .literal(constant)
                .and_then(|literal| db.intrinsic(literal.intrinsic()));
            let expected = expectation(solver, value, below, false)
                .and_then(|expected| solver.reify(expected).ok());
            match (class, expected) {
                (Some(class), Some(expected)) if below(expected, class) => {
                    below(constant, expected)
                }
                _ => true,
            }
        })
    }

    /// A chosen candidate's type and its class's argument: an array's element
    /// type, or any other's schema. An open one's argument is what its
    /// alternative expects of it.
    pub(super) fn candidate(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        candidate: Candidate,
    ) -> (Term, Term) {
        match candidate {
            Candidate::Closed(ty, schema) => (rule.closed(ty), rule.closed(schema)),
            Candidate::Open(alternative, bounds) => {
                let kind = self.argument_kind(class);
                let (argument, ty) = applied_term(rule.solver, rule.db, class, kind, Rest::All);
                rule.constrain(ty, alternative, Provenance::relayed());
                rule.solver.quiesce();
                let below = |actual, expected| self.below(actual, expected);
                let schema = expectation(rule.solver, argument, below, bounds).unwrap_or(argument);
                let ty = rule.term(|holes| {
                    let schema = holes.hole(schema, kind);
                    holes.apply(class, vec![schema])
                });
                (ty, schema)
            }
        }
    }

    /// Whether the element type an open alternative expects of a fresh array of
    /// `class` is more than a variable, as a binder is, found in a fork of the
    /// rule's solver that's discarded. Items checked against only a variable
    /// would be checked against what bounds it so far, so they join into the
    /// element instead, which raises the variable.
    pub(super) fn structured(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        alternative: Term,
    ) -> bool {
        let gas = Gas::default();
        let mut fork = rule.solver.fork(&gas);
        let (argument, ty) = applied_term(&mut fork, rule.db, class, Kind::Type, Rest::All);
        fork.constrain(ty, alternative, Provenance::probe());
        fork.quiesce();
        let Term::Infer(id) = argument else {
            unreachable!("a class's argument is a variable")
        };
        let bounds = fork.bounds(id);
        let mut uppers = bounds
            .upper()
            .map(|upper| fork.resolve(upper).unwrap_or(upper));
        let Some(element) = uppers.next() else {
            return false;
        };
        !matches!(element, Term::Infer(_)) && uppers.all(|other| other == element)
    }

    /// A candidate's schema, if it's solved. An open one's is found in a fork
    /// of the rule's solver that's discarded, so the variable standing for its
    /// class's argument isn't left in the rule with nothing to solve it.
    pub(super) fn candidate_schema(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        candidate: Candidate,
    ) -> Option<TypeId> {
        match candidate {
            Candidate::Closed(_, schema) => Some(schema),
            Candidate::Open(..) => {
                let (db, gas) = (rule.db, &Gas::default());
                let mut fork = rule.solver.fork(gas);
                let mut probe = Rule::new(&mut fork, db, gas);
                probe.blind = true;
                let (_, schema) = self.candidate(&mut probe, class, candidate);
                probe.solver.reify(schema).ok()
            }
        }
    }

    /// Whether a candidate's schema has an item it doesn't repeat, as a key it
    /// requires, and so gives a fresh dict a shape of its own.
    pub(super) fn shaped(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        candidate: Candidate,
    ) -> bool {
        let Some(schema) = self.candidate_schema(rule, class, candidate) else {
            return false;
        };
        // A schema family's cases are told apart by what their items are, so a dict
        // that's to fit one keeps its own
        if self.db.schema_family(schema).is_some() {
            return true;
        }
        let mut found = Vec::new();
        atoms(self.db, schema, Multiplicity::Required, &mut found);
        found.iter().any(|&(multiplicity, atom)| {
            multiplicity != Multiplicity::Repeated && !matches!(atom, Atom::Unknown)
        })
    }

    /// Which lanes of a dict a spread of `ty` can fill, positional then keyed:
    /// those of the schema it spreads, or both where that isn't known
    pub(super) fn spread_lanes(&self, spread: Option<DeclId>, ty: TypeId) -> (bool, bool) {
        let Some(spread) = spread else {
            return (true, true);
        };
        let gas = Gas::default();
        let mut solver = self.solver(&gas);
        let (schema, target) = applied_term(&mut solver, self.db, spread, Kind::Schema, Rest::All);
        solver.constrain(solver.closed(ty), target, Provenance::probe());
        default_where(&mut solver, |_| true, None);
        match solver.reify(schema) {
            Ok(schema) => self.db.schema_lanes(schema),
            Err(_) => (true, true),
        }
    }

    /// What a fresh collection of `class` can be to be `expected`, one candidate for
    /// each alternative of it that the class reaches: `class` applied to the
    /// argument that alternative gives, and that argument, of `kind`. An
    /// alternative that gives no single argument gives no candidate.
    pub(super) fn fresh_candidates(
        &self,
        class: DeclId,
        kind: Kind,
        expected: TypeId,
    ) -> Vec<(TypeId, TypeId)> {
        let key = (class, kind, expected);
        if let Some(candidates) = self.candidates.borrow().get(&key) {
            return candidates.clone();
        }
        let apply = |argument: TypeId| {
            self.db.intern(Type::Apply {
                base: self.db.intern(Type::Decl(class)),
                args: vec![Argument::Positional(argument)].into(),
                kind: Kind::Type,
            })
        };
        let argument = |expected: TypeId| {
            if let Type::Unknown(_) = self.db.ty(expected) {
                return None;
            }
            let gas = Gas::default();
            let mut solver = self.solver(&gas);
            let (argument, term) = applied_term(&mut solver, self.db, class, kind, Rest::All);
            solver.constrain(term, solver.closed(expected), Provenance::probe());
            let outcomes = solver.solve();
            if outcomes
                .iter()
                .any(|outcome| outcome.status == Status::Contradicted)
            {
                return None;
            }
            let decided = outcomes
                .iter()
                .all(|outcome| outcome.status == Status::Proven);
            let argument = expectation(&solver, argument, |a, b| self.below(a, b), false)
                .and_then(|argument| solver.reify(argument).ok())
                .filter(|&ty| !matches!(self.db.ty(ty), Type::Unknown(_)))?;
            // An alternative that waits for the argument, as a protocol judged
            // by its members does, may bound it and still not take the class,
            // so it gives a candidate only if it takes the class with that
            // argument
            if !decided {
                let gas = Gas::default();
                let mut solver = self.solver(&gas);
                let applied = solver.closed(apply(argument));
                solver.constrain(applied, solver.closed(expected), Provenance::probe());
                if solver
                    .solve()
                    .iter()
                    .any(|outcome| outcome.status != Status::Proven)
                {
                    return None;
                }
            }
            Some(argument)
        };
        let mut alternatives = Vec::new();
        if !self.expand(expected, &mut alternatives) {
            alternatives = vec![Some(expected)];
        }
        let mut arguments: Vec<TypeId> = Vec::new();
        for argument in alternatives.into_iter().flatten().filter_map(argument) {
            if !arguments.contains(&argument) {
                arguments.push(argument);
            }
        }
        let candidates: Vec<_> = arguments
            .into_iter()
            .map(|argument| (apply(argument), argument))
            .collect();
        self.candidates.borrow_mut().insert(key, candidates.clone());
        candidates
    }

    /// The one candidate of [`Flow::fresh_candidates`], if there's exactly one
    pub(super) fn fresh_expected(
        &self,
        class: DeclId,
        kind: Kind,
        expected: TypeId,
    ) -> Option<(TypeId, TypeId)> {
        match self.fresh_candidates(class, kind, expected)[..] {
            [candidate] => Some(candidate),
            _ => None,
        }
    }
}
impl Eval<'_, '_, '_> {
    /// A collection literal of a designated class. An array expected to have an
    /// element type has it, and each item, whether a comprehension repeats it or
    /// not, is checked against it; otherwise its items join into its element
    /// type. A dict, tuple or `Pack` whose expectation chooses a schema has it,
    /// and its items are checked against it; otherwise its schema is its items'.
    /// A union expects several schemas of one; it takes the one its items fit,
    /// or else the one its keys do, and its items held back take what that
    /// schema expects of them. Neither a tuple nor a `Pack` has a vertical form,
    /// so neither holds a comprehension. With an expected type, the collection
    /// types the `do` blocks among its items.
    pub(in super::super) fn collection(&mut self, expr: &Expr, expected: Option<Expect>) -> TypeId {
        let ExprKind::Collection { kind, .. } = &expr.kind else {
            unreachable!("a collection")
        };
        let expected_ty = expected.map(Expect::ty);
        let soft = expected.is_some_and(Expect::is_hint);
        let fresh = self.flow.fresh(
            *kind,
            self.flow.designated(collection_role(*kind)),
            expected_ty,
        );
        let prepared = self.prepare_collection_with(expr, Some(&fresh), soft);
        if let Some(ty) = self.flow.unchecked_collection(self.at, &prepared) {
            return ty;
        }
        let seed = match (prepared.kind, soft) {
            (Collection::Array, false) => fresh.array.map(|(ty, _)| ty).or(expected_ty),
            _ => expected_ty,
        };
        let seed = seed.map(|ty| {
            if soft {
                Expect::Hint(ty)
            } else {
                Expect::Exact(ty)
            }
        });
        self.flow
            .conclude_expect(self.at, prepared.span, seed, |flow, rule| {
                let expected = expected_ty.map(|ty| rule.closed(ty));
                vec![flow.collection_term(rule, &prepared, expected, None).0]
            })[0]
    }

    /// A collection's items, evaluated against what `fresh` says is expected of
    /// them. A dict, tuple or `Pack` with candidates holds back the items that
    /// take an expectation until its schema is chosen, then gives them the
    /// schema's.
    /// Without `fresh`, the collection is itself held back: its items that take
    /// an expectation are held back too, and it types its `do` blocks.
    pub(super) fn prepare_collection(
        &mut self,
        expr: &Expr,
        fresh: Option<&Fresh>,
    ) -> PreparedCollection {
        self.prepare_collection_with(expr, fresh, false)
    }

    fn prepare_collection_with(
        &mut self,
        expr: &Expr,
        fresh: Option<&Fresh>,
        soft: bool,
    ) -> PreparedCollection {
        let ExprKind::Collection { kind, items, .. } = &expr.kind else {
            unreachable!("a collection")
        };
        let params = (!soft)
            .then(|| fresh.and_then(|fresh| fresh.array))
            .flatten()
            .map(|(_, element)| Params {
                rest: Some(element),
                ..Params::default()
            });
        let (contextual, hold) = match fresh {
            Some(fresh) => (
                fresh.expected.is_some(),
                !fresh.candidates.is_empty() || (soft && fresh.array.is_some()),
            ),
            None => (true, true),
        };
        let values = self.values(items, params.as_ref(), contextual, hold);
        PreparedCollection {
            kind: *kind,
            class: self.flow.designated(collection_role(*kind)),
            values,
            span: expr.span,
        }
    }
}
/// The designated class a collection literal is
fn collection_role(kind: Collection) -> Designated {
    match kind {
        Collection::Array => Designated::Array,
        Collection::Dict => Designated::Dict,
        Collection::Record => Designated::Record,
        Collection::Tuple => Designated::Intrinsic(Intrinsic::Tuple),
        Collection::Pack => Designated::Pack,
    }
}
/// The constraints of a collection of `class` with `values`, as `shape` says to
/// build it. Returns the term standing for its type.
pub(super) fn collection_constraint<'p>(
    rule: &mut Rule<'_, '_, 'p>,
    values: &'p Values,
    class: DeclId,
    shape: Shape,
    spread: Option<DeclId>,
    span: Span,
) -> Term {
    let unknown = rule.db.unknown();
    match shape {
        Shape::Array(expected) => {
            // An array expected to have an element type has it, and each item is
            // checked against it where it is. Otherwise its items join into its
            // element, and an empty array's element is the least that what it's
            // in allows.
            let element = match (expected, values.values.is_empty()) {
                (Some(expected), _) => expected,
                (None, true) => rule.solver.infer_fresh(Kind::Type, Rest::All),
                (None, false) => rule.solver.infer(),
            };
            let checked = |span| match expected {
                Some(_) => checked_item(span),
                None => Provenance::relayed(),
            };
            for placed in &values.values {
                match placed.value {
                    Value::Pos(ty, span) => rule.constrain(rule.closed(ty), element, checked(span)),
                    Value::Lambda(at, ref lambda, span) => {
                        let term = rule.lambda(lambda, span);
                        let element = match at {
                            ItemAt::Positional => element,
                            ItemAt::Keyword(_) | ItemAt::Pair(..) => rule.closed(unknown),
                        };
                        rule.constrain(term, element, checked(span));
                    }
                    Value::Spread(ty, span) => {
                        let schema = rule.term(|holes| {
                            let element = holes.hole(element, Kind::Type);
                            holes.schema(vec![item(
                                Multiplicity::Repeated,
                                Element::Positional(element),
                            )])
                        });
                        spread_into(rule, spread, ty, schema, span);
                    }
                    Value::Key(..) | Value::Pair(..) => {
                        rule.constrain(rule.closed(unknown), element, Provenance::infallible());
                    }
                    Value::Alike(_, span) => {
                        let term = rule.positional(values, &placed.value, placed.group.is_some());
                        rule.constrain(term, element, checked(span));
                    }
                    Value::Held(at, index, span) => {
                        let term = rule.hold(&values.held[index], placed.group.is_some());
                        let element = match at {
                            ItemAt::Positional => element,
                            ItemAt::Keyword(_) | ItemAt::Pair(..) => rule.closed(unknown),
                        };
                        rule.constrain(term, element, checked(span));
                    }
                }
            }
            rule.term(|holes| {
                let element = holes.hole(element, Kind::Type);
                holes.apply(class, vec![element])
            })
        }
        // What's expected of a dict checks its items one by one, where joining
        // them would lose which is where
        Shape::Chosen(ty, schema) => {
            let (arguments, _) = rule.arguments(values, spread);
            let exact = rule.solver.arguments_schema(&arguments);
            rule.constrain(exact, schema, checked_item(span));
            ty
        }
        Shape::SoftChosen(ty, schema) => {
            let (arguments, _) = rule.arguments(values, spread);
            let exact = rule.solver.arguments_schema(&arguments);
            rule.constrain(exact, schema, Provenance::relayed());
            ty
        }
        // A tuple's or `Pack`'s items are its schema's, which is reported as
        // the collection it is
        Shape::Fitted(ty) => {
            let (arguments, _) = rule.arguments(values, spread);
            let exact = rule.solver.arguments_schema(&arguments);
            let found = rule.term(|holes| {
                let schema = holes.hole(exact, Kind::Schema);
                holes.apply(class, vec![schema])
            });
            rule.constrain(found, ty, checked_item(span));
            ty
        }
        Shape::Empty => {
            let schema = rule.solver.infer_fresh(Kind::Schema, Rest::All);
            rule.constrain_empty(schema, actual(OriginKind::Empty, span));
            rule.term(|holes| {
                let schema = holes.hole(schema, Kind::Schema);
                holes.apply(class, vec![schema])
            })
        }
        // Positional items stay positional, as they were written: only an
        // explicit key is a key
        Shape::Dict {
            positional: has_positional,
            keyed: has_keyed,
            record,
        } => {
            let positional = rule.solver.infer();
            let keys = rule.solver.infer();
            let entries = rule.solver.infer();
            let sym = record.then(|| rule.db.intrinsic(Intrinsic::Sym)).flatten();
            let entry = |rule: &mut Rule<'_, '_, '_>, key: TypeId, value: Term| {
                rule.constrain(rule.closed(key), keys, Provenance::relayed());
                rule.constrain(value, entries, Provenance::relayed());
            };
            let checked_entry =
                |rule: &mut Rule<'_, '_, '_>, key: TypeId, key_span: Span, value: Term| {
                    if let Some(sym) = sym {
                        rule.constrain(
                            rule.closed(key),
                            rule.closed(sym),
                            actual(OriginKind::Misfit(Misfit::Sym), key_span),
                        );
                    }
                    entry(rule, key, value);
                };
            let lanes = |holes: &mut Holes<'_>, has_positional: bool, has_keyed: bool| {
                let mut items = Vec::new();
                if has_positional {
                    let element = holes.hole(positional, Kind::Type);
                    items.push(item(Multiplicity::Repeated, Element::Positional(element)));
                }
                if has_keyed {
                    let key = holes.hole(keys, Kind::Type);
                    let value = holes.hole(entries, Kind::Type);
                    items.push(item(Multiplicity::Repeated, Element::Keyed { key, value }));
                }
                holes.schema(items)
            };
            // A key written in a dict literal is a term, which decays as its value would
            let symbol = |name| rule.db.intern(Type::Fresh(Literal::Sym(name)));
            for placed in &values.values {
                match placed.value {
                    Value::Pos(ty, _) => {
                        rule.constrain(rule.closed(ty), positional, Provenance::relayed())
                    }
                    Value::Key(name, ty, _) => entry(rule, symbol(name), rule.closed(ty)),
                    Value::Alike(..) => {
                        let term = rule.positional(values, &placed.value, placed.group.is_some());
                        rule.constrain(term, positional, Provenance::relayed());
                    }
                    Value::Pair(key_type, ty, key_span) => {
                        checked_entry(rule, key_type, key_span, rule.closed(ty))
                    }
                    Value::Lambda(at, ref lambda, span) => {
                        let term = rule.lambda(lambda, span);
                        match at {
                            ItemAt::Positional => {
                                rule.constrain(term, positional, Provenance::relayed())
                            }
                            ItemAt::Keyword(key) => entry(rule, symbol(key), term),
                            ItemAt::Pair(key, key_span) => checked_entry(rule, key, key_span, term),
                        }
                    }
                    // A record literal always has a positional lane, and a
                    // dict never does
                    Value::Spread(ty, span) => {
                        let schema = rule.term(|holes| lanes(holes, has_positional, true));
                        spread_into(rule, spread, ty, schema, span);
                    }
                    Value::Held(at, index, _) => {
                        let term = rule.hold(&values.held[index], placed.group.is_some());
                        match at {
                            ItemAt::Positional => {
                                rule.constrain(term, positional, Provenance::relayed())
                            }
                            ItemAt::Keyword(key) => entry(rule, symbol(key), term),
                            ItemAt::Pair(key, key_span) => checked_entry(rule, key, key_span, term),
                        }
                    }
                }
            }
            rule.term(|holes| {
                let schema = lanes(holes, has_positional, has_keyed);
                holes.apply(class, vec![schema])
            })
        }
        Shape::Items(lanes) => {
            let mut elements = Vec::new();
            for placed in &values.values {
                match placed.value {
                    Value::Lambda(at, ref lambda, span) => {
                        let key = match at {
                            ItemAt::Positional => None,
                            ItemAt::Keyword(key) => Some(key),
                            ItemAt::Pair(..) => unreachable!("a tuple or `Pack` has no pairs"),
                        };
                        elements.push((key, rule.lambda(lambda, span), Kind::Type));
                    }
                    Value::Pos(ty, _) => {
                        let var = rule.solver.infer();
                        rule.constrain(rule.closed(ty), var, Provenance::relayed());
                        elements.push((None, var, Kind::Type));
                    }
                    Value::Key(key, ty, _) => {
                        let var = rule.solver.infer();
                        rule.constrain(rule.closed(ty), var, Provenance::relayed());
                        elements.push((Some(key), var, Kind::Type));
                    }
                    Value::Spread(ty, span) => {
                        let schema = rule.solver.infer_kind(Kind::Schema, lanes);
                        spread_into(rule, spread, ty, schema, span);
                        elements.push((None, schema, Kind::Schema));
                    }
                    Value::Held(at, index, _) => {
                        let term = rule.hold(&values.held[index], placed.group.is_some());
                        let var = rule.solver.infer();
                        rule.constrain(term, var, Provenance::relayed());
                        let key = match at {
                            ItemAt::Positional => None,
                            ItemAt::Keyword(key) => Some(key),
                            ItemAt::Pair(..) => unreachable!("a tuple or `Pack` has no pairs"),
                        };
                        elements.push((key, var, Kind::Type));
                    }
                    Value::Alike(..) => {
                        let term = rule.positional(values, &placed.value, placed.group.is_some());
                        elements.push((None, term, Kind::Type));
                    }
                    Value::Pair(..) => unreachable!("a tuple or `Pack` has no pairs"),
                }
            }
            rule.term(|holes| {
                let items = elements
                    .iter()
                    .map(|&(key, var, kind)| {
                        let hole = holes.hole(var, kind);
                        let element = match (key, kind) {
                            (_, Kind::Schema) => Element::Include(hole),
                            (Some(key), _) => Element::Keyed {
                                key: holes.db.intern(Type::Literal(Literal::Sym(key))),
                                value: hole,
                            },
                            (None, _) => Element::Positional(hole),
                        };
                        item(Multiplicity::Required, element)
                    })
                    .collect();
                let schema = holes.schema(items);
                holes.apply(class, vec![schema])
            })
        }
    }
}
