//! Checking rules. Each run of a rule solves its constraints with a fresh solver,
//! and only reified types leave it.
//!
//! The rules, each documented where it's made:
//!
//! - a call ([`Eval::call`]), including a value called through its `(call)`
//!   ([`Eval::call_value`]) and an overloaded callee, whose overloads the solver
//!   chooses among by trials;
//! - a member use, operator, index or constructor (see [`super::member`]);
//! - a collection literal ([`Eval::collection`]), and a comprehension's items,
//!   passed as often as its `for` and `if` tree says ([`Eval::gather`]);
//! - a template ([`Eval::fmt_seq`]), an interpolation ([`Eval::fmt`]) and a
//!   binary string ([`Eval::bin_concat`]);
//! - a `for` item, through the iteratee's `(iter)` and `(next)`, and an
//!   unpacking pattern ([`Flow::unpack`]).
//!
//! What a rule's arguments are expected to be comes from its callee's
//! parameters. A type fixed before the fixed point, such as a local's
//! annotation, a def's declared result, or a parameter that doesn't mention the
//! callee's binders, bounds the rule's result as an expectation root (see
//! [`Solver::expect`]), whose contradictions are left to whatever expects it.
//!
//! A rule contributes its results only once it's decided: solved without
//! contradiction, with every result solved without defaulting. Until then it
//! contributes bottom, which adds nothing and never has to be retracted. When the
//! queue empties, the earliest block of each function whose latest run left a rule
//! undecided runs again, once, defaulting the unsolved variables of each rule it
//! leaves undecided, upstream first; a variable with no lower bounds becomes
//! dynamic, and a `do` block's result that isn't known yet is bottom. A rule
//! that such a run is the first to pass its `do` blocks anything from is left
//! once more, for those blocks to run with it. The final pass defaults every
//! rule it leaves undecided. A rule's results are its latest
//! run's: the analysis converges because the joins at block entries and
//! accumulators widen.
//!
//! A value of bottom type is never produced, so a rule with such an input doesn't
//! run: its results are bottom. An item of a comprehension is the exception, since
//! bottom only says that it occurs zero times.
//!
//! An argument held back, as a collection literal that a generic callee's
//! parameter would expect something of, is evaluated as far as it can be when
//! it's met, and finished as a sub-rule of its call's rule: made in a fork of
//! the rule's solver once what the rule makes is solved, toward what that
//! expects of it with the call's binders still open, and taken over by the rule
//! (see [`Flow::release`]). Its checks are the rule's, and only the rule
//! defaults, but in a run that defaults, each sub-rule first defaults its own
//! variables, as a rule of its own would.
//!
//! A call whose callee is intensionally diverging (every signature it reaches
//! declares `-> Never`) ends the path of the step or terminal making it (see
//! [`Flow::diverge`]). It's decided never to return only if its rule is decided
//! and doesn't take a `do` block's result that isn't known yet to be bottom. A
//! union's alternatives end it only if they all do, as do a comprehension `if`'s
//! branches, and a comprehension `for`'s body, which may run no times, never
//! does.
mod blame;
mod call;
mod collection;
mod fmt;
mod gather;
mod unpack;

pub(super) use call::{Call, passed_signature};
pub(super) use unpack::{format_reason, map_pattern_items};

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    At, Detail, Flow, Role, Seen, Template,
    problem::{Misfit, Problem},
};
use crate::{
    diag::{INVALID_SPAN, Span},
    typeck::{
        cfg::{Expect, VarId},
        solver::{
            Gas, InferVarId, ObligationId, Origin, OriginKind, Outcome, Provenance, Residual,
            Solver, Status, Term,
        },
        types::{
            Argument, BoundRef, Database, DeclId, Element, Kind, Multiplicity, Rest, SchemaItem,
            Type, TypeId, UnionMember, Variance,
        },
    },
};

use blame::{Blame, diagnosed, misfit_argument};
use call::{Hole, Lambda, Prepared};
use gather::{ItemAt, Value, Values};
/// Where a constraint's actual side comes from, with nothing said of its
/// expected side
fn actual(kind: OriginKind, span: Span) -> Provenance {
    Provenance {
        actual: Some(Origin::local(kind, span)),
        expected: None,
    }
}
/// Cross-sub-rule accumulators carried between a rule and its held-argument
/// sub-rules (see [`Flow::sub_rule`])
#[derive(Default)]
struct RuleState {
    /// The variables standing for what a call passes the `do` blocks it's given,
    /// by the signature variable each joins into
    passed: Vec<(VarId, Term)>,
    /// The variables standing for the results of `do` blocks not yet known, by
    /// each block's result variable
    pending: Vec<(VarId, Term)>,
    /// The variables standing for the results of `do` blocks, by each block's
    /// result variable, whose upper bounds are what's expected of them
    expecting: Vec<(VarId, Term)>,
    /// The calls held back, by the variable standing for each one's result,
    /// its call obligation, its span, and whether it may occur zero times: a
    /// result that's bottom from an intensionally diverging callee (or an
    /// undecided rule) ends the path, and unless it may not occur, means the
    /// whole isn't produced
    calls: Vec<(Term, ObligationId, Span, bool)>,
    /// The call obligation of the rule's own top-level call, if any
    root_call: Option<ObligationId>,
    /// What the final pass logs once it's solved: the `do` blocks and
    /// arguments held back that it types, and the calls written in source that
    /// it checks
    logged: Vec<Pending>,
    /// For each check made in an argument held back, the bounds that argument,
    /// and each it's held back in, takes from what it's expected to be (see
    /// [`Flow::sub_rule`]): what derives from them is the argument's to report,
    /// not the check's
    isolated: FxHashMap<ObligationId, Vec<ObligationId>>,
    /// The obligations of expectation roots in this rule (see [`Solver::expect`]),
    /// whose derived contradictions are left to whatever expects the value
    expectations: Vec<ObligationId>,
    /// The running `do` block's output, when its writes infer its items
    output: Option<Shared>,
}

/// A rule's constraints, as they are made
struct Rule<'s, 'a, 'p> {
    solver: &'s mut Solver<'a>,
    db: &'a Database,
    /// The budget of the run it's made for, which its sub-rules share
    gas: &'a Gas,
    state: RuleState,
    /// The arguments held back, to be released once what's made so far is
    /// solved (see [`Flow::release`])
    held: Vec<Held<'p>>,
    /// Whether it's made for a final pass that logs facts
    logging: bool,
    /// Whether what it makes is held back in a `for`, so it may occur zero
    /// times
    repeated: bool,
    /// Whether it's made for a run that defaults, so each sub-rule defaults
    /// its own variables, as a rule of its own would
    defaulting: bool,
    /// Whether a `do` block's result is left to a variable even once it's known,
    /// so that choosing a fresh dict's schema doesn't depend on it
    blind: bool,
    /// Whether this rule's expectation is a soft hint synthesized from a pattern
    /// rather than an explicit annotation
    soft: bool,
    /// Each variable standing for the output of a `do` block it's given whose
    /// template joins several expectations, with each of the template's sinks
    /// applied to the block's items (see [`Rule::relate_written`])
    opened: Vec<(Term, Vec<Term>)>,
}

