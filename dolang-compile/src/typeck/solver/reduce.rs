//! Reduction of one subtype judgment.
//!
//! [`Solver::reduce`] tries its rules in order, each of which may decide the
//! judgment or leave it to the next, and then relates the heads by their forms
//! ([`Solver::structure`]):
//!
//! 1. identity, the dynamic type and bottom;
//! 2. forms that can't be judged: `Unsupported`, and an escaped rigid;
//! 3. a schema rigid or skolem as the schema that only includes it;
//! 4. an inference variable on either side, which takes a bound and waits;
//! 5. a union listing the left side, or expanding its pack;
//! 6. a rigid or skolem on the left, through its bounds;
//! 7. projections, related by their variances;
//! 8. a rigid or skolem on the right, below which is only itself;
//! 9. a stuck projection on the right, through what it lowers to;
//! 10. a union on the right, through one of its members;
//! 11. an overloaded function on the left, as one of its overloads.
//!
//! These principles hold across the rules:
//!
//! - The dynamic type is consistent with everything of its kind, in either
//!   direction and in any position. Consistency isn't transitive, so no rule
//!   chains through it: `Int` and `Str` are each consistent with `Unknown`, and
//!   still unrelated. A union on the left keeps it as an ordinary member, so
//!   every other member must still hold.
//! - Inputs are assumed well formed. Exposure substitutes a generic's arguments
//!   without checking their bounds, which well-formedness checking establishes.
//!   Matching constructors decompose by declared variance.
//! - Nominal judgments walk the inheritance graph left to right and depth
//!   first, carrying substitutions, as runtime member lookup does. The first
//!   declaration that matches decides, even when its arguments then contradict
//!   or stay unresolved, and an earlier incomplete branch isn't skipped to
//!   find a later match. Nothing is inferred speculatively or combined from
//!   several paths.
//! - A function type is below another when its parameters include the other's,
//!   its result is below the other's, and its ambient channels are above the
//!   other's. Channels are implicit arguments, so both are contravariant.
//! - A closed union on the right is proved by a member, each probed in
//!   isolation so that no bound leaks into this solver. A literal, function or
//!   class on the left contradicts it only when every member refutes it (see
//!   [`Solver::closed_member`]). A union still to infer through chooses its
//!   member by trials (see [`super::alternatives`]).

use std::ops::ControlFlow::{self, Break, Continue};

use super::schema::{Atom, Collected, Opacity, Shape, Slot, range};
use super::*;
use crate::typeck::r#type::{Case, Projected};

/// A judgment being reduced, with the heads of its terms
struct Judgment {
    obligation: ObligationId,
    actual: Term,
    expected: Term,
    a: Head,
    b: Head,
}

/// A rule of [`Solver::reduce`]
type Rule<'db> = fn(&Solver<'db>, &Judgment) -> Result<ControlFlow<()>, Issue>;

