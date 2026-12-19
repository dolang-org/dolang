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
    rejections: alias::Box<[Rejection]>,
}

impl<'db> Solver<'db> {
    /// Have trials judge `twin` in place of `term`, where `term` is the actual side
    /// of a judgment with alternatives. A `do` block's type whose result is known
    /// has a twin leaving the result to a variable, so that what the block gives
    /// doesn't choose: the choice is then checked with what it gives.
    pub(crate) fn blind(&mut self, term: Term, twin: Term) {
        self.blinded.insert(term, twin);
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
        let fill = match self.relation(obligation) {
            Relation::Subtype { fill, .. } | Relation::Case { fill, .. } => fill,
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => Fill::Arguments,
        };
        Relation::Subtype {
            actual,
            expected,
            fill,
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
        let fill = match self.relation(obligation) {
            Relation::Subtype { fill, .. } | Relation::Case { fill, .. } => fill,
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => Fill::Arguments,
        };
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
        let fill = match self.relation(obligation) {
            Relation::Subtype { fill, .. } | Relation::Case { fill, .. } => fill,
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => Fill::Arguments,
        };
        let judgment = Relation::Case {
            actual,
            expected,
            index,
            fill,
        };
        self.derive_relation(obligation, judgment, Step::Case(index), None);
    }

    /// What trials found of each alternative of a judgment none of whose
    /// alternatives is possible
    pub(crate) fn rejections(&self, obligation: ObligationId) -> alias::Box<[Rejection]> {
        self.alternative_record(obligation, |record| record.rejections.clone())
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
        let none = Issue::Contradiction(Contradiction::NoCase(family));
        self.alternative_record(obligation, |record| {
            (record.none == none).then(|| record.rejections.clone())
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
    /// applications together without fitting any one, and anything beside a
    /// member that is a projection. A class has values outside a member it
    /// doesn't reach or conform to, and one reaching a sole generic member has
    /// none another member collects. `Bool` has only its two literals, so they
    /// may cover it together. A literal's or function's class is fixed,
    /// so its rejections are final, and so are top's, which no member but top
    /// covers.
    pub(super) fn refuted(
        &self,
        actual: Term,
        view: TypeView,
        members: &[UnionMember],
    ) -> Result<Issue, Issue> {
        let residual = Residual::Unsupported("a type that may be inside a union member").into();
        let mut class = None;
        let mut protocol = false;
        let fixed = match self.widened_head(actual) {
            Ok(Head::Structural(view)) => match self.db.ty(view.ty) {
                _ if view.ty == self.db.top() => true,
                Type::Literal(_)
                | Type::Function(_)
                | Type::Quantified { .. }
                | Type::Overloaded { .. } => true,
                _ => return Ok(residual),
            },
            Ok(Head::Nominal(nominal)) => {
                match self.db.declaration(nominal.declaration).source.kind {
                    DeclKind::Class => class = Some(nominal),
                    DeclKind::Protocol => protocol = true,
                    _ => return Ok(residual),
                }
                false
            }
            Ok(_) => return Ok(residual),
            Err(Issue::Residual(_)) => return Ok(residual),
            Err(issue) => return Err(issue),
        };
        let boolean = class.as_ref().is_some_and(|class| {
            self.db
                .intrinsic(Intrinsic::Bool)
                .is_some_and(|backing| *self.db.ty(backing) == Type::Decl(class.declaration))
        });
        let mut reached = 0;
        for member in members {
            let UnionMember::Type(ty) = *member else {
                return Ok(residual);
            };
            if fixed {
                continue;
            }
            if boolean
                && let Ok(Head::Structural(literal)) = self.widened_head(view.child(ty))
                && let Type::Literal(Literal::Bool(_)) = self.db.ty(literal.ty)
            {
                return Ok(residual);
            }
            if protocol {
                if !self.literals_only(view.child(ty)) {
                    return Ok(residual);
                }
                continue;
            }
            // A metatype member is `Type[C]`'s, as the actual's class may
            // reach it, so several of them may cover it together
            match self.widened_head(view.child(ty)) {
                Ok(Head::Nominal(nominal)) if !nominal.arguments.is_empty() => {
                    match class
                        .as_ref()
                        .and_then(|class| self.reaches(class, nominal.declaration))
                    {
                        Some(false) => {}
                        Some(true) => reached += 1,
                        None => return Ok(residual),
                    }
                    if reached > 1 {
                        return Ok(residual);
                    }
                }
                Ok(Head::Infer(_)) | Err(Issue::Residual(_)) => return Ok(residual),
                Ok(_) => {}
                Err(issue) => return Err(issue),
            }
        }
        Ok(Issue::Contradiction(Contradiction::Outside))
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
        let generation = self.generation.get();
        let mut pending: Vec<ObligationId> = self
            .alternative_ids(self.trials_from)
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
                Err(residual) => (Verdict::Failed(residual.into()), Vec::new(), Vec::new()),
            };
            let mut record = self.alternative_record_mut(id);
            record.tried = Some(generation);
            record.possible = possible;
            record.rejections = rejections.into();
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
    fn judge(&self, id: ObligationId) -> Result<(Verdict, Vec<usize>, Vec<Rejection>), Residual> {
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
            if lenient && (!self.lenient || !possible.is_empty()) {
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
                                return Ok((Verdict::Chosen(index), vec![], vec![]));
                            }
                            Ok(Status::Contradicted) => {
                                rejected.push((index, relation));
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
                    let (status, free, fork, outcome) = self.trial(relation, owned, lenient)?;
                    match status {
                        // What's expected of a result alone doesn't reject
                        Status::Contradicted if fork.expected_only(&outcome) => {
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
                            if fork.seeded_only(&outcome) {
                                seeded.push(index);
                            }
                            rejected.push((index, relation));
                        }
                        // Overloads give different results, so another that also takes the
                        // call leaves it ambiguous
                        Status::Proven if free && !owned => {
                            return Ok((Verdict::Chosen(index), vec![], vec![]));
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
            [index] => (Verdict::Chosen(index), vec![], vec![]),
            [] => {
                // What a trial found is only kept to say why no alternative is
                // possible. Its fork is gone by then, so the trial is made
                // again to resolve it.
                rejected.sort_by_key_dyn(&mut |&(index, _)| index);
                let mut rejections = Vec::new();
                for (index, relation) in rejected {
                    let (_, _, mut fork, mut outcome) = self.trial(relation, owned, false)?;
                    // The trial's root is in its judgment's place, as its
                    // contradictions are explained
                    let provenance = self.root_provenance(id);
                    fork.roots[outcome.constraint.index()].provenance = provenance.clone();
                    outcome.provenance = provenance;
                    let root = fork.roots[outcome.constraint.index()].obligation;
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
                (Verdict::Failed(none), vec![], rejections)
            }
            _ => (Verdict::Ambiguous, possible, vec![]),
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

    /// Whether each of an outcome's contradictions derives from what's
    /// expected of a rule's result (see [`Solver::expect`])
    fn expected_only(&self, outcome: &Outcome) -> bool {
        let mut leaves = outcome
            .diagnostics
            .iter()
            .filter(|diagnostic| matches!(diagnostic.issue, Issue::Contradiction(_)))
            .filter_map(|diagnostic| diagnostic.path.last())
            .peekable();
        if leaves.peek().is_none() {
            return false;
        }
        let expected = self.expected();
        !expected.is_empty() && leaves.all(|leaf| expected.contains(leaf))
    }

    /// Whether each of an outcome's contradictions derives from what's
    /// expected of an argument held back (see [`Solver::seed`])
    fn seeded_only(&self, outcome: &Outcome) -> bool {
        let mut leaves = outcome
            .diagnostics
            .iter()
            .filter(|diagnostic| matches!(diagnostic.issue, Issue::Contradiction(_)))
            .filter_map(|diagnostic| diagnostic.path.last())
            .peekable();
        if leaves.peek().is_none() {
            return false;
        }
        let seeded = self.seeded();
        !seeded.is_empty() && leaves.all(|leaf| seeded.contains(leaf))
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
    /// there. If `owned`, the fork settles the variables it creates; if
    /// `lenient`, it relates unions as a lenient solver does (see
    /// [`Solver::lenient`]). A fork that
    /// exhausts the budget exhausts this solver too, since they share it.
    fn trial(
        &self,
        relation: Relation,
        owned: bool,
        lenient: bool,
    ) -> Result<(Status, bool, Solver<'_>, Outcome), Residual> {
        self.spend()?;
        self.gas.count(|counts| counts.trials += 1);
        trace!(self, "trial {}", self.render_relation(relation));
        let mut fork = self.child(Nesting::Trial, self.gas);
        fork.lenient = lenient;
        fork.trials_from = fork.obligation_count();
        // An enclosing trial's variables are its own to settle: one judged here
        // would default them for every judgment beside this one
        fork.owned = owned.then(|| fork.variable_count());
        let generation = fork.generation.get();
        // Alternatives choose through variables, whose recursion is the occurs
        // check's, so a trial starts unguarded
        let obligation = fork.enqueue(relation, fork.root_route());
        let constraint = ConstraintId::new(fork.roots.len());
        fork.roots.push(Root {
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
        let free = fork.generation.get() == generation;
        Ok((status, free, fork, outcome))
    }
}
