//! Blame, overload rejection diagnostics, and unresolved-check settlement.

use rustc_hash::{FxHashMap, FxHashSet};

use super::super::{
    Flow,
    problem::{Io, Misfit, Problem},
};
use crate::{
    diag::Span,
    typeck::{
        report::Report,
        solver::{
            Contradicted, Contradiction, Diagnostic, Issue, Node, ObligationId, Origin, OriginKind,
            Outcome, Provenance, Relation, Residual, Site, Solver, Status, Step as Derivation,
        },
        r#type::{DeclId, Element, Multiplicity, Shown, Style, Type, TypeId},
    },
};
/// Caches `derived` sets and blamed contradiction causes for a single rule's
/// `decide` / `blame` pass.
pub(super) struct Blame<'a, 'g> {
    solver: &'a Solver<'g>,
    outcomes: &'a [Outcome],
    apart: &'a FxHashSet<ObligationId>,
    isolated: &'a FxHashMap<ObligationId, Vec<ObligationId>>,
    derived: FxHashMap<ObligationId, FxHashSet<ObligationId>>,
    causes: FxHashMap<usize, Option<Vec<Contradicted>>>,
}

impl<'a, 'g> Blame<'a, 'g> {
    pub(super) fn new(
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

    pub(super) fn is_blamed(&mut self, index: usize) -> bool {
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
/// What a constraint checks of its own, by where its actual side is and what
/// that is. One whose actual side is an argument held back checks nothing of
/// its own: the argument's sub-rule checks it.
pub(super) fn diagnosed(provenance: &Provenance) -> Option<(Span, &OriginKind)> {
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
impl Flow<'_, '_> {
    /// Diagnose what a rule's final run contradicted of what its constraints
    /// check, and record what it couldn't decide
    pub(super) fn blame(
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
    pub(in super::super) fn unsettled(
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
            _ => residuals(rest),
        };
        Unsettled {
            span,
            problems,
            residuals,
        }
    }

    /// Report what an unresolved outcome comes to (see [`Flow::unsettled`])
    pub(in super::super) fn settle_unresolved(&mut self, unsettled: Unsettled) {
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
        let overloads = solver
            .reify(call.callee)
            .ok()
            .and_then(|ty| self.overload_tys(ty))?;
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
        let value = solver.reify(actual).ok().filter(|&ty| self.overloaded(ty));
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
        let function = solver
            .reify(callee)
            .ok()
            .and_then(|ty| self.overloaded_function(ty));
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
pub(in super::super) struct Unsettled {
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
pub(super) fn misfit_argument(path: &[Node]) -> Option<ObligationId> {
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
/// Why an undecided check's outcome is undecided, each reason once
fn residuals<'a>(diagnostics: impl IntoIterator<Item = &'a Diagnostic>) -> Vec<Residual> {
    let mut residuals = Vec::new();
    for diagnostic in diagnostics {
        if let Issue::Residual(residual) = diagnostic.issue
            && !residuals.contains(&residual)
        {
            residuals.push(residual);
        }
    }
    // Running out of work leaves what it didn't get to undecided too
    if residuals.contains(&Residual::Exhausted) {
        return vec![Residual::Exhausted];
    }
    if residuals.is_empty() {
        residuals.push(Residual::Unsupported("no reason recorded"));
    }
    residuals
}
