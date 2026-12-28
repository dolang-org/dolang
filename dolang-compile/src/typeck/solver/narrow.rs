//! Narrowing of closed types by the relations a condition establishes.
//!
//! A variable's flow type is narrowed member by member against a class `C`, from
//! `Type[C]`, or a literal. The result is sound: it's always above the member's
//! true intersection with the target. An intersection that can't be represented
//! is over-approximated by the member or by `C`, and a reach that can't be proven
//! gives the conservative outcome: a member is kept by a negative relation and
//! becomes `C` by a positive one. A member becomes `C` applied to the member's
//! own arguments where they carry down soundly. A gradual unit's solver gives
//! the rest `Unknown`. A strict unit's gives a covariant binder its bound, of
//! either kind, and a contravariant type binder bottom, and keeps the member
//! where another binder leaves no sound argument. An empty result is bottom, making the edge
//! unreachable.
//!
//! A class marked `#[exhaustive]` has only its direct subclasses' instances, and
//! those exactly its own unless it's abstract. So where a negative relation rules
//! out a class some of an abstract one's cases reach, the member becomes the
//! others, each applied as above, and is dropped once none is left. A rigid is
//! kept as itself until then, since no type is both it and a case. A class that
//! isn't abstract is kept whole: no type is exactly it.
//!
//! A final class without binders, such as `Nil`, also excludes a member it isn't
//! below, as a structural protocol it doesn't conform to.
//!
//! Narrowing against `Func` keeps each function and each class that reaches
//! `Func`. `Func` is disjoint, so a class is dropped as any other is when their
//! nearest disjoint ancestors are unrelated. Any other class becomes the gradual
//! function type, since a subclass may reach `Func`.
//!
//! A class object typed `Type[X]` where `X` has no class to narrow by, as a
//! rigid hasn't, gives an instance type: a positive relation meets the type with
//! `X`, and a negative one keeps it, since the object may be a subclass's.
//!
//! A class's `(==)` may be user-defined, so a literal comparison strips only
//! other literals and keeps a class whole. `Nil`, `Bool` and `Sym` are the
//! exception: they're final and compare by built-in equality, so equality
//! reduces one of them to the literal, or drops it when the literal is of
//! another class. Inequality removes the literal from a `Nil` or `Bool` member,
//! whose values are all literals; `Sym` has no complement to narrow to.
//!
//! A destructuring pattern's mismatch drops each member the pattern always
//! matches, by the schema it unpacks as. Nothing is subtracted from a member's
//! schema.

use super::*;
use crate::typeck::cfg::Relation as Narrowing;

/// What a variable is narrowed against, as flow analysis evaluates an `Against`
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target<'a> {
    /// The class `C` of `Type[C]`, possibly generic and unapplied
    Class(DeclId),
    /// The instance type `X` of a `Type[X]` with no class to narrow by, such as
    /// a rigid. A positive relation meets with it, and a negative one keeps the
    /// type.
    Instance(TypeId),
    /// A literal type
    Literal(TypeId),
    /// A destructuring pattern, through `unpack`, the `Unpack` declaration. Only
    /// its mismatch narrows, dropping each member the pattern always matches.
    Shape {
        unpack: DeclId,
        pattern: &'a PatternShape,
    },
}

/// A union member, as narrowing sees it
enum Member {
    Unknown,
    Top,
    Literal(Literal, Option<Nominal>),
    /// Its class, or a bound rigid's bound's
    Class(Nominal),
    /// An unbounded rigid, or a type whose class can't be found
    Opaque,
}