/// The output of a `do` block whose writes infer its items (see [`Template`]),
/// as every call of a step passes it: its template's body applied to a variable
/// for each item, which the step's calls share, so that one held back bounds
/// it as any other does
struct Shared {
    body: TypeId,
    items: Vec<Term>,
    /// The calls passed it, by obligation, with their spans
    calls: Vec<(ObligationId, Span)>,
}

/// What a rule's final run logs once it's solved
#[derive(Clone, Copy)]
enum Pending {
    /// A `do` block's or an argument held back's value, by the variable
    /// standing for it
    Value(Term, Span),
    /// A call's callee, by its constraint's obligation, with the overload a
    /// callee standing for one is of
    Callee(ObligationId, Span),
}

impl Pending {
    /// What it logs, as `solver` solved it, with `reify` giving a term's type,
    /// or `None` while that's not known
    fn resolve(
        self,
        solver: &Solver<'_>,
        reify: impl Fn(Term) -> Option<TypeId>,
    ) -> Option<(Span, Role, Seen)> {
        match self {
            Pending::Value(term, span) => Some((span, Role::Value, Seen::ty(reify(term)?))),
            Pending::Callee(obligation, span) => {
                let (callee, overload) = solver.called(obligation)?;
                let mut seen = Seen::ty(reify(callee)?);
                if let Some(index) = overload {
                    let index = u32::try_from(index).expect("an overload's index fits");
                    seen.detail = Detail::Overload(index);
                }
                Some((span, Role::Callee, seen))
            }
        }
    }
}

/// An argument held back, with the variable standing for it
#[derive(Clone, Copy)]
struct Held<'p> {
    prepared: &'p Prepared,
    term: Term,
    /// Whether it's in a `for`, so it may occur zero times
    repeated: bool,
}

impl<'s, 'a, 'p> Rule<'s, 'a, 'p> {
    fn new(solver: &'s mut Solver<'a>, db: &'a Database, gas: &'a Gas) -> Self {
        Rule {
            solver,
            db,
            gas,
            state: RuleState::default(),
            held: Vec::new(),
            logging: false,
            repeated: false,
            defaulting: false,
            blind: false,
            soft: false,
            opened: Vec::new(),
        }
    }

    fn constrain(&mut self, actual: Term, expected: Term, provenance: Provenance) {
        self.solver.constrain(actual, expected, provenance);
    }

    /// Bound `actual` above by an expectation `expected`, recording its
    /// obligation so contradictions derived from it are never blamed on this rule
    fn expect(&mut self, actual: Term, expected: Term, span: Span) {
        let provenance = Provenance {
            actual: None,
            expected: Some(Origin::local(OriginKind::ExpectedResult, span)),
        };
        let id = self.solver.expect(actual, expected, provenance);
        self.state.expectations.push(self.solver.obligation(id));
    }

    /// Constrain `schema` to admit the empty schema, once it's solved
    fn constrain_empty(&mut self, schema: Term, provenance: Provenance) {
        self.solver.constrain_empty(schema, provenance);
    }

    fn closed(&self, ty: TypeId) -> Term {
        self.solver.closed(ty)
    }

    /// A `do` block's function type, with a fresh variable in each hole, its
    /// value at `span`
    fn lambda(&mut self, lambda: &Lambda, span: Span) -> Term {
        let (ty, holes) = match (self.blind, &lambda.blinded) {
            (true, Some((ty, holes))) => (*ty, holes),
            _ => (lambda.ty, &lambda.holes),
        };
        let group: Vec<Term> = holes
            .iter()
            .map(|hole| match hole {
                Hole::Passed(var) => {
                    let term = self.solver.infer();
                    self.state.passed.push((*var, term));
                    term
                }
                Hole::Result(var) => {
                    let term = self.solver.infer();
                    self.state.pending.push((*var, term));
                    self.state.expecting.push((*var, term));
                    term
                }
                Hole::Written(template, written) => self.written(template, written),
            })
            .collect();
        let empty = self.solver.empty_environment();
        // Its known result doesn't choose among alternatives either
        let twin = match (self.blind, &lambda.blinded) {
            (false, Some((blinded, _))) => {
                let mut twin = group.clone();
                twin.push(self.solver.infer());
                let environment = self.solver.environment(empty, twin);
                Some(self.solver.view(*blinded, environment))
            }
            _ => None,
        };
        let environment = self.solver.environment(empty, group);
        let term = self.solver.view(ty, environment);
        if let Some(twin) = twin {
            self.solver.blind(term, twin);
        }
        if self.logging {
            self.state.logged.push(Pending::Value(term, span));
        }
        term
    }

    /// A `do` block's output whose writes infer its items: its template, applied
    /// to a variable for each item above what the block wrote to it. Until it
    /// writes any, it's a variable nothing else bounds, so what's expected of it
    /// is solved as it would be without the block.
    fn written(&mut self, template: &Template, written: &[(TypeId, Vec<Span>)]) -> Term {
        let bottom = self.db.bottom();
        if written.iter().all(|&(ty, _)| ty == bottom) {
            return self.solver.infer();
        }
        let items: Vec<Term> = template
            .kinds
            .iter()
            .zip(written)
            .map(|(&kind, (ty, spans))| {
                let item = self.solver.infer_kind(kind, Rest::All);
                if *ty != bottom {
                    let span = spans.first().copied().unwrap_or(INVALID_SPAN);
                    let written = OriginKind::Written(spans.clone().into());
                    let provenance = Provenance {
                        actual: Some(Origin::local(written, span)),
                        expected: None,
                    };
                    self.constrain(self.closed(*ty), item, provenance);
                }
                item
            })
            .collect();
        let environment = self.solver.empty_environment();
        let environment = self.solver.environment(environment, items);
        let sinks: Vec<TypeId> = match self.db.ty(template.sink) {
            Type::Union(members) => members
                .iter()
                .map(|member| match *member {
                    UnionMember::Type(ty) => ty,
                    _ => unreachable!("a template's sinks are types"),
                })
                .collect(),
            _ if template.sink == template.body => {
                return self.solver.view(template.body, environment);
            }
            _ => vec![template.sink],
        };
        // Its body is a union, and what's expected of the block would have to
        // choose a member of it. The expectations are related to its sinks
        // once they're known instead.
        let sinks = sinks
            .into_iter()
            .map(|sink| self.solver.view(sink, environment))
            .collect();
        let output = self.solver.infer();
        self.opened.push((output, sinks));
        output
    }

