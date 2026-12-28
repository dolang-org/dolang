//! Judgments that need one of their alternatives to hold: a union on the right
//! whose terms aren't all closed, where a member must be chosen to infer through,
//! or a callable or overloaded function on the left or called, with several
//! signatures, one of which must fit.
//!
//! Alternatives are judged by trials, each on a fork: a solver nested in the
//! one judging. A trial adds the alternative's own judgment and solves, so
//! nothing it finds reaches the solver it was forked from. A trial whose judgment is contradicted rejects its
//! alternative; any other leaves it possible. One alternative left possible is
//! chosen, and the judgment derives it. A rejection holds under every later state,
//! since bounds only grow, so a choice doesn't depend on the order judgments are
//! made in. Several possible alternatives leave the judgment ambiguous until what
//! they relate grows; none contradicts it.
//!
//! A judgment may be tried against a selection in place of what it relates to,
//! as a call's overloads are tried against what its arguments alone say: its
//! choice is then related to the whole. When every alternative is rejected,
//! what each trial found is kept, to say why (see [`Solver::rejections`]). An
//! alternative that its shape alone rules out is tried only for that (see
//! [`Solver::admits_shape`] and [`Solver::admits_case`]). An alternative whose
//! judgment has closed since is probed instead: it has nothing to infer, a
//! probe stops at its first contradiction, and its verdict is kept for the
//! run.
//!
//! Trials run when solving is quiescent, before any scope is settled, so a fork
//! never holds a judgment half processed. They judge one obligation at a time, in
//! creation order, and solving resumes after each choice.

use dolang_util::sort::SortDyn;

use super::*;

/// How deeply trials nest: a trial's fork judges its own alternatives, but one
/// nested this deep leaves them untried
const TRIAL_DEPTH: usize = 2;

/// What trials found of a judgment's alternatives
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Untried,
    Chosen(usize),
    /// Several remain possible
    Ambiguous,
    /// None is possible, or trials couldn't finish
    Failed(Issue),
}

/// What a trial that rejected an alternative found, resolved on its fork
#[derive(Clone)]
pub(crate) struct Rejection {
    /// The alternative's index
    pub(crate) index: usize,
    /// The alternative's checked side, as its trial solved it
    pub(crate) overload: Option<TypeId>,
    pub(crate) contradictions: alias::Box<[Contradicted]>,
}

/// What trials recorded of rejected alternatives
#[derive(Clone)]
enum Rejections {
    /// Trials explained rejections (empty if none failed or nothing rejected)
    Recorded(alias::Box<[Rejection]>),
    /// The solver was quiet and skipped explaining rejections
    Skipped,
}

impl Default for Rejections {
    fn default() -> Self {
        Self::Recorded(alias::Box::default())
    }
}

/// A judgment that needs one of its alternatives to hold
#[derive(Clone)]
pub(super) struct Alternatives {
    /// Each alternative's own judgment
    judgments: Vec<Relation>,
    /// What trials judge in place of each alternative's judgment, if anything
    selections: Option<Vec<Relation>>,
    /// What the judgment is when no alternative is possible
    none: Issue,
    /// The generation its trials last ran at
    tried: Option<usize>,
    verdict: Verdict,
    /// The alternatives left possible, while several are
    possible: Vec<usize>,
    /// What trials found of every alternative, once they rejected each
    rejections: Rejections,
}

impl<'db> Solver<'db> {
    /// Have trials judge `twin` in place of `term`, where `term` is the actual side
    /// of a judgment with alternatives. A `do` block's type whose result is known
    /// has a twin leaving the result to a variable, so that what the block gives
    /// doesn't choose: the choice is then checked with what it gives.
    pub(crate) fn blind(&mut self, term: Term, twin: Term) {
        self.memos.blinded.get_mut().insert(term, twin);
    }

    /// What trials judge in place of `term`: its twin, if it has one
    pub(crate) fn twin(&self, term: Term) -> Term {
        self.blinded(term).unwrap_or(term)
    }

    /// Relate `actual` to the alternative trials chose among `terms`, labeled by
    /// `step`. Until one is chosen, the judgment is residual.
    pub(super) fn choose(
        &self,
        obligation: ObligationId,
        actual: Term,
        terms: Vec<Term>,
        step: fn(usize) -> Step,
        none: Issue,
    ) -> Result<(), Issue> {
        let judgments = terms
            .into_iter()
            .map(|term| self.alternative(obligation, actual, term))
            .collect();
        self.choose_judgment(obligation, judgments, None, step, none)
    }

    /// Relate the alternative trials chose among `terms` to `expected`, labeled
    /// by `step`. Until one is chosen, the judgment is residual.
    pub(super) fn choose_left(
        &self,
        obligation: ObligationId,
        terms: Vec<Term>,
        expected: Term,
        step: fn(usize) -> Step,
        none: Issue,
    ) -> Result<(), Issue> {
        let judgments = terms
            .into_iter()
            .map(|term| self.alternative(obligation, term, expected))
            .collect();
        self.choose_judgment(obligation, judgments, None, step, none)
    }