impl Solver<'_> {
    /// Reduce one relation, recording bounds or child obligations, or return a diagnostic issue.
    /// Success means local reduction succeeded; child obligations may still fail or remain unresolved.
    ///
    /// Each rule in turn may decide the judgment, by succeeding with
    /// [`Break`] or failing, or leave it to the next with [`Continue`]. Past
    /// [`Self::variables`], neither head is an inference variable.
    pub(super) fn reduce(&self, obligation: ObligationId) -> Result<(), Issue> {
        let (actual, expected) = match self.relation(obligation) {
            Relation::Subtype {
                actual, expected, ..
            } => (actual, expected),
            Relation::Call(call) => return self.call(obligation, call),
            Relation::Empty(schema) => return self.empty(obligation, schema),
            // An assignment's hub judges nothing
            Relation::Assigned(_) => return Ok(()),
            Relation::Case {
                actual,
                expected,
                index,
                ..
            } => return self.case(obligation, actual, expected, index),
        };
        // An erased type stands for one it doesn't name, so only an erased type
        // is known to be below it: the join flow keeps of erased types is
        // itself one
        if self.is_star(actual)? && self.is_star(expected)? {
            return Ok(());
        }
        self.record_bounds(obligation, actual, expected)?;
        // What a write must fit is each item its key selects
        if actual != expected
            && let Term::View(view) = self.resolve(expected)?
            && let Some(values) = self.write_selection(view)?
        {
            for (value, step) in values {
                self.derive(obligation, actual, value, step);
            }
            return Ok(());
        }
        // Anything is below top and the dynamic type, even what can't be exposed
        let b = self.head(expected)?;
        if self.is_unknown(&b) {
            self.mark_dynamic(actual)?;
            return Ok(());
        }
        if matches!(&b, Head::Structural(view) if view.ty == self.db.top())
            && self.kind(actual) == Kind::Type
        {
            return Ok(());
        }
        let a = self.head(actual)?;
        if self.is_unknown(&a) {
            self.mark_dynamic(expected)?;
        }
        // What the dynamic schema fits of a schema family isn't known, so neither
        // are the arguments its case would give
        if self.is_unknown(&a)
            && let Head::Nominal(family) = &b
            && !self.db.declaration(family.declaration).cases.is_empty()
        {
            self.dynamic_case(obligation, family.declaration, expected);
            return Ok(());
        }
        let judgment = Judgment {
            obligation,
            actual,
            expected,
            a,
            b,
        };
        let rules: [Rule<'_>; 13] = [
            Self::identical,
            Self::judgeable,
            Self::abstract_schema,
            Self::variables,
            Self::listed,
            Self::pack,
            Self::bounded,
            Self::literal_run,
            Self::projections,
            Self::abstract_right,
            Self::lowered,
            Self::union_right,
            Self::overloaded,
        ];
        for rule in rules {
            if rule(self, &judgment)?.is_break() {
                return Ok(());
            }
        }
        self.structure(judgment)
    }

    /// Record a bound for an inference variable that either side resolves to
    /// What an empty dict's schema must admit, once it's solved: the empty
    /// schema, related to its solution rather than to it, so that it bounds
    /// nothing
    fn empty(&self, obligation: ObligationId, schema: Term) -> Result<(), Issue> {
        let solved = self.resolve(schema)?;
        if let Term::Infer(_) = solved {
            return Err(Residual::Inference.into());
        }
        let empty = self.closed(self.db.intern(Type::Schema(Default::default())));
        self.derive(obligation, empty, solved, Step::Empty);
        Ok(())
    }

    /// Mark each variable inside a structure related to the dynamic type, which
    /// says nothing of it, so that defaulting gives it the dynamic type rather
    /// than its bound (see [`Solver::dynamic`])
    fn mark_dynamic(&self, other: Term) -> Result<(), Issue> {
        if let Term::Infer(_) = self.resolve(other)? {
            return Ok(());
        }
        let mut leaves = FxHashSet::default();
        self.leaves(other, 0, 0, &mut leaves)?;
        for leaf in leaves {
            let Term::Infer(id) = leaf else {
                continue;
            };
            self.state_mut(id).mark(VariableFlags::DYNAMIC);
        }
        Ok(())
    }

    fn record_bounds(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
    ) -> Result<(), Issue> {
        for (mut term, other, lower) in [(actual, expected, false), (expected, actual, true)] {
            for depth in 0.. {
                self.depth(depth)?;
                self.spend()?;
                match term {
                    Term::Infer(id) => {
                        if term != other {
                            self.add_bound(id, other, lower, obligation)?;
                        }
                        break;
                    }
                    Term::Skolem(_) => break,
                    Term::View(view) => {
                        let Type::Bound { reference, kind } = *self.db.ty(view.ty) else {
                            break;
                        };
                        term = self.lookup(view.environment, reference.depth, reference.slot, kind);
                    }
                }
            }
        }
        Ok(())
    }

    /// The dynamic type or schema is consistent with anything of its kind, bottom
    /// is below any type, and anything is below itself
    fn identical(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let holds = match (&j.a, &j.b) {
            (a, _) if self.is_unknown(a) => true,
            (Head::Structural(a), _)
                if a.ty == self.db.bottom() && self.kind(j.expected) == Kind::Type =>
            {
                true
            }
            (Head::Structural(a), Head::Structural(b)) => {
                self.same(Term::View(*a), Term::View(*b))?
            }
            (Head::Skolem(a), Head::Skolem(b)) => a == b,
            _ => false,
        };
        Ok(if holds { Break(()) } else { Continue(()) })
    }

    /// Past identity, a type the database can't represent can't be judged, and
    /// a rigid of a declaration not being checked has escaped
    fn judgeable(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        for head in [&j.a, &j.b] {
            if let Head::Structural(view) = head
                && let Type::Unsupported { .. } = self.db.ty(view.ty)
            {
                return Err(UNREPRESENTED.into());
            }
        }
        for head in [&j.a, &j.b] {
            if let Head::Structural(view) = head {
                self.rigid(view.ty)?;
            }
        }
        Ok(Continue(()))
    }

    /// A schema-kind rigid or skolem related to a schema relates as the schema
    /// that only includes it, so that `{...X}` is `X` in one place:
    /// [`Self::schemas`] pairs it with itself on the other side, relates it to
    /// a sole opaque there, or relates it through its bound (see
    /// [`Self::by_bounds`]). One without a bound has no lanes to flatten into,
    /// and a rest-shaped schema relates each inclusion to itself whole, so
    /// both are left to the rules that follow.
    fn abstract_schema(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        if self.kind(j.actual) != Kind::Schema {
            return Ok(Continue(()));
        }
        let bounded = |head: &Head| -> Result<bool, Issue> {
            let of = match head {
                Head::Skolem(id) => Abstract::Skolem(*id),
                Head::Structural(view) if self.rigid(view.ty)?.is_some() => {
                    Abstract::Rigid(view.ty)
                }
                _ => return Ok(false),
            };
            Ok(self.abstract_bound(of).is_some())
        };
        let schema = |head: &Head| match head {
            Head::Structural(view) => match self.db.ty(view.ty) {
                Type::Schema(items) => Some((*view, items)),
                _ => None,
            },
            _ => None,
        };
        if bounded(&j.a)?
            && let Some((bv, ys)) = schema(&j.b)
            && !self.rest_shaped_schema(ys)
        {
            let Term::View(av) = self.included(j.actual) else {
                unreachable!("a schema term is a view")
            };
            let Type::Schema(xs) = self.db.ty(av.ty) else {
                unreachable!("an inclusion is a schema")
            };
            self.schemas(av, xs, bv, ys, j.expected, j.obligation)?;
            return Ok(Break(()));
        }
        if bounded(&j.b)?
            && let Some((av, xs)) = schema(&j.a)
        {
            let Term::View(bv) = self.included(j.expected) else {
                unreachable!("a schema term is a view")
            };
            let Type::Schema(ys) = self.db.ty(bv.ty) else {
                unreachable!("an inclusion is a schema")
            };
            self.schemas(av, xs, bv, ys, j.expected, j.obligation)?;
            return Ok(Break(()));
        }
        Ok(Continue(()))
    }

    /// An inference variable on either side takes the other as a bound, and the
    /// judgment waits on its solution
    fn variables(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        match (&j.a, &j.b) {
            (Head::Infer(a), Head::Infer(b)) if a == b => return Ok(Break(())),
            (&Head::Infer(a), &Head::Infer(b)) => {
                self.add_bound(a, Term::Infer(b), false, j.obligation)?;
                self.add_bound(b, Term::Infer(a), true, j.obligation)?;
            }
            (&Head::Infer(id), _) => self.add_bound(id, j.expected, false, j.obligation)?,
            (_, &Head::Infer(id)) => {
                self.occupy(id, j.actual, j.obligation);
                self.add_bound(id, j.actual, true, j.obligation)?;
            }
            _ => return Ok(Continue(())),
        }
        Err(Residual::Inference.into())
    }

    /// What's below a schema variable occupies only its lanes, which a bound
    /// alone wouldn't check: a variable's lower bounds reach another
    /// variable's by propagation, so only what isn't one is checked
    fn occupy(&self, id: InferVarId, actual: Term, obligation: ObligationId) {
        let variable = self.variable(id);
        if variable.kind != Kind::Schema {
            return;
        }
        let top = self.db.top();
        let element = match variable.lanes {
            Rest::All => return,
            Rest::Positional => Element::Positional(top),
            Rest::Keyed => Element::Keyed {
                key: top,
                value: top,
            },
        };
        let lanes = self.db.intern(Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Repeated,
                element,
            }]
            .into(),
        ));
        self.derive(obligation, actual, self.closed(lanes), Step::Lanes);
    }

    /// Anything is below a union that lists it
    fn listed(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        if let Head::Structural(view) = &j.b
            && let Type::Union(members) = self.db.ty(view.ty)
        {
            for member in members.iter() {
                if let UnionMember::Type(ty) = *member
                    && self.same(j.actual, view.child(ty))?
                {
                    return Ok(Break(()));
                }
            }
        }
        Ok(Continue(()))
    }

    /// The members of a union that's a run: two or more literals of one class
    /// that has infinitely many, as written. Anything that isn't a literal
    /// takes every literal of a class or none, so a run is related as one.
    fn run(&self, view: TypeView) -> Option<Vec<TypeId>> {
        let Type::Union(members) = self.db.ty(view.ty) else {
            return None;
        };
        if members.len() < 2 {
            return None;
        }
        let mut class = None;
        members
            .iter()
            .map(|member| {
                let UnionMember::Type(ty) = *member else {
                    return None;
                };
                let Type::Literal(literal) = self.db.ty(ty) else {
                    return None;
                };
                let intrinsic = literal.intrinsic();
                let infinite =
                    matches!(intrinsic, Intrinsic::Int | Intrinsic::Str | Intrinsic::Sym);
                (infinite && *class.get_or_insert(intrinsic) == intrinsic).then_some(ty)
            })
            .collect()
    }

    /// Collect the literals a type is, through aliases, solved variables and
    /// nested unions. Whether it's only literals.
    fn gather_literals(&self, term: Term, found: &mut FxHashSet<TypeId>) -> Result<bool, Issue> {
        let Head::Structural(view) = self.head(term)? else {
            return Ok(false);
        };
        match self.db.ty(view.ty) {
            Type::Literal(_) => {
                found.insert(view.ty);
                Ok(true)
            }
            Type::Union(members) => {
                let mut only = true;
                for member in members.iter() {
                    only &= match *member {
                        UnionMember::Type(ty) => self.gather_literals(view.child(ty), found)?,
                        _ => false,
                    };
                }
                Ok(only)
            }
            _ => Ok(false),
        }
    }

    /// A run on the left (see [`Self::run`]) is related whole, so that the
    /// work is in proportion to its literals and not to their pairs with what
    /// it's related to.
    ///
    /// It's below a class or protocol if one of its literals is. Of a union,
    /// the literals the union lists are below it, and the rest are below one
    /// member that's a class, a protocol or an unsolved variable. One of them
    /// shows which closed member that is; otherwise trials choose, giving a
    /// variable one bound rather than one for each literal.
    /// Only variables could take some of the rest each, by their bounds, which
    /// isn't found: where trials reject every member and two or more are
    /// variables, the judgment is residual. Any other member leaves the
    /// literals to be related one by one (see [`Self::projections`]).
    fn literal_run(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let Head::Structural(view) = &j.a else {
            return Ok(Continue(()));
        };
        let Some(run) = self.run(*view) else {
            return Ok(Continue(()));
        };
        let expected = match &j.b {
            Head::Nominal(_) => {
                self.derive(
                    j.obligation,
                    view.child(run[0]),
                    j.expected,
                    Step::UnionMember(0),
                );
                return Ok(Break(()));
            }
            Head::Structural(expected) => *expected,
            _ => return Ok(Continue(())),
        };
        let Type::Union(members) = self.db.ty(expected.ty) else {
            return Ok(Continue(()));
        };
        // A judgment with alternatives keeps them, whatever its variables have
        // been solved to since
        if self.has_alternatives(j.obligation) {
            let none = Issue::Contradiction(Contradiction::Outside);
            self.choose(j.obligation, j.actual, Vec::new(), Step::UnionMember, none)?;
            return Ok(Break(()));
        }
        let mut listed = FxHashSet::default();
        let mut others = Vec::new();
        let mut variables = 0;
        for member in members.iter() {
            let UnionMember::Type(ty) = *member else {
                return Ok(Continue(()));
            };
            let term = expected.child(ty);
            if self.gather_literals(term, &mut listed)? {
                continue;
            }
            match self.head(term)? {
                Head::Infer(_) => variables += 1,
                Head::Nominal(_) => {}
                _ => return Ok(Continue(())),
            }
            others.push(term);
        }
        let rest: Vec<TypeId> = run
            .iter()
            .copied()
            .filter(|ty| !listed.contains(ty))
            .collect();
        let Some(&first) = rest.first() else {
            return Ok(Break(()));
        };
        // Closed members take every literal left or none, which one of them
        // shows. Where none does, that one says so of the whole union.
        let closed: Option<Vec<TypeId>> =
            others.iter().map(|&term| self.reify(term).ok()).collect();
        if let Some(closed) = closed {
            let literal = self.reify(view.child(first))?;
            let mut rejected = true;
            for member in closed {
                match self.probe(literal, member)? {
                    Status::Proven => return Ok(Break(())),
                    Status::Contradicted => {}
                    Status::Unresolved => rejected = false,
                }
            }
            if rejected {
                let index = run
                    .iter()
                    .position(|&ty| ty == first)
                    .expect("one of the run");
                let step = Step::UnionMember(index);
                self.derive(j.obligation, view.child(first), j.expected, step);
                return Ok(Break(()));
            }
        }
        let actual = match rest[..] {
            [literal] => view.child(literal),
            _ if rest.len() == run.len() => j.actual,
            _ => {
                let rest = rest.into_iter().map(UnionMember::Type).collect();
                view.child(self.db.intern(Type::Union(rest)))
            }
        };
        if let [other] = others[..] {
            self.derive(j.obligation, actual, other, Step::UnionMember(0));
            return Ok(Break(()));
        }
        let none = match variables {
            0 | 1 => Issue::Contradiction(Contradiction::Outside),
            _ => {
                Residual::Unsupported("literals that different members of a union may take").into()
            }
        };
        self.choose(j.obligation, actual, others, Step::UnionMember, none)?;
        Ok(Break(()))
    }

    /// A positional pack's items are each below a union that expands it
    fn pack(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let binding = match &j.a {
            Head::Skolem(id) => Some(self.skolem(*id).binding),
            Head::Structural(view) => self.rigid(view.ty)?.map(|binder| binder.binding),
            _ => None,
        };
        if binding == Some(Binding::Rest(Rest::Positional)) && self.expands_into(j.actual, &j.b)? {
            return Ok(Break(()));
        }
        Ok(Continue(()))
    }

    /// A rigid or skolem is below whatever its bound is below. One with a
    /// declared bound and bounds its item projections imply is below whatever
    /// one of them is below. Without a bound, a skolem is below only a union
    /// with a member that admits anything, since it can't be a member's
    /// alternative; a rigid is left to such a union's members.
    fn bounded(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let of = match &j.a {
            Head::Structural(view) if self.rigid(view.ty)?.is_some() => Abstract::Rigid(view.ty),
            Head::Skolem(id) => Abstract::Skolem(*id),
            _ => return Ok(Continue(())),
        };
        self.by_bounds(of, &j.b, j.expected, j.obligation)
    }

    /// Relate a rigid or skolem to `expected`, whose head is `b`, through its
    /// bounds, as [`Self::bounded`] describes. [`Continue`] leaves a rigid
    /// without a bound to a union's members.
    pub(super) fn by_bounds(
        &self,
        of: Abstract,
        b: &Head,
        expected: Term,
        obligation: ObligationId,
    ) -> Result<ControlFlow<()>, Issue> {
        let mut bounds = self.abstract_bounds(of);
        if bounds.len() > 1 {
            return self.below_any_bound(&bounds, expected).map(Break);
        }
        if let Some((mut bound, step)) = bounds.pop() {
            // A bound that maps over its own binder may ask the same of the
            // binder again. What stands for the binder there is above the
            // bound and doesn't, so it is asked first.
            if let Some(standin) = self.standin_bound(of)
                && let (Ok(actual), Ok(expected)) = (self.reify(standin), self.reify(expected))
                && self.probe(actual, expected)? == Status::Proven
            {
                bound = standin;
            }
            self.derive(obligation, bound, expected, step);
            return Ok(Break(()));
        }
        match of {
            Abstract::Skolem(_) => self.unbounded_skolem(b).map(Break),
            _ if matches!(b, Head::Structural(view)
                if matches!(self.db.ty(view.ty), Type::Union(_))) =>
            {
                Ok(Continue(()))
            }
            _ => Err(Issue::Contradiction(Contradiction::Rigid)),
        }
    }

    /// Whether one of a rigid's or skolem's several bounds is below a type. Each
    /// is probed, since which one is isn't known.
    fn below_any_bound(&self, bounds: &[(Term, Step)], expected: Term) -> Result<(), Issue> {
        let expected = self.reify(expected)?;
        let mut unresolved = false;
        for &(bound, _) in bounds {
            match self.probe(self.reify(bound)?, expected)? {
                Status::Proven => return Ok(()),
                Status::Contradicted => {}
                Status::Unresolved => unresolved = true,
            }
        }
        match unresolved {
            true => Err(Residual::Unsupported("a skolem with several bounds").into()),
            false => Err(Issue::Contradiction(Contradiction::Rigid)),
        }
    }

    /// A union of projections on the left. A projection is of a rigid's schema,
    /// or can't be evaluated. The former is below the same projection of the
    /// rigid's bound. A read of a rigid's member schema is below the same read
    /// of its bound's (see [`Self::widened_fields`]). An `IndexItem` is below
    /// its schema's values (see [`Self::among_values`]). An item projection is
    /// also below one whose key selects as much and whose schema is wider, or
    /// for `AssignItem`, one of the same
    /// schema whose key selects as little. An `IndexItem` with a rigid in its
    /// key is below the one with that key widened toward its bound (see
    /// [`Self::widened_key`]), after its schema is widened; `AssignItem` is
    /// antitone in its key, so its key isn't widened.
    ///
    /// A lenient judgment (see [`Route::lenient`]) whose expected side is
    /// closed needs only the members that may fit it: the others are dropped,
    /// unless none may fit, when each is judged to say why (see
    /// [`Self::may_fit`]). A bound propagated through a variable is lenient
    /// only if both are, so a union a binder's bound must take fits it wholly.
    fn projections(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let Head::Structural(view) = &j.a else {
            return Ok(Continue(()));
        };
        let Type::Union(members) = self.db.ty(view.ty) else {
            return Ok(Continue(()));
        };
        self.conflicting(members)?;
        let mut dropped = vec![false; members.len()];
        if self.lenient_at(j.obligation)
            && let Ok(expected) = self.reify(j.expected)
        {
            let mut fits = false;
            for (index, &member) in members.iter().enumerate() {
                if let UnionMember::Type(ty) = member {
                    let fit = self.may_fit(view.child(ty), expected)?;
                    dropped[index] = !fit;
                    fits |= fit;
                }
            }
            if !fits {
                dropped.fill(false);
            }
        }
        // Literals of one class beside other members are related as a run
        // (see [`Self::literal_run`]), which a union of only them already is
        let mut runs: [Vec<usize>; 3] = Default::default();
        for (index, &member) in members.iter().enumerate() {
            if let UnionMember::Type(ty) = member
                && !dropped[index]
                && let Type::Literal(literal) = self.db.ty(ty)
            {
                match literal.intrinsic() {
                    Intrinsic::Int => runs[0].push(index),
                    Intrinsic::Str => runs[1].push(index),
                    Intrinsic::Sym => runs[2].push(index),
                    _ => {}
                }
            }
        }
        let mut derived = Vec::new();
        for run in runs {
            if run.len() < 2 || run.len() == members.len() {
                continue;
            }
            let step = Step::UnionMember(run[0]);
            let literals = run.iter().map(|&index| members[index]).collect();
            for index in run {
                dropped[index] = true;
            }
            derived.push((view.child(self.db.intern(Type::Union(literals))), step));
        }
        for (index, &member) in members.iter().enumerate() {
            let (term, step) = match member {
                _ if dropped[index] => continue,
                UnionMember::Type(ty) => (view.child(ty), Step::UnionMember(index)),
                _ if self.shares(*view, member, &j.b)? => continue,
                _ if self.congruent(*view, member, &j.b)? => continue,
                _ if self.among_values(*view, member, &j.b)? => continue,
                _ => self
                    .actual_member(*view, member, index)?
                    .ok_or(Residual::Unsupported("an unevaluated projection"))?,
            };
            derived.push((term, step));
        }
        for (term, step) in derived {
            self.derive(j.obligation, term, j.expected, step);
        }
        Ok(Break(()))
    }

    /// Whether a union's member may fit `expected` (see [`Self::projections`]):
    /// a union of types may if one of its members does, and anything else
    /// unless a probe contradicts it. A member that isn't closed may.
    fn may_fit(&self, term: Term, expected: TypeId) -> Result<bool, Issue> {
        self.spend()?;
        if let Head::Structural(view) = self.head(term)?
            && let Type::Union(members) = self.db.ty(view.ty)
            && let Some(types) = members
                .iter()
                .map(|&member| match member {
                    UnionMember::Type(ty) => Some(ty),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        {
            for ty in types {
                if self.may_fit(view.child(ty), expected)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let Ok(actual) = self.reify(term) else {
            return Ok(true);
        };
        Ok(self.probe(actual, expected)? != Status::Contradicted)
    }

    /// Only itself, bottom and the dynamic type are below a rigid or skolem
    fn abstract_right(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let rigid = match &j.b {
            Head::Structural(view) => self.rigid(view.ty)?.is_some(),
            Head::Skolem(_) => true,
            _ => false,
        };
        match rigid {
            true => Err(Issue::Contradiction(Contradiction::Rigid)),
            false => Ok(Continue(())),
        }
    }

    /// A union of projections on the right that's stuck is above what it
    /// lowers to (see [`Self::evaluate`]). What every instance
    /// of its rigids shares is derived; what's only sufficient is probed, and
    /// otherwise left to the rules after.
    fn lowered(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let Head::Structural(view) = &j.b else {
            return Ok(Continue(()));
        };
        if !matches!(self.db.ty(view.ty), Type::Union(_)) || !self.projective(view.ty) {
            return Ok(Continue(()));
        }
        match self.evaluate(*view, Approximation::Lower)? {
            Evaluation::Lower(term, step) => {
                self.derive(j.obligation, j.actual, term, step);
                Ok(Break(()))
            }
            Evaluation::Sufficient(known) => {
                let (Ok(actual), Ok(known)) = (self.reify(j.actual), self.reify(known)) else {
                    return Ok(Continue(()));
                };
                match self.probe(actual, known)? {
                    Status::Proven => Ok(Break(())),
                    _ => Ok(Continue(())),
                }
            }
            Evaluation::Exact(_) | Evaluation::Upper(..) | Evaluation::Stuck { .. } => {
                Ok(Continue(()))
            }
        }
    }

    /// Something below a union is below one of its members. With a member to
    /// infer through, trials choose one; otherwise each is probed.
    fn union_right(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        let Head::Structural(view) = &j.b else {
            return Ok(Continue(()));
        };
        let Type::Union(members) = self.db.ty(view.ty) else {
            return Ok(Continue(()));
        };
        self.conflicting(members)?;
        let alternatives: Vec<Term> = members
            .iter()
            .map(|&member| match member {
                UnionMember::Type(ty) => view.child(ty),
                _ => view.child(self.db.intern(Type::Union(vec![member].into()))),
            })
            .collect();
        // A judgment that once had a member to infer through stays with
        // trials, which judge a `do` block without its result
        let tried = self.has_alternatives(j.obligation);
        // An overloaded function's members are chosen among, as a call's are
        let overloaded = matches!(&j.a, Head::Structural(view)
            if matches!(self.db.ty(view.ty), Type::Overloaded { .. }));
        // A projection is probed as what it evaluates to, its head, so that
        // it's classified as that
        let probed = match (self.resolve(j.actual)?, &j.a) {
            (Term::View(actual), Head::Structural(head)) if self.projective(actual.ty) => {
                Term::View(*head)
            }
            _ => j.actual,
        };
        let closed = self.reify(probed).ok().filter(|_| {
            !tried && !overloaded && alternatives.iter().all(|&term| self.reify(term).is_ok())
        });
        match closed {
            Some(actual) => self.closed_member(j.obligation, actual, *view, members)?,
            None => {
                let refuted = self.refuted(j.actual, *view, members)?;
                let step = Step::UnionMember;
                self.choose(j.obligation, j.actual, alternatives, step, refuted)?;
            }
        }
        Ok(Break(()))
    }

    /// An overloaded function on the left of a function type is one of its
    /// overloads, chosen by trials against what the function type's parameters
    /// alone say (see [`Solver::selection`]); none fitting contradicts it. A
    /// lone overload is chosen without a trial. Anywhere else it's a `Func`, as
    /// any function is: its implementation's signature isn't its type. What's
    /// below it is below each of its overloads.
    fn overloaded(&self, j: &Judgment) -> Result<ControlFlow<()>, Issue> {
        if let Head::Structural(view) = &j.b
            && let Type::Overloaded { overloads, .. } = self.db.ty(view.ty)
        {
            for (index, &ty) in overloads.iter().enumerate() {
                self.derive(
                    j.obligation,
                    j.actual,
                    view.child(ty),
                    Step::Overload(index),
                );
            }
            return Ok(Break(()));
        }
        let Head::Structural(view) = &j.a else {
            return Ok(Continue(()));
        };
        let Type::Overloaded { overloads, .. } = self.db.ty(view.ty) else {
            return Ok(Continue(()));
        };
        let function = match &j.b {
            Head::Structural(function) if self.callee(function.ty) => *function,
            _ => {
                let backing = self
                    .db
                    .intrinsic(Intrinsic::Func)
                    .ok_or(Residual::MissingIntrinsic(Intrinsic::Func))?;
                let step = Step::IntrinsicBacking(Intrinsic::Func);
                self.derive(j.obligation, self.closed(backing), j.expected, step);
                return Ok(Break(()));
            }
        };
        if let Type::Quantified { binders, body } = self.db.ty(function.ty) {
            self.skolemization(function, binders, *body, j.actual, j.obligation)?;
            return Ok(Break(()));
        }
        // A lone overload is always chosen, so what doesn't fit it is diagnosed
        // as for any function
        if let &[overload] = &overloads[..] {
            self.derive(
                j.obligation,
                view.child(overload),
                j.expected,
                Step::Overload(0),
            );
            return Ok(Break(()));
        }
        let terms = overloads.iter().map(|&ty| view.child(ty)).collect();
        let selection = self.selection(function)?;
        let none = Issue::Contradiction(Contradiction::NoOverload);
        self.choose_selected(
            j.obligation,
            terms,
            j.expected,
            selection,
            Step::Overload,
            none,
        )?;
        Ok(Break(()))
    }

    /// What an overloaded function's overloads are tried against in place of
    /// `function`, a function type: it with its result `Value` and with channels
    /// that fit any, since only what's passed chooses. A channel the chosen
    /// overload needs is then found of it alone.
    pub(super) fn selection(&self, function: TypeView) -> Result<Term, Issue> {
        let Type::Function(function_type) = self.db.ty(function.ty) else {
            unreachable!("a function type")
        };
        let ty = self.db.intern(Type::Function(Function {
            params: function_type.params,
            result: self.db.top(),
            input: Some(self.db.bottom()),
            output: Some(self.db.bottom()),
        }));
        Ok(self.view(ty, function.environment))
    }

    /// Whether a closed type is below a member of a closed union, as premises
    /// of `obligation`. Testing closed alternatives must never add bounds to
    /// this solver.
    ///
    /// A literal, class or top is outside a union if every member excludes it,
    /// and so is a rigid without a bound, which may be top.
    /// For a class with infinitely many literals, a finite set of literals
    /// cannot cover it either, nor a protocol, which any class may implement.
    /// `Bool`'s two literals may cover it together.
    /// A class reaching several generic members may be
    /// covered by them together, though not a class object, which is one value,
    /// and not `Type[C]` where its value `Meta[C]` is outside. A protocol a class doesn't conform to excludes
    /// it as a class it doesn't reach does: the class's own instances lack one
    /// of its members or classes. Protocols may be covered by several
    /// implementations, so unrelated alternatives are not enough to refute
    /// their inclusion. A projection that isn't evaluated may hold anything,
    /// except a schema's entries, which are tuples; one that is evaluated
    /// arrives as what it evaluates to (see [`Self::union_right`]).
    fn closed_member(
        &self,
        obligation: ObligationId,
        actual: TypeId,
        view: TypeView,
        members: &[UnionMember],
    ) -> Result<(), Issue> {
        // Literals of these never cover the class
        let infinite = [Intrinsic::Int, Intrinsic::Str, Intrinsic::Sym]
            .into_iter()
            .any(|intrinsic| self.db.intrinsic(intrinsic) == Some(actual));
        let boolean = self.db.intrinsic(Intrinsic::Bool) == Some(actual);
        // An alias of a function is one
        let head = self.widened_head(self.closed(actual));
        let function = matches!(&head, Ok(Head::Structural(view))
            if matches!(self.db.ty(view.ty), Type::Function(_) | Type::Quantified { .. }));
        let protocol = matches!(&head, Ok(Head::Nominal(nominal))
            if self.db.declaration(nominal.declaration).source.kind == DeclKind::Protocol);
        // No members but top and the dynamic type cover top, nor a rigid
        // without a bound, which may be top
        let top = actual == self.db.top()
            || (self.rigid(actual)?.is_some()
                && self.abstract_bounds(Abstract::Rigid(actual)).is_empty());
        let mut outside = function || top || protocol || self.class_like(actual)?;
        // A literal's, function's, top's or class object's rejections are final:
        // a class object is one value
        let fixed = function
            || top
            || self.db.literal(actual).is_some()
            || self.db.meta_of(actual).is_some();
        let class = match fixed {
            true => None,
            false => self.start(actual).ok().flatten(),
        };
        let mut reached = 0;
        let mut cycle = false;
        let tuple = self.db.intrinsic_decl(Intrinsic::Tuple);
        for member in members.iter() {
            let UnionMember::Type(ty) = *member else {
                // A schema's entries are tuples whatever its items are, so
                // one that isn't evaluated still excludes a literal, a
                // function, top, and a class that doesn't reach `Tuple`
                let tuples = matches!(member, UnionMember::Entries(_)) && !protocol;
                let excluded = tuples
                    && (fixed
                        || tuple.is_some_and(|tuple| {
                            let reaches = class.as_ref();
                            reaches.and_then(|class| self.reaches(class, tuple)) == Some(false)
                        }));
                if !excluded {
                    outside = false;
                }
                continue;
            };
            let Ok(expected) = self.reify(view.child(ty)) else {
                outside = false;
                continue;
            };
            if infinite && self.db.literal(expected).is_some() {
                continue;
            }
            if boolean && matches!(self.db.literal(expected), Some(Literal::Bool(_))) {
                outside = false;
                continue;
            }
            // Only literals leave a protocol's other implementations out
            if protocol && !self.literals_only(view.child(ty)) {
                outside = false;
            }
            let (status, recursive) = self.probe_cycle(actual, expected, Some(obligation))?;
            cycle |= recursive;
            match status {
                Status::Proven => return Ok(()),
                // A generic member whose class the actual class doesn't
                // reach rejects it, as a non-generic member does: its own
                // instances, or a subclass inheriting only it, are outside.
                // Where it does reach, the actual class's values may fit
                // several applications together without fitting any one, so
                // its rejection is final only at the sole member it reaches.
                Status::Contradicted => {
                    if !fixed
                        && let Some(member) = self.start(expected)?
                        && !member.arguments.is_empty()
                    {
                        match class
                            .as_ref()
                            .and_then(|class| self.reaches(class, member.declaration))
                        {
                            Some(false) => {}
                            Some(true) => reached += 1,
                            None => outside = false,
                        }
                    }
                }
                Status::Unresolved => outside = false,
            }
        }
        if !(outside && reached < 2) && !cycle {
            // `Type[C]` holds `C`'s own object, `Meta[C]`, so it's outside where
            // that is
            if let Some(witness) = self.own_object(actual)
                && let Err(Issue::Contradiction(_)) =
                    self.closed_member(obligation, witness, view, members)
            {
                return Err(Issue::Contradiction(Contradiction::Outside));
            }
        }
        Err(match (outside && reached < 2, cycle) {
            (true, _) => Issue::Contradiction(Contradiction::Outside),
            (false, true) => Residual::Cycle.into(),
            (false, false) => {
                Residual::Unsupported("a type that may be inside a union member").into()
            }
        })
    }

    /// The object of the class a closed `Type[C[A]]` is of, `Meta[C[A]]`, one of
    /// its values: every class has its own object. `None` for anything else.
    fn own_object(&self, ty: TypeId) -> Option<TypeId> {
        let Type::Apply { base, args, .. } = self.db.ty(ty) else {
            return None;
        };
        if Some(*base) != self.db.intrinsic(Intrinsic::Type) {
            return None;
        }
        let [Argument::Positional(instance)] = **args else {
            return None;
        };
        let (class, args) = match self.db.ty(instance) {
            &Type::Decl(class) => (class, Vec::new()),
            Type::Apply { base, args, .. } => match *self.db.ty(*base) {
                Type::Decl(class) => (class, args.to_vec()),
                _ => return None,
            },
            _ => return None,
        };
        (self.db.declaration(class).source.kind == DeclKind::Class)
            .then(|| self.db.meta(class, args))
    }

    /// Whether a type is a literal or a union of them, through aliases and
    /// however nested
    pub(super) fn literals_only(&self, term: Term) -> bool {
        let Ok(Head::Structural(view)) = self.widened_head(term) else {
            return false;
        };
        match self.db.ty(view.ty) {
            Type::Literal(_) => true,
            Type::Union(members) => members.iter().all(|member| match *member {
                UnionMember::Type(ty) => self.literals_only(view.child(ty)),
                _ => false,
            }),
            _ => false,
        }
    }

    /// Relate the heads by their forms
    fn structure(&self, j: Judgment) -> Result<(), Issue> {
        let Judgment {
            obligation,
            actual,
            expected,
            a,
            b,
        } = j;
        // Top has values outside anything else: top itself and the dynamic type
        // are proven before the rules, and variables, unions and rigids are theirs.
        // A protocol top could conform to by members is trivial, so it's nominal,
        // and every other has a member or a class top lacks.
        if matches!(&a, Head::Structural(view) if view.ty == self.db.top()) {
            return Err(Issue::Contradiction(Contradiction::Outside));
        }
        // What an erased argument stands for isn't known (#993)
        if [&a, &b]
            .into_iter()
            .any(|head| matches!(head, Head::Structural(view) if self.db.is_star(view.ty)))
        {
            return Err(Residual::Unsupported("an erased argument").into());
        }
        match (a, b) {
            (Head::Meta(a), Head::Meta(b)) | (Head::Impl(a), Head::Impl(b)) => {
                self.metatypes(a, b, obligation)
            }
            // A metatype or implementation fits `Meta[X]` or `Impl[X]` written of
            // what isn't yet a class, such as a variable, when its class's
            // instance is exactly `X`
            (Head::Meta(a), Head::Nominal(b))
                if self.written_metatype(b.declaration) == Some(true) =>
            {
                self.written_argument(self.instance_of(&a), b, false, obligation)
            }
            (Head::Impl(a), Head::Nominal(b))
                if self.written_metatype(b.declaration) == Some(false) =>
            {
                self.written_argument(self.instance_of(&a), b, false, obligation)
            }
            (Head::Nominal(a), Head::Meta(b))
                if self.written_metatype(a.declaration) == Some(true) =>
            {
                self.written_argument(self.instance_of(&b), a, true, obligation)
            }
            (Head::Nominal(a), Head::Impl(b))
                if self.written_metatype(a.declaration) == Some(false) =>
            {
                self.written_argument(self.instance_of(&b), a, true, obligation)
            }
            // `Meta[X]` of a rigid reaches `Type[X]`, as a metatype does
            (Head::Nominal(a), Head::Nominal(b))
                if self.written_metatype(a.declaration) == Some(true)
                    && a.declaration == b.declaration =>
            {
                self.nominal(a, b, obligation)
            }
            (Head::Nominal(a), _) if self.written_metatype(a.declaration) == Some(true) => {
                let widened = self.written_meta_reach(&a)?;
                self.derive(obligation, widened, expected, Step::Metatype);
                Ok(())
            }
            (_, Head::Nominal(b)) if self.written_metatype(b.declaration) == Some(true) => {
                Err(Issue::Contradiction(Contradiction::Outside))
            }
            // Only `impl` of a class's object is its implementation
            (_, Head::Impl(_)) => Err(Issue::Contradiction(Contradiction::Outside)),
            (Head::Impl(_), _) => {
                let widened = self.implementation_reach()?;
                self.derive(obligation, widened, expected, Step::Metatype);
                Ok(())
            }
            (Head::Structural(view), Head::Meta(_)) => {
                self.structural_below_class(view, expected, obligation)
            }
            // Only a class's own metatype is exactly its object
            (_, Head::Meta(_)) => Err(Issue::Contradiction(Contradiction::Outside)),
            // Only the exact object constructs, so it's called as its own. A
            // generic class's is instantiated, as a call instantiates it.
            (Head::Meta(a), Head::Structural(view))
                if self.db.literal(view.ty).is_none() && self.callee(view.ty) =>
            {
                if let Some(object) = self.erased_object(&a)? {
                    self.derive(obligation, object, expected, Step::Instantiation);
                    return Ok(());
                }
                self.callable(Head::Meta(a), actual, view, expected, obligation)
            }
            // A class object conforms to a protocol `Type` doesn't reach by the
            // members it's accessed with, which `Type[C]` would lose its static
            // ones from
            (Head::Meta(a), Head::Nominal(b)) if self.object_protocol(&a, &b)? => {
                let closed = self.reify(actual)?;
                self.structural_conformance(obligation, closed, expected, true)
            }
            (Head::Meta(a), _) => {
                let widened = self.metatype_reach(&a)?;
                self.derive(obligation, widened, expected, Step::Metatype);
                Ok(())
            }
            (Head::Nominal(a), Head::Nominal(b)) => self.nominal(a, b, obligation),
            // A schema fits a family by fitting one of its cases, which trials
            // choose
            (Head::Structural(view), Head::Nominal(family))
                if self.kind(actual) == Kind::Schema
                    && !self.db.declaration(family.declaration).cases.is_empty() =>
            {
                let Type::Schema(items) = self.db.ty(view.ty) else {
                    return Err(Residual::Unsupported("this schema below a schema family").into());
                };
                if self.inductive(family.declaration)
                    && self
                        .fold(obligation, actual, expected, view, items, &family)?
                        .is_break()
                {
                    return Ok(());
                }
                match self.choose_case(obligation, actual, expected, family.declaration) {
                    // A schema with dynamic parts may fit several cases, and which
                    // one isn't known
                    Err(Issue::Residual(Residual::Ambiguous))
                        if self
                            .reify(actual)
                            .is_ok_and(|actual| self.db.contains_unknown(actual)) =>
                    {
                        self.dynamic_case(obligation, family.declaration, expected);
                        Ok(())
                    }
                    chosen => chosen,
                }
            }
            // A family is below a schema that each of its cases' schemas is below,
            // whatever the case's binders are
            (Head::Nominal(family), Head::Structural(view))
                if matches!(self.db.ty(view.ty), Type::Schema(_))
                    && !self.db.declaration(family.declaration).cases.is_empty() =>
            {
                let cases = &self.db.declaration(family.declaration).cases;
                let inductive = self.inductive(family.declaration);
                for (index, case) in cases.iter().enumerate() {
                    let body = match inductive {
                        true => self.own_items(family.declaration, case, view)?,
                        false => case.body,
                    };
                    let body = self.closed(body);
                    self.derive(obligation, body, expected, Step::CaseBody(index));
                }
                Ok(())
            }
            (Head::Nominal(nominal), Head::Structural(view)) => {
                if let Some(literal) = self.db.literal(view.ty) {
                    self.class_below_literal(nominal, actual, literal)
                } else if self.callee(view.ty) {
                    self.callable(Head::Nominal(nominal), actual, view, expected, obligation)
                } else {
                    Err(Residual::Unsupported("these kinds of type").into())
                }
            }
            (Head::Structural(a), Head::Structural(b)) => {
                self.structural(a, b, actual, expected, obligation)
            }
            (Head::Structural(view), Head::Nominal(_)) => {
                self.structural_below_class(view, expected, obligation)
            }
            _ => Err(Residual::Unsupported("these kinds of type").into()),
        }
    }

    /// A class is below one of its literals only if it's `nil`'s class, and
    /// outside it if it's outside the literal's class. A class that doesn't
    /// reach the literal's class is outside it whatever its arguments are. The
    /// literal's own class is outside any literal but `nil`, since it has other
    /// values; what else is below the class is left undecided.
    fn class_below_literal(
        &self,
        nominal: Nominal,
        actual: Term,
        literal: &Literal,
    ) -> Result<(), Issue> {
        let intrinsic = literal.intrinsic();
        let backing = self
            .db
            .intrinsic(intrinsic)
            .ok_or(Residual::MissingIntrinsic(intrinsic))?;
        if let Type::Decl(class) = *self.db.ty(backing)
            && self
                .ancestor(nominal, class, &mut FxHashSet::default(), 0)?
                .is_none()
        {
            return Err(Issue::Contradiction(Contradiction::Outside));
        }
        if self.probe(self.reify(actual)?, backing)? == Status::Contradicted {
            return Err(Issue::Contradiction(Contradiction::Outside));
        }
        if self.same(actual, self.closed(backing))? {
            return if *literal == Literal::Nil {
                Ok(())
            } else {
                Err(Issue::Contradiction(Contradiction::Outside))
            };
        }
        Err(Residual::Unsupported("a class below one of its literals").into())
    }

    /// Relate two distinct structural types
    fn structural(
        &self,
        a: TypeView,
        b: TypeView,
        actual: Term,
        expected: Term,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        match (self.db.ty(a.ty), self.db.ty(b.ty)) {
            (Type::Literal(_), Type::Literal(_)) => {
                Err(Issue::Contradiction(Contradiction::DistinctLiterals))
            }
            (Type::Function(a_func), Type::Function(b_func)) => {
                self.functions(a, a_func, b, b_func, obligation)
            }
            (Type::Quantified { binders, body }, Type::Function(_)) => {
                self.instantiation(a, binders, *body, expected, obligation)
            }
            // A schema quantified over binders, as a case of a schema family is, is
            // below what its schema is below under every choice of them
            (Type::Quantified { binders, body }, _) if self.kind(actual) == Kind::Schema => {
                let environment = match self.skolemization_of(obligation) {
                    Some(environment) => environment,
                    None => {
                        let scope = self.enter(self.scope(&[expected, Term::View(a)])?);
                        let environment = self.skolemize(a, binders, scope);
                        self.record_skolemization(obligation, environment);
                        environment
                    }
                };
                let body = self.view(*body, environment);
                self.derive(obligation, body, expected, Step::Skolemization);
                Ok(())
            }
            (_, Type::Quantified { binders, body }) => {
                self.skolemization(b, binders, *body, actual, obligation)
            }
            // A mapping relates to the same mapping pack by pack, and otherwise
            // as the schema it is
            (Type::Schema(xs), Type::Schema(ys)) => {
                if self.mappings(a, b, obligation)? {
                    return Ok(());
                }
                self.schemas(a, xs, b, ys, expected, obligation)
            }
            // A literal is a function only if its class is
            (Type::Literal(literal), Type::Function(_)) => {
                let intrinsic = literal.intrinsic();
                let backing = self
                    .db
                    .intrinsic(intrinsic)
                    .ok_or(Residual::MissingIntrinsic(intrinsic))?;
                let step = Step::IntrinsicBacking(intrinsic);
                self.derive(obligation, self.closed(backing), expected, step);
                Ok(())
            }
            // A function is a literal only if its class is
            (Type::Function(_) | Type::Quantified { .. }, Type::Literal(_)) => {
                let backing = self
                    .db
                    .intrinsic(Intrinsic::Func)
                    .ok_or(Residual::MissingIntrinsic(Intrinsic::Func))?;
                let step = Step::IntrinsicBacking(Intrinsic::Func);
                self.derive(obligation, self.closed(backing), expected, step);
                Ok(())
            }
            // A restriction is its schema or an error, so it's below whatever
            // its schema is
            (&Type::Restricted { schema, .. }, _) => {
                let schema = Term::View(TypeView { ty: schema, ..a });
                self.derive(obligation, schema, expected, Step::Restricted);
                Ok(())
            }
            // Repeated schemas of the same count relate by their items. Their
            // counts must be the same, since one that isn't exact may stand
            // for several.
            (
                &Type::Repeat {
                    item: a_item,
                    count: a_count,
                },
                &Type::Repeat {
                    item: b_item,
                    count: b_count,
                },
            ) if self.same(a.child(a_count), b.child(b_count))? => {
                self.derive(obligation, a.child(a_item), b.child(b_item), Step::Item(0));
                Ok(())
            }
            // Nothing but itself is known to fit a repeated schema interning
            // didn't reduce
            (_, Type::Repeat { .. }) => Err(Issue::Contradiction(Contradiction::Rigid)),
            // One on the actual side is below whatever any count's is
            (&Type::Repeat { item, .. }, _) => {
                let any = Term::View(TypeView {
                    ty: self.any_count(item),
                    ..a
                });
                self.derive(obligation, any, expected, Step::Repeated);
                Ok(())
            }
            // A read schema of a rigid is below its bound's. Any other member
            // schema left as itself is below what every member schema is below,
            // but may be below more, so only that bound's proof counts.
            (Type::Fields { .. }, _) => {
                if let Some((fields, step)) =
                    self.widened_fields(Term::View(a), FieldAccess::Read)?
                {
                    self.derive(obligation, self.closed(fields), expected, step);
                    return Ok(());
                }
                let unreduced = match *self.db.ty(self.reify(Term::View(a))?) {
                    Type::Fields { target, access } => self.fields(target, access).err(),
                    _ => None,
                };
                let unreduced =
                    unreduced.unwrap_or(Residual::Unsupported("these structural types").into());
                match self.probe(self.fields_bound(), self.reify(expected)?)? {
                    Status::Proven => Ok(()),
                    _ => Err(unreduced),
                }
            }
            _ => Err(Residual::Unsupported("these structural types").into()),
        }
    }

    /// Relate a structural type to a class through the class it belongs to
    fn structural_below_class(
        &self,
        view: TypeView,
        expected: Term,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        // A quantified function belongs to its body's class, `Func`, as an
        // unquantified one does
        let mut ty = view.ty;
        while let Type::Quantified { body, .. } = self.db.ty(ty) {
            self.spend()?;
            ty = *body;
        }
        let (class, intrinsic) = match self.db.ty(ty) {
            Type::Function(_) => {
                let class = self
                    .db
                    .func_class(view.ty)
                    .ok_or(Residual::MissingIntrinsic(Intrinsic::Func))?;
                (self.view(class, view.environment), Intrinsic::Func)
            }
            Type::Literal(literal) => {
                let intrinsic = literal.intrinsic();
                let backing = self
                    .db
                    .intrinsic(intrinsic)
                    .ok_or(Residual::MissingIntrinsic(intrinsic))?;
                (self.closed(backing), intrinsic)
            }
            _ => return Err(Residual::Unsupported("a structural type below a class").into()),
        };
        let step = Step::IntrinsicBacking(intrinsic);
        self.derive(obligation, class, expected, step);
        Ok(())
    }

    /// Every new bound is paired with the opposite bounds, and the derived
    /// obligations carry propagation onward. Two bounds that are both unsolved
    /// variables derive nothing: `A <: V <: B` leaves `A` and `B` unrelated
    /// until one of the three is solved. The judgment that imposed a bound
    /// waits on its variables, so it's then reduced again and records the
    /// solution, which pairs as any other bound does. Every other bound still
    /// reaches each variable a chain of them leads to, one at a time, so the
    /// bounds between variables stay the ones imposed rather than their
    /// transitive closure. Around a cycle of variables a bound stops at the
    /// obligation that already carries it.
    ///
    /// A projection is recorded as far as it evaluates exactly (see
    /// [`Self::evaluate`]), so the bound holds no variable or skolem the
    /// projection doesn't depend on.
    ///
    /// A bound may only hold skolems the variable's scope sees. A lower bound
    /// holding one from inside it is promoted: the variable is above what's
    /// above the bound instead. A whole skolem is promoted to its bound, the
    /// least type above it without it, and a union of projections member by
    /// member to what each widens to. Any other escape leaves the bound
    /// unrecorded and the judgment residual; a solution found for the variable
    /// otherwise is then related to the skolem directly. A quantified upper
    /// bound would need impredicative instantiation, so it is residual too.
    fn add_bound(
        &self,
        id: InferVarId,
        term: Term,
        lower: bool,
        source: ObligationId,
    ) -> Result<(), Residual> {
        let term = self.bound_evaluated(term)?;
        if self.resolve(term)? == Term::Infer(id) {
            return Ok(());
        }
        if self.escapes(id, term)? {
            // A solution is related to the skolem directly
            if self.assignment(id).is_some() {
                return Ok(());
            }
            if lower {
                match self.resolve(term)? {
                    Term::Skolem(skolem) => {
                        let bound = match self.abstract_bound(Abstract::Skolem(skolem)) {
                            Some((bound, _)) => bound,
                            None => self.closed(self.db.top()),
                        };
                        self.derive(source, bound, Term::Infer(id), Step::Promotion);
                        return Ok(());
                    }
                    Term::View(view) if let Some(promoted) = self.promoted_members(view)? => {
                        for (term, step) in promoted {
                            self.derive(source, term, Term::Infer(id), step);
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
            return Err(Residual::Escape);
        }
        if !lower && self.quantified(term)? {
            return Err(Residual::Unsupported("a variable below a quantified type"));
        }
        // A new source for an existing term still needs diagnostic edges, even
        // though the resulting subtype obligations may already be interned.
        if !self.insert_bound(id, lower, term, source) {
            return Ok(());
        }
        let sources = self.term_sources(id, lower, term);
        let _ = self.solved_leaves(term, &mut |leaf| {
            if let Term::Infer(leaf) = leaf {
                self.add_watcher(leaf, id);
            }
            Continue(())
        })?;
        self.dirty(id, None, || false);
        self.generation.set(self.generation.get() + 1);
        let edge = matches!(self.resolve(term)?, Term::Infer(_));
        for (other, other_sources) in self.bound_sources(id, !lower) {
            self.spend()?;
            if edge && matches!(self.resolve(other)?, Term::Infer(_)) {
                continue;
            }
            // L <: V <: U requires L <: U. One of them may be an unsolved
            // variable, which then takes the other as a bound and pairs it in
            // turn, so a bound is carried along a chain of variables.
            let (actual, expected) = if lower { (term, other) } else { (other, term) };
            // Each parent is paired with the earliest of the other bound's
            let earliest = |sources: &[ObligationId], upper| {
                sources
                    .iter()
                    .min()
                    .map(|&obligation| Partner { obligation, upper })
            };
            let pairs = [
                (&sources, earliest(&other_sources, lower)),
                (&other_sources, earliest(&sources, !lower)),
            ];
            for (parents, partner) in pairs {
                let partner = partner.expect("a bound has a source");
                for &parent in parents {
                    self.propagate(parent, actual, expected, partner);
                }
            }
        }
        Ok(())
    }

    /// A bound with a projection in an open environment evaluated exactly, if
    /// it can be. One that can't is recorded as itself, and its judgment finds
    /// why.
    fn bound_evaluated(&self, term: Term) -> Result<Term, Residual> {
        let Term::View(view) = self.resolve(term)? else {
            return Ok(term);
        };
        if view.environment == self.empty_environment()
            || !matches!(self.db.ty(view.ty), Type::Union(members)
                if members.iter().any(|member| member.projected().is_some()))
        {
            return Ok(term);
        }
        Ok(match self.evaluate(view, Approximation::Exact) {
            Ok(Evaluation::Exact(evaluated)) => evaluated,
            _ => term,
        })
    }

    /// The members of a union of projections in `view`, each as the actual
    /// side takes it (see [`Self::actual_member`]), with the step that reaches
    /// it. `None` if one is stuck.
    fn promoted_members(&self, view: TypeView) -> Result<Option<Vec<(Term, Step)>>, Residual> {
        let Type::Union(members) = self.db.ty(view.ty) else {
            return Ok(None);
        };
        let mut promoted = Vec::with_capacity(members.len());
        for (index, &member) in members.iter().enumerate() {
            let taken = match member {
                UnionMember::Type(ty) => Some((view.child(ty), Step::UnionMember(index))),
                _ => match self.actual_member(view, member, index) {
                    Ok(taken) => taken,
                    Err(Issue::Residual(residual)) => return Err(residual),
                    Err(Issue::Contradiction(_)) => None,
                },
            };
            let Some(taken) = taken else {
                return Ok(None);
            };
            promoted.push(taken);
        }
        Ok(Some(promoted))
    }

    /// Whether a term is a quantified type, directly or as a declaration's
    fn quantified(&self, term: Term) -> Result<bool, Residual> {
        let Term::View(view) = self.resolve(term)? else {
            return Ok(false);
        };
        let ty = match *self.db.ty(view.ty) {
            Type::Decl(id) if !self.db.declaration(id).source.kind.nominal() => {
                self.db.declaration(id).ty
            }
            _ => view.ty,
        };
        Ok(matches!(self.db.ty(ty), Type::Quantified { .. }))
    }

    /// Whether a skolem without a bound is below an expected head that isn't
    /// itself: only top, `Unknown`, or a union with a member that is either
    fn unbounded_skolem(&self, expected: &Head) -> Result<(), Issue> {
        let Head::Structural(view) = expected else {
            return Err(Issue::Contradiction(Contradiction::Rigid));
        };
        let Type::Union(members) = self.db.ty(view.ty) else {
            return Err(Issue::Contradiction(Contradiction::Rigid));
        };
        let mut unresolved = false;
        for member in members.iter() {
            let UnionMember::Type(ty) = *member else {
                unresolved = true;
                continue;
            };
            match self.head(view.child(ty))? {
                Head::Structural(member)
                    if member.ty == self.db.top()
                        || matches!(self.db.ty(member.ty), Type::Unknown(_)) =>
                {
                    return Ok(());
                }
                Head::Infer(_) => unresolved = true,
                _ => {}
            }
        }
        Err(match unresolved {
            true => Residual::Unsupported("a type that may be inside a union member").into(),
            false => Issue::Contradiction(Contradiction::Rigid),
        })
    }

    /// Whether a projection on the left is also a member of the union on the
    /// right, as a projection of a skolem's schema must be to be below it. A
    /// schema's `Keys` is also below its `IndexKeys`, which every key it has
    /// selects by.
    fn shares(&self, view: TypeView, member: UnionMember, b: &Head) -> Result<bool, Issue> {
        let Head::Structural(other_view) = b else {
            return Ok(false);
        };
        let Type::Union(others) = self.db.ty(other_view.ty) else {
            return Ok(false);
        };
        let single = |member: UnionMember| self.db.intern(Type::Union(vec![member].into()));
        let left = view.child(single(member));
        for &other in others.iter() {
            let other = match (member, other) {
                (UnionMember::Keys(_), UnionMember::IndexKeys(schema)) => UnionMember::Keys(schema),
                _ => other,
            };
            if std::mem::discriminant(&member) == std::mem::discriminant(&other)
                && self.same(left, other_view.child(single(other)))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether an `IndexItem` on the left is below a union on the right that
    /// lists all of its schema's values, whatever its key selects: the same
    /// schema's `Values`, or its `Expand` if the key is an index, which selects
    /// only positions. It holds without evaluating either, so an item of a rigid
    /// schema is among its values without widening the schema to its bound.
    fn among_values(&self, view: TypeView, member: UnionMember, b: &Head) -> Result<bool, Issue> {
        let (UnionMember::IndexItem(schema, key), Head::Structural(other_view)) = (member, b)
        else {
            return Ok(false);
        };
        let Type::Union(others) = self.db.ty(other_view.ty) else {
            return Ok(false);
        };
        let schema = view.child(schema);
        let mut index = None;
        for &other in others.iter() {
            let other_schema = match other {
                UnionMember::Values(other) => other,
                UnionMember::Expand(other) => {
                    let index = match index {
                        Some(index) => index,
                        None => *index.insert(self.index_key(view.child(key))?),
                    };
                    if !index {
                        continue;
                    }
                    other
                }
                _ => continue,
            };
            if self.same(schema, other_view.child(other_schema))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether an item projection on the left is below an item projection of the
    /// same kind on the right, by its variances: `IndexItem` is monotone in its
    /// schema and key, and `AssignItem` keeps its schema and is antitone in its
    /// key
    fn congruent(&self, view: TypeView, member: UnionMember, b: &Head) -> Result<bool, Issue> {
        let (Some(key), Head::Structural(other_view)) = (member.key(), b) else {
            return Ok(false);
        };
        let Type::Union(others) = self.db.ty(other_view.ty) else {
            return Ok(false);
        };
        for &other in others.iter() {
            let Some(other_key) = other.key() else {
                continue;
            };
            if std::mem::discriminant(&member) != std::mem::discriminant(&other) {
                continue;
            }
            let (schema, other_schema) = (view.child(member.id()), other_view.child(other.id()));
            if !self.same(schema, other_schema)?
                && !(matches!(member, UnionMember::IndexItem(..))
                    && self.probe(self.reify(schema)?, self.reify(other_schema)?)?
                        == Status::Proven)
            {
                continue;
            }
            // A key a skolem stands for has no closed form to probe with
            let (key, other_key) = (view.child(key), other_view.child(other_key));
            if self.same(key, other_key)? {
                return Ok(true);
            }
            let (key, other_key) = (self.reify(key)?, self.reify(other_key)?);
            let (lower, upper) = match member {
                UnionMember::IndexItem(..) => (key, other_key),
                _ => (other_key, key),
            };
            if self.probe(lower, upper)? == Status::Proven {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A contradiction if a union's projection has a schema whose keyed view has
    /// a key that may be a position's index (see [`Database::promoted`])
    pub(super) fn conflicting(&self, members: &[UnionMember]) -> Result<(), Issue> {
        let conflict = members
            .iter()
            .any(|&member| matches!(self.db.project(member), Projected::Conflict));
        match conflict {
            true => Err(Issue::Contradiction(Contradiction::Conflict)),
            false => Ok(()),
        }
    }

    /// Find the expected nominal ancestor and derive argument constraints according to variance.
    fn nominal(
        &self,
        actual: Nominal,
        expected: Nominal,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let Some(actual) = self.ancestor(
            actual.clone(),
            expected.declaration,
            &mut FxHashSet::default(),
            0,
        )?
        else {
            return self.unreached(actual, expected, obligation);
        };
        assert_eq!(actual.arguments.len(), expected.arguments.len());
        if actual.arguments.is_empty() {
            return Ok(());
        }
        let Type::Quantified { binders, .. } =
            self.db.ty(self.db.declaration(expected.declaration).ty)
        else {
            unreachable!()
        };
        for (index, ((a, b), binder)) in actual
            .arguments
            .into_iter()
            .zip(expected.arguments)
            .zip(binders.iter())
            .enumerate()
        {
            let step = |reversed| Step::Argument { index, reversed };
            match binder.variance {
                Variance::Covariant => self.derive(obligation, a, b, step(false)),
                Variance::Contravariant => self.derive(obligation, b, a, step(true)),
                Variance::Invariant => {
                    self.derive(obligation, a, b, step(false));
                    self.derive(obligation, b, a, step(true));
                }
            }
        }
        Ok(())
    }

    /// Relate a class or protocol to a protocol it doesn't reach by the
    /// protocol's members, unless the protocol is trivial: every value has its
    /// members, so a class is below it only by naming it. Relating the members
    /// needs the class's closed form. Until its arguments are solved, it's
    /// related only to each class the protocol's ancestry names, which may
    /// solve them, as a sink's item is by a protocol that names `Sink`.
    fn unreached(
        &self,
        actual: Nominal,
        expected: Nominal,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let unrelated = Issue::Contradiction(Contradiction::UnrelatedNominals);
        if self.db.declaration(expected.declaration).source.kind != DeclKind::Protocol {
            return Err(unrelated);
        }
        let runtime = match self.db.declaration(actual.declaration).source.kind {
            DeclKind::Class => true,
            DeclKind::Protocol => false,
            _ => return Err(unrelated),
        };
        if self.db.trivial_protocol(expected.declaration) {
            return Err(Issue::Contradiction(Contradiction::Nominal));
        }
        let Relation::Subtype {
            actual: term,
            expected: protocol,
            ..
        } = self.relation(obligation)
        else {
            unreachable!("a nominal judgment is a subtype relation")
        };
        let closed = match self.reify(term) {
            Ok(closed) => closed,
            Err(Residual::Inference) => {
                for class in self.claimed(protocol)? {
                    self.derive(obligation, term, class, Step::Claimed);
                }
                return Err(Residual::Inference.into());
            }
            Err(residual) => return Err(residual.into()),
        };
        self.structural_conformance(obligation, closed, protocol, runtime)
    }

    /// Whether the metatype of `class` is judged below `protocol` by the members
    /// it has itself: `protocol` isn't trivial, and `Type` doesn't reach it
    fn object_protocol(&self, class: &Nominal, protocol: &Nominal) -> Result<bool, Issue> {
        let declaration = protocol.declaration;
        if !self.is_protocol(declaration) || self.db.trivial_protocol(declaration) {
            return Ok(false);
        }
        let Head::Nominal(class_type) = self.head(self.metatype_reach(class)?)? else {
            return Ok(false);
        };
        let reached = self.ancestor(class_type, declaration, &mut FxHashSet::default(), 0)?;
        Ok(reached.is_none())
    }

    /// Relate two metatypes, given their classes applied to their arguments: only
    /// a class's own relates, invariant in every argument
    fn metatypes(
        &self,
        actual: Nominal,
        expected: Nominal,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        if actual.declaration != expected.declaration {
            return Err(Issue::Contradiction(Contradiction::UnrelatedNominals));
        }
        assert_eq!(actual.arguments.len(), expected.arguments.len());
        let arguments = actual.arguments.into_iter().zip(expected.arguments);
        for (index, (a, b)) in arguments.enumerate() {
            let step = |reversed| Step::Argument { index, reversed };
            self.derive(obligation, a, b, step(false));
            self.derive(obligation, b, a, step(true));
        }
        Ok(())
    }

    /// Relate a class's instance to the argument `X` of `Meta[X]` or `Impl[X]`,
    /// both ways, since both are invariant
    fn written_argument(
        &self,
        instance: Term,
        written: Nominal,
        reversed: bool,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let [argument] = written.arguments[..] else {
            return Err(Residual::Malformed.into());
        };
        let step = |flip: bool| Step::Argument {
            index: 0,
            reversed: reversed != flip,
        };
        self.derive(obligation, instance, argument, step(false));
        self.derive(obligation, argument, instance, step(true));
        Ok(())
    }

    /// Derive a contravariant parameter list and a covariant result. The ambient
    /// channels are implicit arguments, so they are contravariant too; `Sink`'s
    /// own contravariance makes the element types written covariant. An omitted
    /// channel stands for its default bound.
    fn functions(
        &self,
        av: TypeView,
        a: &Function,
        bv: TypeView,
        b: &Function,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        self.derive(
            obligation,
            bv.child(b.params),
            av.child(a.params),
            Step::Parameters,
        );
        self.derive(
            obligation,
            av.child(a.result),
            bv.child(b.result),
            Step::Return,
        );
        // A result that selects by a key is exposed, so a key its schema doesn't
        // admit is reported though nothing uses the result
        if let Type::Union(members) = self.db.ty(a.result)
            && members.iter().any(|member| member.key().is_some())
        {
            self.derive(
                obligation,
                self.closed(self.db.bottom()),
                av.child(a.result),
                Step::Return,
            );
        }
        // An omitted channel is gradual
        let channel = |view: TypeView, ty: Option<TypeId>| match ty {
            Some(ty) => view.child(ty),
            None => self.closed(self.db.unknown()),
        };
        if a.input.is_some() || b.input.is_some() {
            self.derive(
                obligation,
                channel(bv, b.input),
                channel(av, a.input),
                Step::Input,
            );
        }
        if a.output.is_some() || b.output.is_some() {
            self.derive(
                obligation,
                channel(bv, b.output),
                channel(av, a.output),
                Step::Output,
            );
        }
        Ok(())
    }

    /// Relate a quantified function to a function type through fresh variables
    /// for its binders, including implicit ambient ones: a call's own channels
    /// bound them from below. The variables are created once per obligation, so
    /// reprocessing it derives the same obligations. They belong to the
    /// obligation's scope, so they may take the skolems it relates.
    fn instantiation(
        &self,
        view: TypeView,
        binders: &[Binder],
        body: TypeId,
        expected: Term,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let environment = self.instantiate_binders(view, binders, &[], &[expected], obligation)?;
        self.derive(
            obligation,
            self.view(body, environment),
            expected,
            Step::Instantiation,
        );
        Ok(())
    }

    /// Relate `actual` to case `index` of the schema family `expected` applies,
    /// under fresh variables for the binders of the case: `actual` is below the
    /// case's schema, and the application the case builds is below `expected`,
    /// argument by argument as the family's binders vary
    fn case(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
        index: usize,
    ) -> Result<(), Issue> {
        let Head::Nominal(family) = self.head(expected)? else {
            return Err(Residual::Malformed.into());
        };
        let case = &self.db.declaration(family.declaration).cases[index];
        let closed = TypeView {
            ty: case.body,
            environment: EnvironmentId::new(0),
        };
        let (body, result) = match (self.db.ty(case.body), self.db.ty(case.result)) {
            (Type::Quantified { binders, body }, &Type::Quantified { body: result, .. }) => {
                // A family binder the case's result passes through as it is
                // stands for the family's own argument: the body varies with
                // it as the family does, so a copy of it could only be solved
                // to the argument
                let passed = match self.db.ty(result) {
                    Type::Apply { args, .. } if args.len() == family.arguments.len() => args
                        .iter()
                        .zip(&family.arguments)
                        .enumerate()
                        .filter_map(|(slot, (argument, &given))| {
                            let (Argument::Positional(ty)
                            | Argument::Keyword(_, ty)
                            | Argument::Expand(ty)) = *argument;
                            match *self.db.ty(ty) {
                                Type::Bound { reference, .. }
                                    if reference.depth == 0
                                        && usize::from(reference.slot) == slot =>
                                {
                                    Some((slot, given))
                                }
                                _ => None,
                            }
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                let environment = self.instantiate_binders(
                    closed,
                    binders,
                    &passed,
                    &[actual, expected],
                    obligation,
                )?;
                (
                    self.view(*body, environment),
                    self.view(result, environment),
                )
            }
            _ => (self.closed(case.body), self.closed(case.result)),
        };
        self.derive(obligation, actual, body, Step::CaseBody(index));
        self.derive(obligation, result, expected, Step::CaseResult);
        Ok(())
    }

    /// A step of folding a schema over the inductive family `expected`
    /// applies. Where each of the schema's items is required and positional,
    /// and their count leaves one case, the schema is related to that case
    /// without a trial. The case's own items take the leading ones, and what
    /// is left is related to the family as the case applies it, so each step
    /// solves the case's binders from the items before the rest. Any other
    /// count is left to trials. A schema that may be anything fits a case
    /// that isn't known.
    ///
    /// An application of the same family may end the schema: alone it is
    /// related to `expected` as it is, and after items its count is at least
    /// that of the family's shortest case. A schema with optional or repeated
    /// items is folded by [`Self::fold_quantified`].
    fn fold(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
        view: TypeView,
        items: &[SchemaItem],
        family: &Nominal,
    ) -> Result<ControlFlow<()>, Issue> {
        let mut shape = Shape::default();
        self.flatten(view, items, None, None, &mut shape, 0)?;
        self.drop_vacuous(&mut shape)?;
        if !shape.keyed.is_empty() {
            return Ok(Continue(()));
        }
        let mut atoms = Vec::new();
        let mut more = None;
        for (position, slot) in shape.positional.iter().enumerate() {
            let index = match *slot {
                Slot::Atom(atom) => {
                    atoms.push(atom);
                    continue;
                }
                Slot::Opaque(index) => index,
            };
            let included = shape.opaque[index];
            match included.opacity {
                Opacity::Unknown => {
                    self.dynamic_case(obligation, family.declaration, expected);
                    return Ok(Break(()));
                }
                Opacity::Infer(_) | Opacity::Mapped(_) => {
                    return Err(Residual::Inference.into());
                }
                Opacity::Rest(term)
                    if position + 1 == shape.positional.len()
                        && matches!(self.head(term)?, Head::Nominal(ended)
                            if ended.declaration == family.declaration) =>
                {
                    more = Some((term, included.item));
                }
                Opacity::Rigid(_) | Opacity::Rest(_) => {
                    return Err(Residual::Unsupported(
                        "an included schema below a schema family that includes itself",
                    )
                    .into());
                }
            }
        }
        let required = |atom: &Atom| atom.multiplicity == Multiplicity::Required;
        if let (Some((term, item)), []) = (more, &atoms[..]) {
            self.derive(obligation, term, expected, Step::Item(item));
            return Ok(Break(()));
        }
        if !atoms.iter().all(required) {
            if more.is_some() {
                return Err(Residual::Unsupported(
                    "optional or repeated items before a schema family included in the schema \
                     being checked",
                )
                .into());
            }
            return self.fold_quantified(obligation, actual, expected, &atoms, family);
        }
        let count = atoms.len();
        let chosen = self.counted_case(family.declaration, count, Some(count), more.is_some());
        let Some(index) = chosen else {
            return Ok(Continue(()));
        };
        // Each step is the work of an item of the schema, so a fold's budget
        // grows with what it folds over, and not with how often a trial or a
        // shorter schema derived from this one folds the same items again
        self.gas.grant_items(count);
        self.derive_case(obligation, actual, expected, index);
        Ok(Break(()))
    }

    /// A step of folding a schema with optional or repeated items over the
    /// inductive family `expected` applies, where the family has the form
    /// [`Self::threaded`] reads. Every schema the items may make has to
    /// fit, so an item that may be absent or repeat is summarized by a state:
    /// an application `F[u]` of the family to a fresh variable for each
    /// binder the fold threads. Items that fit `F[u]` after it fit what
    /// precedes them whether the item is there or not:
    ///
    /// - the state fits the family as it stood before the item, which is the
    ///   item absent;
    /// - the item followed by the state fits the family as it stood before
    ///   an optional item, and the state itself for a repeated one, which then
    ///   takes what it gives.
    ///
    /// The family's variance turns these into the variable's bounds. An item
    /// that may be the last, since each after it may be absent, also fits the
    /// family alone, which its count sends to the case that ends the schema.
    ///
    /// A required first item takes the case its count leaves, as in a schema
    /// without such items. Where each item after it may be absent, those are
    /// all summarized here: what is left of them when one is present isn't a
    /// schema to relate.
    fn fold_quantified(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
        atoms: &[Atom],
        family: &Nominal,
    ) -> Result<ControlFlow<()>, Issue> {
        let required = |atom: &Atom| atom.multiplicity == Multiplicity::Required;
        let Some(passes) = self.threaded(family.declaration) else {
            return Err(Residual::Unsupported(
                "optional or repeated items below this schema family",
            )
            .into());
        };
        let declaration = self.db.declaration(family.declaration);
        let binders: &[Binder] = match self.db.ty(declaration.ty) {
            Type::Quantified { binders, .. } => binders,
            _ => &[],
        };
        let threaded = |slot: usize| passes[slot];
        if (0..binders.len())
            .any(|slot| threaded(slot) && binders[slot].variance != Variance::Contravariant)
        {
            return Err(Residual::Unsupported(
                "optional or repeated items below a schema family that passes on a binder \
                 that isn't contravariant",
            )
            .into());
        }
        let (head, rest) = atoms.split_first().expect("an optional or repeated item");
        let absent = !rest.iter().any(required);
        if required(head) {
            let low = atoms.iter().filter(|atom| required(atom)).count();
            let high = atoms
                .iter()
                .try_fold(0, |total, atom| Some(total + range(atom.multiplicity).1?));
            if let Some(index) = self.counted_case(family.declaration, low, high, false) {
                self.gas.grant_items(atoms.len());
                self.derive_case(obligation, actual, expected, index);
                return Ok(Break(()));
            }
            if !absent {
                return Ok(Continue(()));
            }
        } else if absent {
            // It may be empty, which fits no case
            return Ok(Continue(()));
        }
        // The states, one for the first item and one for each after it that
        // has a next state
        let states = match required(head) {
            true => {
                1 + rest
                    .iter()
                    .enumerate()
                    .filter(|&(at, atom)| {
                        atom.multiplicity == Multiplicity::Repeated || at + 1 < rest.len()
                    })
                    .count()
            }
            false => 1,
        };
        // Each state's arguments are recorded whole, the family's own with the
        // fresh variables, so a later reduction builds the same terms: an
        // obligation is interned by its terms, and `family`'s arguments are
        // resolved, so a state built from them once one is assigned would
        // be folded against as another one
        let environment = match self.instantiation_of(obligation) {
            Some(environment) => environment,
            None => {
                let scope = self.scope(&[actual, expected])?;
                let group = (0..states)
                    .flat_map(|_| 0..binders.len())
                    .map(|slot| match threaded(slot) {
                        true => self.fresh(binders[slot].kind, Rest::All, scope),
                        false => family.arguments[slot],
                    })
                    .collect();
                let environment = self.intern_environment(self.empty_environment(), group);
                self.record_instantiation(obligation, environment);
                environment
            }
        };
        let variables = self.frame(environment).group.clone();
        if variables.len() != states * binders.len() {
            debug_assert!(false, "a fold's items changed in count");
            return Err(Residual::Inference.into());
        }
        self.gas.grant_items(atoms.len());
        let base = self.db.intern(Type::Decl(family.declaration));
        let state = |number: usize| -> Term {
            let group = variables[number * binders.len()..][..binders.len()].to_vec();
            let args = binders
                .iter()
                .enumerate()
                .map(|(slot, binder)| {
                    let ty = self.db.intern(Type::Bound {
                        reference: BoundRef::new(0, slot),
                        kind: binder.kind,
                    });
                    match binder.binding {
                        Binding::Keyword(name) => Argument::Keyword(name, ty),
                        Binding::Rest(_) => Argument::Expand(ty),
                        Binding::Positional | Binding::Implicit => Argument::Positional(ty),
                    }
                })
                .collect();
            let applied = self.db.intern(Type::Apply {
                base,
                args,
                kind: Kind::Schema,
            });
            self.view(
                applied,
                self.intern_environment(self.empty_environment(), group),
            )
        };
        let alone = |atom: &Atom| {
            Collected::Atom(Atom {
                multiplicity: Multiplicity::Required,
                ..*atom
            })
        };
        // The item alone, where it may be the last
        let last = |atom: &Atom, before: Term| {
            let schema = self.synthetic(&[alone(atom)]);
            self.derive(
                obligation,
                schema,
                before,
                Step::Rest(vec![atom.item].into()),
            );
        };
        // The item followed by a state
        let prefix = |atom: &Atom, after: Term, before: Term| {
            let schema = self.synthetic(&[alone(atom), Collected::Include(after, atom.item)]);
            let items = vec![atom.item, atom.item].into();
            let step = match after == before {
                true => Step::Repeat(items),
                false => Step::Rest(items),
            };
            self.derive(obligation, schema, before, step);
        };
        let skip = |atom: &Atom, after: Term, before: Term| {
            self.derive(obligation, after, before, Step::Item(atom.item));
        };
        if !required(head) {
            let next = state(0);
            skip(head, next, expected);
            match head.multiplicity {
                Multiplicity::Repeated => prefix(head, next, next),
                _ => prefix(head, next, expected),
            }
            let left: Vec<Collected> = rest.iter().map(|&atom| Collected::Atom(atom)).collect();
            let items = rest.iter().map(|atom| atom.item).collect();
            self.derive(obligation, self.synthetic(&left), next, Step::Rest(items));
            return Ok(Break(()));
        }
        last(head, expected);
        let mut before = state(0);
        prefix(head, before, expected);
        let mut number = 1;
        for (at, atom) in rest.iter().enumerate() {
            if atom.multiplicity == Multiplicity::Repeated {
                let next = state(number);
                number += 1;
                skip(atom, next, before);
                last(atom, next);
                prefix(atom, next, next);
                before = next;
                continue;
            }
            last(atom, before);
            if at + 1 < rest.len() {
                let next = state(number);
                number += 1;
                skip(atom, next, before);
                prefix(atom, next, before);
                before = next;
            }
        }
        Ok(Break(()))
    }

    /// The body of a case of the inductive family `family` without its
    /// inclusion of the family, to relate to `expected`, a schema that admits
    /// any number of the items it admits: the family is below such a schema if
    /// each case's own items are, by induction on how many cases a schema of it
    /// goes through
    fn own_items(&self, family: DeclId, case: &Case, expected: TypeView) -> Result<TypeId, Issue> {
        let unsupported = || -> Issue {
            Residual::Unsupported("a schema family that includes itself below this schema").into()
        };
        let Type::Schema(wanted) = self.db.ty(expected.ty) else {
            return Err(unsupported());
        };
        if !self.rest_shaped_schema(wanted) {
            return Err(unsupported());
        }
        let (binders, body) = match self.db.ty(case.body) {
            Type::Quantified { binders, body } => (Some(binders), *body),
            _ => (None, case.body),
        };
        let Type::Schema(items) = self.db.ty(body) else {
            return Err(unsupported());
        };
        let own: Vec<SchemaItem> = items
            .iter()
            .filter(|item| !self.includes_family(item, family))
            .cloned()
            .collect();
        if own.len() == items.len() {
            return Ok(case.body);
        }
        let body = self.db.intern(Type::Schema(own.into()));
        Ok(match binders {
            Some(binders) => self.db.intern(Type::Quantified {
                binders: binders.clone(),
                body,
            }),
            None => body,
        })
    }

    /// Relate the schema family `family` applied to dynamic arguments to `expected`,
    /// which applies it: what a schema that isn't known fits of the family gives
    fn dynamic_case(&self, obligation: ObligationId, family: DeclId, expected: Term) {
        let base = self.db.intern(Type::Decl(family));
        let result = match self.db.ty(self.db.declaration(family).ty) {
            Type::Quantified { binders, .. } => {
                let args = binders
                    .iter()
                    .map(|binder| {
                        let ty = self.db.unknown_of(binder.kind);
                        match binder.binding {
                            Binding::Keyword(name) => Argument::Keyword(name, ty),
                            Binding::Rest(_) => Argument::Expand(ty),
                            Binding::Positional | Binding::Implicit => Argument::Positional(ty),
                        }
                    })
                    .collect();
                self.db.intern(Type::Apply {
                    base,
                    args,
                    kind: Kind::Schema,
                })
            }
            _ => base,
        };
        self.derive(obligation, self.closed(result), expected, Step::CaseResult);
    }

    /// The environment of fresh variables for a quantified type's binders, each
    /// below its bound, related by `obligation` to `others`
    pub(super) fn instantiate_binders(
        &self,
        view: TypeView,
        binders: &[Binder],
        fixed: &[(usize, Term)],
        others: &[Term],
        obligation: ObligationId,
    ) -> Result<EnvironmentId, Issue> {
        let known = self.instantiation_of(obligation);
        let environment = match known {
            Some(environment) => environment,
            None => {
                let mut terms = vec![Term::View(view)];
                terms.extend_from_slice(others);
                let scope = self.scope(&terms)?;
                let group: Vec<Term> = binders
                    .iter()
                    .enumerate()
                    .map(|(slot, binder)| {
                        let fixed = fixed.iter().find(|&&(at, _)| at == slot);
                        match (fixed, binder.binding) {
                            (Some(&(_, term)), _) => term,
                            (None, Binding::Rest(rest)) => self.fresh(binder.kind, rest, scope),
                            // A schema binder's items occupy the lanes its bound
                            // has, as written
                            (None, _) => {
                                let lanes = match binder.bound {
                                    Some(bound) if binder.kind == Kind::Schema => {
                                        match self.db.schema_lanes(bound) {
                                            (true, false) => Rest::Positional,
                                            (false, true) => Rest::Keyed,
                                            _ => Rest::All,
                                        }
                                    }
                                    _ => Rest::All,
                                };
                                self.fresh(binder.kind, lanes, scope)
                            }
                        }
                    })
                    .collect();
                let own = |slot: usize| !fixed.iter().any(|&(at, _)| at == slot);
                for slot in self.db.item_keys(view.ty) {
                    if let Some(&Term::Infer(id)) = group.get(usize::from(slot))
                        && own(usize::from(slot))
                    {
                        self.state_mut(id).mark(VariableFlags::EXACT);
                    }
                }
                let environment = self.intern_environment(view.environment, group.clone());
                for (slot, term) in group.iter().enumerate() {
                    if let (&Term::Infer(id), true) = (term, own(slot)) {
                        self.state_mut(id).mark(VariableFlags::BINDER);
                    }
                }
                for (slot, (binder, term)) in binders.iter().zip(&group).enumerate() {
                    if let (Some(default), &Term::Infer(id), true) =
                        (binder.default, term, own(slot))
                    {
                        let default = self.view(default, environment);
                        self.state_mut(id).fallback.set(Some(default));
                    }
                }
                self.record_instantiation(obligation, environment);
                environment
            }
        };
        let group = self.frame(environment).group.clone();
        for (index, (binder, term)) in binders.iter().zip(&group).enumerate() {
            let bound = match (binder.bound, binder.binding) {
                (Some(bound), _) => self.view(bound, environment),
                (None, Binding::Rest(rest)) => self.closed(self.db.rest_shape(rest)),
                (None, _) => continue,
            };
            self.derive(obligation, *term, bound, Step::InstantiationBound(index));
            if let Some(shape) = self.db.sigil_shape(binder, index as u16) {
                let shape = self.closed(shape);
                self.derive(obligation, *term, shape, Step::InstantiationBound(index));
            }
        }
        // A rigid takes its implied bounds as facts, so each instantiation
        // establishes them
        for (slot, bound) in self.db.implied_bounds(view.ty) {
            let index = usize::from(slot);
            let bound = self.view(bound, environment);
            self.derive(
                obligation,
                group[index],
                bound,
                Step::InstantiationBound(index),
            );
        }
        Ok(environment)
    }

    /// The environment of a skolem for each of a quantified type's binders, bounded
    /// by the binder's bound, in `scope`, inside the view's environment
    pub(super) fn skolemize(
        &self,
        view: TypeView,
        binders: &[Binder],
        scope: ScopeId,
    ) -> EnvironmentId {
        let group: Vec<Term> = binders
            .iter()
            .map(|binder| {
                Term::Skolem(self.push_skolem(Skolem {
                    kind: binder.kind,
                    binding: binder.binding,
                    bound: Cell::new(None),
                    implied: MonoVec::new(),
                    standin: Cell::new(None),
                    scope,
                }))
            })
            .collect();
        let environment = self.intern_environment(view.environment, group.clone());
        for (slot, (binder, term)) in binders.iter().zip(&group).enumerate() {
            let bound = match (binder.bound, binder.binding) {
                (Some(bound), _) => Some(self.view(bound, environment)),
                (None, Binding::Rest(rest)) => Some(self.closed(self.db.rest_shape(rest))),
                (None, _) => None,
            };
            let &Term::Skolem(id) = term else {
                unreachable!()
            };
            self.skolem(id).bound.set(bound);
            let standin =
                (binder.bound.zip(self.db.standin(binder, slot as u16))).map(|(bound, standin)| {
                    let mut group = group.clone();
                    group[slot] = self.closed(standin);
                    self.view(bound, self.intern_environment(view.environment, group))
                });
            self.skolem(id).standin.set(standin);
        }
        for (slot, bound) in self.db.implied_bounds(view.ty) {
            let Term::Skolem(id) = group[usize::from(slot)] else {
                unreachable!()
            };
            self.skolem(id).implied.push(self.view(bound, environment));
        }
        environment
    }

    /// Relate a type to a quantified type through a skolem for each of its
    /// binders, bounded by the binder's bound, in a new scope inside the
    /// obligation's. Its body must hold for every choice of binders, so it must
    /// hold for these. The skolems are created once per obligation, so
    /// reprocessing it derives the same obligation.
    pub(super) fn skolemization(
        &self,
        view: TypeView,
        binders: &[Binder],
        body: TypeId,
        actual: Term,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let environment = match self.skolemization_of(obligation) {
            Some(environment) => environment,
            None => {
                let scope = self.enter(self.scope(&[actual, Term::View(view)])?);
                let environment = self.skolemize(view, binders, scope);
                self.record_skolemization(obligation, environment);
                environment
            }
        };
        self.derive(
            obligation,
            actual,
            self.view(body, environment),
            Step::Skolemization,
        );
        Ok(())
    }
}