    /// Relate what's expected of each `do` block's output whose template joins
    /// several expectations to its sinks, so that what the block wrote
    /// reaches each sink's items. Only an expectation of a sink's class is
    /// related to it: the others are closed, and the block's writes were
    /// checked against them.
    fn relate_written(&mut self) {
        if self.opened.is_empty() {
            return;
        }
        self.solver.quiesce();
        for (output, sinks) in std::mem::take(&mut self.opened) {
            let Term::Infer(id) = output else {
                unreachable!("an output is a variable")
            };
            let base = |term| match self.solver.resolve(term) {
                Ok(Term::View(view)) => match *self.db.ty(view.ty) {
                    Type::Apply { base, .. } => Some(base),
                    _ => None,
                },
                _ => None,
            };
            let lower: Vec<Term> = self.solver.bounds(id).lower().collect();
            let related: Vec<(Term, Term)> = sinks
                .iter()
                .flat_map(|&sink| {
                    let expected = lower.iter().filter(move |&&term| base(term) == base(sink));
                    expected.map(move |&expected| (expected, sink))
                })
                .collect();
            for (expected, sink) in related {
                self.constrain(expected, sink, Provenance::relayed());
            }
        }
        self.solver.quiesce();
    }

    /// A fresh variable standing for an argument held back, above what it's
    /// known to be already
    fn hold(&mut self, prepared: &'p Prepared, repeated: bool) -> Term {
        let term = self.solver.infer();
        if self.logging {
            let value = prepared.span().map(|span| Pending::Value(term, span));
            self.state.logged.extend(value);
        }
        self.held.push(Held {
            prepared,
            term,
            repeated: repeated || self.repeated,
        });
        if let Some(preview) = prepared.preview() {
            let provenance = prepared.provenance();
            self.constrain(self.closed(preview), term, provenance);
        }
        term
    }

    /// The term of a positional item an `if`'s branches can join (see
    /// [`Value::joins`])
    fn positional(&mut self, values: &'p Values, value: &'p Value, repeated: bool) -> Term {
        match *value {
            Value::Pos(ty, _) => self.closed(ty),
            Value::Lambda(ItemAt::Positional, ref lambda, span) => self.lambda(lambda, span),
            Value::Held(ItemAt::Positional, index, _) => self.hold(&values.held[index], repeated),
            Value::Alike(ref alternatives, _) => {
                let var = self.solver.infer();
                for alternative in alternatives {
                    let term = self.positional(values, alternative, repeated);
                    self.constrain(term, var, Provenance::relayed());
                }
                var
            }
            _ => unreachable!("a positional item an `if`'s branches join"),
        }
    }

    /// A term for the type `build` makes, whose holes the terms it passes fill
    fn term(&mut self, build: impl FnOnce(&mut Holes<'a>) -> TypeId) -> Term {
        let mut holes = Holes {
            db: self.db,
            group: Vec::new(),
        };
        let ty = build(&mut holes);
        let environment = self
            .solver
            .environment(self.solver.empty_environment(), holes.group);
        self.solver.view(ty, environment)
    }
}
/// A run of a rule (see [`Flow::decide`])
struct Run<'g> {
    solver: Solver<'g>,
    results: Vec<Term>,
    state: RuleState,
    outcomes: Vec<Outcome>,
    /// The results waited on that are expected something mentioning what only
    /// they would give, which is taken to be bottom until they're known, and
    /// so isn't expected of them
    starved: FxHashSet<VarId>,
}

impl Run<'_> {
    /// Whether any of the first `count` outcomes has `status`
    fn any(&self, count: usize, status: Status) -> bool {
        self.outcomes[..count]
            .iter()
            .any(|outcome| outcome.status == status)
    }
}

/// Builds a type with holes: bound references at depth 0 into a group of terms
struct Holes<'a> {
    db: &'a Database,
    group: Vec<Term>,
}

impl Holes<'_> {
    fn hole(&mut self, term: Term, kind: Kind) -> TypeId {
        self.group.push(term);
        self.db.intern(Type::Bound {
            reference: BoundRef::new(0, self.group.len() - 1),
            kind,
        })
    }

    /// A class applied to one argument for each of its binders
    fn apply(&self, class: DeclId, args: Vec<TypeId>) -> TypeId {
        self.db.intern(Type::Apply {
            base: self.db.intern(Type::Decl(class)),
            args: args.into_iter().map(Argument::Positional).collect(),
            kind: Kind::Type,
        })
    }

    fn schema(&self, items: Vec<SchemaItem>) -> TypeId {
        self.db.intern(Type::Schema(items.into()))
    }
}

fn item(multiplicity: Multiplicity, element: Element) -> SchemaItem {
    SchemaItem {
        multiplicity,
        element,
    }
}
/// What a run of a rule concludes (see [`Flow::decide`])
struct Decision {
    /// Its results
    values: Vec<TypeId>,
    /// Whether they're decided
    decided: bool,
    /// Whether the rule's top-level call intensionally diverges (`-> Never`)
    diverges: bool,
}