    /// Relate the alternative trials chose among `terms` to `expected`, labeled
    /// by `step`, where trials relate them to `selection` instead
    pub(super) fn choose_selected(
        &self,
        obligation: ObligationId,
        terms: Vec<Term>,
        expected: Term,
        selection: Term,
        step: fn(usize) -> Step,
        none: Issue,
    ) -> Result<(), Issue> {
        let (judgments, selections) = terms
            .into_iter()
            .map(|term| {
                (
                    self.alternative(obligation, term, expected),
                    self.alternative(obligation, term, selection),
                )
            })
            .unzip();
        self.choose_judgment(obligation, judgments, Some(selections), step, none)
    }

    /// Relate the call trials chose among `calls` in place of `obligation`'s,
    /// labeled by `step`, where trials judge `selections` instead, if any
    pub(super) fn choose_call(
        &self,
        obligation: ObligationId,
        calls: Vec<Call>,
        selections: Option<Vec<Call>>,
        step: fn(usize) -> Step,
        none: Issue,
    ) -> Result<(), Issue> {
        let judgments = calls.into_iter().map(Relation::Call).collect();
        let selections = selections.map(|calls| calls.into_iter().map(Relation::Call).collect());
        self.choose_judgment(obligation, judgments, selections, step, none)
    }

    /// An alternative's judgment, `actual <: expected`, reading schemas as its
    /// parent's does
    fn alternative(&self, obligation: ObligationId, actual: Term, expected: Term) -> Relation {
        Relation::Subtype {
            actual,
            expected,
            fill: self.relation(obligation).fill(),
        }
    }

    /// Relate `actual` to the case trials chose among the `count` cases of the
    /// schema family `expected` applies. Until one is chosen, the judgment is
    /// residual. A trial instantiates its case's binders on its fork, so only the
    /// chosen case's reach this solver.
    pub(super) fn choose_case(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
        family: DeclId,
    ) -> Result<(), Issue> {
        let count = self.db.declaration(family).cases.len();
        let fill = self.relation(obligation).fill();
        let judgments = (0..count)
            .map(|index| Relation::Case {
                actual,
                expected,
                index,
                fill,
            })
            .collect();
        let none = Issue::Contradiction(Contradiction::NoCase(family));
        self.choose_judgment(obligation, judgments, None, Step::Case, none)
    }

    /// Relate `actual` to case `index` of the schema family `expected`
    /// applies, which needs no trial to choose
    pub(super) fn derive_case(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
        index: usize,
    ) {
        let judgment = Relation::Case {
            actual,
            expected,
            index,
            fill: self.relation(obligation).fill(),
        };
        self.derive_relation(obligation, judgment, Step::Case(index), None);
    }

    /// What trials found of each alternative of a judgment none of whose
    /// alternatives is possible
    pub(crate) fn rejections(&self, obligation: ObligationId) -> alias::Box<[Rejection]> {
        assert!(
            self.ctx.explain_rejections,
            "rejections read from a quiet solver"
        );
        self.alternative_record(obligation, |record| match &record.rejections {
            Rejections::Recorded(rejections) => rejections.clone(),
            Rejections::Skipped => panic!("rejections were skipped when judging alternatives"),
        })
        .unwrap_or_default()
    }

