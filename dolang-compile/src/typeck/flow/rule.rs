//! Checking rules. Each run of a rule solves its constraints with a fresh solver,
//! and only reified types leave it.
//!
//! The rules, each documented where it's made:
//!
//! - a call ([`Flow::call`]), including a value called through its `(call)`
//!   ([`Flow::call_value`]) and an overloaded callee, whose overloads the solver
//!   chooses among by trials;
//! - a member use, operator, index or constructor (see [`super::member`]);
//! - a collection literal ([`Flow::collection`]), and a comprehension's items,
//!   passed as often as its `for` and `if` tree says ([`Flow::gather`]);
//! - a template ([`Flow::fmt_seq`]), an interpolation ([`Flow::fmt`]) and a
//!   binary string ([`Flow::bin_concat`]);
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
//! A call that gives bottom ends the path of the step or terminal making it (see
//! [`Flow::diverge`]), unless defaulting chose it (see [`Solver::chosen`]): that
//! bottom only picks the least type the call's result can have. It's decided
//! never to return only if its rule is decided and doesn't take a `do` block's
//! result that isn't known yet to be bottom. A union's alternatives end it only
//! if they all do, as do a comprehension `if`'s branches, and a comprehension
//! `for`'s body, which may run no times, never does.

use crate::diag::INVALID_SPAN;
use std::{collections::VecDeque, mem, ops::ControlFlow};

use dolang_util::{alias, sort::SortDyn};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Ambient, At, Detail, Flow, Role, Seen, State, Template,
    member::CallTarget,
    problem::{Io, Misfit, Problem},
    state::Group,
};
use crate::typeck::report::Report;
use crate::{
    diag::Span,
    typeck::{
        cfg::{
            Collection, Expr, ExprKind, FmtSpec, FuncId, Item, Member, Pattern, PatternItem,
            PatternKey, VarId,
        },
        elab::Designated,
        solver::{
            Call as SolverCall, CallArgument, ConstraintId, Contradicted, Contradiction, Gas,
            InferVarId, Issue, ItemPlace, Node, ObligationId, Origin, OriginKind, Outcome,
            PatternShape, Provenance, Reason, Relation, Residual, Site, Solver, Status,
            Step as Derivation, Term, Unpacked,
        },
        r#type::{
            Argument, BoundRef, Database, DeclId, Element, Function, Intrinsic, Kind, Literal,
            Multiplicity, Rest, SchemaItem, Shown, Style, SymbolId, Type, TypeId, UnionMember,
            Variance,
        },
    },
};

/// Caches `derived` sets and blamed contradiction causes for a single rule's
/// `decide` / `blame` pass.
struct Blame<'a, 'g> {
    solver: &'a Solver<'g>,
    outcomes: &'a [Outcome],
    apart: &'a FxHashSet<ObligationId>,
    isolated: &'a FxHashMap<ObligationId, Vec<ObligationId>>,
    derived: FxHashMap<ObligationId, FxHashSet<ObligationId>>,
    causes: FxHashMap<usize, Option<Vec<Contradicted>>>,
}

impl<'a, 'g> Blame<'a, 'g> {
    fn new(
        solver: &'a Solver<'g>,
        outcomes: &'a [Outcome],
        apart: &'a FxHashSet<ObligationId>,
        isolated: &'a FxHashMap<ObligationId, Vec<ObligationId>>,
    ) -> Self {
        Self {
            solver,
            outcomes,
            apart,
            isolated,
            derived: FxHashMap::default(),
            causes: FxHashMap::default(),
        }
    }

    fn derived(&mut self, id: ObligationId) -> &FxHashSet<ObligationId> {
        self.derived
            .entry(id)
            .or_insert_with(|| self.solver.derived(id))
    }

    fn is_blamed(&mut self, index: usize) -> bool {
        if !self.causes.contains_key(&index) {
            let result = self.compute(index);
            self.causes.insert(index, result);
        }
        self.causes[&index].is_some()
    }

    fn take(&mut self, index: usize) -> Option<Vec<Contradicted>> {
        match self.causes.remove(&index) {
            Some(cached) => cached,
            None => self.compute(index),
        }
    }

    /// What a rule is blamed for of `outcome`, a contradiction it diagnoses: its
    /// causes, if any remain. What derives from what's expected of the rule's
    /// result is left to whatever expects it, and what derives from what's
    /// expected of an argument held back, to the argument. What another of
    /// `outcomes` derives is that check's.
    fn compute(&mut self, index: usize) -> Option<Vec<Contradicted>> {
        let outcome = &self.outcomes[index];
        let own_root = root(outcome);
        let seeds = self.isolated.get(&own_root).into_iter().flatten();
        let mut seeded = FxHashSet::default();
        for &seed in seeds {
            seeded.extend(self.derived(seed).iter().copied());
        }
        let mut causes = self.solver.explain(outcome).to_vec();
        let all = causes.len();
        causes.retain(|cause| {
            cause.path.last().is_none_or(|node| {
                !self.apart.contains(&node.obligation) && !seeded.contains(&node.obligation)
            })
        });
        // A contradiction that another check derives, and this one only reaches
        // through a variable's assignment, is that check's to report
        if !causes.is_empty() {
            let other_roots: Vec<ObligationId> = self
                .outcomes
                .iter()
                .filter(|other| {
                    other.status == Status::Contradicted
                        && diagnosed(&other.provenance).is_some()
                        && root(other) != own_root
                })
                .map(root)
                .collect();
            self.derived(own_root);
            for &other_root in &other_roots {
                self.derived(other_root);
            }
            let own = &self.derived[&own_root];
            let derived = &self.derived;
            causes.retain(|cause| {
                cause.path.last().is_none_or(|node| {
                    own.contains(&node.obligation)
                        || !other_roots
                            .iter()
                            .any(|other| derived[other].contains(&node.obligation))
                })
            });
        }
        (all == 0 || !causes.is_empty()).then_some(causes)
    }
}

/// Where a constraint's actual side comes from, with nothing said of its
/// expected side
fn actual(kind: OriginKind, span: Span) -> Provenance {
    Provenance {
        actual: Some(Origin::local(kind, span)),
        expected: None,
    }
}

/// What a constraint checks of its own, by where its actual side is and what
/// that is. One whose actual side is an argument held back checks nothing of
/// its own: the argument's sub-rule checks it.
fn diagnosed(provenance: &Provenance) -> Option<(Span, &OriginKind)> {
    let Origin { kind, site } = provenance.actual.as_ref()?;
    match (kind, *site) {
        (
            OriginKind::Expression
            | OriginKind::Call { .. }
            | OriginKind::Misfit(_)
            | OriginKind::Empty,
            Site::Local(span),
        ) => Some((span, kind)),
        _ => None,
    }
}

/// A rule's constraints, as they are made
struct Rule<'s, 'a, 'p> {
    solver: &'s mut Solver<'a>,
    db: &'a Database,
    /// The budget of the run it's made for, which its sub-rules share
    gas: &'a Gas,
    /// The variables standing for what a call passes the `do` blocks it's given,
    /// by the signature variable each joins into
    passed: Vec<(VarId, Term)>,
    /// The variables standing for the results of `do` blocks not yet known, by
    /// each block's result variable
    pending: Vec<(VarId, Term)>,
    /// The variables standing for the results of `do` blocks, by each block's
    /// result variable, whose upper bounds are what's expected of them
    expecting: Vec<(VarId, Term)>,
    /// The arguments held back, to be released once what's made so far is
    /// solved (see [`Flow::release`])
    held: Vec<Held<'p>>,
    /// The calls held back, by the variable standing for each one's result and
    /// its span, and whether it may occur zero times: a result that's bottom
    /// ends the path, and unless it may not occur, means the whole isn't
    /// produced
    calls: Vec<(Term, Span, bool)>,
    /// Whether it's made for a final pass that logs facts
    logging: bool,
    /// What the final pass logs once it's solved: the `do` blocks and
    /// arguments held back that it types, and the calls written in source that
    /// it checks
    logged: Vec<Pending>,
    /// Whether what it makes is held back in a `for`, so it may occur zero
    /// times
    repeated: bool,
    /// Whether it's made for a run that defaults, so each sub-rule defaults
    /// its own variables, as a rule of its own would
    defaulting: bool,
    /// For each check made in an argument held back, the bounds that argument,
    /// and each it's held back in, takes from what it's expected to be (see
    /// [`Flow::sub_rule`]): what derives from them is the argument's to report,
    /// not the check's
    isolated: FxHashMap<ObligationId, Vec<ObligationId>>,
    /// Whether a `do` block's result is left to a variable even once it's known,
    /// so that choosing a fresh dict's schema doesn't depend on it
    blind: bool,
    /// The running `do` block's output, when its writes infer its items
    output: Option<Shared>,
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
            passed: Vec::new(),
            pending: Vec::new(),
            expecting: Vec::new(),
            held: Vec::new(),
            calls: Vec::new(),
            logging: false,
            logged: Vec::new(),
            repeated: false,
            defaulting: false,
            isolated: FxHashMap::default(),
            blind: false,
            output: None,
            opened: Vec::new(),
        }
    }

    fn constrain(&mut self, actual: Term, expected: Term, provenance: Provenance) {
        self.solver.constrain(actual, expected, provenance);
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
                    self.passed.push((*var, term));
                    term
                }
                Hole::Result(var) => {
                    let term = self.solver.infer();
                    self.pending.push((*var, term));
                    self.expecting.push((*var, term));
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
            self.logged.push(Pending::Value(term, span));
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
            self.logged.extend(value);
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

    /// A call's arguments, or a collection's items, as often as each is passed,
    /// with the span each is diagnosed at: its own, its group's, or `fallback`
    fn arguments(
        &mut self,
        values: &'p Values,
        spread: Option<DeclId>,
        fallback: Span,
    ) -> (Vec<(Multiplicity, CallArgument)>, Vec<Span>) {
        let rule = self;
        // A spread's schema is the least its value spreads as, solved before the
        // rest, which can't show that an unsolved schema supplies what's expected
        let spreads: Vec<Term> = values
            .values
            .iter()
            .filter_map(|placed| match placed.value {
                Value::Spread(ty, span) => {
                    let schema = rule.solver.infer_kind(Kind::Schema, Rest::All);
                    spread_into(rule, spread, ty, schema, span);
                    Some(schema)
                }
                _ => None,
            })
            .collect();
        if !spreads.is_empty() {
            rule.solver.quiesce();
        }
        let mut solved = Vec::new();
        for schema in spreads {
            if let Term::Infer(id) = schema {
                let _ = rule.solver.default(id);
            }
            let reified = rule.solver.reify(schema).ok();
            solved.push((reified.map_or(schema, |ty| rule.closed(ty)), reified));
        }
        let mut spreads = solved.into_iter();
        let unknown_schema = rule.db.unknown_of(Kind::Schema);
        let mut groups: Vec<Option<Joined>> = values.groups.iter().map(|_| None).collect();
        // Each argument, or a group whose arguments go where its first item is
        let mut entries = Vec::new();
        let symbol = |key| rule.db.intern(Type::Literal(Literal::Sym(key)));
        for placed in &values.values {
            let multiplicity = placed.multiplicity;
            // A spread gives its schema's items, unless it's passed once, so
            // that none is an inclusion the solver can't repeat or leave out
            let mut flat = Vec::new();
            if let Value::Spread(_, span) = placed.value {
                let (term, schema) = spreads.next().expect("a schema for each spread");
                if multiplicity == Multiplicity::Required {
                    let argument = CallArgument::Spread(term);
                    entries.push(Entry::Argument(multiplicity, argument, span));
                    continue;
                }
                let schema = schema.unwrap_or(unknown_schema);
                atoms(rule.db, schema, multiplicity, &mut flat);
            }
            if let Some(group) = placed.group {
                let joined = group_entry(&mut groups, &mut entries, group);
                match placed.value {
                    Value::Pos(ty, _) => joined.positional.add(rule, Part::Closed(ty)),
                    Value::Key(key, ty, _) => joined.keyed(rule, symbol(key), Part::Closed(ty)),
                    Value::Pair(key, ty) => {
                        joined.keyed(rule, rule.db.regular(key), Part::Closed(ty))
                    }
                    Value::Lambda(at, ref lambda, span) => {
                        let term = Part::Term(rule.lambda(lambda, span));
                        match at {
                            ItemAt::Positional => joined.positional.add(rule, term),
                            ItemAt::Keyword(key) => joined.keyed(rule, symbol(key), term),
                            ItemAt::Pair(key) => joined.keyed(rule, rule.db.regular(key), term),
                        }
                    }
                    Value::Held(at, index, _) => {
                        let term = Part::Term(rule.hold(&values.held[index], true));
                        match at {
                            ItemAt::Positional => joined.positional.add(rule, term),
                            ItemAt::Keyword(key) => joined.keyed(rule, symbol(key), term),
                            ItemAt::Pair(key) => joined.keyed(rule, rule.db.regular(key), term),
                        }
                    }
                    Value::Spread(..) => {
                        for (_, atom) in flat {
                            joined.atom(rule, atom);
                        }
                    }
                    Value::Alike(ref alternatives, _) => {
                        for alternative in alternatives {
                            let term = rule.positional(values, alternative, true);
                            joined.positional.add(rule, Part::Term(term));
                        }
                    }
                }
                continue;
            }
            let arguments = match placed.value {
                Value::Pos(ty, span) => {
                    vec![(
                        multiplicity,
                        CallArgument::Positional(rule.closed(ty)),
                        span,
                    )]
                }
                Value::Key(key, ty, span) => {
                    vec![(
                        multiplicity,
                        CallArgument::Keyword(key, rule.closed(ty)),
                        span,
                    )]
                }
                // A key passed is exact, as a keyword's is
                Value::Pair(key, ty) => {
                    let key = rule.closed(rule.db.regular(key));
                    let argument = CallArgument::Pair(key, rule.closed(ty));
                    vec![(multiplicity, argument, fallback)]
                }
                Value::Lambda(at, ref lambda, span) => {
                    let term = rule.lambda(lambda, span);
                    let argument = match at {
                        ItemAt::Positional => CallArgument::Positional(term),
                        ItemAt::Keyword(key) => CallArgument::Keyword(key, term),
                        ItemAt::Pair(key) => {
                            CallArgument::Pair(rule.closed(rule.db.regular(key)), term)
                        }
                    };
                    vec![(multiplicity, argument, span)]
                }
                Value::Held(at, index, span) => {
                    let term = rule.hold(&values.held[index], false);
                    let argument = match at {
                        ItemAt::Positional => CallArgument::Positional(term),
                        ItemAt::Keyword(key) => CallArgument::Keyword(key, term),
                        ItemAt::Pair(key) => {
                            CallArgument::Pair(rule.closed(rule.db.regular(key)), term)
                        }
                    };
                    vec![(multiplicity, argument, span)]
                }
                Value::Alike(_, span) => {
                    let term = rule.positional(values, &placed.value, false);
                    vec![(multiplicity, CallArgument::Positional(term), span)]
                }
                Value::Spread(_, span) => flat
                    .into_iter()
                    .map(|(multiplicity, atom)| {
                        let argument = match atom {
                            Atom::Positional(ty) => CallArgument::Positional(rule.closed(ty)),
                            Atom::Keyed(key, ty) => {
                                CallArgument::Pair(rule.closed(key), rule.closed(ty))
                            }
                            Atom::Unknown => CallArgument::Spread(rule.closed(unknown_schema)),
                        };
                        (multiplicity, argument, span)
                    })
                    .collect(),
            };
            for (multiplicity, argument, span) in arguments {
                entries.push(Entry::Argument(multiplicity, argument, span));
            }
        }
        let mut arguments = Vec::new();
        let mut spans = Vec::new();
        for entry in entries {
            match entry {
                Entry::Argument(multiplicity, argument, span) => {
                    arguments.push((multiplicity, argument));
                    spans.push(span);
                }
                Entry::Group(group) => {
                    let joined = groups[group].as_ref().expect("a group's items");
                    for argument in joined.arguments(rule) {
                        arguments.push((Multiplicity::Repeated, argument));
                        spans.push(values.groups[group]);
                    }
                }
            }
        }
        (arguments, spans)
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
    passed: Vec<(VarId, Term)>,
    /// The results not yet known that it waits on (see [`Flow::decide`])
    pending: Vec<(VarId, Term)>,
    /// The results whose upper bounds it expects of them (see
    /// [`expected_results`])
    expecting: Vec<(VarId, Term)>,
    calls: Vec<(Term, Span, bool)>,
    logged: Vec<Pending>,
    outcomes: Vec<Outcome>,
    /// The constraint bounding its result by what's expected of it
    expectation: Option<ConstraintId>,
    isolated: FxHashMap<ObligationId, Vec<ObligationId>>,
    output: Option<Shared>,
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

/// An evaluated item of an argument list or collection
enum Value {
    Pos(TypeId, Span),
    Key(SymbolId, TypeId, Span),
    Pair(TypeId, TypeId),
    Spread(TypeId, Span),
    /// A `do` block that the rule types, positional or keyed
    Lambda(ItemAt, Lambda, Span),
    /// An argument held back until the call's parameters give it an expectation,
    /// by its index into [`Values::held`]
    Held(ItemAt, usize, Span),
    /// One positional item of an `if`'s branches, which are alike: one of these,
    /// each a positional [`Value::Pos`], [`Value::Lambda`] or [`Value::Held`]
    Alike(Vec<Value>, Span),
}

impl Value {
    /// Whether it's one positional item that an `if`'s branches can join
    fn joins(&self) -> bool {
        matches!(
            self,
            Self::Pos(..)
                | Self::Lambda(ItemAt::Positional, ..)
                | Self::Held(ItemAt::Positional, ..)
                | Self::Alike(..)
        )
    }

    /// Its alternatives, if it's [`Value::Alike`], and otherwise itself
    fn alternatives(self) -> Vec<Value> {
        match self {
            Self::Alike(values, _) => values,
            value => vec![value],
        }
    }
}

/// Where a `do` block the rule types, or an argument held back, goes
#[derive(Clone, Copy)]
enum ItemAt {
    Positional,
    Keyword(SymbolId),
    /// Under an evaluated key
    Pair(TypeId),
}

/// An argument held back, evaluated as far as it can be before the call's
/// parameters give it an expectation. It's finished as a sub-rule of the
/// call's (see [`Flow::release`]).
enum Prepared {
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
    fn span(&self) -> Option<Span> {
        match self {
            Prepared::Call { call, .. } => Some(call.span),
            Prepared::Collection(collection) => Some(collection.span),
            Prepared::Fmt(template) => Some(template.span),
        }
    }

    /// Where a constraint on the variable it's held back as comes from: it
    /// stands for the argument
    fn provenance(&self) -> Provenance {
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
    fn preview(&self) -> Option<TypeId> {
        match self {
            Prepared::Fmt(template) => Some(template.preview),
            Prepared::Call { .. } | Prepared::Collection(_) => None,
        }
    }
}

/// A template held back: its interpolated values, and the schema its holes
/// give, unrefined. Its holes are known before its expectation is, so it's
/// previewed as `Fmt[Never, S]`, with no values yet.
struct PreparedFmt {
    class: DeclId,
    values: Values,
    schema: TypeId,
    preview: TypeId,
    span: Span,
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
            args: &[],
            expected,
            span: self.span,
            callee: self.member,
            logs: self.logs,
            isolated: self.isolated,
        }
    }
}

/// A collection literal, its items evaluated
struct PreparedCollection {
    kind: Collection,
    class: Option<DeclId>,
    values: Values,
    span: Span,
}

/// What's expected of a fresh collection, and what that lets it be
struct Fresh {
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
enum Candidate {
    Closed(TypeId, TypeId),
    /// An alternative, and whether a binder's bound in it gives the shape (see
    /// [`expectation`])
    Open(Term, bool),
}

/// What a collection's rule builds
#[derive(Clone, Copy)]
enum Shape {
    /// An array, with the element type expected of it, if one is, which may be
    /// open in the rule's variables
    Array(Option<Term>),
    /// A dict whose schema is chosen: its type, and the schema
    Chosen(Term, Term),
    /// A tuple or `Pack` whose schema is chosen: its type
    Fitted(Term),
    /// A dict with the lanes its items can fill, positional then keyed
    Dict(bool, bool),
    /// An empty dict, whose schema is left to what it's in, so long as it admits
    /// no items
    Empty,
    /// A tuple or `Pack`, with the lanes its spreads can fill
    Items(Rest),
}

/// A `do` block passed to a rule, which types it: its function type, with a hole
/// at depth 0 for each item its signature leaves to the rule
pub(super) struct Lambda {
    func: FuncId,
    ty: TypeId,
    holes: Vec<Hole>,
    /// Its type and holes with a hole for its result, once that's known
    blinded: Option<(TypeId, Vec<Hole>)>,
}

#[derive(Clone)]
enum Hole {
    /// A parameter's or channel's type, joined into its signature variable
    Passed(VarId),
    /// The block's result, until it's known, with its variable
    Result(VarId),
    /// Its output, once its writes infer its items: its template, applied to
    /// a variable for each item above what its writes gave it so far
    Written(Template, Vec<(TypeId, Vec<Span>)>),
}

/// An evaluated item, and how often it occurs
struct Placed {
    value: Value,
    multiplicity: Multiplicity,
    /// The outermost `for` it's in, by index into [`Values::groups`]. The items of
    /// a `for` join into one repeated item of each kind.
    group: Option<usize>,
}

/// The evaluated items of an argument list or collection
#[derive(Default)]
struct Values {
    values: Vec<Placed>,
    /// Each outermost `for`'s span
    groups: Vec<Span>,
    /// Whether a value isn't produced, so neither is the whole
    never: bool,
    /// Whether it has a comprehension
    comprehension: bool,
    /// The arguments held back, in order
    held: Vec<Prepared>,
}

impl Values {
    fn lambdas(&self) -> impl Iterator<Item = &Lambda> {
        self.values.iter().flat_map(|placed| {
            let values = match &placed.value {
                Value::Alike(values, _) => &values[..],
                value => std::slice::from_ref(value),
            };
            values.iter().filter_map(|value| match value {
                Value::Lambda(_, lambda, _) => Some(lambda),
                _ => None,
            })
        })
    }
}

/// Where items are gathered: how often they occur, relative to the `if` branch
/// they're in, unless they're in a `for`
#[derive(Clone, Copy)]
struct Place {
    multiplicity: Multiplicity,
    group: Option<usize>,
    /// Whether they're in a comprehension, where a value that isn't produced
    /// occurs zero times
    comprehension: bool,
}

/// What items are gathered against
struct Gathering<'p> {
    /// What each positional or keyed item is expected to be
    params: Option<&'p Params>,
    /// Whether a `do` block among them is left for the rule to type
    contextual: bool,
    /// Whether an item whose parameter isn't known yet is held back, to be
    /// released toward what the call's rule expects of it (see
    /// [`Flow::release`])
    hold: bool,
    /// The next positional item's position, or, unless `exact`, the least it
    /// can be
    position: usize,
    exact: bool,
}

impl Gathering<'_> {
    /// What the next positional item is expected to be. Past the parameters that
    /// take one item each, every item is expected to be the rest's, wherever
    /// exactly it lands.
    fn expected(&self) -> Option<TypeId> {
        let params = self.params?;
        match params.positional.get(self.position) {
            Some(&ty) if self.exact => ty,
            Some(_) => None,
            None => params.rest,
        }
    }

    /// Count a positional item. One in a comprehension may not occur.
    fn advance(&mut self, place: Place) {
        if !place.comprehension {
            self.position += 1;
        }
    }
}

