//! Schema-family case reduction and inductive folding.
//!
//! A schema fits a schema family by fitting one of its cases, chosen by trials,
//! or for an inductive family by folding required items directly into the unique
//! case their count selects (or summarizing optional/repeated items with fresh
//! threaded-state variables).

use crate::typeck::r#type::Case;

use super::schema::{Atom, Collected, Opacity, Shape, Slot, range};
use super::*;

/// Shared context while folding optional/repeated items over an inductive family
struct QuantifiedFold<'a> {
    obligation: ObligationId,
    actual: Term,
    expected: Term,
    family: &'a Nominal,
    binders: &'a [Binder],
}

impl Solver<'_> {
    /// Relate a concrete schema `actual` (viewed as `view` with `items`) below
    /// a schema family application `expected` (`family`).
    pub(super) fn schema_below_family(
        &self,
        obligation: ObligationId,
        actual: Term,
        expected: Term,
        view: TypeView,
        family: &Nominal,
    ) -> Result<(), Issue> {
        let Type::Schema(items) = self.db.ty(view.ty) else {
            return Err(Residual::Unsupported("this schema below a schema family").into());
        };
        if self.inductive(family.declaration)
            && self
                .fold(obligation, actual, expected, view, items, family)?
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

    /// Relate a schema family `family` below a schema `expected` (`view`): each
    /// case's schema must fit `expected`, dropping self-inclusions for inductive
    /// families.
    pub(super) fn family_below_schema(
        &self,
        obligation: ObligationId,
        family: &Nominal,
        expected: Term,
        view: TypeView,
    ) -> Result<(), Issue> {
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

    /// Relate `actual` to case `index` of the schema family `expected` applies
    pub(super) fn case(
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
        let (binders, passes) = self.threaded_family_binders(family.declaration)?;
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
        let ctx = QuantifiedFold {
            obligation,
            actual,
            expected,
            family,
            binders,
        };
        let variables = self.fold_state_variables(&ctx, &passes, states)?;
        self.gas.grant_items(atoms.len());
        self.emit_fold_transitions(&ctx, &variables, head, rest);
        Ok(Break(()))
    }

    /// Check that `family` threads binders cleanly for quantified folding and
    /// return its binders with the threaded-slot mask.
    fn threaded_family_binders(&self, family: DeclId) -> Result<(&[Binder], Vec<bool>), Issue> {
        let Some(passes) = self.threaded(family) else {
            return Err(Residual::Unsupported(
                "optional or repeated items below this schema family",
            )
            .into());
        };
        let binders = self.decl_binders(family);
        if (0..binders.len())
            .any(|slot| passes[slot] && binders[slot].variance != Variance::Contravariant)
        {
            return Err(Residual::Unsupported(
                "optional or repeated items below a schema family that passes on a binder \
                 that isn't contravariant",
            )
            .into());
        }
        Ok((binders, passes))
    }

    /// Retrieve or allocate the memoized state-variable group for `ctx.obligation`'s
    /// quantified fold so reprocessing reuses identical state terms.
    fn fold_state_variables(
        &self,
        ctx: &QuantifiedFold<'_>,
        passes: &[bool],
        states: usize,
    ) -> Result<Vec<Term>, Issue> {
        // Each state's arguments are recorded whole, the family's own with the
        // fresh variables, so a later reduction builds the same terms: an
        // obligation is interned by its terms, and `family`'s arguments are
        // resolved, so a state built from them once one is assigned would
        // be folded against as another one
        let environment = match self.instantiation_of(ctx.obligation) {
            Some(environment) => environment,
            None => {
                let scope = self.scope(&[ctx.actual, ctx.expected])?;
                let group = (0..states)
                    .flat_map(|_| 0..ctx.binders.len())
                    .map(|slot| match passes[slot] {
                        true => self.fresh(ctx.binders[slot].kind, Rest::All, scope),
                        false => ctx.family.arguments[slot],
                    })
                    .collect();
                let environment = self.intern_environment(self.empty_environment(), group);
                self.record_instantiation(ctx.obligation, environment);
                environment
            }
        };
        let variables = self.frame(environment).group.clone();
        if variables.len() != states * ctx.binders.len() {
            debug_assert!(false, "a fold's items changed in count");
            return Err(Residual::Inference.into());
        }
        Ok(variables)
    }

    /// Emit the state-machine obligations summarizing optional/repeated items
    /// in `head` and `rest` against `ctx.expected`.
    fn emit_fold_transitions(
        &self,
        ctx: &QuantifiedFold<'_>,
        variables: &[Term],
        head: &Atom,
        rest: &[Atom],
    ) {
        let base = self.db.intern(Type::Decl(ctx.family.declaration));
        let state = |number: usize| -> Term {
            let group = variables[number * ctx.binders.len()..][..ctx.binders.len()].to_vec();
            let args = ctx
                .binders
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
                ctx.obligation,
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
            self.derive(ctx.obligation, schema, before, step);
        };
        let skip = |atom: &Atom, after: Term, before: Term| {
            self.derive(ctx.obligation, after, before, Step::Item(atom.item));
        };
        if head.multiplicity != Multiplicity::Required {
            let next = state(0);
            skip(head, next, ctx.expected);
            match head.multiplicity {
                Multiplicity::Repeated => prefix(head, next, next),
                _ => prefix(head, next, ctx.expected),
            }
            let left: Vec<Collected> = rest.iter().map(|&atom| Collected::Atom(atom)).collect();
            let items = rest.iter().map(|atom| atom.item).collect();
            self.derive(
                ctx.obligation,
                self.synthetic(&left),
                next,
                Step::Rest(items),
            );
            return;
        }
        last(head, ctx.expected);
        let mut before = state(0);
        prefix(head, before, ctx.expected);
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
    pub(super) fn dynamic_case(&self, obligation: ObligationId, family: DeclId, expected: Term) {
        let base = self.db.intern(Type::Decl(family));
        let binders = self.decl_binders(family);
        let result = match binders.is_empty() {
            false => {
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
            true => base,
        };
        self.derive(obligation, self.closed(result), expected, Step::CaseResult);
    }
}