/// Phase 4 output of [`Flow::decide`], carried from [`Flow::reify_decision`]
/// into [`Flow::commit_decision`]
struct Reified {
    values: Vec<TypeId>,
    decided: bool,
    apart: FxHashSet<ObligationId>,
    left: bool,
}
impl<'a> Flow<'a, '_> {
    /// Run a rule: solve the constraints `build` makes and conclude its results in
    /// this context, replacing what its earlier runs concluded. Once the rule
    /// is made, `expected` bounds its first result above. A rule left
    /// undecided is solved again with defaulting if its block defaults, or in the
    /// final pass; otherwise it marks its block undecided. Defaulting takes a `do`
    /// block's result that isn't known yet to be bottom: the block never completes,
    /// until its result grows and runs the rule again.
    fn conclude<'p>(
        &mut self,
        at: At,
        span: Span,
        expected: Option<TypeId>,
        build: impl Fn(&Self, &mut Rule<'_, '_, 'p>) -> Vec<Term>,
    ) -> Vec<TypeId> {
        self.decide_with(at, span, expected.map(Expect::Exact), &build)
            .values
    }

    /// Run a rule as [`Flow::conclude`] does, carrying whether `expected` is an
    /// exact annotation or a soft pattern hint
    fn conclude_expect<'p>(
        &mut self,
        at: At,
        span: Span,
        expected: Option<Expect>,
        build: impl Fn(&Self, &mut Rule<'_, '_, 'p>) -> Vec<Term>,
    ) -> Vec<TypeId> {
        self.decide_with(at, span, expected, &build).values
    }

    fn decide<'p>(
        &mut self,
        at: At,
        span: Span,
        expected: Option<TypeId>,
        build: &dyn Fn(&Self, &mut Rule<'_, '_, 'p>) -> Vec<Term>,
    ) -> Decision {
        self.decide_with(at, span, expected.map(Expect::Exact), build)
    }

    /// Run a rule as [`Flow::conclude`] does, also saying whether its results are
    /// decided: solved, or defaulted without an unresolved check and without
    /// taking a `do` block's result that it waits on to be bottom. It waits on
    /// one that isn't known yet only where what it concludes can mention it;
    /// otherwise the result is bottom at once, the rule's block doesn't run
    /// again when it's known, and the final pass checks it. A decided
    /// bottom is a value that's never produced, where an undecided one only
    /// stands in for what isn't known yet. It also says which results are a
    /// bottom that defaulting chose (see [`Solver::chosen`]).
    ///
    /// Each run solves what `build` makes before releasing the arguments it
    /// holds back, each as a sub-rule (see [`Flow::release`]). The rule is made
    /// once: defaulting, when a round left it to default or the pass observes,
    /// and otherwise without, which leaves one that isn't decided to a round.
    /// `expected` bounds the first result without choosing how
    /// it's made (see [`Solver::expect`]). What contradicts it is left to
    /// whatever expects it, which checks the result as it's found apart from
    /// that bound, so a value that doesn't fit what's expected of it is
    /// reported where it's checked against that, rather than taking it as its
    /// type. A call held back whose result is bottom ends the path, and means
    /// the whole isn't produced unless it's in a `for`.
    fn decide_with<'p>(
        &mut self,
        at: At,
        span: Span,
        expected: Option<Expect>,
        build: &dyn Fn(&Self, &mut Rule<'_, '_, 'p>) -> Vec<Term>,
    ) -> Decision {
        let gas = Gas::default();
        let template = self.step_template(at);
        // A rule a round left to default, or one in a run that observes, is made
        // defaulting at once: one that's decided without a default is made the
        // same either way
        let default =
            self.worklist.defaulted.contains(&(at.block, at.ctx, span)) || self.observing();
        let run = self.build_rule(&gas, span, expected, default, template.as_ref(), build);
        let mut reified = self.reify_decision(at, span, default, &run);
        // What a run that ran out of budget concludes is only what it got to,
        // and joins what it passes as any run's does, so the final pass reports
        // that the call couldn't be checked, whichever run ran out
        if gas.is_exhausted() {
            self.worklist.exhausted.insert(span);
        }
        if self.observing() && self.worklist.exhausted.contains(&span) {
            self.undecided(span, Residual::Exhausted);
        }
        let diverges = self.commit_decision(at, span, run, &mut reified);
        Decision {
            values: reified.values,
            decided: reified.decided,
            diverges,
        }
    }

    /// Phase 1–3 of [`Flow::decide`]: build the rule's constraints, release
    /// held arguments, prune unwaited pending lambda results, and solve or
    /// default.
    fn build_rule<'g, 'p>(
        &self,
        gas: &'g Gas,
        span: Span,
        expected: Option<Expect>,
        default: bool,
        template: Option<&Template>,
        build: &dyn Fn(&Self, &mut Rule<'_, '_, 'p>) -> Vec<Term>,
    ) -> Run<'g>
    where
        'a: 'g,
    {
        let mut solver = self.solver(gas);
        // Made before anything forks, so that every call, held back
        // or not, shares them
        let output = template.map(|template| {
            let items = template
                .kinds
                .iter()
                .map(|&kind| solver.infer_kind(kind, Rest::All))
                .collect();
            Shared {
                body: template.body,
                items,
                calls: Vec::new(),
            }
        });
        let mut rule = Rule {
            defaulting: default,
            logging: self.logging && self.observing(),
            soft: expected.is_some_and(Expect::is_hint),
            state: RuleState {
                output,
                ..RuleState::default()
            },
            ..Rule::new(&mut solver, self.db, gas)
        };
        let results = build(self, &mut rule);
        if let Some(expected) = expected {
            let expected = rule.closed(expected.ty());
            rule.expect(results[0], expected, span);
        }
        if !rule.held.is_empty() {
            rule.solver.quiesce();
            self.release(&mut rule);
        }
        rule.relate_written();
        let mut state = rule.state;
        prune_unwaited(&mut solver, self.db, &results, &mut state);
        let (outcomes, starved) = if default {
            self.default_rule(&mut solver, span, &results, &state, template)
        } else {
            (solver.solve(), FxHashSet::default())
        };
        trace!(
            "{}: {} make spent {} of {} on {} checks: {}",
            self.tables.locate(self.unit, &span),
            if default { "defaulting" } else { "plain" },
            gas.used(),
            gas.limit(),
            outcomes.len(),
            gas.counts()
        );
        Run {
            solver,
            results,
            state,
            outcomes,
            starved,
        }
    }

    /// Phase 3 (defaulting) of [`Flow::decide`]: ground starved pending lambda
    /// results, unconstrained sink template items, and unwritten `Type` output
    /// items, then default all variables.
    fn default_rule(
        &self,
        solver: &mut Solver<'_>,
        span: Span,
        results: &[Term],
        state: &RuleState,
        template: Option<&Template>,
    ) -> (Vec<Outcome>, FxHashSet<VarId>) {
        let mut starved = FxHashSet::default();
        // The blocks it passes values to have run with them, so a
        // result that isn't known yet is one that never completes
        // What's expected of such a result mentions only what the
        // result would give: nothing, until it's known
        let mut given: Vec<InferVarId> = Vec::new();
        for &(var, term) in &state.pending {
            let Term::Infer(id) = term else {
                continue;
            };
            let upper: Vec<Term> = solver.bounds(id).upper().collect();
            let Ok(mentioned) = solver.mentioned(&upper) else {
                continue;
            };
            let before = given.len();
            given.extend(mentioned.into_iter().filter(|&id| solver.ungrounded(id)));
            if given.len() > before {
                starved.insert(var);
            }
        }
        for term in state
            .pending
            .iter()
            .map(|&(_, term)| term)
            .chain(given.into_iter().map(Term::Infer))
        {
            let bottom = solver.closed(self.db.bottom());
            solver.constrain(bottom, term, Provenance::infallible());
        }
        // A sink a block is passed whose items nothing is below
        // wasn't inferred from the block's writes, which are checked
        // against it. Its items are the most that's expected of them,
        // so that the writes fit: their upper bounds, or without any
        // what an unconstrained binder is. Only an item whose binder
        // defaults to bottom needs it, as a family's case's does:
        // that default would otherwise be taken, and fit no write.
        solver.quiesce();
        let sinks: Vec<InferVarId> = state
            .passed
            .iter()
            .filter_map(|&(_, term)| match term {
                Term::Infer(id) => Some(id),
                _ => None,
            })
            .flat_map(|id| solver.bounds(id).lower().collect::<Vec<_>>())
            .filter_map(|lower| solver.sink_template(lower, true))
            .flat_map(|(_, _, items)| items)
            .collect();
        for id in sinks {
            if !solver.ungrounded(id)
                || !solver.least_fallback(id)
                || solver.default_upper(id).is_ok()
                || solver.bounds(id).upper().next().is_some()
            {
                continue;
            }
            let kind = solver.variable_kind(id);
            let most = match solver.settings().sound_bodies() {
                true if kind == Kind::Type => self.db.top(),
                true => continue,
                false => self.db.unknown_of(kind),
            };
            let most = solver.closed(most);
            solver.constrain(most, Term::Infer(id), Provenance::infallible());
        }
        // An item nothing writes is bottom. Until then, one that's
        // left open may be what a block passed on writes, as the
        // final stage of a pipeline does.
        let written = state.output.iter().flat_map(|shared| &shared.items);
        let kinds = template.iter().flat_map(|template| &template.kinds);
        for (&item, _) in written
            .clone()
            .zip(kinds)
            .filter(|(_, kind)| **kind == Kind::Type)
        {
            let bottom = solver.closed(self.db.bottom());
            solver.constrain(bottom, item, Provenance::infallible());
        }
        // An iteratee's results have no alias a later write
        // could widen, so they lock nothing in. What the blocks
        // are passed is rooted as [`passed`] roots it, so each
        // default decays as it would there.
        let parameters: Vec<Term> = state.passed.iter().map(|&(_, term)| term).collect();
        let roots = match self.step.iteratee {
            Some(iteratee) if iteratee == span => outputs(&[], &parameters),
            _ => outputs(results, &parameters),
        };
        let roots: Vec<_> = roots
            .into_iter()
            .chain(written.map(|&item| (item, Variance::Covariant)))
            .collect();
        let outcomes = default_all(solver, self.db, true, Some(&roots));
        (outcomes, starved)
    }

    /// Phase 4 of [`Flow::decide`]: reify results and classify the run as
    /// decided, defaulted (reporting undetermined empty collections or open
    /// results), or left for a defaulting round.
    fn reify_decision(&mut self, at: At, span: Span, default: bool, run: &Run<'_>) -> Reified {
        // What derives from what's expected of a contradicted run's result,
        // whose contradictions are left to whatever expects it, and which its
        // results are found apart from
        let mut apart = FxHashSet::default();
        let contradicted = run.any(run.outcomes.len(), Status::Contradicted);
        // A check left unresolved may be decided by defaulting
        let unresolved = run.any(run.outcomes.len(), Status::Unresolved);
        let reified: Option<Vec<TypeId>> = run
            .results
            .iter()
            .map(|&term| run.solver.reify(term).ok())
            .collect();
        // Whether it's left for a defaulting round
        let mut left = false;
        let (values, decided): (Vec<TypeId>, bool) = match reified {
            Some(values) if !default && !contradicted && !unresolved => (values, true),
            _ if default => {
                if contradicted {
                    for &obligation in &run.state.expectations {
                        apart.extend(run.solver.derived(obligation));
                    }
                }
                // In a contradicted run, what nothing determines is dynamic, as
                // a `do` block's channels are outside a rule, and the
                // contradiction is the run's diagnostic. A result keeps the rest
                // of its type, for what expects it to check: unknown in its place
                // would fit anything. What an argument that doesn't fit imposes
                // is left out, as it would otherwise be checked again in the
                // result.
                let mut excluded = apart.clone();
                if contradicted {
                    for outcome in &run.outcomes {
                        if outcome.status != Status::Contradicted {
                            continue;
                        }
                        for cause in run.solver.explain(outcome).iter() {
                            if let Some(argument) = misfit_argument(&cause.path) {
                                excluded.extend(run.solver.derived(argument));
                            }
                        }
                    }
                }
                let reified: Vec<_> = run
                    .results
                    .iter()
                    .map(|&term| match contradicted {
                        true => run.solver.reify_open(term, &excluded).ok(),
                        false => run.solver.reify(term).ok(),
                    })
                    .collect();
                // A strict unit's defaulting leaves what nothing determines
                // unresolved. A check it leaves unresolved is recorded instead.
                let decided = !run.any(run.outcomes.len(), Status::Unresolved);
                let (mut empty, mut others, mut recorded) = (false, false, false);
                for outcome in &run.outcomes {
                    let kind = diagnosed(&outcome.provenance).map(|(_, kind)| kind);
                    match (kind, outcome.status) {
                        (Some(OriginKind::Empty), Status::Unresolved) => empty = true,
                        (kind, Status::Unresolved) => {
                            others = true;
                            recorded |= kind.is_some();
                        }
                        _ => {}
                    }
                }
                let mut open = run
                    .results
                    .iter()
                    .zip(&reified)
                    .filter(|(_, ty)| ty.is_none());
                empty |= open.clone().any(|(&term, _)| run.solver.holds_fresh(term));
                // A result left open is unknown, which whatever expects it
                // passes, so the checks that left it open and that no origin
                // diagnoses, such as what's expected of it, are recorded here
                if others && !recorded && open.clone().next().is_some() {
                    for outcome in &run.outcomes {
                        if outcome.status == Status::Unresolved {
                            let unsettled = self.unsettled(span, &run.solver, outcome);
                            self.settle_unresolved(unsettled);
                        }
                    }
                }
                // An empty collection wants an annotation, which an unannotated
                // field's default is reported as missing already
                if !others && empty {
                    if !self.ir.is_unannotated(span) {
                        self.problem(Problem::Undetermined(span));
                    }
                } else if !others && open.next().is_some() {
                    self.gap(span, "a type nothing determines");
                }
                let values = reified
                    .into_iter()
                    .map(|ty| ty.unwrap_or(self.db.unknown()))
                    .collect();
                (values, decided && run.state.pending.is_empty())
            }
            _ => {
                let spans = self
                    .worklist
                    .unsettled
                    .entry((at.block, at.ctx))
                    .or_default();
                if !spans.contains(&span) {
                    spans.push(span);
                }
                left = true;
                (vec![self.db.bottom(); run.results.len()], false)
            }
        };
        Reified {
            values,
            decided,
            apart,
            left,
        }
    }

    /// Phases 5–6 of [`Flow::decide`]: count trial failures, propagate held-call
    /// divergence, and either blame/log (reporting pass) or publish fixed-point
    /// facts to `do`-block signatures and output templates.
    fn commit_decision(&mut self, at: At, span: Span, run: Run<'_>, reified: &mut Reified) -> bool {
        let Reified {
            values,
            decided,
            apart,
            left,
        } = reified;
        let (decided, left) = (*decided, *left);
        let Run {
            mut solver,
            results,
            state:
                RuleState {
                    passed,
                    pending,
                    expecting,
                    calls,
                    root_call,
                    logged,
                    isolated,
                    expectations: _,
                    output,
                },
            outcomes,
            starved,
            ..
        } = run;
        // A rule blamed for a contradiction fails the alternative of a union
        // it checks a use of, where only one needs to hold
        let mut blame = (self.step.trying > 0 || self.observing())
            .then(|| Blame::new(&solver, &outcomes, apart, &isolated));
        if self.step.trying > 0
            && let Some(blame) = &mut blame
            && (0..outcomes.len()).any(|index| {
                outcomes[index].status == Status::Contradicted
                    && diagnosed(&outcomes[index].provenance).is_some()
                    && blame.is_blamed(index)
            })
        {
            self.step.failures += 1;
        }
        let bottom = self.db.bottom();
        for &(term, obligation, span, repeated) in &calls {
            if solver.reify(term).is_ok_and(|ty| ty == bottom)
                && (!decided || solver.diverges(obligation))
            {
                self.diverge(span, decided);
                if !repeated {
                    values.fill(bottom);
                }
            }
        }
        let diverges = decided
            && values.first().copied() == Some(bottom)
            && root_call.is_some_and(|obligation| solver.diverges(obligation));
        if self.observing() {
            let blame = blame.as_mut().expect("created when observing");
            self.blame(&solver, &outcomes, apart, &isolated, blame);
            let unknown = self.db.unknown();
            let reify = |term| Some(solver.reify(term).unwrap_or(unknown));
            for pending in logged {
                if let Some((span, role, seen)) = pending.resolve(&solver, reify) {
                    self.log(span, role, seen);
                }
            }
        } else {
            // It runs again once a result it waits on is known
            for &(var, _) in &pending {
                self.joined(var, at);
            }
            let concluded = self::passed(
                &mut solver,
                self.db,
                &results,
                &passed,
                &pending,
                output.as_ref(),
                left,
            );
            if left && !concluded.complete {
                self.worklist.gaps.insert((at.block, at.ctx));
            }
            // A block passed twice in one rule joins what each gives it
            let mut given: Vec<(VarId, TypeId)> = Vec::new();
            for (var, ty) in concluded.joined {
                match given.iter_mut().find(|(other, _)| *other == var) {
                    Some((_, joined)) => *joined = self.lub(*joined, ty),
                    None => given.push((var, ty)),
                }
            }
            let source = super::Source::Rule(at.block, at.ctx, span);
            for (var, ty) in given {
                self.give(var, source, ty);
            }
            for (var, ty) in expected_results(&solver, &expecting) {
                let ty = ty.filter(|_| !starved.contains(&var));
                self.expect_result(var, source, ty);
            }
            for (var, template) in concluded.open {
                if self.block_output(var) {
                    self.join_template(var, template);
                }
            }
            if output.is_some()
                && let Some(var) = self.step_output(at)
            {
                self.join_written(var, concluded.written);
            }
        }
        diverges
    }

    /// Values that must each fit a type, giving a known result. Without the type,
    /// a value is unchecked.
    pub(super) fn fits(
        &mut self,
        at: At,
        values: &[(TypeId, Span)],
        ty: Option<TypeId>,
        misfit: Misfit,
        result: TypeId,
    ) -> TypeId {
        let bottom = self.db.bottom();
        if values.iter().any(|&(value, _)| value == bottom) {
            return bottom;
        }
        let Some(ty) = ty else {
            return result;
        };
        let span = values.first().map_or(INVALID_SPAN, |&(_, span)| span);
        self.conclude(at, span, None, |_, rule| {
            for &(value, span) in values {
                rule.constrain(
                    rule.closed(value),
                    rule.closed(ty),
                    actual(OriginKind::Misfit(misfit), span),
                );
            }
            vec![rule.closed(result)]
        })[0]
    }

    /// A value stored where its type must be `ty`, as a field is
    pub(super) fn store(&mut self, at: At, value: TypeId, ty: TypeId, span: Span) {
        if value == self.db.bottom() {
            return;
        }
        self.conclude(at, span, None, |_, rule| {
            let provenance = actual(OriginKind::Expression, span);
            rule.constrain(rule.closed(value), rule.closed(ty), provenance);
            Vec::new()
        });
    }
}
/// What a rule concludes for the `do` blocks it's given and runs in (see
/// [`passed`])
struct Concluded {
    /// What it passes each block's signature variable
    joined: Vec<(VarId, TypeId)>,
    /// The signature variables it can't solve that a sink with open items is
    /// below, as an output its block's writes may infer, with that sink as a
    /// template
    open: Vec<(VarId, Template)>,
    /// What the calls of the block it runs in wrote to each item of its output,
    /// when its writes infer them, with the spans of the calls that wrote it
    written: Vec<(TypeId, Vec<Span>)>,
    /// Whether, taking each block's result that isn't known yet to be bottom,
    /// it solves its results and everything it passes with nothing left
    /// unresolved: it's undecided only for those results. Found only for a
    /// rule left undecided.
    complete: bool,
}

