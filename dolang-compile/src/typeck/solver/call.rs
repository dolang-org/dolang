//! Reduction of calls.
//!
//! A call relates its arguments to its callee's parameters, and its callee's
//! result to its own. A callee that isn't a function is called in place of
//! something that is: a quantified function's body under fresh variables, an
//! overload or callable signature chosen by trials, each member of a union, or
//! a rigid's or literal's bound. A callee that is still a variable leaves the
//! call waiting for its solution: a call never bounds its callee.

use super::*;

impl Solver<'_> {
    /// Reduce a call, deriving its relations to what it calls
    pub(super) fn call(&self, obligation: ObligationId, call: Call) -> Result<(), Issue> {
        let head = self.head(call.callee)?;
        // A dynamic callee takes anything and gives the dynamic type, and a
        // callee without values is never called
        if self.is_unknown(&head) {
            return Ok(());
        }
        let through = |callee: Term, step: Step| {
            self.derive_call(obligation, Call { callee, ..call }, step);
            Ok(())
        };
        let view = match head {
            Head::Infer(_) => return Err(Residual::Inference.into()),
            Head::Skolem(id) => {
                return match self.abstract_bound(Abstract::Skolem(id)) {
                    Some((bound, step)) => through(bound, step),
                    None => Err(Issue::Contradiction(Contradiction::Rigid)),
                };
            }
            // A metatype constructs, as only the class's own object does. A
            // generic class's object is called as instantiated.
            head @ (Head::Nominal(_) | Head::Meta(_)) => {
                if let Head::Meta(class) = &head
                    && let Some(object) = self.erased_object(class)?
                {
                    return through(object, Step::Instantiation);
                }
                return self.call_nominal(obligation, call, head);
            }
            // An implementation is called as `std.Impl` is
            Head::Impl(_) => return through(self.implementation_reach()?, Step::Metatype),
            Head::Structural(view) => view,
        };
        if view.ty == self.db.bottom() {
            return Ok(());
        }
        if view.ty == self.db.top() {
            return Err(Issue::Contradiction(Contradiction::Outside));
        }
        if self.rigid(view.ty)?.is_some() {
            return match self.abstract_bound(Abstract::Rigid(view.ty)) {
                Some((bound, step)) => through(bound, step),
                None => Err(Issue::Contradiction(Contradiction::Rigid)),
            };
        }
        match self.db.ty(view.ty) {
            Type::Function(function) => {
                self.call_function(obligation, call, view, function);
                Ok(())
            }
            Type::Quantified { binders, body } => {
                let others = [
                    Some(call.arguments),
                    Some(call.result),
                    call.input,
                    call.output,
                ];
                let others: Vec<Term> = others.into_iter().flatten().collect();
                let fixed = self.call_channels(binders, *body, call);
                let environment =
                    self.instantiate_binders(view, binders, &fixed, &others, obligation)?;
                through(self.view(*body, environment), Step::Instantiation)
            }
            Type::Overloaded { overloads, .. } => {
                // A lone overload is always chosen, so what doesn't fit it is
                // diagnosed as for any function
                if let &[overload] = &overloads[..] {
                    return through(view.child(overload), Step::Overload(0));
                }
                let calls: Vec<Call> = overloads
                    .iter()
                    .map(|&ty| Call {
                        callee: view.child(ty),
                        ..call
                    })
                    .collect();
                // Only what's passed chooses, as its twin says it: a trial's
                // channels fit any, and the call's are judged of the overload
                // chosen
                let any = Some(self.closed(self.db.bottom()));
                let selections = calls
                    .iter()
                    .map(|&call| Call {
                        arguments: self.twin(call.arguments),
                        result: self.closed(self.db.top()),
                        input: any,
                        output: any,
                        ..call
                    })
                    .collect();
                let none = Issue::Contradiction(Contradiction::NoOverload);
                self.choose_call(obligation, calls, Some(selections), Step::Overload, none)
            }
            // Each member may be the callee
            Type::Union(members) => {
                self.conflicting(members)?;
                let mut derived = Vec::new();
                for (index, &member) in members.iter().enumerate() {
                    let (callee, step) = match member {
                        UnionMember::Type(ty) => (view.child(ty), Step::UnionMember(index)),
                        // A projection is called as what it evaluates or
                        // widens to
                        _ => self
                            .actual_member(view, member, index)?
                            .ok_or(Residual::Unsupported("an unevaluated projection"))?,
                    };
                    derived.push((callee, step));
                }
                for (callee, step) in derived {
                    through(callee, step)?;
                }
                Ok(())
            }
            // A literal is called as its class
            Type::Literal(literal) => {
                let intrinsic = literal.intrinsic();
                let backing = self
                    .db
                    .intrinsic(intrinsic)
                    .ok_or(Residual::MissingIntrinsic(intrinsic))?;
                through(self.closed(backing), Step::IntrinsicBacking(intrinsic))
            }
            _ => Err(Residual::Unsupported("these structural types").into()),
        }
    }

    /// The signature a call reached and, if it chose one of an overloaded
    /// function's signatures to reach it, its index: the callee of the call it
    /// derived that relates its arguments to a function's parameters. `None`
    /// until it's reduced that far, and for a dynamic callee or one that
    /// reaches several, as a union's members do.
    pub(crate) fn called(&self, obligation: ObligationId) -> Option<(Term, Option<usize>)> {
        let mut at = obligation;
        let mut overload = None;
        let mut seen = vec![at];
        loop {
            let Relation::Call(call) = self.relation(at) else {
                return None;
            };
            let mut next = None;
            for dependency in self.dependencies(at) {
                match dependency.step {
                    Step::Arguments => return Some((call.callee, overload)),
                    Step::Instantiation
                    | Step::Overload(_)
                    | Step::Callable(_)
                    | Step::RigidBound
                    | Step::SkolemBound
                    | Step::IntrinsicBacking(_)
                    | Step::Metatype => match next {
                        Some((child, _)) if child != dependency.obligation => return None,
                        _ => next = Some((dependency.obligation, dependency.step)),
                    },
                    _ => {}
                }
            }
            let (child, step) = next?;
            if let Step::Overload(index) = step {
                overload = Some(index);
            }
            if seen.contains(&child) {
                return None;
            }
            seen.push(child);
            at = child;
        }
    }

    /// Whether a call's callee is intensionally diverging: every function
    /// signature the call reaches declares `-> Never` (rather than a generic
    /// or projected return type that later instantiated to bottom).
    pub(crate) fn diverges(&self, obligation: ObligationId) -> bool {
        self.diverges_at(obligation, &mut Vec::new())
    }

    fn diverges_at(&self, obligation: ObligationId, seen: &mut Vec<ObligationId>) -> bool {
        if seen.contains(&obligation) {
            return false;
        }
        seen.push(obligation);
        let Relation::Call(call) = self.relation(obligation) else {
            return false;
        };
        let mut union = Vec::new();
        let mut next = None;
        for dependency in self.dependencies(obligation) {
            match dependency.step {
                Step::Arguments => {
                    return matches!(
                        self.head(call.callee),
                        Ok(Head::Structural(view))
                            if matches!(self.db.ty(view.ty), Type::Function(func) if func.diverges)
                    );
                }
                Step::UnionMember(_) => union.push(dependency.obligation),
                Step::Instantiation
                | Step::Overload(_)
                | Step::Callable(_)
                | Step::RigidBound
                | Step::SkolemBound
                | Step::IntrinsicBacking(_)
                | Step::Metatype => match next {
                    Some(child) if child != dependency.obligation => return false,
                    _ => next = Some(dependency.obligation),
                },
                _ => {}
            }
        }
        if !union.is_empty() {
            return union.into_iter().all(|child| self.diverges_at(child, seen));
        }
        next.is_some_and(|child| self.diverges_at(child, seen))
    }

    /// The implicit binders a call's own channels fill, by slot: the caller
    /// supplies its channels, so they're never inferred. An omitted one is
    /// gradual.
    fn call_channels(&self, binders: &[Binder], body: TypeId, call: Call) -> Vec<(usize, Term)> {
        let Type::Function(function) = self.db.ty(body) else {
            return Vec::new();
        };
        let channel = |term: Option<Term>| term.unwrap_or_else(|| self.closed(self.db.unknown()));
        [(function.input, call.input), (function.output, call.output)]
            .into_iter()
            .filter_map(|(own, given)| match self.db.ty(own?) {
                &Type::Bound { reference, .. }
                    if reference.depth == 0
                        && binders
                            .get(usize::from(reference.slot))
                            .is_some_and(|binder| binder.binding == Binding::Implicit) =>
                {
                    Some((usize::from(reference.slot), channel(given)))
                }
                _ => None,
            })
            .collect()
    }

    /// Derive a call's arguments below a function's parameters and its result
    /// below the call's. The ambient channels are implicit arguments; an omitted
    /// one is gradual.
    fn call_function(
        &self,
        obligation: ObligationId,
        call: Call,
        view: TypeView,
        function: &Function,
    ) {
        self.derive(
            obligation,
            call.arguments,
            view.child(function.params),
            Step::Arguments,
        );
        self.derive(
            obligation,
            view.child(function.result),
            call.result,
            Step::Return,
        );
        // A result that selects by a key is exposed, so a key its schema doesn't
        // admit is reported though nothing uses the result
        if let Type::Union(members) = self.db.ty(function.result)
            && members.iter().any(|member| member.key().is_some())
        {
            self.derive(
                obligation,
                self.closed(self.db.bottom()),
                view.child(function.result),
                Step::Return,
            );
        }
        let channel = |term: Option<Term>| term.unwrap_or_else(|| self.closed(self.db.unknown()));
        let own = |ty: Option<TypeId>| ty.map(|ty| view.child(ty));
        if call.input.is_some() || function.input.is_some() {
            let accepted = channel(own(function.input));
            self.derive(obligation, channel(call.input), accepted, Step::Input);
        }
        if call.output.is_some() || function.output.is_some() {
            let accepted = channel(own(function.output));
            self.derive(obligation, channel(call.output), accepted, Step::Output);
        }
    }

    /// Call a nominal value or a metatype through the signatures it's called
    /// with, chosen by trials when it has several
    fn call_nominal(
        &self,
        obligation: ObligationId,
        call: Call,
        callee: Head,
    ) -> Result<(), Issue> {
        let Some(signatures) = self.call_signatures(callee)? else {
            return Ok(());
        };
        let calls = signatures
            .into_interface()
            .into_iter()
            .map(|callee| Call { callee, ..call })
            .collect();
        let none = Issue::Contradiction(Contradiction::NoOverload);
        self.choose_call(obligation, calls, None, Step::Callable, none)
    }
}