    /// What trials found of each case of the schema family `family`, where
    /// `obligation` is a judgment none of its cases fits: only what tells each
    /// case from the others, which is what rejects it
    pub(crate) fn case_rejections(
        &self,
        obligation: ObligationId,
        family: DeclId,
    ) -> alias::Box<[Rejection]> {
        assert!(
            self.ctx.explain_rejections,
            "case rejections read from a quiet solver"
        );
        let none = Issue::Contradiction(Contradiction::NoCase(family));
        self.alternative_record(obligation, |record| {
            (record.none == none).then(|| match &record.rejections {
                Rejections::Recorded(rejections) => rejections.clone(),
                Rejections::Skipped => {
                    panic!("rejections were skipped when judging alternatives")
                }
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    /// The alternatives left possible of a judgment that's ambiguous
    pub(crate) fn possible(&self, obligation: ObligationId) -> Vec<usize> {
        self.alternative_record(obligation, |record| {
            (record.verdict == Verdict::Ambiguous).then(|| record.possible.clone())
        })
        .flatten()
        .unwrap_or_default()
    }

    /// The sides of each alternative left possible of every judgment that's
    /// ambiguous, where the alternative relates types: what a choice among them
    /// still waits on
    pub(crate) fn undecided_sides(&self) -> Vec<Term> {
        let mut sides = Vec::new();
        for id in self.alternative_ids(0) {
            self.alternative_record(id, |record| {
                if record.verdict != Verdict::Ambiguous {
                    return;
                }
                for &index in &record.possible {
                    if let Relation::Subtype {
                        actual, expected, ..
                    } = record.judgments[index]
                    {
                        sides.extend([actual, expected]);
                    }
                }
            });
        }
        sides
    }

    /// The checked side of each alternative left possible of a judgment that's
    /// ambiguous, by its index, where the alternatives relate values: an
    /// overloaded function's overloads, or a callable's signatures
    pub(crate) fn possible_terms(&self, obligation: ObligationId) -> Vec<(usize, Term)> {
        self.alternative_record(obligation, |record| {
            let possible = match record.verdict {
                Verdict::Ambiguous => &record.possible[..],
                _ => &[],
            };
            possible
                .iter()
                .filter_map(|&index| match record.judgments[index] {
                    Relation::Subtype { actual, .. } => Some((index, actual)),
                    Relation::Call(_)
                    | Relation::Empty(_)
                    | Relation::Case { .. }
                    | Relation::Assigned(_) => None,
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// Derive the alternative judgment trials chose, labeled by `step`
    fn choose_judgment(
        &self,
        obligation: ObligationId,
        judgments: Vec<Relation>,
        selections: Option<Vec<Relation>>,
        step: fn(usize) -> Step,
        none: Issue,
    ) -> Result<(), Issue> {
        let verdict = self.alternative_record(obligation, |record| match record.verdict {
            Verdict::Chosen(index) => Ok((index, record.judgments[index])),
            Verdict::Untried => Err(Residual::Inference.into()),
            Verdict::Ambiguous => Err(Residual::Ambiguous.into()),
            Verdict::Failed(issue) => Err(issue),
        });
        let Some(verdict) = verdict else {
            self.add_alternatives(
                obligation,
                Alternatives {
                    judgments,
                    selections,
                    none,
                    tried: None,
                    verdict: Verdict::Untried,
                    possible: Vec::new(),
                    rejections: Default::default(),
                },
            );
            return Err(Residual::Inference.into());
        };
        if !judgments.is_empty()
            && matches!(
                verdict,
                Err(Issue::Residual(Residual::Inference | Residual::Ambiguous))
            )
        {
            self.alternative_record_mut(obligation).none = none;
        }
        let (index, judgment) = verdict?;
        self.derive_relation(obligation, judgment, step(index), None);
        Ok(())
    }

    /// What a union on the right is when trials reject every member: a
    /// contradiction for a literal, a class or a function, which have values
    /// outside a union none of whose members admits them. A protocol may be
    /// covered by several members' classes, so it is left residual, unless
    /// every member is literals: any class may implement a protocol, so it has
    /// values outside a set of literals. So is a
    /// class reaching several generic members, whose values may fit their
    /// applications together without fitting any one (unless `actual` upcast to
    /// a member's class is disjoint from that member at a carried binder), and
    /// anything beside a member that is a projection. A class has values
    /// outside a member it doesn't reach or conform to, and one reaching a sole
    /// generic member has none another member collects. `Bool` has only its two
    /// literals, so they may cover it together. A literal's or function's class
    /// is fixed, so its rejections are final, and so are top's, which no member
    /// but top covers.
    pub(super) fn refuted(
        &self,
        obligation: ObligationId,
        actual: Term,
        view: TypeView,
        members: &[UnionMember],
    ) -> Result<Issue, Issue> {
        let verdict = UnionRefutation::check(self, obligation, actual, view, members, |_| {
            Ok(MemberVerdict::Rejected)
        })?;
        Ok(match verdict {
            UnionVerdict::Outside => Issue::Contradiction(Contradiction::Outside),
            UnionVerdict::Open | UnionVerdict::Cycle => {
                Residual::Unsupported("a type that may be inside a union member").into()
            }
            UnionVerdict::Proven => unreachable!("refuted never reports Proven"),
        })
    }

    /// Judge the alternatives of each judgment whose trials haven't seen the
    /// current generation, in creation order. Each judgment whose verdict
    /// changes is reduced again, once all are judged: every trial then starts
    /// from the same bounds, so judging many judgments that bound one variable
    /// doesn't relate what each adds to what those before it did. A rejection
    /// is final, since bounds only grow, so a choice made without the others'
    /// bounds is the one made with them, if one is. Whether any verdict changed.
    pub(super) fn try_alternatives(&self) -> bool {
        if self.trial_depth() >= TRIAL_DEPTH {
            return false;
        }
        let generation = self.tables.generation.get();
        let mut pending: Vec<ObligationId> = self
            .alternative_ids(self.ctx.trials_from)
            .into_iter()
            .filter(|&id| {
                self.alternative_record(id, |record| {
                    matches!(record.verdict, Verdict::Untried | Verdict::Ambiguous)
                        && record.tried != Some(generation)
                }) == Some(true)
            })
            .collect();
        pending.sort_by_key_dyn(&mut |id| id.0);
        let mut changed = false;
        // A trial processes what's queued, so nothing is until every one is made
        let mut judged = Vec::new();
        for id in pending {
            let (verdict, possible, rejections) = match self.judge(id) {
                Ok(judged) => judged,
                Err(_) if self.gas.is_exhausted() => break,
                Err(residual) => (
                    Verdict::Failed(residual.into()),
                    Vec::new(),
                    Rejections::default(),
                ),
            };
            let mut record = self.alternative_record_mut(id);
            record.tried = Some(generation);
            record.possible = possible;
            record.rejections = rejections;
            if record.verdict != verdict {
                record.verdict = verdict;
                changed = true;
                judged.push(id);
            }
        }
        for id in judged {
            self.schedule(id);
        }
        changed
    }

    /// Try each of a judgment's alternatives. One proven without adding a bound
    /// holds outright and is chosen even beside other possible ones, unless
    /// they're overloads. Returns the
    /// verdict, the alternatives left possible, and what trials found of every
    /// alternative, if they rejected each.
    fn judge(&self, id: ObligationId) -> Result<(Verdict, Vec<usize>, Rejections), Residual> {
        let (judgments, selections, none) = self
            .alternative_record(id, |record| {
                (
                    record.judgments.clone(),
                    record.selections.clone(),
                    record.none,
                )
            })
            .expect("a judgment with alternatives");
        let mut possible = Vec::new();
        // The alternatives strict trials rejected, each with what its trial
        // judged
        let mut rejected = Vec::new();
        // Those rejected only by what's expected of an argument held back in
        // them (see [`Solver::seed`])
        let mut seeded = Vec::new();
        // Only the arguments choose an overload, under the least choice of its
        // own binders, as a call of it alone is solved
        let owned = selections.is_some();
        // An overload whose parameters can't take the call's keys or count is
        // tried only to say why, if none takes it
        // So is a case that what tells it from its family's others rules out
        let (shaped, misshapen): (Vec<usize>, Vec<usize>) =
            (0..judgments.len()).partition(|&index| {
                (!owned || self.admits_shape(judgments[index]))
                    && self.admits_case(judgments[index])
            });
        let passes = [shaped, misshapen];
        // What's expected of a result alone doesn't reject, which a trial's
        // outcome says
        let expecting = !self.expected().is_empty();
        // Trials are strict. A lenient solver tries again leniently if they
        // reject every alternative, and chooses the one that leaves possible,
        // if only one; otherwise the strict rejections say why.
        for lenient in [false, true] {
            if lenient && (!self.ctx.lenient || !possible.is_empty()) {
                break;
            }
            for (pass, indexes) in passes.iter().enumerate() {
                if pass > 0 && !possible.is_empty() {
                    break;
                }
                for &index in indexes {
                    let judgment = judgments[index];
                    let relation = match selections
                        .as_ref()
                        .map_or(judgment, |selections| selections[index])
                    {
                        Relation::Subtype {
                            actual,
                            expected,
                            fill,
                        } => {
                            let resolved = self.resolve(actual)?;
                            let actual = self.blinded(resolved).unwrap_or(actual);
                            Relation::Subtype {
                                actual,
                                expected,
                                fill,
                            }
                        }
                        call => call,
                    };
                    // A closed alternative adds no bound whatever it's found
                    // to be, so it's probed: a probe stops at a contradiction,
                    // and its verdict is kept
                    let closed = match relation {
                        Relation::Subtype {
                            actual,
                            expected,
                            fill: Fill::Arguments,
                        } if !owned && !lenient && !expecting => {
                            self.reify(actual).ok().zip(self.reify(expected).ok())
                        }
                        _ => None,
                    };
                    if let Some((actual, expected)) = closed {
                        match self.probe(actual, expected) {
                            Ok(Status::Proven) => {
                                return Ok((Verdict::Chosen(index), vec![], Rejections::default()));
                            }
                            Ok(Status::Contradicted) => {
                                if self.ctx.explain_rejections {
                                    rejected.push((index, relation));
                                }
                                continue;
                            }
                            Ok(Status::Unresolved) => {
                                possible.push(index);
                                continue;
                            }
                            Err(Residual::Exhausted) => return Err(Residual::Exhausted),
                            Err(_) => {}
                        }
                    }
                    let (status, free, fork, outcome) =
                        self.trial(relation, TrialOptions { owned, lenient })?;
                    match status {
                        // What's expected of a result alone doesn't reject
                        Status::Contradicted
                            if fork.contradictions_within(&outcome, &fork.expected()) =>
                        {
                            possible.push(index)
                        }
                        // Only what tells a case from the others rejects it: one
                        // that's meant is chosen, and what else doesn't fit it is
                        // then found of the judgment itself
                        Status::Contradicted
                            if matches!(judgment, Relation::Case { .. })
                                && !outcome
                                    .diagnostics
                                    .iter()
                                    .any(|diagnostic| fork.discriminates(diagnostic)) =>
                        {
                            possible.push(index)
                        }
                        Status::Contradicted if lenient => {}
                        Status::Contradicted => {
                            if fork.contradictions_within(&outcome, &fork.seeded()) {
                                seeded.push(index);
                            }
                            if self.ctx.explain_rejections {
                                rejected.push((index, relation));
                            }
                        }
                        // Overloads give different results, so another that also takes the
                        // call leaves it ambiguous
                        Status::Proven if free && !owned => {
                            return Ok((Verdict::Chosen(index), vec![], Rejections::default()));
                        }
                        _ => possible.push(index),
                    }
                }
            }
            if lenient && possible.len() > 1 {
                possible.clear();
            }
        }
        // What's expected of an argument held back chooses among alternatives
        // that take it otherwise. Where it rules out every one, those it alone
        // rules out stay possible: it's the argument that doesn't fit what's
        // expected of it, which its own check reports.
        if possible.is_empty() && !seeded.is_empty() {
            possible = seeded;
        }
        Ok(match possible[..] {
            [index] => (Verdict::Chosen(index), vec![], Rejections::default()),
            [] if !self.ctx.explain_rejections => {
                (Verdict::Failed(none), vec![], Rejections::Skipped)
            }
            [] => {
                // What a trial found is only kept to say why no alternative is
                // possible. Its fork is gone by then, so the trial is made
                // again to resolve it.
                rejected.sort_by_key_dyn(&mut |&(index, _)| index);
                let mut rejections = Vec::new();
                for (index, relation) in rejected {
                    let (_, _, mut fork, mut outcome) = self.trial(
                        relation,
                        TrialOptions {
                            owned,
                            lenient: false,
                        },
                    )?;
                    // The trial's root is in its judgment's place, as its
                    // contradictions are explained
                    let provenance = self.root_provenance(id);
                    fork.tables.roots[outcome.constraint.index()].provenance = provenance.clone();
                    outcome.provenance = provenance;
                    let root = fork.tables.roots[outcome.constraint.index()].obligation;
                    let overload = fork.reify(fork.relation(root).checked());
                    // A case is rejected by what tells it from the others
                    if matches!(judgments[index], Relation::Case { .. }) {
                        outcome
                            .diagnostics
                            .retain(|diagnostic| fork.discriminates(diagnostic));
                    }
                    rejections.push(Rejection {
                        index,
                        overload: overload.ok(),
                        contradictions: fork.explain(&outcome),
                    });
                }
                (
                    Verdict::Failed(none),
                    vec![],
                    Rejections::Recorded(rejections.into()),
                )
            }
            _ => (Verdict::Ambiguous, possible, Rejections::default()),
        })
    }

    /// Whether a diagnostic of a case's trial is a contradiction of what tells
    /// the case from the others: the keys its schema has, and the items its
    /// family's other cases share no value with (see
    /// [`Database::discriminate`]).
    /// Type arguments and a function's signature tell no cases apart, so a
    /// contradiction within one of such an item isn't one. What its other
    /// items are, and the application of its family it builds, are checked of
    /// the case once it's chosen.
    fn discriminates(&self, diagnostic: &Diagnostic) -> bool {
        if !matches!(diagnostic.issue, Issue::Contradiction(_)) {
            return false;
        }
        let discriminants = diagnostic.path.iter().find_map(|&obligation| {
            let Relation::Case {
                expected, index, ..
            } = self.relation(obligation)
            else {
                return None;
            };
            let Ok(Head::Nominal(family)) = self.head(expected) else {
                return None;
            };
            Some(&self.db.declaration(family.declaration).cases[index].discriminants)
        });
        let mut item = false;
        for edge in &diagnostic.edges {
            match edge.step {
                Step::CaseResult => return false,
                Step::Key(_) if !item => return true,
                Step::Item(_) if !item => {
                    let Relation::Subtype { expected, .. } = self.relation(edge.obligation) else {
                        return true;
                    };
                    // An included schema is still the case's own
                    if self.kind(expected) != Kind::Schema {
                        let written = match expected {
                            Term::View(view) => Some(view.ty),
                            _ => None,
                        };
                        let found = written
                            .zip(discriminants)
                            .is_some_and(|(ty, found)| found.binary_search(&ty).is_ok());
                        if !found {
                            return false;
                        }
                        item = true;
                    }
                }
                Step::Argument { .. }
                | Step::Parameters
                | Step::Return
                | Step::Input
                | Step::Output
                    if item =>
                {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    /// Whether every contradiction in `outcome` has its leaf obligation in `set`
    /// (used for both expected-result roots and seeded held-argument roots)
    fn contradictions_within(&self, outcome: &Outcome, set: &FxHashSet<ObligationId>) -> bool {
        if set.is_empty() {
            return false;
        }
        let mut leaves = outcome
            .diagnostics
            .iter()
            .filter(|diagnostic| matches!(diagnostic.issue, Issue::Contradiction(_)))
            .filter_map(|diagnostic| diagnostic.path.last())
            .peekable();
        leaves.peek().is_some() && leaves.all(|leaf| set.contains(leaf))
    }

    /// Whether a call's arguments may fit its callee's parameters by their
    /// shape alone: the keys passed and required, and how many are positional.
    /// Anything it can't read, such as a spread or a key domain passed, may fit.
    fn admits_shape(&self, relation: Relation) -> bool {
        let Relation::Call(call) = relation else {
            return true;
        };
        let (Term::View(arguments), Term::View(callee)) = (call.arguments, call.callee) else {
            return true;
        };
        let Type::Schema(arguments) = self.db.ty(arguments.ty) else {
            return true;
        };
        let mut function = callee.ty;
        if let Type::Quantified { body, .. } = self.db.ty(function) {
            function = *body;
        }
        let Type::Function(function) = self.db.ty(function) else {
            return true;
        };
        let Type::Schema(params) = self.db.ty(function.params) else {
            return true;
        };
        let sym = |key: TypeId| match self.db.ty(key) {
            &Type::Literal(Literal::Sym(name)) => Some(name),
            _ => None,
        };
        let mut positional = 0;
        let mut keys = Vec::new();
        for item in arguments.iter() {
            match (item.multiplicity, &item.element) {
                (Multiplicity::Required, Element::Positional(_)) => positional += 1,
                (Multiplicity::Required, &Element::Keyed { key, .. }) => match sym(key) {
                    Some(name) => keys.push(name),
                    None => return true,
                },
                _ => return true,
            }
        }
        let (mut required, mut most) = (0, Some(0));
        let mut domain = false;
        for item in params.iter() {
            match &item.element {
                Element::Positional(_) => {
                    required += usize::from(item.multiplicity == Multiplicity::Required);
                    most = match item.multiplicity {
                        Multiplicity::Repeated => None,
                        _ => most.map(|most| most + 1),
                    };
                }
                &Element::Keyed { key, .. } => match sym(key) {
                    Some(name) => {
                        let passed = keys.contains(&name);
                        if item.multiplicity == Multiplicity::Required && !passed {
                            return false;
                        }
                        keys.retain(|&key| key != name);
                    }
                    None => domain = true,
                },
                Element::Include(_) | Element::Map(_) => return true,
            }
        }
        (domain || keys.is_empty())
            && positional >= required
            && most.is_none_or(|most| positional <= most)
    }

    /// Whether a schema may fit a case of a family by what's read of both
    /// without solving. It can't where an item the case writes that tells it from
    /// the family's other cases (see [`Database::discriminate`]) is literals, and
    /// the schema's item of that key is another literal, or where the case
    /// requires a literal key that the schema, each of whose items is required
    /// and has a literal key, lacks. Its trial would reject it by that item or
    /// key (see [`Solver::discriminates`]). Anything it can't read may fit.
    fn admits_case(&self, relation: Relation) -> bool {
        let Relation::Case {
            actual,
            expected,
            index,
            fill: Fill::Arguments | Fill::Contents,
        } = relation
        else {
            return true;
        };
        let Ok(Head::Nominal(family)) = self.head(expected) else {
            return true;
        };
        let case = &self.db.declaration(family.declaration).cases[index];
        let mut body = case.body;
        if let Type::Quantified { body: inner, .. } = self.db.ty(body) {
            body = *inner;
        }
        let Type::Schema(wanted) = self.db.ty(body) else {
            return true;
        };
        let Ok(Term::View(view)) = self.resolve(actual) else {
            return true;
        };
        let Type::Schema(given) = self.db.ty(view.ty) else {
            return true;
        };
        // The schema's required items of a literal key whose value is a literal,
        // and its keys, if each item is required and has a literal one
        let mut literals = Vec::new();
        let mut keys = Some(Vec::new());
        for item in given.iter() {
            let key = match &item.element {
                &Element::Keyed { key, value } if item.multiplicity == Multiplicity::Required => {
                    let key = self.literal_type(view.child(key)).ok().flatten();
                    key.map(|key| (key, value))
                }
                _ => None,
            };
            let Some((key, value)) = key else {
                keys = None;
                continue;
            };
            if let Some(keys) = &mut keys {
                keys.push(key);
            }
            // A literal term's type relates as its regular twin does
            if let Ok(value) = self.reify(view.child(value))
                && self.db.literal(value).is_some()
            {
                literals.push((key, self.db.regular(value)));
            }
        }
        let keyed = |item: &SchemaItem| match item.element {
            Element::Keyed { key, value } => Some((key, value)),
            _ => None,
        };
        // Whether a type is literals, none of them `literal`
        let excludes = |ty: TypeId, literal: TypeId| match self.db.ty(ty) {
            Type::Literal(_) => ty != literal,
            Type::Union(members) => members.iter().all(|member| match *member {
                UnionMember::Type(member) => {
                    matches!(self.db.ty(member), Type::Literal(_)) && member != literal
                }
                _ => false,
            }),
            _ => false,
        };
        // A key the case requires that the schema lacks
        let lacking = keys.is_some_and(|keys| {
            wanted.iter().any(|item| match item.element {
                Element::Keyed { key, .. } => {
                    item.multiplicity == Multiplicity::Required
                        && matches!(self.db.ty(key), Type::Literal(_))
                        && !keys.contains(&key)
                }
                _ => false,
            })
        });
        !lacking
            && !wanted.iter().filter_map(keyed).any(|(key, value)| {
                // A key written once has one item to land on
                let once = wanted
                    .iter()
                    .filter_map(keyed)
                    .filter(|&(other, _)| other == key);
                case.discriminants.binary_search(&value).is_ok()
                    && once.count() == 1
                    && literals
                        .iter()
                        .any(|&(given, literal)| given == key && excludes(value, literal))
            })
    }

    /// Solve `relation` on a solver nested in this one, whose work is charged to
    /// this one. Returns the judgment's status, whether the fork's bounds and
    /// assignments stayed as they were, the fork, and the judgment's outcome
    /// there. If `options.owned`, the fork settles the variables it creates; if
    /// `options.lenient`, it relates unions as a lenient solver does. A fork
    /// that exhausts the budget exhausts this solver too, since they share it.
    fn trial(
        &self,
        relation: Relation,
        options: TrialOptions,
    ) -> Result<(Status, bool, Solver<'_>, Outcome), Residual> {
        self.spend()?;
        self.gas.count(|counts| counts.trials += 1);
        trace!(self, "trial {}", self.render_relation(relation));
        let mut fork = self.child(Nesting::Trial, self.gas);
        fork.ctx.lenient = options.lenient;
        fork.ctx.trials_from = fork.obligation_count();
        // An enclosing trial's variables are its own to settle: one judged here
        // would default them for every judgment beside this one
        fork.ctx.owned = options.owned.then(|| fork.variable_count());
        let generation = fork.tables.generation.get();
        // Alternatives choose through variables, whose recursion is the occurs
        // check's, so a trial starts unguarded
        let obligation = fork.enqueue(relation, fork.root_route());
        let constraint = ConstraintId::new(fork.tables.roots.len());
        fork.tables.roots.push(Root {
            obligation,
            provenance: Provenance::probe(),
            expectation: false,
            seed: false,
        });
        fork.quiesce();
        if self.gas.is_exhausted() {
            return Err(Residual::Exhausted);
        }
        let outcome = fork.outcome(constraint);
        let status = outcome.status;
        trace!(self, "trial: {status:?}");
        let free = fork.tables.generation.get() == generation;
        Ok((status, free, fork, outcome))
    }
}

/// Options controlling a trial fork
#[derive(Clone, Copy, Debug)]
struct TrialOptions {
    owned: bool,
    lenient: bool,
}

/// How a caller judged a single `UnionMember::Type` member
pub(super) enum MemberVerdict {
    Proven,
    Rejected,
    Open,
    Cycle,
}

/// Overall verdict of checking an actual type against an RHS union's members
pub(super) enum UnionVerdict {
    Proven,
    Outside,
    Cycle,
    Open,
}

/// Whether a nominal class has finite boolean literals or infinitely many literals
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassLiterals {
    None,
    /// `Int`, `Str`, or `Sym` (finite literals never cover it)
    Infinite,
    /// `Bool` (its two literals may cover it together)
    Bool,
}

/// Immutable classification of `actual` for RHS union refutation
enum ActualKind {
    /// Rejections are final (top, unbounded rigid, literal, fresh, function,
    /// quantified, overloaded, or exact class object `Meta[C]`)
    Fixed,
    /// A protocol (only literal-only members leave other implementations outside)
    Protocol,
    /// A nominal class, for checking whether generic RHS members are reached
    Class {
        nominal: Nominal,
        literals: ClassLiterals,
    },
    /// Unclassified (e.g. infer variable or residual): never known outside
    Other,
}

/// Shared classifier for whether failing every member of an RHS union proves
/// `actual` has a value outside the union (`UnionVerdict::Outside`), rather
/// than potentially being covered by several members together
/// (`UnionVerdict::Open`).
pub(super) struct UnionRefutation {
    /// Immutable classification of `actual`
    kind: ActualKind,
    /// Cached `Tuple` declaration for `UnionMember::Entries`
    tuple: Option<DeclId>,
    /// Whether `actual` is still known to have a value outside all seen members
    outside: bool,
    /// How many generic RHS members `class` reaches (if >= 2, they may cover
    /// `class` together)
    reached: usize,
    /// Whether any member probe hit an unresolved cycle
    cycle: bool,
}

impl UnionRefutation {
    /// Check `actual` against each member of an RHS union, calling `judge` for
    /// each `UnionMember::Type` that is not already settled before probing.
    pub(super) fn check(
        solver: &Solver<'_>,
        obligation: ObligationId,
        actual: Term,
        view: TypeView,
        members: &[UnionMember],
        mut judge: impl FnMut(Term) -> Result<MemberVerdict, Issue>,
    ) -> Result<UnionVerdict, Issue> {
        let mut state = Self::new(solver, actual)?;
        for member in members {
            let UnionMember::Type(ty) = *member else {
                state.observe_projection(solver, member);
                continue;
            };
            let member = view.child(ty);
            if state.observe_type_before_probe(solver, member) {
                continue;
            }
            match judge(member)? {
                MemberVerdict::Proven => return Ok(UnionVerdict::Proven),
                MemberVerdict::Rejected => state.observe_rejected_type(solver, member)?,
                MemberVerdict::Open => state.mark_open(),
                MemberVerdict::Cycle => {
                    state.cycle = true;
                    state.mark_open();
                }
            }
        }
        if state.is_outside() {
            return Ok(UnionVerdict::Outside);
        }
        if state.cycle {
            return Ok(UnionVerdict::Cycle);
        }
        // `Type[C]` holds `C`'s own object, `Meta[C]`, so it's outside where
        // that is (when the members are closed enough to refute it)
        let actual_ty = match actual {
            Term::View(v) if v.environment == solver.empty_environment() => Ok(v.ty),
            _ => solver.reify(actual),
        };
        if let Ok(actual_ty) = actual_ty
            && let Some(witness) = solver.own_object(actual_ty)
            && let Err(Issue::Contradiction(_)) =
                solver.closed_member(obligation, witness, view, members)
        {
            return Ok(UnionVerdict::Outside);
        }
        Ok(UnionVerdict::Open)
    }

    fn new(solver: &Solver<'_>, actual: Term) -> Result<Self, Issue> {
        let kind = Self::classify(solver, actual)?;
        let outside = !matches!(kind, ActualKind::Other);
        let tuple = matches!(kind, ActualKind::Class { .. })
            .then(|| solver.db.intrinsic_decl(Intrinsic::Tuple))
            .flatten();
        Ok(Self {
            kind,
            tuple,
            outside,
            reached: 0,
            cycle: false,
        })
    }

    fn classify(solver: &Solver<'_>, actual: Term) -> Result<ActualKind, Issue> {
        // A class object (`Meta[C]`) is one value, so its rejections are final;
        // check before `widened_head` widens it to `Type[C]`.
        match solver.head(actual) {
            Ok(Head::Meta(_)) => return Ok(ActualKind::Fixed),
            Ok(Head::Nominal(nominal))
                if solver.written_metatype(nominal.declaration) == Some(MetaForm::Meta) =>
            {
                return Ok(ActualKind::Fixed);
            }
            Err(issue @ Issue::Contradiction(_)) => return Err(issue),
            _ => {}
        }
        match solver.widened_head(actual) {
            Ok(Head::Structural(view)) => match solver.db.ty(view.ty) {
                _ if view.ty == solver.db.top() => Ok(ActualKind::Fixed),
                // An unbounded rigid may be top
                Type::Rigid { .. }
                    if solver.rigid(view.ty)?.is_some()
                        && solver.abstract_bounds(Abstract::Rigid(view.ty)).is_empty() =>
                {
                    Ok(ActualKind::Fixed)
                }
                Type::Literal(_)
                | Type::Fresh(_)
                | Type::Function(_)
                | Type::Quantified { .. }
                | Type::Overloaded { .. } => Ok(ActualKind::Fixed),
                _ => Ok(ActualKind::Other),
            },
            Ok(Head::Nominal(nominal)) => {
                match solver.db.declaration(nominal.declaration).source.kind {
                    DeclKind::Class => {
                        let literals = if [Intrinsic::Int, Intrinsic::Str, Intrinsic::Sym]
                            .into_iter()
                            .any(|intrinsic| solver.is_intrinsic(nominal.declaration, intrinsic))
                        {
                            ClassLiterals::Infinite
                        } else if solver.is_intrinsic(nominal.declaration, Intrinsic::Bool) {
                            ClassLiterals::Bool
                        } else {
                            ClassLiterals::None
                        };
                        Ok(ActualKind::Class { nominal, literals })
                    }
                    DeclKind::Protocol => Ok(ActualKind::Protocol),
                    _ => Ok(ActualKind::Other),
                }
            }
            Ok(_) | Err(Issue::Residual(_)) => Ok(ActualKind::Other),
            Err(issue) => Err(issue),
        }
    }

    fn mark_open(&mut self) {
        self.outside = false;
    }

    fn observe_projection(&mut self, solver: &Solver<'_>, member: &UnionMember) {
        // A schema's entries are tuples whatever its items are, so one that
        // isn't evaluated still excludes a literal, a function, top, a class
        // object, and a class that doesn't reach `Tuple`.
        let excluded = matches!(member, UnionMember::Entries(_))
            && match &self.kind {
                ActualKind::Fixed => true,
                ActualKind::Class { nominal, .. } => self
                    .tuple
                    .is_some_and(|tuple| solver.reaches(nominal, tuple) == Some(false)),
                ActualKind::Protocol | ActualKind::Other => false,
            };
        if !excluded {
            self.outside = false;
        }
    }

    /// Observe literal-covering and protocol rules for a type member before
    /// probing. Returns `true` if `actual` cannot be covered by this member
    /// alone and probing may be skipped (finite literal vs infinite class, or
    /// boolean literal vs `Bool`).
    fn observe_type_before_probe(&mut self, solver: &Solver<'_>, member: Term) -> bool {
        match self.kind {
            ActualKind::Class {
                literals: literals @ (ClassLiterals::Infinite | ClassLiterals::Bool),
                ..
            } => {
                if let Ok(Head::Structural(view)) = solver.widened_head(member)
                    && let Some(literal) = solver.db.literal(view.ty)
                {
                    if literals == ClassLiterals::Infinite {
                        return true;
                    }
                    if matches!(literal, Literal::Bool(_)) {
                        self.outside = false;
                        return true;
                    }
                }
            }
            // Only literals leave a protocol's other implementations out
            ActualKind::Protocol => {
                if !solver.literals_only(member) {
                    self.outside = false;
                }
            }
            ActualKind::Fixed | ActualKind::Class { .. } | ActualKind::Other => {}
        }
        false
    }

    /// Observe a rejected union member: for a non-fixed class, a generic member
    /// whose class `actual` reaches may cover `actual` together with another
    /// reached generic member, unless `actual` upcast to that class is disjoint
    /// from the member at a carried binder.
    fn observe_rejected_type(
        &mut self,
        solver: &Solver<'_>,
        mut member: Term,
    ) -> Result<(), Issue> {
        let ActualKind::Class { nominal: class, .. } = &self.kind else {
            return Ok(());
        };
        for depth in 0.. {
            solver.depth(depth)?;
            match solver.widened_head(member) {
                Ok(Head::Nominal(nominal)) => {
                    if !nominal.arguments.is_empty() {
                        match solver.ancestor(
                            class.clone(),
                            nominal.declaration,
                            &mut FxHashSet::default(),
                            0,
                        ) {
                            Ok(None) => {}
                            Ok(Some(upcast)) => {
                                if !solver.disjoint_carried_args(&upcast, &nominal, 0) {
                                    self.reached += 1;
                                }
                            }
                            Err(_) => self.outside = false,
                        }
                    }
                    return Ok(());
                }
                Ok(Head::Structural(view))
                    if matches!(solver.db.ty(view.ty), Type::Rigid { .. }) =>
                {
                    solver.rigid(view.ty)?;
                    if let Some((bound, _)) = solver.abstract_bound(Abstract::Rigid(view.ty)) {
                        member = bound;
                        continue;
                    }
                    return Ok(());
                }
                Ok(Head::Infer(_)) | Err(Issue::Residual(_)) => {
                    self.outside = false;
                    return Ok(());
                }
                Ok(_) => return Ok(()),
                Err(issue) => return Err(issue),
            }
        }
        unreachable!()
    }

    fn is_outside(&self) -> bool {
        self.outside && self.reached < 2
    }
}