/// What a rule expects of the results of the `do` blocks it's given, by each
/// block's result variable: the type its result's variable is bounded by above,
/// if that's one closed type. A block passed twice in one rule is expected only
/// what both expect alike.
fn expected_results(
    solver: &Solver<'_>,
    expecting: &[(VarId, Term)],
) -> Vec<(VarId, Option<TypeId>)> {
    let mut expected: Vec<(VarId, Option<TypeId>)> = Vec::new();
    for &(var, term) in expecting {
        let ty = match term {
            Term::Infer(id) => {
                let bounds = solver.bounds(id);
                let mut uppers = bounds.upper().map(|upper| solver.reify(upper).ok());
                let first = uppers.next().flatten();
                first.filter(|&first| uppers.all(|upper| upper == Some(first)))
            }
            _ => None,
        };
        match expected.iter_mut().find(|(other, _)| *other == var) {
            Some((_, other)) if *other != ty => *other = None,
            Some(_) => {}
            None => expected.push((var, ty)),
        }
    }
    expected
}

/// What a rule passes the `do` blocks it's given: each variable's solution, once
/// everything that defaulting can solve is. It runs after the rule is concluded,
/// so its defaults decide nothing. A block's result that isn't known yet is taken
/// to be bottom here, as a defaulting run takes it, so that a callee's binder it
/// also bounds, as `T` in `fold[T] init@T f@((T, T) -> T)`, is solved from the
/// other bounds. A variable it can't solve with a sink with open items below it
/// is concluded as a template of what's below it (see [`Template`]). It also
/// concludes what the calls of the block it runs in wrote to its `output`, by
/// the least solution of each item.
fn passed(
    solver: &mut Solver<'_>,
    db: &Database,
    results: &[Term],
    passed: &[(VarId, Term)],
    pending: &[(VarId, Term)],
    output: Option<&Shared>,
    left: bool,
) -> Concluded {
    let mut concluded = Concluded {
        joined: Vec::new(),
        open: Vec::new(),
        written: Vec::new(),
        complete: false,
    };
    if passed.is_empty() && output.is_none() && !(left && !pending.is_empty()) {
        return concluded;
    }
    for &(_, term) in pending {
        solver.constrain(solver.closed(db.bottom()), term, Provenance::infallible());
    }
    let parameters: Vec<Term> = passed.iter().map(|&(_, term)| term).collect();
    let mut roots = outputs(results, &parameters);
    let items = output.iter().flat_map(|shared| &shared.items);
    roots.extend(items.clone().map(|&item| (item, Variance::Covariant)));
    let outcomes = default_all(solver, db, false, Some(&roots));
    concluded.complete = left
        && !pending.is_empty()
        && outcomes
            .iter()
            .all(|outcome| outcome.status != Status::Unresolved)
        && results.iter().all(|&term| solver.reify(term).is_ok())
        && passed.iter().all(|&(_, term)| solver.reify(term).is_ok());
    for &(var, term) in passed {
        if let Ok(ty) = solver.reify(term) {
            concluded.joined.push((var, ty));
            continue;
        }
        let Term::Infer(id) = term else {
            continue;
        };
        // Sinks with items left unsolved, of which one at least has an item
        // nothing bounds above, and otherwise closed expectations
        let (mut sinks, mut closed) = (Vec::new(), Vec::new());
        let (mut open, mut inferred) = (true, false);
        for lower in solver.bounds(id).lower() {
            // A variable below it gives it what's below that one in turn
            if let Ok(Term::Infer(_)) = solver.resolve(lower) {
                continue;
            }
            if let Some((sink, kinds, _)) = solver.sink_template(lower, false) {
                inferred = true;
                sinks.push((sink, kinds));
            } else if let Ok(ty) = solver.reify(lower) {
                closed.push(ty);
            } else if let Some((sink, kinds, _)) = solver.sink_template(lower, true) {
                // What's expected of its items isn't solved until something
                // is written to them
                sinks.push((sink, kinds));
            } else {
                open = false;
            }
        }
        sinks.sort_unstable_by_key(|&(sink, _)| sink);
        sinks.dedup();
        // Sinks of several classes share their items: what the block writes
        // goes to each
        let Some((_, kinds)) = sinks.first().cloned() else {
            continue;
        };
        if !open || !inferred || sinks.iter().any(|(_, other)| *other != kinds) {
            continue;
        }
        let union = |members: Vec<TypeId>| match members[..] {
            [member] => member,
            _ => db.intern(Type::Union(
                members.into_iter().map(UnionMember::Type).collect(),
            )),
        };
        let sinks: Vec<TypeId> = sinks.into_iter().map(|(sink, _)| sink).collect();
        let sink = union(sinks.clone());
        closed.sort_unstable();
        closed.dedup();
        let body = union(closed.into_iter().chain(sinks).collect());
        concluded.open.push((var, Template { body, sink, kinds }));
    }
    let Some(output) = output else {
        return concluded;
    };
    for &item in &output.items {
        let Term::Infer(id) = item else {
            unreachable!("an item is a variable")
        };
        let Ok(ty) = solver.reify(item) else {
            // What's written to a dynamic sink could be anything
            let written = match solver.dynamic(id) {
                true => db.unknown_of(solver.variable_kind(id)),
                false => db.bottom(),
            };
            concluded.written.push((written, Vec::new()));
            continue;
        };
        // The calls whose checks bound it from below wrote it
        let sources: FxHashSet<ObligationId> = solver
            .bound_sources(id, true)
            .into_iter()
            .flat_map(|(_, sources)| sources)
            .collect();
        let spans = output
            .calls
            .iter()
            .filter(|&&(call, _)| !solver.derived(call).is_disjoint(&sources))
            .map(|&(_, span)| span)
            .collect();
        // Its literals decay, as a value a variable joins does
        concluded.written.push((db.decay(ty), spans));
    }
    concluded
}