/// A `for`'s items in a call, each kind joined into one repeated item
#[derive(Default)]
struct Joined {
    positional: Slot,
    /// By literal key
    keyed: Vec<(TypeId, Slot)>,
    /// Every other key, and its values
    pair: Option<(TypeId, Slot)>,
    /// Whether it spreads a schema whose items aren't known
    unknown: bool,
}

/// Values joined into one: their closed types' join, so that a mismatch names it,
/// and the terms of `do` blocks, which only a variable can join
#[derive(Default)]
struct Slot {
    closed: Option<TypeId>,
    terms: Vec<Term>,
}

/// A value joined into a [`Slot`]
#[derive(Clone, Copy)]
enum Part {
    Closed(TypeId),
    Term(Term),
}

impl Slot {
    fn add(&mut self, rule: &Rule<'_, '_, '_>, part: Part) {
        match part {
            Part::Closed(ty) => {
                self.closed = Some(match self.closed {
                    Some(joined) => rule.solver.lub(joined, ty),
                    None => ty,
                });
            }
            Part::Term(term) => self.terms.push(term),
        }
    }

    /// Its values' join, if any value reaches it
    fn term(&self, rule: &mut Rule<'_, '_, '_>) -> Option<Term> {
        let closed = self.closed.map(|ty| rule.closed(ty));
        if self.terms.is_empty() {
            return closed;
        }
        let var = rule.solver.infer();
        for &term in closed.iter().chain(&self.terms) {
            rule.constrain(term, var, Provenance::relayed());
        }
        Some(var)
    }
}

impl Joined {
    fn keyed(&mut self, rule: &Rule<'_, '_, '_>, key: TypeId, value: Part) {
        if let Type::Literal(_) = rule.db.ty(key) {
            let index = match self.keyed.iter().position(|&(other, _)| other == key) {
                Some(index) => index,
                None => {
                    self.keyed.push((key, Slot::default()));
                    self.keyed.len() - 1
                }
            };
            self.keyed[index].1.add(rule, value);
            return;
        }
        let (keys, values) = self.pair.get_or_insert_with(|| (key, Slot::default()));
        *keys = rule.solver.lub(*keys, key);
        values.add(rule, value);
    }

    fn atom(&mut self, rule: &Rule<'_, '_, '_>, atom: Atom) {
        match atom {
            Atom::Positional(ty) => self.positional.add(rule, Part::Closed(ty)),
            Atom::Keyed(key, value) => self.keyed(rule, key, Part::Closed(value)),
            Atom::Unknown => self.unknown = true,
        }
    }

    /// Its repeated arguments
    fn arguments(&self, rule: &mut Rule<'_, '_, '_>) -> Vec<CallArgument> {
        let mut arguments: Vec<_> = self
            .positional
            .term(rule)
            .map(CallArgument::Positional)
            .into_iter()
            .collect();
        for (key, slot) in &self.keyed {
            let value = slot.term(rule).expect("a value for each key");
            arguments.push(CallArgument::Pair(rule.closed(*key), value));
        }
        if let Some((key, slot)) = &self.pair {
            let value = slot.term(rule).expect("a value for each key");
            arguments.push(CallArgument::Pair(rule.closed(*key), value));
        }
        if self.unknown {
            let unknown = rule.db.unknown_of(Kind::Schema);
            arguments.push(CallArgument::Spread(rule.closed(unknown)));
        }
        arguments
    }
}

/// An argument of a call, or where a group's go
enum Entry {
    Argument(Multiplicity, CallArgument, Span),
    Group(usize),
}

/// A group's joined items, entered where its first item is
fn group_entry<'g>(
    groups: &'g mut [Option<Joined>],
    entries: &mut Vec<Entry>,
    group: usize,
) -> &'g mut Joined {
    groups[group].get_or_insert_with(|| {
        entries.push(Entry::Group(group));
        Joined::default()
    })
}

/// An item of a solved schema, flattened
#[derive(Clone, Copy)]
enum Atom {
    Positional(TypeId),
    Keyed(TypeId, TypeId),
    /// A schema whose items aren't known
    Unknown,
}

/// A solved schema's items included `multiplicity` times, flattened, so that none
/// is an inclusion that the solver can't repeat or make optional
fn atoms(
    db: &Database,
    schema: TypeId,
    multiplicity: Multiplicity,
    atoms: &mut Vec<(Multiplicity, Atom)>,
) {
    let Type::Schema(items) = db.ty(schema) else {
        atoms.push((multiplicity, Atom::Unknown));
        return;
    };
    for item in items.iter() {
        let multiplicity = multiplicity.compose(item.multiplicity);
        match item.element {
            Element::Positional(ty) => atoms.push((multiplicity, Atom::Positional(ty))),
            Element::Keyed { key, value } => atoms.push((multiplicity, Atom::Keyed(key, value))),
            Element::Include(schema) => self::atoms(db, schema, multiplicity, atoms),
            Element::Map(_) => atoms.push((multiplicity, Atom::Unknown)),
        }
    }
}

/// A `do` block's declared type, with what `fill` gives each parameter and
/// channel its signature leaves to the calls it's passed to, in order. A rest's
/// element type isn't left to them. `None` if the declared type doesn't line up
/// with its parameters.
pub(super) fn passed_signature(
    db: &Database,
    data: &super::super::cfg::Func,
    declared: &Function,
    mut fill: impl FnMut(VarId) -> TypeId,
) -> Option<Function> {
    let signature = data.signature.as_ref()?;
    // A function type its signature writes without a channel shares the block's,
    // so each channel is filled once, first
    let [input, output] = [signature.input, signature.output].map(|var| var.map(&mut fill));
    let own: Vec<TypeId> = [input, output].into_iter().flatten().collect();
    let declared = &super::instantiate_block(db, declared, &own);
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
        schema.push(self::item(item.multiplicity, element));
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

/// Whether to hold an item back: if it takes an expectation that its position
/// doesn't give yet, as a collection literal, range, call or template does. A
/// call that can't use its context is finished once it's prepared (see
/// [`Flow::held_call`]).
fn hold(gathering: &Gathering<'_>, expected: Option<TypeId>, value: &Expr) -> bool {
    gathering.hold && expected.is_none() && takes_expectation(value)
}

/// Whether an item takes an expectation, as a collection literal, range, call
/// or template does
fn takes_expectation(value: &Expr) -> bool {
    matches!(
        value.kind,
        ExprKind::Collection { .. }
            | ExprKind::Range { .. }
            | ExprKind::Call { .. }
            | ExprKind::Fmt(_)
    )
}

/// A call's own arguments, what its result is expected to be, and where it is,
/// with the member it calls, if any, to name it by
#[derive(Clone, Copy)]
pub(super) struct Call<'e> {
    pub(super) args: &'e [Item],
    pub(super) expected: Option<TypeId>,
    pub(super) span: Span,
    pub(super) callee: Option<Member>,
    /// Whether it's written in source, so the final pass logs its callee and
    /// the members it reaches
    pub(super) logs: bool,
    /// Whether the callee runs without the caller's channels, as a getter or
    /// setter does, so it's passed `Value` for each
    pub(super) isolated: bool,
}

/// What a call can pass its arguments against, when the callee's parameters are
/// known from its signature alone
#[derive(Default)]
struct Params {
    positional: Vec<Option<TypeId>>,
    /// The type of every positional argument past `positional`
    rest: Option<TypeId>,
    keyed: Vec<(SymbolId, TypeId)>,
}