impl Solver<'_> {
    /// Narrow a closed type by `relation` against `target`, or by its negation
    pub(crate) fn narrow(
        &self,
        ty: TypeId,
        relation: Narrowing,
        negated: bool,
        target: Target<'_>,
    ) -> TypeId {
        let literal = match target {
            Target::Class(_) => None,
            Target::Instance(instance) => {
                return match negated {
                    true => ty,
                    false => self.refine(ty, instance),
                };
            }
            Target::Shape { unpack, pattern } => {
                return match negated {
                    true => self.mismatched(ty, unpack, pattern),
                    false => ty,
                };
            }
            Target::Literal(literal) => match self.db.literal(literal) {
                Some(literal) => Some(literal),
                None => return ty,
            },
        };
        let mut members = Vec::new();
        self.exposed_members(ty, &mut FxHashSet::default(), &mut members);
        let mut result = self.db.bottom();
        for member in members {
            // A projection's members are unknown, so it's kept
            let member = match member {
                UnionMember::Type(member) => member,
                _ => {
                    let pack = self.db.intern(Type::Union(vec![member].into()));
                    result = self.lub(result, pack);
                    continue;
                }
            };
            let narrowed = match (target, literal) {
                (Target::Class(class), _) => self.narrow_class(member, relation, negated, class),
                (_, Some(literal)) => {
                    assert_eq!(relation, Narrowing::Exact, "narrowing below a literal");
                    self.narrow_literal(member, negated, literal)
                }
                (Target::Literal(_), None)
                | (Target::Instance(_), _)
                | (Target::Shape { .. }, _) => unreachable!(),
            };
            if let Some(narrowed) = narrowed {
                result = self.lub(result, narrowed);
            }
        }
        result
    }

    /// A type without the members a pattern always matches, as its mismatch
    /// leaves it. Only whole members are dropped.
    fn mismatched(&self, ty: TypeId, unpack: DeclId, pattern: &PatternShape) -> TypeId {
        let mut members = Vec::new();
        self.exposed_members(ty, &mut FxHashSet::default(), &mut members);
        let mut result = self.db.bottom();
        for member in members {
            let kept = match member {
                UnionMember::Type(member) if self.guaranteed(member, unpack, pattern) => continue,
                UnionMember::Type(member) => member,
                _ => self.db.intern(Type::Union(vec![member].into())),
            };
            result = self.lub(result, kept);
        }
        result
    }

    /// Whether two closed types share no value: each pair of their exposed members
    /// meets in the bottom type (or is separated by a rigid's bound)
    pub(crate) fn disjoint_types(&self, a: TypeId, b: TypeId) -> bool {
        self.disjoint_types_at(a, b, 0)
    }

    /// [`Self::disjoint_types`], bounding recursion with `depth`
    pub(super) fn disjoint_types_at(&self, a: TypeId, b: TypeId, depth: usize) -> bool {
        if self.depth(depth).is_err() {
            return false;
        }
        let (a, b) = (self.exposed(a), self.exposed(b));
        a.iter()
            .all(|&a| b.iter().all(|&b| self.member_disjoint_at(a, b, depth)))
    }

    /// Whether two exposed members share no value at `depth`: they meet in the
    /// bottom type, or a rigid's bound is disjoint from the other side
    fn member_disjoint_at(&self, a: TypeId, b: TypeId, depth: usize) -> bool {
        if self.member_meet_at(a, b, depth) == Some(self.db.bottom()) {
            return true;
        }
        let bounds = |ty: TypeId| match self.db.ty(ty) {
            Type::Rigid { .. } if matches!(self.rigid(ty), Ok(Some(_))) => {
                Some(self.rigid_bounds(ty))
            }
            _ => None,
        };
        if let Some(of_a) = bounds(a)
            && of_a
                .into_iter()
                .any(|(bound, _)| self.disjoint_types_at(bound, b, depth + 1))
        {
            return true;
        }
        if let Some(of_b) = bounds(b)
            && of_b
                .into_iter()
                .any(|(bound, _)| self.disjoint_types_at(a, bound, depth + 1))
        {
            return true;
        }
        false
    }

    /// A fact met with `bound`, a closed type known to hold the same value on its
    /// own, member by member. Where two members are neither ordered nor disjoint,
    /// `bound`'s is kept, which is above their meet: a fact's member the solver
    /// can't relate to a member of `bound` most likely lies outside it, as a
    /// function type does beside a class.
    pub(crate) fn refine(&self, fact: TypeId, bound: TypeId) -> TypeId {
        let bound = self.exposed(bound);
        let mut result = self.db.bottom();
        for member in self.exposed(fact) {
            for &other in &bound {
                let met = self.member_meet(member, other).unwrap_or(other);
                result = self.lub(result, met);
            }
        }
        result
    }

    /// A type's exposed members, each as a type of its own
    pub(super) fn exposed(&self, ty: TypeId) -> Vec<TypeId> {
        let mut members = Vec::new();
        self.exposed_members(ty, &mut FxHashSet::default(), &mut members);
        members
            .into_iter()
            .map(|member| match member {
                UnionMember::Type(member) => member,
                member => self.db.intern(Type::Union(vec![member].into())),
            })
            .collect()
    }

    /// The meet of two members, as [`Self::meet`] finds it; `None` when they're
    /// neither ordered nor disjoint, or either is dynamic
    fn member_meet(&self, a: TypeId, b: TypeId) -> Option<TypeId> {
        self.member_meet_at(a, b, 0)
    }

    /// [`Self::member_meet`], bounding recursion with `depth`
    fn member_meet_at(&self, a: TypeId, b: TypeId, depth: usize) -> Option<TypeId> {
        let unknown = self.db.unknown();
        if a == unknown || b == unknown {
            return None;
        }
        self.meet_at(a, b, &mut true, depth)
            .ok()
            .filter(|&met| met != unknown)
    }

    /// A type's union members, with each transparent alias of a union, the whole
    /// or a member, replaced by its alternatives. An alias can hide alternatives
    /// a relation drops, as `A` in `A | :GZIP:` does `:TAR:` and `:ZIP:`, or whose
    /// class test preserves their own type arguments, as `FmtSegment[V]` does.
    /// A projection is replaced by what it evaluates to, as `Entries[...S]` is
    /// once a transparent declaration's schema `S` is exposed.
    fn exposed_members(
        &self,
        ty: TypeId,
        exposed: &mut FxHashSet<TypeId>,
        members: &mut Vec<UnionMember>,
    ) {
        for member in self.union_members(ty) {
            if let UnionMember::Type(alias) = member
                && let Ok(Head::Structural(view)) = self.head(self.closed(alias))
                && matches!(self.db.ty(view.ty), Type::Union(_))
                && exposed.insert(alias)
                && let Ok(body) = self.reify(Term::View(view))
            {
                self.exposed_members(body, exposed, members);
            } else if member.projected().is_some()
                && let Some(projected) = self.evaluated_member(member)
                && exposed.insert(projected)
            {
                self.exposed_members(projected, exposed, members);
            } else {
                members.push(member);
            }
        }
    }

    /// A closed projection member evaluated alone (see [`Self::evaluate`]), or
    /// `None` if it's stuck or can't be evaluated
    fn evaluated_member(&self, member: UnionMember) -> Option<TypeId> {
        let view = TypeView {
            ty: self.db.intern(Type::Union(vec![member].into())),
            environment: self.empty_environment(),
        };
        match self.evaluate(view, Approximation::Exact) {
            Ok(Evaluation::Exact(Term::View(evaluated)))
                if evaluated.environment == self.empty_environment() =>
            {
                Some(evaluated.ty)
            }
            _ => None,
        }
    }

    /// A member narrowed against a class, or `None` when it's dropped
    fn narrow_class(
        &self,
        kept: TypeId,
        relation: Narrowing,
        negated: bool,
        class: DeclId,
    ) -> Option<TypeId> {
        let seen = self.classify(kept);
        // An `Unknown` member stays dynamic as `C`
        let unknown = matches!(seen, Member::Unknown);
        let whole = || match unknown {
            true => self.apply_unknown(class),
            false => self.whole(class, kept),
        };
        match (relation, negated) {
            (Narrowing::Upper, false) => match seen {
                Member::Class(nominal) => match self.reaches(&nominal, class) {
                    Some(true) => Some(kept),
                    Some(false) if self.disjoint(&nominal, class) || self.excludes(class, kept) => {
                        None
                    }
                    _ => Some(self.below(class, &nominal, kept)),
                },
                Member::Literal(_, Some(nominal)) => match self.reaches(&nominal, class) {
                    Some(true) => Some(kept),
                    Some(false) => None,
                    None => Some(whole()),
                },
                Member::Literal(_, None) => Some(kept),
                Member::Unknown | Member::Top | Member::Opaque => Some(whole()),
            },
            (Narrowing::Upper, true) => match seen {
                Member::Class(nominal) | Member::Literal(_, Some(nominal))
                    if self.reaches(&nominal, class) == Some(true) =>
                {
                    None
                }
                Member::Class(nominal) => {
                    let left = self.without(&nominal, kept, class);
                    // Its cases may be a rigid's bound's
                    let rigid = !matches!(self.head(self.closed(kept)), Ok(Head::Nominal(_)));
                    left.map(|left| if rigid { kept } else { left })
                }
                _ => Some(kept),
            },
            (Narrowing::Exact, false) => match seen {
                Member::Class(nominal) if nominal.declaration == class => Some(kept),
                Member::Class(nominal) => match self.descent(class, nominal.declaration) {
                    Ok(Some(_)) => Some(self.below(class, &nominal, kept)),
                    // An instance of exactly `C` is a member's only if `C` reaches it
                    Ok(None) => None,
                    Err(_) => Some(whole()),
                },
                Member::Literal(_, Some(nominal)) => (nominal.declaration == class).then_some(kept),
                Member::Literal(_, None) => Some(kept),
                Member::Unknown | Member::Top | Member::Opaque => Some(whole()),
            },
            (Narrowing::Exact, true) => match seen {
                // A literal's class is exactly its intrinsic
                Member::Literal(_, Some(nominal)) if nominal.declaration == class => None,
                _ => Some(kept),
            },
        }
    }

    /// `kept`, whose class `nominal` doesn't reach `class`, without the cases that
    /// do if it's exhaustive and abstract, or `None` if it has no others. It's
    /// unchanged if none does, or if an argument for another can't be found.
    fn without(&self, nominal: &Nominal, kept: TypeId, class: DeclId) -> Option<TypeId> {
        let decl = nominal.declaration;
        let cases = match self.db.subclasses(decl) {
            Some(cases) if self.db.declaration(decl).source.is_abstract => cases,
            _ => return Some(kept),
        };
        let mut left = self.db.bottom();
        let mut excluded = false;
        for &case in cases {
            if self.db.reaches_decl(case, class) {
                excluded = true;
                continue;
            }
            let below = self.below(case, nominal, kept);
            if below == kept {
                return Some(kept);
            }
            let remaining = match self.classify(below) {
                Member::Class(nominal) => self.without(&nominal, below, class),
                _ => Some(below),
            };
            excluded |= remaining != Some(below);
            if let Some(remaining) = remaining {
                left = self.lub(left, remaining);
            }
        }
        match excluded {
            true => (left != self.db.bottom()).then_some(left),
            false => Some(kept),
        }
    }

    /// A member narrowed by equality with a literal, or `None` when it's dropped
    fn narrow_literal(&self, kept: TypeId, negated: bool, target: &Literal) -> Option<TypeId> {
        match self.classify(kept) {
            Member::Literal(literal, _) => ((literal == *target) != negated).then_some(kept),
            Member::Class(nominal) if negated => {
                let is = |intrinsic| self.intrinsic_decl(intrinsic) == Some(nominal.declaration);
                match target {
                    // `Nil` and `Bool` hold only literals, with built-in equality
                    Literal::Nil if is(Intrinsic::Nil) => None,
                    &Literal::Bool(value) if is(Intrinsic::Bool) => {
                        Some(self.db.intern(Type::Literal(Literal::Bool(!value))))
                    }
                    _ => Some(kept),
                }
            }
            // A final built-in class's values compare by built-in equality, so
            // only the literal itself can equal one of them
            Member::Class(nominal) => {
                let builtin = [Intrinsic::Nil, Intrinsic::Bool, Intrinsic::Sym]
                    .into_iter()
                    .find(|&intrinsic| self.intrinsic_decl(intrinsic) == Some(nominal.declaration));
                match builtin {
                    Some(intrinsic) if intrinsic == target.intrinsic() => {
                        Some(self.db.intern(Type::Literal(target.clone())))
                    }
                    Some(_) => None,
                    None => Some(kept),
                }
            }
            _ => Some(kept),
        }
    }

    /// A member as narrowing sees it, through any transparent alias, as `Unset`
    /// in `@let Unset = :UNSET:` is the literal
    fn classify(&self, ty: TypeId) -> Member {
        let seen = match self.head(self.closed(ty)) {
            Ok(Head::Structural(view)) => view.ty,
            _ => ty,
        };
        match self.db.ty(seen) {
            Type::Unknown(_) => return Member::Unknown,
            Type::Top => return Member::Top,
            Type::Literal(literal) | Type::Fresh(literal) => {
                return Member::Literal(literal.clone(), self.start(ty).ok().flatten());
            }
            _ => {}
        }
        match self.start(ty) {
            Ok(Some(nominal)) => Member::Class(nominal),
            _ => Member::Opaque,
        }
    }

    /// Whether a class reaches `target`, or `None` when that can't be proven
    pub(super) fn reaches(&self, nominal: &Nominal, target: DeclId) -> Option<bool> {
        self.ancestor(nominal.clone(), target, &mut FxHashSet::default(), 0)
            .ok()
            .map(|found| found.is_some())
    }

    /// Whether a class that doesn't reach `class` provably has no instance of it:
    /// it is final, as `Nil`, `Bool` and `Sym` are, and `class` doesn't reach it
    /// either, or their nearest disjoint ancestors are unrelated. Another class
    /// may have a subclass that is also a `class`.
    fn disjoint(&self, nominal: &Nominal, class: DeclId) -> bool {
        let final_apart = self.db.declaration(nominal.declaration).source.is_final
            && matches!(self.descent(class, nominal.declaration), Ok(None));
        final_apart || self.db.disjoint_apart(nominal.declaration, class)
    }

    /// Whether a final class without binders, such as `Nil`, provably has no
    /// instance in a member: its instances are exactly the class's, so none is
    /// one if the class isn't below the member, by nominal or structural
    /// conformance alike
    fn excludes(&self, class: DeclId, member: TypeId) -> bool {
        self.db.declaration(class).source.is_final
            && self.decl_binders(class).is_empty()
            && matches!(
                self.probe(self.db.intern(Type::Decl(class)), member),
                Ok(Status::Contradicted)
            )
    }

    fn intrinsic_decl(&self, intrinsic: Intrinsic) -> Option<DeclId> {
        self.db.intrinsic_decl(intrinsic)
    }

    /// `class` applied to its own rigids, walked to `decl`: the arguments `decl`
    /// has there, or `None` when `class` doesn't reach it
    fn descent(&self, class: DeclId, decl: DeclId) -> Result<Option<Vec<TypeId>>, Issue> {
        let mut nested = self.nested(Nesting::Side)?;
        let environment = nested.rigid_environment(class);
        let arguments = self
            .db
            .rigids(class)
            .into_iter()
            .map(|ty| nested.closed(ty))
            .collect();
        let start = Nominal {
            declaration: class,
            arguments,
            environment,
        };
        nested
            .ancestor(start, decl, &mut FxHashSet::default(), 0)
            .and_then(|found| {
                found
                    .map(|found| {
                        found
                            .arguments
                            .into_iter()
                            .map(|term| nested.reify(term))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()
                    .map_err(Issue::from)
            })
    }

    /// `class` as a whole, for a member `kept` whose class says nothing of it.
    /// A gradual solver applies it to `Unknown`; a strict one approximates its
    /// arguments soundly, or keeps the member when it can't.
    fn whole(&self, class: DeclId, kept: TypeId) -> TypeId {
        if !self.ctx.settings.sound_bodies() {
            return self.apply_unknown(class);
        }
        self.approximate(class, &|_| None).unwrap_or(kept)
    }

    /// `class` applied to `carried`'s argument for each binder that has one, and
    /// for the rest a [sound argument](Solver::sound_argument); `None` when a
    /// binder has neither
    fn approximate(
        &self,
        class: DeclId,
        carried: &dyn Fn(usize) -> Option<TypeId>,
    ) -> Option<TypeId> {
        let base = self.db.intern(Type::Decl(class));
        let binders = self.decl_binders(class);
        if binders.is_empty() {
            return Some(base);
        }
        let args = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                carried(slot)
                    .or_else(|| self.sound_argument(binder, binders))
                    .map(Argument::Positional)
            })
            .collect::<Option<_>>()?;
        Some(self.db.intern(Type::Apply {
            base,
            args,
            kind: Kind::Type,
        }))
    }

    /// An argument every instance's own is below or above, as the binder varies
    /// (see [`Self::sound_item`])
    fn sound_argument(&self, binder: &Binder, binders: &[Binder]) -> Option<TypeId> {
        self.sound_item(binder.variance, binder, binders)
    }

    /// What every type or schema standing for `binder` is below or above, where
    /// it's used with `variance`, written without `Unknown`: a covariant use's
    /// is the binder's bound, or without one `Value` or the open schema, and a
    /// contravariant type's is the bottom. A bound that needs the other binders
    /// of its group isn't one, and there's no bottom schema.
    pub(super) fn sound_item(
        &self,
        variance: Variance,
        binder: &Binder,
        binders: &[Binder],
    ) -> Option<TypeId> {
        match (variance, binder.kind) {
            (Variance::Covariant, _) => {
                let unknowns: Vec<_> = binders
                    .iter()
                    .map(|binder| self.db.unknown_of(binder.kind))
                    .collect();
                let bound = match (self.db.binder_bound(binder, &unknowns), binder.kind) {
                    (Some(bound), _) => bound,
                    (None, Kind::Type) => return Some(self.db.top()),
                    (None, Kind::Schema) => self.db.rest_shape(Rest::All),
                };
                (!self.db.contains_unknown(bound)).then_some(bound)
            }
            (Variance::Contravariant, Kind::Type) => Some(self.db.bottom()),
            (Variance::Contravariant, Kind::Schema) | (Variance::Invariant, _) => None,
        }
    }

    /// `class`, which a value of `member` is an instance of, with the arguments
    /// that carry down from `member`, and the rest as for [`Solver::whole`]
    pub(super) fn below(&self, class: DeclId, member: &Nominal, kept: TypeId) -> TypeId {
        let binders = self.decl_binders(class);
        if binders.is_empty() {
            return self.whole(class, kept);
        }
        let member_binders = self.decl_binders(member.declaration);
        let (Ok(Some(descent)), Ok(arguments), false) = (
            self.descent(class, member.declaration),
            member
                .arguments
                .iter()
                .map(|&term| self.reify(term))
                .collect::<Result<Vec<_>, _>>(),
            member_binders.is_empty(),
        ) else {
            return self.whole(class, kept);
        };
        let rigids = self.db.rigids(class);
        let carried: Vec<Option<TypeId>> = binders
            .iter()
            .zip(rigids)
            .map(|(binder, rigid)| {
                // A value of `C[x]` is a `member[a]`; `C[a]` is above `C[x]` if
                // the member's binder is invariant or both vary alike
                let mut carried = descent
                    .iter()
                    .zip(&arguments)
                    .zip(member_binders.iter())
                    .filter(|&((&found, _), _)| found == rigid)
                    .map(|((_, &argument), member_binder)| {
                        (member_binder.variance == Variance::Invariant
                            || member_binder.variance == binder.variance)
                            .then_some(argument)
                    });
                let first = carried.next().flatten();
                first.filter(|&first| carried.all(|other| other == Some(first)))
            })
            .collect();
        if self.ctx.settings.sound_bodies() {
            return self
                .approximate(class, &|slot| carried[slot])
                .unwrap_or(kept);
        }
        let args = binders
            .iter()
            .zip(carried)
            .map(|(binder, carried)| {
                Argument::Positional(carried.unwrap_or_else(|| self.db.unknown_of(binder.kind)))
            })
            .collect();
        self.db.intern(Type::Apply {
            base: self.db.intern(Type::Decl(class)),
            args,
            kind: Kind::Type,
        })
    }

    /// `class` applied to `Unknown` for each binder
    fn apply_unknown(&self, class: DeclId) -> TypeId {
        let base = self.db.intern(Type::Decl(class));
        let binders = self.decl_binders(class);
        if binders.is_empty() {
            return base;
        }
        let args = binders
            .iter()
            .map(|binder| Argument::Positional(self.db.unknown_of(binder.kind)))
            .collect();
        self.db.intern(Type::Apply {
            base,
            args,
            kind: Kind::Type,
        })
    }
}