/// What a rule produces, for [`Solver::locked`]: its results, and what it
/// passes the parameters of the `do` blocks it's given. A parameter joins what
/// it's passed as a variable joins a result, so a literal locks in only under
/// a position inside it that isn't covariant.
fn outputs(results: &[Term], parameters: &[Term]) -> Vec<(Term, Variance)> {
    results
        .iter()
        .chain(parameters)
        .map(|&term| (term, Variance::Covariant))
        .collect()
}

/// Solve, defaulting every unsolved variable whose lower bounds are solved, and,
/// if `bare`, then any variable with nothing below it but unsolved variables
/// (see [`Solver::ungrounded`]) to its binder's default, or
/// without one that its upper bounds admit (see [`Solver::fall_back`]), to
/// the meet of its upper bounds (see [`Solver::default_upper`]),
/// until nothing more can be defaulted. A round that can default no bare
/// variable these ways defaults them all to the dynamic type of their kind.
/// A strict unit's solver doesn't make up `Unknown`: it defaults only the
/// [unconstrained](Solver::unconstrained) binders of type kind among them, to
/// the top type, and leaves the rest unresolved. Literals decay as
/// [`default_where`] decays them.
fn default_all(
    solver: &mut Solver<'_>,
    db: &Database,
    bare: bool,
    roots: Option<&[(Term, Variance)]>,
) -> Vec<Outcome> {
    default_where(solver, |_| true, roots);
    if !bare {
        return solver.report();
    }
    // The rounds end when one solves or grounds no bare variable, or the budget
    // runs out. Neither is undone, and a variable is only made by work the
    // budget pays for, so they do end.
    let mut last: Vec<InferVarId> = Vec::new();
    loop {
        let bare: Vec<_> = solver
            .unresolved()
            .filter(|&id| solver.ungrounded(id))
            .collect();
        let still: FxHashSet<_> = bare.iter().copied().collect();
        if bare.is_empty()
            || solver.exhausted()
            || !last.is_empty() && last.iter().all(|id| still.contains(id))
        {
            break;
        }
        // An upper bound may wait on another bare variable's default, so one
        // whose bounds don't give a default yet waits a round for it
        let mut deferred = Vec::new();
        let gradual = !solver.settings().sound_bodies();
        for &id in &bare {
            // What was related to the dynamic type could be anything, so it
            // takes neither its binder's default nor its bound
            if gradual && solver.dynamic(id)
                || !solver.fall_back(id) && solver.default_upper(id).is_err()
            {
                deferred.push(id);
            }
        }
        if deferred.len() == bare.len() {
            if solver.settings().sound_bodies() {
                // What met the dynamic type, which only `!@` or a reported
                // error brings in here, is dynamic too. An unconstrained binder
                // can be anything here, so it takes the top type, which a later
                // use reports a mismatch against.
                let top = solver.closed(db.top());
                let mut any = false;
                for id in deferred {
                    let kind = solver.variable_kind(id);
                    if solver.dynamic(id) {
                        let unknown = solver.closed(db.unknown_of(kind));
                        solver.constrain(unknown, Term::Infer(id), Provenance::infallible());
                        any = true;
                    } else if kind == Kind::Type && solver.unconstrained(id) {
                        solver.constrain(top, Term::Infer(id), Provenance::infallible());
                        any = true;
                    }
                }
                if !any {
                    break;
                }
            } else {
                for id in deferred {
                    let unknown = solver.closed(db.unknown_of(solver.variable_kind(id)));
                    solver.constrain(unknown, Term::Infer(id), Provenance::infallible());
                }
            }
        }
        default_where(solver, |_| true, roots);
        last = bare;
    }
    solver.report()
}