/// What a run of a rule concludes (see [`Flow::decide`])
struct Decision {
    /// Its results
    values: Vec<TypeId>,
    /// Whether they're decided
    decided: bool,
    /// Whether each is a bottom that defaulting chose
    chosen: Vec<bool>,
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
        self.decide(at, span, expected, &build).values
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
    fn decide<'p>(
        &mut self,
        at: At,
        span: Span,
        expected: Option<TypeId>,
        build: &dyn Fn(&Self, &mut Rule<'_, '_, 'p>) -> Vec<Term>,
    ) -> Decision {
        let gas = Gas::default();
        let template = self.step_template(at);
        // A rule a round left to default, or one in a run that observes, is made
        // defaulting at once: one that's decided without a default is made the
        // same either way
        let default = self.defaulted.contains(&(at.block, at.ctx, span)) || self.observing();
        let run = {
            let gas = &gas;
            let mut solver = self.solver(gas);
            // Made before anything forks, so that every call, held back
            // or not, shares them
            let output = template.as_ref().map(|template| {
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
                output,
                ..Rule::new(&mut solver, self.db, gas)
            };
            let results = build(self, &mut rule);
            let expectation = expected.map(|expected| {
                let expected = rule.closed(expected);
                let provenance = Provenance {
                    actual: None,
                    expected: Some(Origin::local(OriginKind::ExpectedResult, span)),
                };
                rule.solver.expect(results[0], expected, provenance)
            });
            if !rule.held.is_empty() {
                rule.solver.quiesce();
                self.release(&mut rule);
            }
            rule.relate_written();
            let Rule {
                passed,
                mut pending,
                expecting,
                calls,
                logged,
                isolated,
                output,
                ..
            } = rule;
            // A `do` block's result that isn't known yet is waited on only where
            // what the rule concludes can mention it: its results, what it passes
            // its blocks, and what its output is written. One that only a check
            // mentions is bottom at once, and is checked once it's known. One
            // already solved, as a held argument's defaulting run makes it
            // bottom, may be in what the rule concludes, where reaching it
            // can't see.
            let mut free = FxHashSet::default();
            if !pending.is_empty() {
                solver.quiesce();
                let written = output.iter().flat_map(|shared| &shared.items);
                let concluded: Vec<Term> = results
                    .iter()
                    .chain(passed.iter().map(|(_, term)| term))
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
                    free = pending
                        .iter()
                        .filter(|&&(_, term)| !waited(term))
                        .map(|&(var, _)| var)
                        .collect();
                    // A block passed twice is waited on if either result is
                    for &(var, term) in &pending {
                        if waited(term) {
                            free.remove(&var);
                        }
                    }
                }
            }
            for &(var, term) in &pending {
                if free.contains(&var) {
                    let bottom = solver.closed(self.db.bottom());
                    solver.constrain(bottom, term, Provenance::infallible());
                }
            }
            pending.retain(|(var, _)| !free.contains(var));
            let mut starved = FxHashSet::default();
            let outcomes = if default {
                // The blocks it passes values to have run with them, so a
                // result that isn't known yet is one that never completes
                // What's expected of such a result mentions only what the
                // result would give: nothing, until it's known
                let mut given: Vec<InferVarId> = Vec::new();
                for &(var, term) in &pending {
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
                for term in pending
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
                let sinks: Vec<InferVarId> = passed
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
                let written = output.iter().flat_map(|shared| &shared.items);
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
                let parameters: Vec<Term> = passed.iter().map(|&(_, term)| term).collect();
                let roots = match self.iteratee {
                    Some(iteratee) if iteratee == span => outputs(&[], &parameters),
                    _ => outputs(&results, &parameters),
                };
                let roots: Vec<_> = roots
                    .into_iter()
                    .chain(written.map(|&item| (item, Variance::Covariant)))
                    .collect();
                default_all(&mut solver, self.db, true, Some(&roots))
            } else {
                solver.solve()
            };
            trace!(
                "{}: {} make spent {} of {} on {} checks: {}",
                self.tables.locate(self.unit, span),
                if default { "defaulting" } else { "plain" },
                gas.used(),
                gas.limit(),
                outcomes.len(),
                gas.counts()
            );
            Run {
                solver,
                results,
                passed,
                pending,
                expecting,
                calls,
                logged,
                outcomes,
                expectation,
                isolated,
                output,
                starved,
            }
        };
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
        let (mut values, decided): (Vec<TypeId>, bool) = match reified {
            Some(values) if !default && !contradicted && !unresolved => (values, true),
            _ if default => {
                apart = match run.expectation {
                    Some(id) if run.any(run.outcomes.len(), Status::Contradicted) => {
                        run.solver.derived(run.solver.obligation(id))
                    }
                    _ => FxHashSet::default(),
                };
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
                (values, decided && run.pending.is_empty())
            }
            _ => {
                let spans = self.unsettled.entry((at.block, at.ctx)).or_default();
                if !spans.contains(&span) {
                    spans.push(span);
                }
                left = true;
                (vec![self.db.bottom(); run.results.len()], false)
            }
        };
        // What a run that ran out of budget concludes is only what it got to,
        // and joins what it passes as any run's does, so the final pass reports
        // that the call couldn't be checked, whichever run ran out
        if gas.is_exhausted() {
            self.exhausted.insert(span);
        }
        if self.observing() && self.exhausted.contains(&span) {
            self.undecided(span, Residual::Exhausted);
        }
        let Run {
            mut solver,
            results,
            passed,
            pending,
            expecting,
            calls,
            logged,
            outcomes,
            isolated,
            output,
            starved,
            ..
        } = run;
        // A rule blamed for a contradiction fails the alternative of a union
        // it checks a use of, where only one needs to hold
        let mut blame = (self.trying > 0 || self.observing())
            .then(|| Blame::new(&solver, &outcomes, &apart, &isolated));
        if self.trying > 0
            && let Some(blame) = &mut blame
            && (0..outcomes.len()).any(|index| {
                outcomes[index].status == Status::Contradicted
                    && diagnosed(&outcomes[index].provenance).is_some()
                    && blame.is_blamed(index)
            })
        {
            self.failures += 1;
        }
        let bottom = self.db.bottom();
        let chosen = |solver: &Solver<'_>, term| solver.chosen(term).unwrap_or(false);
        for &(term, span, repeated) in &calls {
            if solver.reify(term).is_ok_and(|ty| ty == bottom) && !chosen(&solver, term) {
                self.diverge(span, decided);
                if !repeated {
                    values.fill(bottom);
                }
            }
        }
        let chosen = values
            .iter()
            .zip(&results)
            .map(|(&ty, &term)| ty == bottom && chosen(&solver, term))
            .collect();
        if self.observing() {
            let blame = blame.as_mut().expect("created when observing");
            self.blame(&solver, &outcomes, &apart, &isolated, blame);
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
                self.gaps.insert((at.block, at.ctx));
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
        Decision {
            values,
            decided,
            chosen,
        }
    }

    /// Diagnose what a rule's final run contradicted of what its constraints
    /// check, and record what it couldn't decide
    fn blame(
        &mut self,
        solver: &Solver<'_>,
        outcomes: &[Outcome],
        apart: &FxHashSet<ObligationId>,
        isolated: &FxHashMap<ObligationId, Vec<ObligationId>>,
        blame: &mut Blame<'_, '_>,
    ) {
        // What a value that doesn't fit is found as leaves out what's expected
        // of it
        let mut found = solver.seeded();
        found.extend(apart);
        // What derives from a check an argument held back makes of itself is
        // that check's to report, not also the call's it's passed to
        let mut held = FxHashSet::default();
        for (index, outcome) in outcomes.iter().enumerate() {
            if outcome.status == Status::Contradicted
                && let Some((_, OriginKind::Expression)) = diagnosed(&outcome.provenance)
                && isolated.contains_key(&root(outcome))
                && blame.is_blamed(index)
            {
                held.extend(blame.derived(root(outcome)).iter().copied());
            }
        }
        // A contradiction leaves undetermined what the contradicted check would
        // have determined, and is the run's diagnostic, so a type nothing
        // determines isn't also reported
        let contradicted = (0..outcomes.len()).any(|index| {
            outcomes[index].status == Status::Contradicted
                && diagnosed(&outcomes[index].provenance).is_some()
                && blame.is_blamed(index)
        });
        for (index, outcome) in outcomes.iter().enumerate() {
            let Some((span, kind)) = diagnosed(&outcome.provenance) else {
                continue;
            };
            match (kind, outcome.status) {
                // Its rule reports it left undecided
                (OriginKind::Empty, Status::Unresolved) | (_, Status::Proven) => {}
                (_, Status::Unresolved) => {
                    let mut unsettled = self.unsettled(span, solver, outcome);
                    if contradicted {
                        unsettled
                            .residuals
                            .retain(|residual| *residual != Residual::Inference);
                    }
                    self.settle_unresolved(unsettled);
                }
                (kind, Status::Contradicted) => {
                    let Some(mut causes) = blame.take(index) else {
                        continue;
                    };
                    if let OriginKind::Call { .. } = kind {
                        let all = causes.len();
                        causes.retain(|cause| {
                            let leaf = cause.path.last();
                            leaf.is_none_or(|node| !held.contains(&node.obligation))
                        });
                        if all > 0 && causes.is_empty() {
                            continue;
                        }
                    }
                    let relation = solver.relation(root(outcome));
                    // The callee, or the value that doesn't fit, as what's found
                    // of it if an argument held back in it is left unsolved
                    let checked = relation.checked();
                    let actual = solver
                        .reify_apart(checked, &found)
                        .or_else(|_| solver.reify(checked))
                        .or_else(|_| solver.reify_found(checked))
                        .or_else(|_| solver.reify_open(checked, &found))
                        .ok();
                    // The leaves of a call's binders' bounds that fail
                    let bounds: Vec<_> = (causes.iter())
                        .filter(|cause| {
                            call_argument(&found_origins(&cause.path)).is_none()
                                && (cause.path.iter()).any(|node| {
                                    matches!(node.step, Some(Derivation::InstantiationBound(_)))
                                })
                        })
                        .map(leaf)
                        .collect();
                    let causes = match kind {
                        OriginKind::Misfit(_) => causes,
                        kind => distinct(causes, matches!(kind, OriginKind::Call { .. })),
                    };
                    let problems: Vec<Problem> = match *kind {
                        // An argument is reported once, with a note for each of
                        // its parts that doesn't fit
                        OriginKind::Call { ref callee, .. } => {
                            let callee = callee.as_deref().map(str::to_owned);
                            let mut problems = Vec::new();
                            for cause in causes.iter() {
                                if let (Contradiction::NoOverload, [_]) =
                                    (cause.contradiction, &cause.path[..])
                                {
                                    let overloaded = root(outcome);
                                    let problem = match self.unstaffed(solver, span, overloaded) {
                                        true => Problem::MissingArgument(span),
                                        false => Problem::NoOverload {
                                            span,
                                            callee: callee.clone(),
                                            notes: self.rejections(solver, span, overloaded),
                                        },
                                    };
                                    merge(&mut problems, problem);
                                    continue;
                                }
                                // What doesn't fit the overload chosen is said
                                // of it, not of them all
                                let chosen = cause.path.iter().find_map(|node| {
                                    let Some(Derivation::Overload(index)) = node.step else {
                                        return None;
                                    };
                                    let overload = solver.relation(node.obligation).checked();
                                    let overload = solver.reify(overload).ok()?;
                                    Some(self.overload(solver, root(outcome), index, overload))
                                });
                                let callee = chosen.or_else(|| actual.map(|ty| self.shown(ty)));
                                let mut problem = self.call_problem(
                                    solver,
                                    span,
                                    &cause.path,
                                    cause.contradiction,
                                    &callee,
                                );
                                // An argument that fits its parameter, but solves
                                // a binder whose bound fails, is shown alone
                                if bounds.contains(&leaf(cause))
                                    && let Problem::Argument { expected, .. } = &mut problem
                                {
                                    *expected = None;
                                }
                                merge(&mut problems, problem);
                            }
                            problems
                        }
                        OriginKind::Misfit(misfit) => {
                            let found = actual
                                .map_or(Shown::Type("?".to_owned()), |found| self.subject(found));
                            let excess = (misfit == Misfit::Spreadable)
                                .then(|| {
                                    causes.iter().find_map(|cause| {
                                        self.spread_excess(&cause.path, cause.contradiction)
                                    })
                                })
                                .flatten();
                            match excess {
                                Some((false, item)) => {
                                    vec![Problem::KeyedSpread { span, found, item }]
                                }
                                Some((true, item)) => {
                                    vec![Problem::PositionalSpread { span, found, item }]
                                }
                                None => vec![Problem::Misfit {
                                    span,
                                    found,
                                    misfit,
                                }],
                            }
                        }
                        _ => {
                            let mut notes = Vec::new();
                            for cause in causes.iter() {
                                if let Some(note) =
                                    self.cause(solver, &cause.path, 0, cause.contradiction)
                                    && !notes.contains(&note)
                                {
                                    notes.push(note);
                                }
                            }
                            // A family none of whose cases the value fits is
                            // named alone, as its note names it
                            let family = causes.iter().find_map(|cause| {
                                match (cause.contradiction, &cause.path[..]) {
                                    (Contradiction::NoCase(family), [_]) => Some(family),
                                    _ => None,
                                }
                            });
                            let expected = match family {
                                Some(family) => Some(self.db.intern(Type::Decl(family))),
                                None => relation
                                    .sides()
                                    .and_then(|(_, expected)| solver.reify(expected).ok()),
                            };
                            let (found, expected) = match (actual, expected) {
                                (Some(found), Some(expected)) => {
                                    let (found, expected) = self.pair(found, expected);
                                    (found, Some(expected))
                                }
                                (found, _) => (
                                    found.map_or(Shown::Type("?".to_owned()), |found| {
                                        self.subject(found)
                                    }),
                                    None,
                                ),
                            };
                            vec![Problem::Argument {
                                span,
                                found,
                                expected,
                                causes: notes,
                                written: Vec::new(),
                            }]
                        }
                    };
                    for problem in problems {
                        self.problem(problem);
                    }
                }
            }
        }
    }

    /// Whether each overload of a call none accepts is rejected only for an
    /// argument that isn't passed, which is then all there is to say
    fn unstaffed(&self, solver: &Solver<'_>, span: Span, overloaded: ObligationId) -> bool {
        let rejections = solver.rejections(overloaded);
        !rejections.is_empty()
            && rejections.iter().all(|rejection| {
                !rejection.contradictions.is_empty()
                    && rejection.contradictions.iter().all(|cause| {
                        let problem = self.call_problem(
                            solver,
                            span,
                            &cause.path,
                            cause.contradiction,
                            &None,
                        );
                        matches!(problem, Problem::MissingArgument(_))
                    })
            })
    }

    /// Why each overload of an overloaded callee was rejected by a call: the
    /// overload, and what its trial's contradictions say, as they would of a
    /// call of it alone
    fn rejections(&self, solver: &Solver<'_>, span: Span, overloaded: ObligationId) -> Vec<String> {
        let mut notes = Vec::new();
        for rejection in solver.rejections(overloaded).iter() {
            let overload = rejection
                .overload
                .map(|ty| self.overload(solver, overloaded, rejection.index, ty));
            let mut problems = Vec::new();
            for cause in &rejection.contradictions {
                let problem =
                    self.call_problem(solver, span, &cause.path, cause.contradiction, &overload);
                merge(&mut problems, problem);
            }
            let mut reasons = Vec::new();
            for problem in problems {
                let mut reason = String::new();
                let _ = problem.message(&mut reason);
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
            let overload = overload.unwrap_or_else(|| "?".to_owned());
            notes.push(match &reasons[..] {
                [] => format!("`{overload}`"),
                _ => format!("`{overload}`: {}", reasons.join("; ")),
            });
        }
        notes
    }

    /// What an unresolved outcome at `span` comes to: an error for each choice
    /// of overload trials left ambiguous with nothing dynamic to excuse it, and
    /// what's undecided besides
    pub(super) fn unsettled(
        &self,
        span: Span,
        solver: &Solver<'_>,
        outcome: &Outcome,
    ) -> Unsettled {
        let root = diagnosed(&outcome.provenance).map(|(_, kind)| kind);
        let mut problems = Vec::new();
        let mut rest = Vec::new();
        let mut found = FxHashMap::default();
        for diagnostic in &outcome.diagnostics {
            let ambiguous = match (diagnostic.issue, &diagnostic.path[..]) {
                (Issue::Residual(Residual::Ambiguous), [.., leaf]) => *leaf,
                _ => {
                    rest.push(diagnostic);
                    continue;
                }
            };
            let problem = match solver.relation(ambiguous) {
                // A call is only placed at its own span
                Relation::Call(_) => match (root, &diagnostic.path[..]) {
                    (Some(OriginKind::Call { callee, .. }), [_]) => self
                        .ambiguous_call(solver, ambiguous)
                        .map(|survivors| Problem::AmbiguousCall {
                            span,
                            callee: callee.as_deref().map(str::to_owned),
                            survivors,
                        }),
                    _ => None,
                },
                Relation::Subtype { .. } => {
                    self.ambiguous_value(solver, ambiguous)
                        .map(|(value, expected, survivors)| {
                            // A value passed is placed at its argument
                            let path = solver.trace(
                                outcome,
                                &diagnostic.path,
                                &diagnostic.edges,
                                &mut found,
                            );
                            let span = call_argument(&found_origins(&path))
                                .map_or(span, |(_, argument)| argument);
                            Problem::AmbiguousValue {
                                span,
                                value,
                                expected,
                                survivors,
                            }
                        })
                }
                Relation::Empty(_) | Relation::Case { .. } | Relation::Assigned(_) => None,
            };
            match problem {
                Some(problem) => problems.push(problem),
                None => rest.push(diagnostic),
            }
        }
        let residuals = match (problems.is_empty(), rest.is_empty()) {
            (false, true) => Vec::new(),
            _ => super::residuals(rest),
        };
        Unsettled {
            span,
            problems,
            residuals,
        }
    }

    /// Report what an unresolved outcome comes to (see [`Flow::unsettled`])
    pub(super) fn settle_unresolved(&mut self, unsettled: Unsettled) {
        for problem in unsettled.problems {
            self.problem(problem);
        }
        for residual in unsettled.residuals {
            self.undecided(unsettled.span, residual);
        }
    }

    /// The overloads left possible of an overloaded call trials left ambiguous,
    /// unless what it's passed is partly dynamic. Several may then fit only for
    /// lack of what would tell them apart, so the call is only undecided.
    fn ambiguous_call(&self, solver: &Solver<'_>, overloaded: ObligationId) -> Option<Vec<String>> {
        let possible = solver.possible(overloaded);
        if possible.is_empty() {
            return None;
        }
        let Relation::Call(call) = solver.relation(overloaded) else {
            return None;
        };
        // What chooses: the arguments' twin
        let gradual = solver
            .reify(solver.twin(call.arguments))
            .map_or(true, |ty| self.db.contains_unknown(ty));
        if gradual {
            return None;
        }
        let overloads = match solver.reify(call.callee).map(|ty| self.db.ty(ty)) {
            Ok(Type::Overloaded { overloads, .. }) => overloads.clone(),
            Ok(&Type::Decl(decl)) => self
                .db
                .overloads(decl)
                .iter()
                .map(|&overload| self.db.declaration(overload).ty)
                .collect(),
            _ => return None,
        };
        let survivors = possible
            .into_iter()
            .filter_map(|index| Some((index, *overloads.get(index)?)))
            .map(|(index, overload)| self.overload(solver, overloaded, index, overload))
            .collect();
        Some(survivors)
    }

    /// An overloaded value, or a callable with several signatures, related to
    /// a function type whose parameters trials left several of them taking:
    /// the value's name, if it has one, the function type, and the overloads
    /// left possible. `None` if what would tell them apart is partly dynamic,
    /// or the judgment's alternatives aren't overloads.
    fn ambiguous_value(
        &self,
        solver: &Solver<'_>,
        judgment: ObligationId,
    ) -> Option<(Option<String>, Shown, Vec<String>)> {
        let Relation::Subtype {
            actual, expected, ..
        } = solver.relation(judgment)
        else {
            return None;
        };
        // Only the parameters and channels choose
        let expected = solver.reify(expected).ok()?;
        let Type::Function(function) = self.db.ty(expected) else {
            return None;
        };
        let selection = [Some(function.params), function.input, function.output];
        if selection
            .into_iter()
            .flatten()
            .any(|ty| self.db.contains_unknown(ty))
        {
            return None;
        }
        let possible = solver.possible_terms(judgment);
        if possible.len() < 2 {
            return None;
        }
        let survivors = possible
            .into_iter()
            .map(|(index, term)| {
                let ty = solver.reify(term).ok()?;
                Some(self.overload(solver, judgment, index, ty))
            })
            .collect::<Option<_>>()?;
        // A callable's signatures are its class's, not its own
        let value = solver
            .reify(actual)
            .ok()
            .filter(|&ty| match self.db.ty(ty) {
                Type::Overloaded { .. } => true,
                &Type::Decl(decl) => !self.db.overloads(decl).is_empty(),
                _ => false,
            });
        let value = value.map(|ty| self.shown(ty));
        Some((value, self.subject(expected), survivors))
    }

    /// An overload of the overloaded callee of `overloaded`'s judgment, by its
    /// index, as its declaration names it
    fn overload(
        &self,
        solver: &Solver<'_>,
        overloaded: ObligationId,
        index: usize,
        ty: TypeId,
    ) -> String {
        let callee = solver.relation(overloaded).checked();
        let function = match solver.reify(callee).map(|ty| self.db.ty(ty)) {
            Ok(&Type::Overloaded { function, .. }) => function,
            Ok(&Type::Decl(decl)) => Some(decl),
            _ => None,
        };
        match function.and_then(|function| self.db.overloads(function).get(index)) {
            Some(&decl) => self
                .db
                .render_declared(decl, ty, &self.names(), Style::Reader),
            None => self.shown(ty),
        }
    }

    /// What a contradiction under a call's constraint says, through the path of
    /// derivations to it
    fn call_problem(
        &self,
        solver: &Solver<'_>,
        span: Span,
        path: &[Node],
        contradiction: Contradiction,
        callee: &Option<String>,
    ) -> Problem {
        match contradiction {
            Contradiction::Conflict => return Problem::Conflict(span),
            Contradiction::Unadmitted(key) => {
                let key = self.subject(key);
                return Problem::Unadmitted { span, key };
            }
            Contradiction::Required(key) => {
                let key = self.subject(key);
                return Problem::Required { span, key };
            }
            Contradiction::Unrepeatable(key) => {
                let key = self.subject(key);
                return Problem::Unrepeatable { span, key };
            }
            Contradiction::Shifted(key) => {
                let key = self.subject(key);
                return Problem::Shifted { span, key };
            }
            Contradiction::Unextendable => return Problem::Unextendable(span),
            _ => {}
        }
        let origins = found_origins(path);
        // Several arguments, or none, are what a rest takes: where they fit no
        // case of its schema family, the cases say why
        let causes = match contradiction {
            Contradiction::NoCase(_) => self
                .cause(solver, path, path.len() - 1, contradiction)
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let fallback = Problem::Call {
            span,
            callee: callee.clone().unwrap_or_else(|| "?".to_owned()),
            causes,
        };
        let argument = call_argument(&origins);
        let Some((root, arg)) = argument else {
            // The call's own input or output, shown as an argument is
            if let Some((index, io)) = call_io(path)
                && let Some((found, expected)) = self.node_shown(&path[index])
            {
                let causes = self
                    .cause(solver, path, index, contradiction)
                    .into_iter()
                    .collect();
                return Problem::Io {
                    span,
                    io,
                    found,
                    expected,
                    causes,
                };
            }
            return match (contradiction, origins.last()) {
                (Contradiction::Excess(index), Some(Some(origin)))
                    if let OriginKind::Arguments(arguments) = &origin.kind =>
                {
                    Problem::ExtraArgument(arguments.get(index).copied().unwrap_or(span))
                }
                (Contradiction::Missing(_), Some(Some(origin)))
                    if matches!(origin.kind, OriginKind::Arguments(_)) =>
                {
                    Problem::MissingArgument(span)
                }
                // Arguments that may all be absent fit no case of a family,
                // and no case is rejected for what's passed: each takes an
                // argument that's always passed
                (Contradiction::NoCase(family), _)
                    if let Some(node) = path.last()
                        && solver.case_rejections(node.obligation, family).is_empty()
                        && let Some((Some(found), _)) = node.sides
                        && let Type::Schema(items) = self.db.ty(found)
                        && (items.iter())
                            .all(|item| item.multiplicity != Multiplicity::Required) =>
                {
                    Problem::MissingArgument(span)
                }
                _ => fallback,
            };
        };
        // The node where the argument is reached, each unsolved side shown as
        // the bound of it that fails, or what's found of it
        let Some((found, expected)) = self.node_shown(&path[root]) else {
            return fallback;
        };
        // What fails may lie deeper than the argument's own relation, as in a
        // binder's bound its type solves
        let causes = self
            .cause(solver, path, root, contradiction)
            .into_iter()
            .collect();
        // A `do` block's writes its output doesn't fit
        let mut written = Vec::new();
        for node in path {
            for origin in [&node.origins.actual, &node.origins.expected]
                .into_iter()
                .flatten()
            {
                if let OriginKind::Written(spans) = &origin.kind {
                    for &span in spans.iter() {
                        if !written.contains(&span) {
                            written.push(span);
                        }
                    }
                }
            }
        }
        Problem::Argument {
            span: arg,
            found,
            expected,
            causes,
            written,
        }
    }

    /// A node's sides as a diagnostic shows them (see [`shown_sides`]),
    /// rendered: its found side, and its expected one where that's shown
    fn node_shown(&self, node: &Node) -> Option<(Shown, Option<Shown>)> {
        let (Some(found), expected) = shown_sides(node)? else {
            return None;
        };
        Some(match expected {
            Some(expected) => {
                let (found, expected) = self.pair(found, expected);
                (found, Some(expected))
            }
            None => (self.subject(found), None),
        })
    }

    /// Notes on a contradiction below the relation at `path[start]`, which its
    /// diagnostic shows: what doesn't fit what, then each type found around it,
    /// innermost first. Each step that reverses a relation, as into a
    /// contravariant position, swaps which of its sides is the found one. A
    /// literal's class only restates the literal, and a contradiction of the
    /// shown relation itself needs a note only to name an item, or to say that
    /// an item may repeat.
    fn cause(
        &self,
        solver: &Solver<'_>,
        path: &[Node],
        start: usize,
        contradiction: Contradiction,
    ) -> Option<Vec<String>> {
        let step = |index: usize| path[index].step.as_ref();
        let mut end = path.len();
        while end > start + 1 && matches!(step(end - 1), Some(Derivation::IntrinsicBacking(_))) {
            end -= 1;
        }
        // Whether each obligation's expected side is the found one
        let reversed: Vec<bool> = path[start + 1..end]
            .iter()
            .scan(false, |reversed, node| {
                *reversed ^= node.step.as_ref().is_some_and(Derivation::reverses);
                Some(*reversed)
            })
            .collect();
        let reversed = |index: usize| index > start && reversed[index - start - 1];
        // Below a check's root, only subtypes are derived
        let sides = |index: usize| path[index].sides;
        let found_side = |index: usize| {
            let (actual, expected) = sides(index)?;
            match reversed(index) {
                false => actual,
                true => expected,
            }
        };
        let (leaf_actual, leaf_expected) = sides(end - 1)?;
        // A family is named alone: which case a schema fits doesn't depend on
        // the family's arguments, which may not be solved
        let leaf_expected = match contradiction {
            Contradiction::NoCase(family) => Some(self.db.intern(Type::Decl(family))),
            _ => leaf_expected,
        };
        let (actual, expected) = self.pair(leaf_actual?, leaf_expected?);
        // An item that may repeat is related once, after itself as well as
        // after what precedes it. That is said of the shown relation too: what
        // the item doesn't fit there may be what it gives itself.
        const REPEATS: &str = "it may repeat, so it must also fit after itself";
        let repeats = (0..end).any(|index| matches!(step(index), Some(Derivation::Repeat(_))));
        let note = match (contradiction, reversed(end - 1)) {
            (Contradiction::Missing(item), flipped) => {
                match (
                    leaf_expected.and_then(|schema| self.schema_item(schema, item)),
                    flipped,
                ) {
                    (Some(item), false) => format!("{actual} may be missing {item}"),
                    (Some(item), true) => {
                        format!("{expected} requires {item}, which {actual} may be missing")
                    }
                    (None, _) => format!("{actual} may be missing an item of {expected}"),
                }
            }
            (Contradiction::Excess(item), _) => {
                match leaf_actual.and_then(|schema| self.schema_item(schema, item)) {
                    Some(item) => format!("{expected} doesn't admit {item}"),
                    None => format!("{expected} doesn't admit every item of {actual}"),
                }
            }
            (Contradiction::Reordered(first, second), _) => match leaf_actual.and_then(|schema| {
                Some((
                    self.schema_item(schema, first)?,
                    self.schema_item(schema, second)?,
                ))
            }) {
                Some((first, second)) => format!(
                    "{actual} has {first} before {second}, but {expected} has them the other way around"
                ),
                None => format!("{actual} has positional items in another order than {expected}"),
            },
            (Contradiction::Nominal, _) => format!(
                "{expected} is nominal: every value has its members, so a class is below it only by naming it"
            ),
            (Contradiction::MissingMember(key), _) => {
                let member = self.db.member_name(key);
                format!("{actual} has no `{member}`, which {expected} requires")
            }
            (
                Contradiction::ChangedMember {
                    key,
                    provided,
                    required,
                },
                _,
            ) => {
                let member = self.db.member_name(key);
                format!(
                    "{expected} requires `{member}` to be {required}, but {actual}'s is {provided}"
                )
            }
            (Contradiction::NoCase(_), _) => format!("{actual} fits no case of {expected}"),
            // The shown relation needs no note, nor does one shown as the same
            // types
            (_, flipped)
                if end == start + 1
                    || (!flipped
                        && shown_sides(&path[start]) == Some((leaf_actual, leaf_expected))) =>
            {
                return repeats.then(|| vec![REPEATS.to_owned()]);
            }
            (_, false) => format!("{actual} does not fit {expected}"),
            (_, true) => format!("{expected} doesn't accept {actual}"),
        };
        let mut notes = vec![note];
        if let Contradiction::NoCase(family) = contradiction {
            notes.extend(self.case_notes(solver, path[end - 1].obligation, family));
        }
        let shown = found_side(start).map(|ty| self.shown(ty));
        let mut last = found_side(end - 1).map(|ty| self.shown(ty));
        for index in (start + 1..end).rev() {
            // A member a protocol requires is named, even at the leaf
            if let Some(&Derivation::Member { key, .. }) = step(index) {
                let member = self.db.member_name(key);
                notes.push(format!("in member `{member}`"));
                continue;
            }
            // What a case builds isn't written where the schema that fits it is
            if let Some(Derivation::CaseResult) = step(index) {
                if let Some(built) = found_side(index) {
                    notes.push(format!("the case it fits gives `{}`", self.shown(built)));
                }
                continue;
            }
            if index == end - 1 {
                continue;
            }
            // Only steps into a type's parts are where a reader can look
            if !matches!(
                step(index),
                Some(
                    Derivation::Argument { .. }
                        | Derivation::Parameters
                        | Derivation::Arguments
                        | Derivation::Return
                        | Derivation::Input
                        | Derivation::Output
                        | Derivation::UnionMember(_)
                        | Derivation::Item(_)
                        | Derivation::Key(_)
                )
            ) {
                continue;
            }
            let Some(around) = found_side(index).map(|ty| self.shown(ty)) else {
                continue;
            };
            if Some(&around) == last.as_ref() || Some(&around) == shown.as_ref() {
                continue;
            }
            notes.push(format!("in `{around}`"));
            last = Some(around);
        }
        if repeats {
            notes.push(REPEATS.to_owned());
        }
        Some(notes)
    }

    /// Why each case of a schema family was rejected by a schema none of them
    /// fits: what tells the case from the others that the schema doesn't fit.
    /// Cases rejected for the same reasons share a note.
    fn case_notes(&self, solver: &Solver<'_>, judged: ObligationId, family: DeclId) -> Vec<String> {
        let mut groups: Vec<(Vec<usize>, Vec<String>)> = Vec::new();
        let cases = &self.db.declaration(family).cases;
        for rejection in solver.case_rejections(judged, family).iter() {
            // A case's schema is shown as it's written where its binders
            // aren't solved
            let written = match self.db.ty(cases[rejection.index].body) {
                Type::Quantified { body, .. } => *body,
                _ => cases[rejection.index].body,
            };
            let mut reasons = Vec::new();
            for cause in &rejection.contradictions {
                let mut path = cause.path.to_vec();
                if let [_, body] = &mut path[..]
                    && let Some((actual, None)) = body.sides
                {
                    body.sides = Some((actual, Some(written)));
                }
                let notes = self.cause(solver, &path, 0, cause.contradiction);
                if let Some(reason) = notes.and_then(|notes| notes.into_iter().next())
                    && !reasons.contains(&reason)
                {
                    reasons.push(reason);
                }
            }
            match groups.iter_mut().find(|(_, other)| *other == reasons) {
                Some((cases, _)) => cases.push(rejection.index + 1),
                None => groups.push((vec![rejection.index + 1], reasons)),
            }
        }
        // Nothing is known of why where the schema's items weren't yet
        if groups.iter().all(|(_, reasons)| reasons.is_empty()) {
            return Vec::new();
        }
        groups
            .into_iter()
            .map(|(cases, reasons)| {
                let cases = match cases[..] {
                    [case] => format!("case {case}"),
                    [first, .., last] if last - first + 1 == cases.len() && cases.len() > 2 => {
                        format!("cases {first} to {last}")
                    }
                    _ => {
                        let cases: Vec<String> = cases.iter().map(usize::to_string).collect();
                        format!("cases {}", cases.join(", "))
                    }
                };
                match reasons.is_empty() {
                    true => cases,
                    false => format!("{cases}: {}", reasons.join("; ")),
                }
            })
            .collect()
    }

    /// The item a spread's target refuses, where that's what `contradiction`
    /// at the end of `path` is, and whether it's positional: a keyed item is
    /// what a sequence can't take, and a positional one what a dict can't
    fn spread_excess(&self, path: &[Node], contradiction: Contradiction) -> Option<(bool, String)> {
        let Contradiction::Excess(index) = contradiction else {
            return None;
        };
        let (Some(schema), _) = path.last()?.sides? else {
            return None;
        };
        let Type::Schema(items) = self.db.ty(schema) else {
            return None;
        };
        let positional = match items.get(index)?.element {
            Element::Positional(_) => true,
            Element::Keyed { .. } => false,
            Element::Include(_) | Element::Map(_) => return None,
        };
        Some((positional, self.schema_item(schema, index)?))
    }

    /// A schema's top-level item as a diagnostic names it
    fn schema_item(&self, schema: TypeId, index: usize) -> Option<String> {
        self.db
            .schema_item(schema, index, &self.names(), Style::Reader)
    }

    /// A call: its callee's type below the function type its arguments call it as.
    /// A `do` block among them enters as its function type, with a fresh variable
    /// for each parameter and channel its signature leaves open. What the callee
    /// passes them joins into its signature, and its result, until the block's
    /// analysis gives it, is a variable that keeps the call undecided. An argument
    /// that takes an expectation its generic callee's signature alone doesn't give
    /// is held back, and released in the call's rule (see [`Flow::release`]).
    /// A comprehension's arguments are passed as often as it says: see
    /// [`Flow::gather`]. A callee that isn't a function is called as
    /// [`Flow::call_value`] says.
    pub(super) fn call(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let ExprKind::Call { callee, args, .. } = &expr.kind else {
            unreachable!("a call")
        };
        let callee_type = self.eval(at, state, operands, callee);
        let call = Call {
            args,
            expected,
            span: expr.span,
            callee: None,
            logs: true,
            isolated: false,
        };
        self.call_value(at, state, operands, (callee_type, callee.span), &[], call)
    }

    /// A call of an evaluated callee, passing `leading` before the call's own
    /// arguments, as calling a member's value passes an operator's operands. How
    /// it reaches a signature is [`Flow::call_target`]'s. Each alternative of a
    /// union must take the call (see [`Flow::call_union`]).
    pub(super) fn call_value(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        callee: (TypeId, Span),
        leading: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let targets = self.value_targets(callee, leading, call.span);
        self.call_targets(at, state, operands, targets, call)
    }

    /// The targets calling `callee` reaches, passing `leading` before the call's
    /// own arguments: one for each alternative of a union
    pub(super) fn value_targets(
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

    /// A call through each of `targets`, which must all take it. Several are
    /// called as [`Flow::call_union`] says.
    pub(super) fn call_targets(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        targets: Vec<CallTarget>,
        call: Call<'_>,
    ) -> TypeId {
        match <[CallTarget; 1]>::try_from(targets) {
            Ok([target]) => {
                let receivers = &target.receivers;
                let call = Call {
                    callee: target.member.or(call.callee),
                    isolated: target.isolated,
                    ..call
                };
                let given =
                    self.call_signature(at, state, operands, &target.signature, receivers, call);
                target.gives(given, self.db.bottom())
            }
            Err(targets) => self.call_union(at, state, operands, &targets, call),
        }
    }

    /// A call of `callee`, passing `receivers` before the call's own arguments, as
    /// a method call passes its receiver
    pub(super) fn call_with(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        callee_type: TypeId,
        receivers: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> TypeId {
        let prepared = self.prepare_call(at, state, operands, callee_type, receivers, call);
        self.finish_prepared(at, prepared, call.expected)
    }

    /// A call of `callee` as [`Flow::call_with`] makes it, with its arguments
    /// evaluated and its expectation not yet given
    pub(super) fn prepare_call(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        callee: TypeId,
        receivers: &[(TypeId, Span)],
        call: Call<'_>,
    ) -> PreparedCall {
        for &receiver in receivers {
            self.turns_on(call.span, receiver);
        }
        let mut params = self.params(callee).unwrap_or_default();
        let skipped = receivers.len().min(params.positional.len());
        params.positional.drain(..skipped);
        let generic =
            matches!(self.db.ty(callee), Type::Quantified { .. }) || self.overloaded(callee);
        let mut values = self.values(at, state, operands, call.args, Some(&params), true, generic);
        received(&mut values, receivers, self.db.bottom());
        PreparedCall {
            callee,
            values,
            member: call.callee,
            span: call.span,
            logs: call.logs,
            isolated: call.isolated,
            channels: self.passed_channels(at, call.isolated),
        }
    }

    /// Finish a call [`Flow::prepare_call`] made, expecting `expected` of its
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

    /// A call of a union's alternatives, its arguments evaluated once. Each is
    /// solved separately, with the arguments held back released in its own rule,
    /// so a diagnostic's argument indexes are its own receivers', and the call
    /// gives what they give.
    fn call_union(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        targets: &[CallTarget],
        call: Call<'_>,
    ) -> TypeId {
        let (bottom, unknown) = (self.db.bottom(), self.db.unknown());
        let mut values = self.values(at, state, operands, call.args, None, true, true);
        values.never |= targets
            .iter()
            .flat_map(|target| &target.receivers)
            .any(|&(ty, _)| ty == bottom);
        if values.never {
            self.diverge(call.span, false);
            return bottom;
        }
        // An alternative that never returns ends the path only if they all do
        let diverged = self.diverged;
        let given = self.each_alternative(targets, |flow, target| {
            received(&mut values, &target.receivers, bottom);
            let callee = target.signature.callee(flow.db).unwrap_or(unknown);
            let call = Call {
                callee: target.member.or(call.callee),
                isolated: target.isolated,
                ..call
            };
            let given = flow.finish_call(at, callee, &values, call);
            values.values.drain(..target.receivers.len());
            let given = target.gives(given, bottom);
            trace!(
                "{}: alternative {} gives {}",
                flow.tables.locate(flow.unit, call.span),
                flow.show(callee),
                flow.show(given)
            );
            given
        });
        let result = self.lub_all(given);
        if result != bottom {
            self.diverged = diverged;
        }
        result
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
            vec![call_constraint(
                rule,
                values,
                spread,
                (span, name.clone(), call.logs),
                callee_type,
                input,
                output.clone(),
            )]
        });
        let given = decision.values[0];
        if given == bottom && !decision.chosen[0] {
            self.diverge(span, decision.decided);
        }
        trace!(
            "{}: call of {} gives {}",
            self.tables.locate(self.unit, span),
            self.show(callee_type),
            self.show(given)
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
    fn unchecked(&mut self, at: At, values: &Values, span: Span) {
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
    pub(super) fn callable(&self, callee: TypeId) -> bool {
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
        match self.db.ty(call.callee) {
            Type::Overloaded { overloads, .. } => overloads.iter().any(|&ty| signature(ty)),
            _ => signature(call.callee),
        }
    }

    /// Evaluate an item held back as far as it can be without its expectation.
    /// What's left to finish is held back; anything else is evaluated whole,
    /// giving its type: a call of a union's alternatives, one its rule won't
    /// check or one that can't use its context, and what's never produced.
    fn prepare(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
    ) -> Result<Prepared, TypeId> {
        match &expr.kind {
            ExprKind::Call { callee, args, .. } => {
                let callee_type = self.eval(at, state, operands, callee);
                let targets = self.value_targets((callee_type, callee.span), &[], expr.span);
                let call = Call {
                    args,
                    expected: None,
                    span: expr.span,
                    callee: None,
                    logs: true,
                    isolated: false,
                };
                match <[CallTarget; 1]>::try_from(targets) {
                    Ok([target]) => {
                        let callee = target
                            .signature
                            .callee(self.db)
                            .unwrap_or(self.db.unknown());
                        let call = Call {
                            callee: target.member,
                            ..call
                        };
                        let receivers = &target.receivers;
                        let call = self.prepare_call(at, state, operands, callee, receivers, call);
                        self.held_call(at, call, target.instance())
                    }
                    Err(targets) => Err(self.call_union(at, state, operands, &targets, call)),
                }
            }
            ExprKind::Range { .. } => match self.prepare_range(at, state, operands, expr) {
                Ok(call) => self.held_call(at, call, None),
                Err(ty) => Err(ty),
            },
            ExprKind::Collection { .. } => {
                let collection = self.prepare_collection(at, state, operands, expr, None);
                match self.unchecked_collection(at, &collection) {
                    Some(ty) => Err(ty),
                    None => Ok(Prepared::Collection(collection)),
                }
            }
            ExprKind::Fmt(parts) => {
                let Some(class) = self.designated(Designated::Fmt) else {
                    return Err(self.eval(at, state, operands, expr));
                };
                let values = self.fmt_parts(at, state, operands, parts, None);
                if values.never {
                    return Err(self.db.bottom());
                }
                let schema = self.fmt_holes(parts);
                let preview = self.fmt_application(Designated::Fmt, vec![self.db.bottom(), schema]);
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
                self.show(call.callee)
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
    fn release<'p>(&self, rule: &mut Rule<'_, '_, 'p>) {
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
            let argument = match kind {
                Collection::Array => fork.infer(),
                Collection::Tuple => fork.infer_kind(Kind::Schema, Rest::Positional),
                Collection::Dict | Collection::Record | Collection::Pack => {
                    fork.infer_kind(Kind::Schema, Rest::All)
                }
            };
            let kind = match kind {
                Collection::Array => Kind::Type,
                _ => Kind::Schema,
            };
            let mut holes = Holes {
                db: self.db,
                group: Vec::new(),
            };
            let hole = holes.hole(argument, kind);
            let ty = holes.apply(*class, vec![hole]);
            let environment = fork.environment(fork.empty_environment(), holes.group);
            let shape = fork.view(ty, environment);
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
        let pending = rule.pending.len();
        trace!(
            "{}: sub-rule of a held argument",
            self.tables
                .locate(self.unit, held.prepared.span().unwrap_or(INVALID_SPAN))
        );
        let delta = {
            let mut fork = rule.solver.fork(gas);
            let mut sub = Rule {
                passed: std::mem::take(&mut rule.passed),
                pending: std::mem::take(&mut rule.pending),
                expecting: std::mem::take(&mut rule.expecting),
                calls: std::mem::take(&mut rule.calls),
                logging: rule.logging,
                logged: std::mem::take(&mut rule.logged),
                isolated: std::mem::take(&mut rule.isolated),
                repeated: held.repeated,
                defaulting: rule.defaulting,
                blind: rule.blind,
                output: rule.output.take(),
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
                for index in pending..sub.pending.len() {
                    let (_, term) = sub.pending[index];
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
            let Rule {
                passed,
                pending,
                expecting,
                calls,
                logged,
                mut isolated,
                output,
                ..
            } = sub;
            rule.output = output;
            // The checks made in it, as one solved alone would make them,
            // don't take in what's expected of it
            for check in fork.root_obligations() {
                if !seeds.contains(&check) {
                    isolated.entry(check).or_default().extend(&seeds);
                }
            }
            (
                rule.passed,
                rule.pending,
                rule.expecting,
                rule.calls,
                rule.logged,
                rule.isolated,
            ) = (passed, pending, expecting, calls, logged, isolated);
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
                let result = call_constraint(
                    rule,
                    &call.values,
                    spread,
                    (call.span, name, call.logs),
                    call.callee,
                    input,
                    output,
                );
                rule.calls.push((result, call.span, rule.repeated));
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
    fn contextual(&mut self, at: At, func: FuncId) -> Option<Lambda> {
        let (db, ir) = (self.db, self.ir);
        let data = ir.func(func);
        let signature = data.signature.as_ref()?;
        let declared = self.declared[func.index()].clone()?;
        if !self.observing() {
            let key = (at.block, at.ctx);
            self.typed.insert(func, key);
            self.passes.entry(key).or_default().push(func);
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
    fn params(&self, callee: TypeId) -> Option<Params> {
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

    /// Evaluate the items of an argument list or collection in order, each
    /// expecting what `params` gives its position. With `contextual`, a `do` block
    /// among them is left for the rule to type. With `hold`, an item that takes an
    /// expectation, but whose position `params` doesn't know, is held back (see
    /// [`Flow::release`]).
    #[expect(clippy::too_many_arguments, reason = "how items are gathered")]
    fn values(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        items: &[Item],
        params: Option<&Params>,
        contextual: bool,
        hold: bool,
    ) -> Values {
        let mut values = Values::default();
        let mut gathering = Gathering {
            params,
            contextual,
            hold,
            position: 0,
            exact: true,
        };
        let place = Place {
            multiplicity: Multiplicity::Required,
            group: None,
            comprehension: false,
        };
        let mut placed = Vec::new();
        self.gather(
            at,
            state,
            operands,
            items,
            &mut gathering,
            place,
            &mut values,
            &mut placed,
        );
        values.values = placed;
        values
    }

    /// Gather items into `out`, as they occur at `place`. An `if` outside every
    /// `for` gives its branches' items once each, if they're alike, and otherwise
    /// makes them optional.
    #[expect(clippy::too_many_arguments, reason = "one recursion's state")]
    fn gather(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        items: &[Item],
        gathering: &mut Gathering<'_>,
        place: Place,
        values: &mut Values,
        out: &mut Vec<Placed>,
    ) {
        let bottom = self.db.bottom();
        let produced = |values: &mut Values, ty: TypeId| {
            let never = ty == bottom;
            values.never |= never && !place.comprehension;
            !never
        };
        let placed = |value| Placed {
            value,
            multiplicity: place.multiplicity,
            group: place.group,
        };
        for item in items {
            // A rule types a `do` block it's given
            let lambda = match item {
                Item::Pos(value) | Item::Key(_, value) if gathering.contextual => {
                    match value.kind {
                        ExprKind::Lambda(func) => self.contextual(at, func),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(lambda) = lambda {
                let (item_at, value) = match item {
                    Item::Pos(value) => {
                        gathering.advance(place);
                        (ItemAt::Positional, value)
                    }
                    &Item::Key(key, ref value) => (ItemAt::Keyword(key), value),
                    _ => unreachable!("a positional or keyed item"),
                };
                out.push(placed(Value::Lambda(item_at, lambda, value.span)));
                continue;
            }
            match item {
                Item::Pos(value) => {
                    let expected = gathering.expected();
                    gathering.advance(place);
                    let ty = match hold(gathering, expected, value) {
                        true => match self.prepare(at, state, operands, value) {
                            Ok(prepared) => {
                                values.held.push(prepared);
                                let index = values.held.len() - 1;
                                let held = Value::Held(ItemAt::Positional, index, value.span);
                                out.push(placed(held));
                                continue;
                            }
                            Err(ty) => ty,
                        },
                        false => self.expect(at, state, operands, value, expected),
                    };
                    if produced(values, ty) {
                        out.push(placed(Value::Pos(ty, value.span)));
                    }
                }
                &Item::Key(key, ref value) => {
                    let expected = gathering.params.and_then(|params| {
                        params
                            .keyed
                            .iter()
                            .find_map(|&(name, ty)| (name == key).then_some(ty))
                    });
                    let ty = match hold(gathering, expected, value) {
                        true => match self.prepare(at, state, operands, value) {
                            Ok(prepared) => {
                                values.held.push(prepared);
                                let index = values.held.len() - 1;
                                let held = Value::Held(ItemAt::Keyword(key), index, value.span);
                                out.push(placed(held));
                                continue;
                            }
                            Err(ty) => ty,
                        },
                        false => self.expect(at, state, operands, value, expected),
                    };
                    if produced(values, ty) {
                        out.push(placed(Value::Key(key, ty, value.span)));
                    }
                }
                // The key is evaluated first, as its operands come first
                Item::Pair(key, value) => {
                    let key_type = self.eval(at, state, operands, key);
                    let key_produced = produced(values, key_type);
                    let lambda = match value.kind {
                        ExprKind::Lambda(func) if key_produced && gathering.contextual => {
                            self.contextual(at, func)
                        }
                        _ => None,
                    };
                    if let Some(lambda) = lambda {
                        let lambda = Value::Lambda(ItemAt::Pair(key_type), lambda, value.span);
                        out.push(placed(lambda));
                        continue;
                    }
                    let ty = match key_produced && hold(gathering, None, value) {
                        true => match self.prepare(at, state, operands, value) {
                            Ok(prepared) => {
                                values.held.push(prepared);
                                let index = values.held.len() - 1;
                                let held = Value::Held(ItemAt::Pair(key_type), index, value.span);
                                out.push(placed(held));
                                continue;
                            }
                            Err(ty) => ty,
                        },
                        false => self.eval(at, state, operands, value),
                    };
                    if key_produced && produced(values, ty) {
                        out.push(placed(Value::Pair(key_type, ty)));
                    }
                }
                // What's spread is what the value's `(spread)` gives
                Item::Spread(value) => {
                    gathering.exact = false;
                    let mut ty = self.eval(at, state, operands, value);
                    if self.designated(Designated::Spread).is_some() {
                        ty = self.send_special(at, state, ty, "spread", value.span);
                    }
                    if produced(values, ty) {
                        out.push(placed(Value::Spread(ty, value.span)));
                    }
                }
                &Item::For { ref items, span } => {
                    values.comprehension = true;
                    gathering.exact = false;
                    let group = place.group.unwrap_or_else(|| {
                        values.groups.push(span);
                        values.groups.len() - 1
                    });
                    let inner = Place {
                        multiplicity: Multiplicity::Repeated,
                        group: Some(group),
                        comprehension: true,
                    };
                    // The body may run no times, so what never returns in it
                    // doesn't end the path
                    let diverged = self.diverged;
                    self.gather(at, state, operands, items, gathering, inner, values, out);
                    self.diverged = diverged;
                }
                Item::If { arms, else_ } => {
                    values.comprehension = true;
                    gathering.exact = false;
                    // A branch that never returns ends the path only if all do
                    let diverged = self.diverged.take();
                    let mut first = None;
                    let mut converges = false;
                    let mut branch_diverged = |flow: &mut Self| {
                        let branch = flow.diverged.take();
                        first = first.or(branch);
                        converges |= branch.is_none();
                    };
                    let branches = arms.iter().map(|(items, _)| items).chain([else_]);
                    if place.group.is_some() {
                        let inner = Place {
                            comprehension: true,
                            ..place
                        };
                        for items in branches {
                            self.gather(at, state, operands, items, gathering, inner, values, out);
                            branch_diverged(self);
                        }
                        self.diverged = diverged.or(first.filter(|_| !converges));
                        continue;
                    }
                    let inner = Place {
                        multiplicity: Multiplicity::Required,
                        group: None,
                        comprehension: true,
                    };
                    let mut gathered = Vec::new();
                    for items in branches {
                        let mut branch = Vec::new();
                        self.gather(
                            at,
                            state,
                            operands,
                            items,
                            gathering,
                            inner,
                            values,
                            &mut branch,
                        );
                        branch_diverged(self);
                        gathered.push(branch);
                    }
                    self.diverged = diverged.or(first.filter(|_| !converges));
                    let joined = match self.alike(gathered, arms[0].1) {
                        Ok(joined) => joined,
                        // Join what each arm and the arms after it give
                        Err(mut gathered) => {
                            let mut joined = gathered.pop().expect("an `if` has an `else_`");
                            for (then, &(_, span)) in gathered.into_iter().zip(arms).rev() {
                                joined = match self.alike(vec![then, joined], span) {
                                    Ok(joined) => joined,
                                    Err(branches) => branches
                                        .into_iter()
                                        .flatten()
                                        .map(|placed| Placed {
                                            multiplicity: Multiplicity::Optional
                                                .compose(placed.multiplicity),
                                            ..placed
                                        })
                                        .collect(),
                                };
                            }
                            joined
                        }
                    };
                    out.extend(joined.into_iter().map(|arm| Placed {
                        multiplicity: place.multiplicity.compose(arm.multiplicity),
                        ..arm
                    }));
                }
            }
        }
    }

    /// The branches of an `if` or `match` as one set of items, if they're alike:
    /// the items of every branch that has any are required, and pairwise of the
    /// same kind and key. They're required if every branch has items, and
    /// otherwise optional. A joined value is diagnosed at the `if` or `match`.
    /// Positional items join whatever they are, a `do` block or an argument held
    /// back among them, as one of either.
    fn alike(
        &self,
        branches: Vec<Vec<Placed>>,
        span: Span,
    ) -> Result<Vec<Placed>, Vec<Vec<Placed>>> {
        let required = Multiplicity::Required;
        let mut full = branches.iter().filter(|branch| !branch.is_empty());
        let Some(model) = full.next() else {
            return Ok(Vec::new());
        };
        let alike = model.iter().all(|placed| placed.multiplicity == required)
            && full.all(|branch| {
                branch.len() == model.len()
                    && branch.iter().zip(model).all(|(a, b)| {
                        a.multiplicity == required
                            && match (&a.value, &b.value) {
                                (Value::Key(k, ..), Value::Key(l, ..)) => k == l,
                                (Value::Pair(..), Value::Pair(..)) => true,
                                (a, b) => a.joins() && b.joins(),
                            }
                    })
            });
        if !alike {
            return Err(branches);
        }
        let multiplicity = match branches.iter().any(Vec::is_empty) {
            true => Multiplicity::Optional,
            false => required,
        };
        let mut full = branches.into_iter().filter(|branch| !branch.is_empty());
        let first = full.next().expect("a branch has items");
        let mut joined: Vec<Value> = first.into_iter().map(|placed| placed.value).collect();
        for branch in full {
            for (value, placed) in joined.iter_mut().zip(branch) {
                let a = mem::replace(value, Value::Alike(Vec::new(), span));
                *value = match (a, placed.value) {
                    (Value::Pos(x, _), Value::Pos(y, _)) => Value::Pos(self.lub(x, y), span),
                    (Value::Key(k, x, _), Value::Key(_, y, _)) => {
                        Value::Key(k, self.lub(x, y), span)
                    }
                    (Value::Pair(k, x), Value::Pair(l, y)) => {
                        Value::Pair(self.lub(k, l), self.lub(x, y))
                    }
                    (a, b) => {
                        let mut alternatives = a.alternatives();
                        alternatives.extend(b.alternatives());
                        Value::Alike(alternatives, span)
                    }
                };
            }
        }
        Ok(joined
            .into_iter()
            .map(|value| Placed {
                value,
                multiplicity,
                group: None,
            })
            .collect())
    }

    /// Instantiate each `do` block among values that no rule types
    fn untyped(&mut self, at: At, values: &Values) {
        for lambda in values.lambdas() {
            self.lambda(at, lambda.func, INVALID_SPAN);
        }
    }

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
    pub(super) fn collection(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let ExprKind::Collection { kind, .. } = &expr.kind else {
            unreachable!("a collection")
        };
        let fresh = self.fresh(*kind, self.designated(collection_role(*kind)), expected);
        let prepared = self.prepare_collection(at, state, operands, expr, Some(&fresh));
        if let Some(ty) = self.unchecked_collection(at, &prepared) {
            return ty;
        }
        let seed = match prepared.kind {
            Collection::Array => fresh.array.map(|(ty, _)| ty).or(expected),
            _ => expected,
        };
        self.conclude(at, prepared.span, seed, |flow, rule| {
            let expected = expected.map(|ty| rule.closed(ty));
            vec![flow.collection_term(rule, &prepared, expected, None).0]
        })[0]
    }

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

    /// A collection's items, evaluated against what `fresh` says is expected of
    /// them. A dict, tuple or `Pack` with candidates holds back the items that
    /// take an expectation until its schema is chosen, then gives them the
    /// schema's.
    /// Without `fresh`, the collection is itself held back: its items that take
    /// an expectation are held back too, and it types its `do` blocks.
    fn prepare_collection(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
        fresh: Option<&Fresh>,
    ) -> PreparedCollection {
        let ExprKind::Collection { kind, items, .. } = &expr.kind else {
            unreachable!("a collection")
        };
        let params = fresh
            .and_then(|fresh| fresh.array)
            .map(|(_, element)| Params {
                rest: Some(element),
                ..Params::default()
            });
        let (contextual, hold) = match fresh {
            Some(fresh) => (fresh.expected.is_some(), !fresh.candidates.is_empty()),
            None => (true, true),
        };
        let values = self.values(
            at,
            state,
            operands,
            items,
            params.as_ref(),
            contextual,
            hold,
        );
        PreparedCollection {
            kind: *kind,
            class: self.designated(collection_role(*kind)),
            values,
            span: expr.span,
        }
    }

    /// The type of a collection that no rule checks, if it's one: one that's
    /// never produced, a tuple or `Pack` with a comprehension, or one without
    /// its class
    fn unchecked_collection(&mut self, at: At, prepared: &PreparedCollection) -> Option<TypeId> {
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
    fn collection_term<'p>(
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
            // schema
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
                // Else a binder's bound with items of its own gives the shape,
                // but not the items' types: the dict's schema is below the
                // bound's, as its items decay. One that only repeats lanes, as
                // a constructor's does, leaves the dict as it would be without
                // the call.
                let bounded = candidates.is_empty() && !values.values.is_empty();
                if bounded {
                    candidates = shape
                        .or(expected)
                        .map(|expected| self.candidates(rule, class, expected, true))
                        .unwrap_or_default();
                    candidates.retain(|&candidate| self.shaped(rule, class, candidate));
                }
                match self.choose(rule, class, &candidates, values, span) {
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
                    Some(candidate) => {
                        let (ty, schema) = self.candidate(rule, class, candidate);
                        Shape::Chosen(ty, schema)
                    }
                    None if values.values.is_empty() => Shape::Empty,
                    // A lane is present where an item can fill it, and an empty
                    // dict has the keyed lane
                    None => {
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
                        Shape::Dict(has_positional, has_keyed)
                    }
                }
            }
            // A tuple or `Pack` whose expectation chooses its schema is checked
            // against it, as a dict is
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
    fn argument_kind(&self, class: DeclId) -> Kind {
        match self.designated(Designated::Array) == Some(class) {
            true => Kind::Type,
            false => Kind::Schema,
        }
    }

    /// The candidates of a fresh collection of `class` expected to be
    /// `expected`: those of [`Flow::fresh_candidates`] if it's solved, and
    /// otherwise one for each alternative of it the class reaches with an
    /// argument that's expected of it, open in the binders the alternative names
    fn candidates(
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
    fn reaches(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        alternative: Term,
        bounds: bool,
    ) -> bool {
        let gas = Gas::default();
        let mut fork = rule.solver.fork(&gas);
        let kind = self.argument_kind(class);
        let (argument, ty) = applied_term(&mut fork, rule.db, class, kind);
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
    fn choose<'p>(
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
        // Two survivors are as many as it takes to choose none
        let mut chosen = Vec::new();
        for &candidate in candidates {
            if self.shape_fits(rule, class, candidate, values, span) {
                chosen.push(candidate);
                if chosen.len() == 2 {
                    break;
                }
            }
        }
        trace!(
            "{}: {} candidates, {}",
            self.tables.locate(self.unit, span),
            candidates.len(),
            match chosen[..] {
                [] => "none fits the dict".to_owned(),
                [Candidate::Closed(ty, _)] => format!("chose {}", self.show(ty)),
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
    fn shape_fits<'p>(
        &self,
        rule: &mut Rule<'_, '_, 'p>,
        class: DeclId,
        candidate: Candidate,
        values: &'p Values,
        span: Span,
    ) -> bool {
        let spread = self.designated(Designated::Spread);
        let (db, gas) = (rule.db, &Gas::default());
        let mut fork = rule.solver.fork(gas);
        let mut probe = Rule::new(&mut fork, db, gas);
        let (_, schema) = self.candidate(&mut probe, class, candidate);
        let (mut arguments, _) = probe.arguments(values, spread, span);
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
    fn candidate(
        &self,
        rule: &mut Rule<'_, '_, '_>,
        class: DeclId,
        candidate: Candidate,
    ) -> (Term, Term) {
        match candidate {
            Candidate::Closed(ty, schema) => (rule.closed(ty), rule.closed(schema)),
            Candidate::Open(alternative, bounds) => {
                let kind = self.argument_kind(class);
                let (argument, ty) = applied_term(rule.solver, rule.db, class, kind);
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
    fn structured(&self, rule: &mut Rule<'_, '_, '_>, class: DeclId, alternative: Term) -> bool {
        let gas = Gas::default();
        let mut fork = rule.solver.fork(&gas);
        let (argument, ty) = applied_term(&mut fork, rule.db, class, Kind::Type);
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
    fn candidate_schema(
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
    fn shaped(&self, rule: &mut Rule<'_, '_, '_>, class: DeclId, candidate: Candidate) -> bool {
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
    fn spread_lanes(&self, spread: Option<DeclId>, ty: TypeId) -> (bool, bool) {
        let Some(spread) = spread else {
            return (true, true);
        };
        let gas = Gas::default();
        let mut solver = self.solver(&gas);
        let schema = solver.infer_kind(Kind::Schema, Rest::All);
        let mut holes = Holes {
            db: self.db,
            group: Vec::new(),
        };
        let hole = holes.hole(schema, Kind::Schema);
        let target = holes.apply(spread, vec![hole]);
        let environment = solver.environment(solver.empty_environment(), holes.group);
        let target = solver.view(target, environment);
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
    fn fresh_candidates(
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
            let (argument, term) = applied_term(&mut solver, self.db, class, kind);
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
    fn fresh_expected(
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

    /// The one application of `class` to a single argument that `expected` is, or
    /// that is a member of it, seen through aliases: the application, and its
    /// argument
    fn applied(&self, class: DeclId, expected: TypeId) -> Option<(TypeId, TypeId)> {
        let (ty, arguments) = self.application(class, expected)?;
        match arguments[..] {
            [arg] => Some((ty, arg)),
            _ => None,
        }
    }

    /// The one application of `class` that `expected` is, or that is a member of
    /// it, seen through aliases: the application, and its arguments
    fn application(&self, class: DeclId, expected: TypeId) -> Option<(TypeId, Vec<TypeId>)> {
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let applied = |ty: TypeId| match solver.exposed_nominal(ty)? {
            (decl, arguments) if decl == class => Some((ty, arguments)),
            _ => None,
        };
        let mut alternatives = Vec::new();
        if !self.expand(expected, &mut alternatives) {
            return applied(expected);
        }
        let mut found = alternatives.into_iter().flatten().filter_map(applied);
        let first = found.next()?;
        found.next().is_none().then_some(first)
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

    /// A `do` block a type is expected of, which types it as a call types the
    /// block it's given. Whoever expected it reports a block that doesn't fit.
    /// Without an expectation, or a signature to line it up with, it's
    /// instantiated as it is anywhere else.
    pub(super) fn expected_lambda(
        &mut self,
        at: At,
        func: FuncId,
        expected: Option<TypeId>,
        span: Span,
    ) -> TypeId {
        let Some((expected, lambda)) =
            expected.and_then(|expected| Some((expected, self.contextual(at, func)?)))
        else {
            return self.lambda(at, func, span);
        };
        self.conclude(at, span, None, |_, rule| {
            let term = rule.lambda(&lambda, span);
            rule.constrain(term, rule.closed(expected), Provenance::relayed());
            vec![term]
        })[0]
    }

    /// A pattern item's default, joined with `present`, the item's type where
    /// it's present: a rule whose result lies above both, so that what the
    /// default leaves open takes the least choice, `present` if it fits there.
    /// Returns the default's own type, which joins `present` as the join does.
    pub(super) fn default_above(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        value: &Expr,
        present: TypeId,
    ) -> TypeId {
        let span = value.span;
        let held = takes_expectation(value);
        let mut values = Values::default();
        let placed = |value| Placed {
            value,
            multiplicity: Multiplicity::Required,
            group: None,
        };
        let prepared = match held {
            true => self.prepare(at, state, operands, value),
            false => Err(self.expect(at, state, operands, value, None)),
        };
        match prepared {
            Ok(prepared) => {
                values.held.push(prepared);
                values
                    .values
                    .push(placed(Value::Held(ItemAt::Positional, 0, span)));
            }
            Err(ty) if ty == self.db.bottom() => return ty,
            Err(ty) => values.values.push(placed(Value::Pos(ty, span))),
        }
        let spread = self.designated(Designated::Spread);
        self.conclude(at, span, None, |_, rule| {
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

    /// A binary string: each interpolated part must be binary
    pub(super) fn bin_concat(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        parts: &[Expr],
    ) -> TypeId {
        let values: Vec<_> = parts
            .iter()
            .map(|part| (self.eval(at, state, operands, part), part.span))
            .collect();
        let bin = self.designated(Designated::Bin);
        let result = self.designated_type(Designated::Bin);
        let bin = bin.map(|decl| self.db.intern(Type::Decl(decl)));
        self.fits(at, &values, bin, Misfit::Binary, result)
    }

    /// An interpolation or a parameter hole: its specification's width and precision
    /// must be `Int`s
    pub(super) fn fmt(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        expr: &Expr,
    ) -> TypeId {
        let (value, spec, role) = match &expr.kind {
            ExprKind::FmtValue { value, spec, .. } => (Some(&**value), spec, Designated::FmtValue),
            ExprKind::FmtParam { spec, .. } => (None, spec, Designated::FmtParam),
            _ => unreachable!("an interpolation or parameter hole"),
        };
        let bottom = self.db.bottom();
        let value_type = value.map(|value| self.eval(at, state, operands, value));
        let never = value_type == Some(bottom);
        let values: Vec<_> = ([&spec.width, &spec.precision].into_iter().flatten())
            .map(|part| (self.eval(at, state, operands, part), part.span))
            .collect();
        if never {
            return bottom;
        }
        let int = self.db.intrinsic(Intrinsic::Int);
        let result = match value_type {
            Some(value) => self.fmt_application(role, vec![self.db.decay(value)]),
            None => self.designated_type(role),
        };
        self.fits(at, &values, int, Misfit::Int, result)
    }

    /// A designated format class applied to its arguments. Synthetic standard
    /// declarations with no binders still describe the unparameterized class.
    fn fmt_application(&self, role: Designated, args: Vec<TypeId>) -> TypeId {
        let Some(class) = self.designated(role) else {
            return self.db.unknown();
        };
        if self.tables.binder_count(class, 0) == 0 {
            return self.designated_type(role);
        }
        self.db.intern(Type::Apply {
            base: self.db.intern(Type::Decl(class)),
            args: args.into_iter().map(Argument::Positional).collect(),
            kind: Kind::Type,
        })
    }

    /// The arguments of the unique expected template, including in a union
    fn fmt_arguments(&self, expected: Option<TypeId>) -> Option<(TypeId, TypeId)> {
        let class = self.designated(Designated::Fmt)?;
        match self.application(class, expected?)?.1[..] {
            [value, schema] => Some((value, schema)),
            _ => None,
        }
    }

    /// The values' type of the unique expected template, including in a union
    fn fmt_value(&self, expected: Option<TypeId>) -> Option<TypeId> {
        self.fmt_arguments(expected).map(|(value, _)| value)
    }

    /// Refine only holes of a cached template, preserving its actual key set.
    fn contextual_fmt(&self, preview: TypeId, expected: Option<TypeId>) -> TypeId {
        let Some((values, schema)) = self.fmt_arguments(Some(preview)) else {
            return preview;
        };
        let refined = self.contextual_schema(schema, expected);
        if refined == schema {
            return preview;
        }
        self.fmt_application(Designated::Fmt, vec![values, refined])
    }

    /// A template's hole schema with each hole's type refined from the expected
    /// template's schema, keeping its key set; unchanged without one
    fn contextual_schema(&self, schema: TypeId, expected: Option<TypeId>) -> TypeId {
        let Some((_, expected)) = self.fmt_arguments(expected) else {
            return schema;
        };
        let Type::Schema(items) = self.db.ty(schema) else {
            return schema;
        };
        let mut position = 0;
        let mut refined = Vec::new();
        for source in items.iter() {
            let (place, value) = match source.element {
                Element::Positional(value) => {
                    position += 1;
                    (ItemPlace::Position(position - 1), value)
                }
                Element::Keyed { key, value } => (ItemPlace::Key(key), value),
                Element::Include(_) | Element::Map(_) => return schema,
            };
            let value = self
                .solver(&Gas::default())
                .landing_item(expected, place)
                .unwrap_or(value);
            let element = match place {
                ItemPlace::Position(_) => Element::Positional(value),
                ItemPlace::Key(key) => Element::Keyed { key, value },
            };
            refined.push(item(source.multiplicity, element));
        }
        self.db.intern(Type::Schema(refined.into()))
    }

    /// The schema of a template's holes, before an expectation refines them:
    /// one required item for each distinct hole. Numeric names are positions
    /// only for the contiguous prefix from zero; names after a gap stay integer
    /// keys. A hole takes any value, dynamically outside a sound body.
    fn fmt_holes(&self, parts: &[Expr]) -> TypeId {
        let mut holes = FxHashMap::default();
        let mut positional = FxHashSet::default();
        for part in parts {
            if let ExprKind::FmtParam { name, .. } = &part.kind {
                let key = self.db.intern(Type::Literal(name.clone()));
                holes.entry(key).or_insert(name.clone());
                if let Literal::Int(index) = name {
                    positional.insert(*index);
                }
            }
        }
        let prefix = (0..).take_while(|index| positional.contains(index)).count();
        let mut items = Vec::new();
        let mut keyed = Vec::new();
        let value = match self.settings().sound_bodies() {
            true => self.db.top(),
            false => self.db.unknown(),
        };
        // Keep the schema's keyed items in TypeId order.
        let mut holes: Vec<_> = holes.into_iter().collect();
        holes.sort_unstable_by_key_dyn(&mut |(key, _)| *key);
        for (key, name) in holes {
            let element = match name {
                Literal::Int(index) if index < prefix as i128 => {
                    items.push((
                        index,
                        item(Multiplicity::Required, Element::Positional(value)),
                    ));
                    continue;
                }
                // A number after a gap is an integer key
                _ => Element::Keyed { key, value },
            };
            keyed.push(item(Multiplicity::Required, element));
        }
        items.sort_by_key_dyn(&mut |(index, _)| *index);
        let mut schema: Vec<_> = items.into_iter().map(|(_, item)| item).collect();
        schema.extend(keyed);
        self.db.intern(Type::Schema(schema.into()))
    }

    /// A template's parts evaluated in order, for a rule to check its
    /// interpolated values (see [`fmt_constraint`]): each toward `value`, the
    /// type an expectation gives them, or without it, held back if it takes an
    /// expectation. A `do` block is typed by the rule. A specification's width
    /// and precision must be `Int`s.
    fn fmt_parts(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        parts: &[Expr],
        value: Option<TypeId>,
    ) -> Values {
        let bottom = self.db.bottom();
        let mut values = Values::default();
        for part in parts {
            let (interpolated, spec) = match &part.kind {
                ExprKind::FmtValue { value, spec, .. } => (Some(&**value), spec),
                ExprKind::FmtParam { spec, .. } => (None, spec),
                _ => {
                    values.never |= self.eval(at, state, operands, part) == bottom;
                    continue;
                }
            };
            if let Some(interpolated) = interpolated {
                let span = interpolated.span;
                let lambda = match interpolated.kind {
                    ExprKind::Lambda(func) => self.contextual(at, func),
                    _ => None,
                };
                let ty = match lambda {
                    Some(lambda) => Ok(Value::Lambda(ItemAt::Positional, lambda, span)),
                    None if value.is_none() && takes_expectation(interpolated) => self
                        .prepare(at, state, operands, interpolated)
                        .map(|prepared| {
                            values.held.push(prepared);
                            Value::Held(ItemAt::Positional, values.held.len() - 1, span)
                        }),
                    None => Err(self.expect(at, state, operands, interpolated, value)),
                };
                let value = match ty {
                    Ok(value) => value,
                    Err(ty) if ty == bottom => {
                        values.never = true;
                        continue;
                    }
                    Err(ty) => Value::Pos(ty, span),
                };
                values.values.push(Placed {
                    value,
                    multiplicity: Multiplicity::Required,
                    group: None,
                });
            }
            values.never |= self.fmt_spec(at, state, operands, spec);
        }
        values
    }

    /// Check that a format specification's width and precision are `Int`s:
    /// whether one isn't produced
    fn fmt_spec(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        spec: &FmtSpec,
    ) -> bool {
        let values: Vec<_> = ([&spec.width, &spec.precision].into_iter().flatten())
            .map(|part| (self.eval(at, state, operands, part), part.span))
            .collect();
        let int = self.db.intrinsic(Intrinsic::Int);
        let unit = self.db.unknown();
        self.fits(at, &values, int, Misfit::Int, unit) == self.db.bottom()
    }

    /// A template retains its values and the distinct names its consumer binds:
    /// it is `Fmt[V, S]`, where `S` holds one required item for each distinct
    /// hole (see [`Flow::fmt_holes`]). An expected template gives the holes
    /// their types, and its values' type is `V`: each interpolated value is
    /// checked against it where it's written. Otherwise `V` joins the
    /// interpolated values' types. A nested template contributes its type to
    /// `V`, not its holes to `S`.
    pub(super) fn fmt_seq(
        &mut self,
        at: At,
        state: &mut State,
        operands: &mut VecDeque<TypeId>,
        parts: &[Expr],
        span: Span,
        expected: Option<TypeId>,
    ) -> TypeId {
        let schema = self.fmt_holes(parts);
        let bottom = self.db.bottom();
        let class = self.designated(Designated::Fmt);
        if let (Some(class), Some(value)) = (class, self.fmt_value(expected)) {
            let values = self.fmt_parts(at, state, operands, parts, Some(value));
            if values.never {
                return bottom;
            }
            let schema = self.contextual_schema(schema, expected);
            return self.conclude(at, span, None, |_, rule| {
                let value = rule.closed(value);
                vec![fmt_constraint(rule, &values, class, Some(value), schema)]
            })[0];
        }
        let mut values = Vec::new();
        let mut never = false;
        for part in parts {
            let ty = self.eval(at, state, operands, part);
            never |= ty == bottom;
            if let ExprKind::FmtValue { .. } = part.kind {
                let value = self
                    .designated(Designated::FmtValue)
                    .and_then(|class| self.applied(class, ty).map(|(_, value)| value))
                    .unwrap_or(self.db.unknown());
                values.push(value);
            }
        }
        if never {
            return bottom;
        }
        let values = self.lub_all(values);
        self.contextual_fmt(
            self.fmt_application(Designated::Fmt, vec![values, schema]),
            expected,
        )
    }

    /// A pattern's items as the walk sees them, with each constant key evaluated
    pub(super) fn pattern_shape(
        &mut self,
        at: At,
        state: &mut State,
        items: &[PatternItem],
    ) -> PatternShape {
        let mut pattern = PatternShape {
            positional: Vec::new(),
            keyed: Vec::new(),
            rests: Vec::new(),
        };
        for item in items {
            match item.key {
                PatternKey::Pos => pattern.positional.push(item.default),
                PatternKey::Key(key) => {
                    let key = self.db.intern(Type::Literal(Literal::Sym(key)));
                    pattern.keyed.push((key, item.default));
                }
                PatternKey::ConstKey(ref key) => {
                    // A constant, without operands
                    let key = self.eval(at, state, &mut VecDeque::new(), key);
                    pattern.keyed.push((self.db.regular(key), item.default));
                }
                PatternKey::Rest(kind) => pattern.rests.push(kind),
            }
        }
        pattern
    }

    /// The types a pattern's items unpack from a value, diagnosed at `span`,
    /// with the columns correlating them (see [`Group`]); `None` if the pattern
    /// can't match it. What its `(unpack)` gives must be
    /// an `Unpack[S]`. In a strict unit, an `irrefutable` pattern must match
    /// every value `S` admits.
    /// The pattern is walked against `S` (see [`Solver::unpack_pattern`]), giving
    /// a rest `Unpack[tail]`. Where `S` can't be found, every item is optional and
    /// the pattern admits any others, giving a const key or a rest `Unknown`.
    ///
    /// Each alternative of a union is sent `(unpack)` on its own, and walked on
    /// its own for a column, so the columns don't depend on how the solver joins
    /// what they give.
    pub(super) fn unpack(
        &mut self,
        at: At,
        state: &mut State,
        items: &[PatternItem],
        value: TypeId,
        span: Span,
        irrefutable: bool,
    ) -> Option<(Vec<TypeId>, Group)> {
        let unknown = self.db.unknown();
        let bottom = self.db.bottom();
        let original = value;
        if value == bottom {
            return Some((vec![value; items.len()], Group::default()));
        }
        let Some(unpack) = self.designated(Designated::Unpack) else {
            return Some((vec![unknown; items.len()], Group::default()));
        };
        // A refutable pattern fails to match a value with no `(unpack)` rather
        // than raising, so it unpacks only the rest; those values stay in the
        // leftover, as no shape is guaranteed of them
        let value = match irrefutable {
            true => value,
            false => self.unpackable(value, span),
        };
        if value == bottom {
            return Some((vec![value; items.len()], Group::default()));
        }
        // What's unpacked is what the value's `(unpack)` gives
        let each = self.send_special_each(at, state, value, "unpack", span);
        let value = match &each {
            Some(each) => self.lub_all(each.iter().map(|&(_, given)| given)),
            None => self.send_special(at, state, value, "unpack", span),
        };
        if value == bottom {
            // Each alternative's column is impossible until its `(unpack)` gives
            // something, so the links made here survive joining a later pass's
            let group = Group {
                columns: match &each {
                    Some(each) => vec![vec![bottom; items.len() + 1].into(); each.len()],
                    None => Vec::new(),
                },
            };
            return Some((vec![value; items.len()], group));
        }
        let check = actual(OriginKind::Misfit(Misfit::Unpackable), span);
        let pattern = self.pattern_shape(at, state, items);
        if let Some(unpacked) = self
            .solver(&Gas::default())
            .unpack_pattern(value, unpack, &pattern)
        {
            self.conclude(at, span, None, |_, rule| {
                let target = rule.term(|holes| {
                    let unknown = holes.db.unknown();
                    let schema = holes.schema(vec![
                        self::item(Multiplicity::Repeated, Element::Positional(unknown)),
                        self::item(
                            Multiplicity::Repeated,
                            Element::Keyed {
                                key: unknown,
                                value: unknown,
                            },
                        ),
                    ]);
                    holes.apply(unpack, vec![schema, unknown, unknown, unknown])
                });
                rule.constrain(rule.closed(value), target, check.clone());
                Vec::new()
            });
            if !unpacked.possible {
                return None;
            }
            if irrefutable
                && let Some(severity) = self.settings().irrefutable().severity()
                && self.observing()
                && let Some(rejection) = unpacked.rejection
            {
                let schema = self.shown(rejection.schema);
                let items = |count| match count {
                    0 => "no items".to_owned(),
                    1 => "1 item".to_owned(),
                    _ => format!("{count} items"),
                };
                let (missing, example) = match rejection.reason {
                    Reason::Fewer(count) => (true, format!("may have {}", items(count))),
                    Reason::More(count) => (false, format!("may have {}", items(count))),
                    Reason::Lacks(key) => (
                        true,
                        format!("may have no item keyed `{}`", self.shown(key)),
                    ),
                    Reason::Extra(key) => (
                        false,
                        format!("may have an item keyed `{}`", self.shown(key)),
                    ),
                };
                let whole = match self.db.ty(original) {
                    Type::Union(_) => "a member",
                    _ => "it",
                };
                let note = format!("{whole} unpacks as `{schema}`, which {example}");
                let found = self.subject(original);
                self.problem(Problem::Unguaranteed {
                    span,
                    found,
                    missing,
                    note,
                    severity,
                });
            }
            let types = item_order(items, &pattern, &unpacked);
            let group = match each {
                Some(each) => self.columns(items, &pattern, unpack, &each),
                None => Group::default(),
            };
            return Some((types, group));
        }
        self.turns_on(span, (original, span));
        self.gap(span, "a pattern against a schema that can't be found");
        let types = self.conclude(at, span, None, |_, rule| {
            let vars: Vec<Option<Term>> = items
                .iter()
                .map(|item| match item.key {
                    PatternKey::Pos | PatternKey::Key(_) => Some(rule.solver.infer()),
                    PatternKey::ConstKey(_) | PatternKey::Rest(_) => None,
                })
                .collect();
            let target = rule.term(|holes| {
                let mut schema: Vec<SchemaItem> = items
                    .iter()
                    .zip(&vars)
                    .filter_map(|(item, var)| {
                        let hole = holes.hole((*var)?, Kind::Type);
                        let element = match item.key {
                            PatternKey::Key(key) => Element::Keyed {
                                key: holes.db.intern(Type::Literal(Literal::Sym(key))),
                                value: hole,
                            },
                            _ => Element::Positional(hole),
                        };
                        Some(self::item(Multiplicity::Optional, element))
                    })
                    .collect();
                let unknown = holes.db.unknown();
                schema.push(self::item(
                    Multiplicity::Repeated,
                    Element::Positional(unknown),
                ));
                schema.push(self::item(
                    Multiplicity::Repeated,
                    Element::Keyed {
                        key: unknown,
                        value: unknown,
                    },
                ));
                let schema = holes.schema(schema);
                holes.apply(unpack, vec![schema, unknown, unknown, unknown])
            });
            rule.constrain(rule.closed(value), target, check.clone());
            vars.into_iter()
                .map(|var| var.unwrap_or(rule.closed(unknown)))
                .collect()
        });
        Some((types, Group::default()))
    }

    /// The members of `value` with an `(unpack)`, reporting the rest, which a
    /// refutable pattern never matches, as the unit's settings say
    fn unpackable(&mut self, value: TypeId, span: Span) -> TypeId {
        let bottom = self.db.bottom();
        let mut alternatives = Vec::new();
        if !self.expand(value, &mut alternatives) {
            alternatives = vec![Some(value)];
        } else if alternatives.contains(&None) {
            return value;
        }
        let (mut kept, mut never) = (bottom, bottom);
        for alternative in alternatives.into_iter().flatten() {
            match self.lacks_special(alternative, "unpack", span) {
                true => never = self.lub(never, alternative),
                false => kept = self.lub(kept, alternative),
            }
        }
        if never == bottom {
            return value;
        }
        if let Some(severity) = self.settings().unmatchable().severity()
            && self.observing()
        {
            let found = self.subject(never);
            self.problem(Problem::NeverUnpacks {
                span,
                found,
                severity,
            });
        }
        kept
    }

    /// The columns of a pattern's items walked against what each alternative's
    /// `(unpack)` gave, each ending with the alternative itself. An alternative
    /// it can't match has a column of bottom. None when an alternative's schema
    /// can't be found or is dynamic, or fewer than two can match.
    fn columns(
        &self,
        items: &[PatternItem],
        pattern: &PatternShape,
        unpack: DeclId,
        each: &[(TypeId, TypeId)],
    ) -> Group {
        let (unknown, bottom) = (self.db.unknown(), self.db.bottom());
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let mut columns = Vec::new();
        for &(alternative, given) in each {
            let unpacked = match given == bottom {
                true => None,
                false => match solver.unpack_pattern(given, unpack, pattern) {
                    Some(unpacked) => unpacked.possible.then_some(unpacked),
                    None => return Group::default(),
                },
            };
            let mut column = match &unpacked {
                Some(unpacked) => item_order(items, pattern, unpacked),
                None => vec![bottom; items.len()],
            };
            if column.contains(&unknown) {
                return Group::default();
            }
            column.push(match unpacked {
                Some(_) => alternative,
                None => bottom,
            });
            columns.push(column.into_boxed_slice());
        }
        let live = columns
            .iter()
            .filter(|column| column.iter().any(|&ty| ty != bottom))
            .count();
        match live {
            0 | 1 => Group::default(),
            _ => Group { columns },
        }
    }
}

/// An unpacked pattern's types, in the order of its items
fn item_order(items: &[PatternItem], pattern: &PatternShape, unpacked: &Unpacked) -> Vec<TypeId> {
    let (positional, keyed) = unpacked.slots.split_at(pattern.positional.len());
    let (mut positional, mut keyed) = (positional.iter(), keyed.iter());
    let mut rests = unpacked.rests.iter();
    items
        .iter()
        .map(|item| {
            let slot = match item.key {
                PatternKey::Pos => positional.next(),
                PatternKey::Key(_) | PatternKey::ConstKey(_) => keyed.next(),
                PatternKey::Rest(_) => rests.next(),
            };
            *slot.expect("a type for each item")
        })
        .collect()
}

/// Constrain a spread value to spread as `schema`
fn spread_into(
    rule: &mut Rule<'_, '_, '_>,
    spread: Option<DeclId>,
    ty: TypeId,
    schema: Term,
    span: Span,
) {
    let Some(spread) = spread else {
        let unknown = rule.db.unknown_of(Kind::Schema);
        rule.constrain(rule.closed(unknown), schema, Provenance::infallible());
        return;
    };
    let target = rule.term(|holes| {
        let schema = holes.hole(schema, Kind::Schema);
        holes.apply(spread, vec![schema])
    });
    rule.constrain(
        rule.closed(ty),
        target,
        actual(OriginKind::Misfit(Misfit::Spreadable), span),
    );
}

/// A cause's contradiction, with its leaf's sides
fn leaf(cause: &Contradicted) -> (Contradiction, Option<TypeId>, Option<TypeId>) {
    let (actual, expected) = (cause.path.last())
        .and_then(|node| node.sides)
        .unwrap_or_default();
    (cause.contradiction, actual, expected)
}

/// One cause of each failure among a contradiction's causes. Causes that reach
/// the same part of the same value, where it meets a variable's other bounds,
/// are one failure the solver derived more than one way, as through each side
/// of an invariant argument or through a binder's bound as well as the value
/// that solves it. The most direct of them that shows both sides of its leaf
/// is kept. A cause on no argument whose leaf is another's says nothing more.
fn distinct(causes: Vec<Contradicted>, arguments: bool) -> Vec<Contradicted> {
    let start = |path: &[Node]| match arguments {
        false => Some(0),
        true => call_argument(&found_origins(path))
            .map(|(index, _)| index)
            .or_else(|| call_io(path).map(|(index, _)| index)),
    };
    // The value's node, and the steps into its parts below it
    let site = |path: &[Node]| {
        let start = start(path)?;
        let parts: Vec<Derivation> = path[start + 1..]
            .iter()
            .map_while(|node| match node.step {
                Some(Derivation::Argument { index, .. }) => Some(Derivation::Argument {
                    index,
                    reversed: false,
                }),
                Some(
                    ref step @ (Derivation::Parameters
                    | Derivation::Arguments
                    | Derivation::Return
                    | Derivation::Input
                    | Derivation::Output
                    | Derivation::UnionMember(_)
                    | Derivation::Item(_)
                    | Derivation::Key(_)),
                ) => Some(step.clone()),
                _ => None,
            })
            .collect();
        Some((path[start].obligation, parts))
    };
    // Preferred: a leaf with both sides, then one that says what doesn't fit
    // rather than what doesn't accept it, then a shorter path
    let rank = |cause: &Contradicted| {
        let (_, actual, expected) = leaf(cause);
        let shown = actual.is_some() && expected.is_some();
        let flipped = (cause.path.iter())
            .filter(|node| node.step.as_ref().is_some_and(Derivation::reverses))
            .count()
            % 2;
        (!shown, flipped, cause.path.len())
    };
    let sites: Vec<_> = causes.iter().map(|cause| site(&cause.path)).collect();
    let kept: Vec<bool> = (0..causes.len())
        .map(|index| match &sites[index] {
            Some(at) => (0..causes.len()).all(|other| {
                other == index
                    || sites[other].as_ref() != Some(at)
                    || (rank(&causes[index]), index) < (rank(&causes[other]), other)
            }),
            None => !(0..causes.len()).any(|other| {
                sites[other].is_some() && leaf(&causes[other]) == leaf(&causes[index])
            }),
        })
        .collect();
    causes
        .into_iter()
        .zip(kept)
        .filter_map(|(cause, kept)| kept.then_some(cause))
        .collect()
}

/// Each node's found-side origin: its actual side's, or its expected side's
/// below an odd number of steps that reverse a relation
fn found_origins(path: &[Node]) -> Vec<Option<Origin>> {
    let mut reversed = false;
    path.iter()
        .map(|node| {
            reversed ^= node.step.as_ref().is_some_and(Derivation::reverses);
            match reversed {
                false => node.origins.actual.clone(),
                true => node.origins.expected.clone(),
            }
        })
        .collect()
}

/// A node's sides as a diagnostic shows them: each as what's shown in its place
/// (see [`Node::bounds`]), or else as it reifies, or else, for its actual side,
/// as what's found of it
fn shown_sides(node: &Node) -> Option<(Option<TypeId>, Option<TypeId>)> {
    let (lower, upper) = node.bounds;
    let (actual, expected) = node.sides?;
    Some((lower.or(actual).or(node.found), upper.or(expected)))
}

/// The first node of a path from a call whose found side is one of the call's
/// arguments, whether the path narrows the arguments to it or meets it as a
/// partner, as through a channel: its index, and the argument's span
fn call_argument(origins: &[Option<Origin>]) -> Option<(usize, Span)> {
    let arguments = match origins.first() {
        Some(Some(Origin {
            kind: OriginKind::Call { arguments, .. },
            ..
        })) => &arguments[..],
        _ => &[],
    };
    origins
        .iter()
        .enumerate()
        .find_map(|(index, origin)| match origin {
            Some(Origin {
                kind: OriginKind::Call { .. } | OriginKind::Arguments(_),
                ..
            }) => None,
            Some(Origin {
                site: Site::Local(site),
                ..
            }) if arguments.contains(site) => Some((index, *site)),
            _ => None,
        })
}

/// The node of a path from a call that relates the call's own input or output
/// to its callee's, and which it is: one reached before the arguments or the
/// result, whose function types relate their own
fn call_io(path: &[Node]) -> Option<(usize, Io)> {
    path.iter()
        .enumerate()
        .find_map(|(index, node)| match node.step {
            Some(Derivation::Input) => Some(Some((index, Io::Input))),
            Some(Derivation::Output) => Some(Some((index, Io::Output))),
            Some(Derivation::Arguments | Derivation::Return) => Some(None),
            _ => None,
        })
        .flatten()
}

/// What an unresolved outcome comes to (see [`Flow::unsettled`])
pub(super) struct Unsettled {
    span: Span,
    problems: Vec<Problem>,
    residuals: Vec<Residual>,
}

/// Add a problem to a call's, as a note on the one already reported for its
/// argument, or its input or output, if any
fn merge(problems: &mut Vec<Problem>, problem: Problem) {
    let same = |other: &Problem| match (&problem, other) {
        (Problem::Argument { span, .. }, Problem::Argument { span: at, .. }) => span == at,
        (
            Problem::Io { span, io, .. },
            Problem::Io {
                span: at,
                io: other,
                ..
            },
        ) => span == at && io == other,
        _ => false,
    };
    if let Problem::Argument { causes, .. } | Problem::Io { causes, .. } = &problem
        && let Some(Problem::Argument { causes: notes, .. } | Problem::Io { causes: notes, .. }) =
            problems.iter_mut().find(|other| same(other))
    {
        for cause in causes {
            // A cause that says only part of what another does adds nothing, as
            // when a schema was first found to fit no case of a family before
            // its items were known
            if notes.iter().any(|other| other.starts_with(cause)) {
                continue;
            }
            match notes.iter_mut().find(|other| cause.starts_with(other)) {
                Some(other) => *other = cause.clone(),
                None => notes.push(cause.clone()),
            }
        }
    } else if !problems.contains(&problem) {
        problems.push(problem);
    }
}

/// The obligation of the argument a call's contradiction is in: the one past its
/// arguments' list on the path, or the list itself if none is
fn misfit_argument(path: &[Node]) -> Option<ObligationId> {
    let at = path
        .iter()
        .position(|node| node.step == Some(Derivation::Arguments))?;
    path.get(at + 1)
        .or(path.get(at))
        .map(|node| node.obligation)
}

/// The obligation of a contradicted constraint: the root of its diagnostics' paths
fn root(outcome: &Outcome) -> ObligationId {
    outcome
        .diagnostics
        .iter()
        .find_map(|diagnostic| diagnostic.path.first().copied())
        .expect("a contradicted constraint has a diagnostic")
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
) -> Term {
    let (arguments, spans) = rule.arguments(values, spread, span);
    let result = rule.solver.infer_result();
    let input = input.map(|ty| rule.closed(ty));
    let (output, open) = match (output, &rule.output) {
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
    if open && let Some(shared) = &mut rule.output {
        shared
            .calls
            .push((rule.solver.obligation(constraint), span));
    }
    if rule.logging && logs {
        let obligation = rule.solver.obligation(constraint);
        rule.logged.push(Pending::Callee(obligation, span));
    }
    result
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

/// Where a constraint checking an item against what's expected of it comes
/// from: the item, where it's written
fn checked_item(span: Span) -> Provenance {
    Provenance {
        expected: Some(Origin::local(OriginKind::ExpectedResult, span)),
        ..actual(OriginKind::Expression, span)
    }
}

/// A template's term, `Fmt[V, S]`. Where its values' type `V` is expected,
/// each interpolated value is checked against it where it's written, as an
/// array's items are against an expected element type. Otherwise they decay
/// and join into `V`, which with none is `Never`.
fn fmt_constraint<'p>(
    rule: &mut Rule<'_, '_, 'p>,
    values: &'p Values,
    class: DeclId,
    expected: Option<Term>,
    schema: TypeId,
) -> Term {
    let value = match (expected, values.values.is_empty()) {
        (Some(expected), _) => expected,
        (None, true) => rule.closed(rule.db.bottom()),
        (None, false) => rule.solver.infer(),
    };
    for placed in &values.values {
        let (term, span) = match placed.value {
            // A value checked against `V` keeps its literal type, to show it
            // where it doesn't fit; one joined decays
            Value::Pos(ty, span) => match expected {
                Some(_) => (rule.closed(ty), span),
                None => (rule.closed(rule.db.decay(ty)), span),
            },
            Value::Lambda(_, ref lambda, span) => (rule.lambda(lambda, span), span),
            Value::Held(_, index, span) => (rule.hold(&values.held[index], false), span),
            _ => unreachable!("an interpolated value"),
        };
        let provenance = match expected {
            Some(_) => checked_item(span),
            None => Provenance::relayed(),
        };
        rule.constrain(term, value, provenance);
    }
    rule.term(|holes| {
        let value = holes.hole(value, Kind::Type);
        holes.apply(class, vec![value, schema])
    })
}

/// The constraints of a collection of `class` with `values`, as `shape` says to
/// build it. Returns the term standing for its type.
fn collection_constraint<'p>(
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
                            ItemAt::Keyword(_) | ItemAt::Pair(_) => rule.closed(unknown),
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
                            ItemAt::Keyword(_) | ItemAt::Pair(_) => rule.closed(unknown),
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
            let (arguments, _) = rule.arguments(values, spread, span);
            let exact = rule.solver.arguments_schema(&arguments);
            let provenance = Provenance {
                expected: Some(Origin::local(OriginKind::ExpectedResult, span)),
                ..actual(OriginKind::Expression, span)
            };
            rule.constrain(exact, schema, provenance);
            ty
        }
        // A tuple's or `Pack`'s items are its schema's, which is reported as
        // the collection it is
        Shape::Fitted(ty) => {
            let (arguments, _) = rule.arguments(values, spread, span);
            let exact = rule.solver.arguments_schema(&arguments);
            let found = rule.term(|holes| {
                let schema = holes.hole(exact, Kind::Schema);
                holes.apply(class, vec![schema])
            });
            let provenance = Provenance {
                expected: Some(Origin::local(OriginKind::ExpectedResult, span)),
                ..actual(OriginKind::Expression, span)
            };
            rule.constrain(found, ty, provenance);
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
        Shape::Dict(has_positional, has_keyed) => {
            let positional = rule.solver.infer();
            let keys = rule.solver.infer();
            let entries = rule.solver.infer();
            let entry = |rule: &mut Rule<'_, '_, '_>, key: TypeId, value: Term| {
                rule.constrain(rule.closed(key), keys, Provenance::relayed());
                rule.constrain(value, entries, Provenance::relayed());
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
                    Value::Pair(key_type, ty) => entry(rule, key_type, rule.closed(ty)),
                    Value::Lambda(at, ref lambda, span) => {
                        let term = rule.lambda(lambda, span);
                        match at {
                            ItemAt::Positional => {
                                rule.constrain(term, positional, Provenance::relayed())
                            }
                            ItemAt::Keyword(key) => entry(rule, symbol(key), term),
                            ItemAt::Pair(key) => entry(rule, key, term),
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
                            ItemAt::Pair(key) => entry(rule, key, term),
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
                            ItemAt::Pair(_) => unreachable!("a tuple or `Pack` has no pairs"),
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
                            ItemAt::Pair(_) => unreachable!("a tuple or `Pack` has no pairs"),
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

/// `class` applied to a fresh variable of `kind`: the variable, and the
/// application
fn applied_term(solver: &mut Solver<'_>, db: &Database, class: DeclId, kind: Kind) -> (Term, Term) {
    let argument = solver.infer_kind(kind, Rest::All);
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