/// Solve, defaulting every unsolved variable that `keep` admits whose lower
/// bounds are solved, until nothing more can be defaulted. A default decays its
/// literals only if a literal would lock in: if the variable is among what
/// [`Solver::locked`] finds from `roots`, the rule's outputs, or always without
/// them.
fn default_where(
    solver: &mut Solver<'_>,
    keep: impl Fn(InferVarId) -> bool,
    roots: Option<&[(Term, Variance)]>,
) {
    default_rounds(solver, |_, id| keep(id), roots, false)
}

/// Solve, defaulting a fork's own variables as [`default_where`] defaults
/// variables. A round that can't default any breaks a cycle of variables that
/// bound each other (see [`Solver::default_open`]): a fork's own, or one with
/// what it's nested in, which a rule of its own wouldn't have made.
fn default_own(solver: &mut Solver<'_>, roots: Option<&[(Term, Variance)]>) {
    default_rounds(solver, |solver, id| solver.owns(id), roots, true)
}

fn default_rounds(
    solver: &mut Solver<'_>,
    keep: impl Fn(&Solver<'_>, InferVarId) -> bool,
    roots: Option<&[(Term, Variance)]>,
    open: bool,
) {
    solver.quiesce();
    // The rounds end when one defaults nothing, or the budget runs out. A
    // default is never undone, and a variable is only made by work the budget
    // pays for, so they do end.
    while !solver.exhausted() {
        let unsolved: Vec<_> = solver.unresolved().filter(|&id| keep(solver, id)).collect();
        // Defaults add bounds, so what's locked is found again each round
        let locked = roots.map(|roots| solver.locked(roots, open));
        let decays = |id| match &locked {
            Some(Ok(locked)) => locked.contains(&id),
            Some(Err(_)) | None => true,
        };
        let mut progress = false;
        for &id in &unsolved {
            progress |= solver.default_with(id, decays(id)).is_ok();
        }
        // One variable breaks the cycle
        if !progress && open {
            progress = unsolved
                .iter()
                .any(|&id| solver.default_open(id, decays(id)).is_ok());
        }
        if !progress {
            break;
        }
        solver.quiesce();
    }
}
/// Where a constraint checking an item against what's expected of it comes
/// from: the item, where it's written
fn checked_item(span: Span) -> Provenance {
    Provenance {
        expected: Some(Origin::local(OriginKind::ExpectedResult, span)),
        ..actual(OriginKind::Expression, span)
    }
}
/// Phase 2 of [`Flow::decide`]: a `do` block's result that isn't known yet is
/// waited on only where what the rule concludes can mention it (its results,
/// what it passes its blocks, and what its output is written). Any other is
/// grounded to bottom at once and removed from `state.pending`.
fn prune_unwaited(solver: &mut Solver<'_>, db: &Database, results: &[Term], state: &mut RuleState) {
    let mut free = FxHashSet::default();
    if !state.pending.is_empty() {
        solver.quiesce();
        let written = state.output.iter().flat_map(|shared| &shared.items);
        let concluded: Vec<Term> = results
            .iter()
            .chain(state.passed.iter().map(|(_, term)| term))
            .chain(written)
            .copied()
            .collect();
        if let Ok(reached) = solver.reached(&concluded) {
            // What's expected of a result may mention what the rule
            // concludes, as `Iterable[U]` does a result `Iter[U]`: the
            // result then decides it, though nothing bounds it by the
            // result yet
            let expects = |id| {
                let upper: Vec<Term> = solver.bounds(id).upper().collect();
                solver
                    .mentioned(&upper)
                    .is_ok_and(|mentioned| !mentioned.is_disjoint(&reached))
            };
            let waited = |term| match term {
                Term::Infer(id) => {
                    reached.contains(&id) || solver.solution(id).is_some() || expects(id)
                }
                _ => true,
            };
            free = state
                .pending
                .iter()
                .filter(|&&(_, term)| !waited(term))
                .map(|&(var, _)| var)
                .collect();
            // A block passed twice is waited on if either result is
            for &(var, term) in &state.pending {
                if waited(term) {
                    free.remove(&var);
                }
            }
        }
    }
    for &(var, term) in &state.pending {
        if free.contains(&var) {
            let bottom = solver.closed(db.bottom());
            solver.constrain(bottom, term, Provenance::infallible());
        }
    }
    state.pending.retain(|(var, _)| !free.contains(var));
}

/// `class` applied to a fresh variable of `kind` with rest lanes `rest`: the
/// variable, and the application
fn applied_term(
    solver: &mut Solver<'_>,
    db: &Database,
    class: DeclId,
    kind: Kind,
    rest: Rest,
) -> (Term, Term) {
    let argument = solver.infer_kind(kind, rest);
    let mut holes = Holes {
        db,
        group: Vec::new(),
    };
    let hole = holes.hole(argument, kind);
    let ty = holes.apply(class, vec![hole]);
    let environment = solver.environment(solver.empty_environment(), holes.group);
    (argument, solver.view(ty, environment))
}

/// What a variable standing for a value, as a held argument, is expected to be
/// so far: its upper bounds, seen through the variables it's below, as the
/// variable of a `for`'s joined items stands between them. That's the one open
/// in what isn't solved yet, as the binders of a call its parameter names, or
/// else the solved one `below` shows is below the others. Without another, it's
/// the variable that ends the walk. `None` if the bounds don't agree.
///
/// A binder's bound isn't what's expected of the binder, so unless `bounds`, an
/// upper bound only one gives is passed over (see [`Solver::bound_only`]): the
/// bound still keeps a literal from decaying past it, but doesn't widen it to
/// the bound (#1680). With `bounds`, it's the shape a fresh dict can take
/// when nothing else gives one.
fn expectation(
    solver: &Solver<'_>,
    held: Term,
    below: impl Fn(TypeId, TypeId) -> bool,
    bounds: bool,
) -> Option<Term> {
    let mut open: Option<Term> = None;
    let mut closed: Vec<TypeId> = Vec::new();
    let mut last = None;
    let mut pending = vec![held];
    let mut seen = FxHashSet::default();
    while let Some(term) = pending.pop() {
        let Term::Infer(id) = term else {
            unreachable!("a variable stands for a value")
        };
        if !seen.insert(id) {
            continue;
        }
        let mut bounded = false;
        for upper in solver.bounds(id).upper() {
            if !bounds && solver.bound_only(id, upper) {
                continue;
            }
            bounded = true;
            let upper = solver.resolve(upper).unwrap_or(upper);
            match (upper, solver.reify(upper)) {
                (_, Ok(ty)) if !closed.contains(&ty) => closed.push(ty),
                (_, Ok(_)) => {}
                (Term::Infer(_), Err(_)) => pending.push(upper),
                (_, Err(_)) => match open {
                    Some(other) if other != upper => return None,
                    _ => open = Some(upper),
                },
            }
        }
        if !bounded {
            last = Some(term);
        }
    }
    match (open, &closed[..]) {
        (Some(open), []) => Some(open),
        (Some(_), _) => None,
        (None, []) => last,
        (None, closed) => closed
            .iter()
            .copied()
            .find(|&ty| closed.iter().all(|&other| other == ty || below(ty, other)))
            .map(|ty| solver.closed(ty)),
    }
}
