//! Joins and widening of closed types, for flow state.
//!
//! A join is a union with subsumption: a member below another member is dropped.
//! Consistency with the dynamic type isn't antisymmetric, so a member containing
//! `Unknown` neither subsumes nor is subsumed, and `Unknown` itself absorbs the
//! join. A comparison that isn't proven keeps both members.
//!
//! Joining alone doesn't converge on a type that keeps growing, such as `x = [x]`
//! in a loop. [`Widening`] counts a flow variable's increases at a widening point
//! and widens in two stages: first to the least ancestor its union's members
//! share, then to `Unknown`. Sharing only `Value` widens to `Unknown` directly,
//! since a static top would make every later use a contradiction. A strict
//! unit's solver widens to `Value` instead, and those contradictions ask for an
//! annotation.
//!
//! Narrowing by a condition's relations is in [`super::narrow`].

use super::*;

/// Increases a variable's join may make at a widening point before each stage
pub(crate) const WIDENING_LIMIT: u32 = 3;

/// A flow variable's widening state at one widening point
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Widening {
    increases: u32,
}

impl Widening {
    /// Join `new` into `old`, widening once the join has grown too many times
    pub(crate) fn join(&mut self, solver: &Solver<'_>, old: TypeId, new: TypeId) -> TypeId {
        let joined = solver.lub(old, new);
        if joined == old {
            return old;
        }
        self.increases += 1;
        let top = match solver.ctx.settings.sound_bodies() {
            true => solver.db.top(),
            false => solver.db.unknown(),
        };
        if self.increases > 2 * WIDENING_LIMIT {
            top
        } else if self.increases > WIDENING_LIMIT {
            solver.common_supertype(joined).unwrap_or(top)
        } else {
            joined
        }
    }
}

/// A join being built: its members, indexed so that a member joined in is
/// compared only with those it may be below or above
#[derive(Default)]
struct Joined {
    /// The members, `None` where one was dropped
    members: Vec<Option<UnionMember>>,
    /// Where each member is
    positions: FxHashMap<UnionMember, usize>,
    /// Where the member with each regular literal is, fresh or regular: a join
    /// holds at most one of each
    literals: FxHashMap<TypeId, usize>,
    /// Where the members that are compared and aren't literals are
    others: Vec<usize>,
}

impl Joined {
    /// Add a member, with its literal's regular twin if it's a literal, and
    /// whether it's compared
    fn push(&mut self, member: UnionMember, regular: Option<TypeId>, comparable: bool) {
        let index = self.members.len();
        self.members.push(Some(member));
        self.positions.insert(member, index);
        match regular {
            Some(regular) => {
                self.literals.entry(regular).or_insert(index);
            }
            None if comparable => self.others.push(index),
            None => {}
        }
    }

    /// Put a regular literal in place of its fresh twin
    fn replace(&mut self, index: usize, member: UnionMember) {
        let old = self.members[index].replace(member).expect("a member");
        self.positions.remove(&old);
        self.positions.insert(member, index);
    }

    /// Drop a member
    fn remove(&mut self, index: usize, regular: Option<TypeId>) {
        let old = self.members[index].take().expect("a member");
        self.positions.remove(&old);
        match regular {
            Some(regular) => {
                if self.literals.get(&regular) == Some(&index) {
                    self.literals.remove(&regular);
                }
            }
            None => self.others.retain(|&other| other != index),
        }
    }
}

impl Solver<'_> {
    /// The join of two closed types (see [`Self::join_all`])
    pub(crate) fn lub(&self, a: TypeId, b: TypeId) -> TypeId {
        self.join_all([a, b]).expect("two types")
    }

    /// The join of closed types: their union, without members that are below
    /// another member. `None` without any. The first's members are taken as a
    /// join leaves them, none below another, so only the others' are compared,
    /// each with the members joined before it that it may be below or above.
    /// Distinct literals are neither, so a literal is compared only with the
    /// members that aren't literals and its own fresh or regular twin: a join
    /// of many literals is linear in their number.
    pub(crate) fn join_all(&self, types: impl IntoIterator<Item = TypeId>) -> Option<TypeId> {
        let unknown = UnionMember::Type(self.db.unknown());
        let below = |x: TypeId, y: TypeId| self.probe(x, y) == Ok(Status::Proven);
        let comparable = |member: UnionMember| match member {
            UnionMember::Type(ty) => (!self.db.contains_unknown(ty)).then_some(ty),
            _ => None,
        };
        let regular = |member: UnionMember| match member {
            UnionMember::Type(ty) if self.db.literal(ty).is_some() => Some(self.db.regular(ty)),
            _ => None,
        };
        let mut types = types.into_iter();
        let mut joined = Joined::default();
        for member in self.union_members(types.next()?) {
            if member == unknown {
                return Some(self.db.unknown());
            }
            joined.push(member, regular(member), comparable(member).is_some());
        }
        for ty in types {
            for member in self.union_members(ty) {
                if member == unknown {
                    return Some(self.db.unknown());
                }
                if joined.positions.contains_key(&member) {
                    continue;
                }
                let class = regular(member);
                let twin = class.and_then(|class| joined.literals.get(&class).copied());
                // A regular literal replaces its fresh twin, as normalization
                // keeps it
                if let Some(twin) = twin
                    && Some(member) == class.map(UnionMember::Type)
                {
                    joined.replace(twin, member);
                    continue;
                }
                let Some(ty) = comparable(member) else {
                    joined.push(member, class, false);
                    continue;
                };
                let candidates: Vec<usize> = match class {
                    Some(_) => joined.others.iter().copied().chain(twin).collect(),
                    None => joined
                        .others
                        .iter()
                        .copied()
                        .chain(joined.literals.values().copied())
                        .collect(),
                };
                let kept = |index: usize| {
                    let member = joined.members[index].expect("a member");
                    comparable(member).expect("a compared member")
                };
                let diverges = |ty: TypeId| match self.db.ty(ty) {
                    Type::Function(func) => func.diverges,
                    Type::Quantified { body, .. } => {
                        matches!(self.db.ty(*body), Type::Function(func) if func.diverges)
                    }
                    _ => false,
                };
                if let Some(&index) = candidates.iter().find(|&&index| below(ty, kept(index))) {
                    // Two mutually-subtyping functions differing only in
                    // `diverges` join to the non-diverging one, regardless of order
                    if !diverges(ty) && diverges(kept(index)) && below(kept(index), ty) {
                        joined.replace(index, member);
                    }
                    continue;
                }
                let dropped: Vec<(usize, Option<TypeId>)> = candidates
                    .into_iter()
                    .filter(|&index| below(kept(index), ty))
                    .map(|index| (index, regular(joined.members[index].expect("a member"))))
                    .collect();
                for (index, regular) in dropped {
                    joined.remove(index, regular);
                }
                joined.push(member, class, true);
            }
        }
        let members: Vec<UnionMember> = joined.members.into_iter().flatten().collect();
        Some(self.db.intern(Type::Union(members.into())))
    }

    /// The members of a closed type, as a union's
    pub(super) fn union_members(&self, ty: TypeId) -> Vec<UnionMember> {
        match self.db.ty(ty) {
            Type::Union(members) => members.to_vec(),
            _ => vec![UnionMember::Type(ty)],
        }
    }

    /// The least ancestor a union's members share, other than `Value`, with its
    /// arguments combined by variance. `None` when there is none, or it can't be
    /// found. A type other than a union is its own.
    pub(crate) fn common_supertype(&self, ty: TypeId) -> Option<TypeId> {
        let Type::Union(members) = self.db.ty(ty) else {
            return Some(ty);
        };
        let starts = members
            .iter()
            .map(|member| match *member {
                UnionMember::Type(ty) => self.start(ty).ok().flatten(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let mut candidates = Vec::new();
        self.preorder(
            starts.first()?.clone(),
            &mut FxHashSet::default(),
            0,
            &mut |visited| {
                if let Visited::Nominal(nominal) = visited
                    && !candidates.contains(&nominal.declaration)
                {
                    candidates.push(nominal.declaration);
                }
                Ok(None::<()>)
            },
        )
        .ok()?;
        let shared: Vec<_> = candidates
            .into_iter()
            .filter_map(|decl| self.shared(decl, &starts).map(|ty| (decl, ty)))
            .collect();
        // A shared ancestor above another isn't least; of those left, as a
        // diamond can leave several, the first in MRO order is taken
        let minimal = shared.iter().find(|&&(decl, _)| {
            shared.iter().all(|&(other, _)| {
                other == decl
                    || !matches!(
                        self.ancestor(self.bare(other), decl, &mut FxHashSet::default(), 0),
                        Ok(Some(_))
                    )
            })
        })?;
        Some(minimal.1)
    }

    /// Where a member's ancestors start: its nominal head, a literal's or a
    /// function's class, or a rigid's bound's
    pub(super) fn start(&self, ty: TypeId) -> Result<Option<Nominal>, Issue> {
        let mut term = self.closed(ty);
        for depth in 0.. {
            self.depth(depth)?;
            // A metatype's ancestors are `Type[C]`'s
            let view = match self.widened_head(term)? {
                Head::Nominal(nominal) => return Ok(Some(nominal)),
                Head::Meta(_) | Head::Impl(_) => unreachable!("a metatype is widened"),
                Head::Infer(_) | Head::Skolem(_) => return Ok(None),
                Head::Structural(view) => view,
            };
            let mut body = view.ty;
            while let Type::Quantified { body: inner, .. } = self.db.ty(body) {
                body = *inner;
            }
            let intrinsic = match self.db.ty(body) {
                Type::Function(_) => {
                    let Some(class) = self.db.func_class(view.ty) else {
                        return Ok(None);
                    };
                    term = self.view(class, view.environment);
                    continue;
                }
                Type::Literal(literal) => literal.intrinsic(),
                Type::Rigid { .. } => {
                    self.rigid(view.ty)?;
                    match self.abstract_bound(Abstract::Rigid(view.ty)) {
                        Some((bound, _)) => {
                            term = bound;
                            continue;
                        }
                        None => return Ok(None),
                    }
                }
                _ => return Ok(None),
            };
            let Some(class) = self.db.intrinsic(intrinsic) else {
                return Ok(None);
            };
            term = self.closed(class);
        }
        unreachable!()
    }

    /// A declaration as the head of its own ancestor walk. Its arguments are
    /// irrelevant, since only whether it reaches another declaration is asked,
    /// but its supertypes are viewed in their environment.
    pub(super) fn bare(&self, decl: DeclId) -> Nominal {
        let arguments: Vec<Term> = self
            .decl_binders(decl)
            .iter()
            .map(|binder| self.closed(self.db.unknown_of(binder.kind)))
            .collect();
        let environment = match arguments.is_empty() {
            true => EnvironmentId::new(0),
            false => self.intern_environment(EnvironmentId::new(0), arguments.clone()),
        };
        Nominal {
            declaration: decl,
            arguments,
            environment,
        }
    }

    /// `decl` applied to the combination of each start's arguments for it, when
    /// every start reaches it and the arguments combine
    fn shared(&self, decl: DeclId, starts: &[Nominal]) -> Option<TypeId> {
        let binders = self.decl_binders(decl);
        if binders.iter().any(|b| b.binding != Binding::Positional) {
            return None;
        }
        let mut arguments: Vec<Vec<TypeId>> = vec![Vec::new(); binders.len()];
        for start in starts {
            let found = self
                .ancestor(start.clone(), decl, &mut FxHashSet::default(), 0)
                .ok()??;
            for (slot, term) in found.arguments.into_iter().enumerate() {
                arguments[slot].push(self.reify(term).ok()?);
            }
        }
        let base = self.db.intern(Type::Decl(decl));
        if binders.is_empty() {
            return Some(base);
        }
        let args = binders
            .iter()
            .zip(arguments)
            .map(|(binder, args)| self.combine(binder, &args).map(Argument::Positional))
            .collect::<Option<_>>()?;
        Some(self.db.intern(Type::Apply {
            base,
            args,
            kind: Kind::Type,
        }))
    }

    /// Combine the arguments a binder receives from each member, by its variance
    fn combine(&self, binder: &Binder, args: &[TypeId]) -> Option<TypeId> {
        let (&first, rest) = args.split_first()?;
        let same = rest.iter().all(|&arg| arg == first);
        if same || binder.kind == Kind::Schema {
            return same.then_some(first);
        }
        match binder.variance {
            Variance::Covariant => self.join_all(args.iter().copied()),
            Variance::Contravariant => args.iter().copied().find(|&lowest| {
                args.iter()
                    .all(|&arg| self.probe(lowest, arg) == Ok(Status::Proven))
            }),
            Variance::Invariant => None,
        }
    }

    /// The meet of two closed types, where it needs no intersection: the lower
    /// of two that are ordered, and otherwise the dynamic type, or unresolved for
    /// a strict unit's solver. Unions meet member by member, so `Str | Int` and
    /// `Str | Bin` meet in `Str`, and need an intersection only where a pair of
    /// their members does. Two classes neither below the other share the
    /// values of a subclass of both, so they meet in the bottom type only when
    /// one is a literal, or final and doesn't reach the other, or when their
    /// nearest disjoint ancestors are unrelated, or when they reach a common
    /// class whose upcast arguments are disjoint at a carried binder.
    pub(super) fn meet(&self, a: TypeId, b: TypeId) -> Result<TypeId, Issue> {
        self.meet_at(a, b, &mut true, 0)
    }

    /// [`Self::meet`], clearing `exact` where it falls back to the dynamic type
    pub(super) fn meet_tracked(
        &self,
        a: TypeId,
        b: TypeId,
        exact: &mut bool,
    ) -> Result<TypeId, Issue> {
        self.meet_at(a, b, exact, 0)
    }

    /// [`Self::meet_tracked`], bounding mutual recursion through carried
    /// binders with `depth`
    pub(super) fn meet_at(
        &self,
        a: TypeId,
        b: TypeId,
        exact: &mut bool,
        depth: usize,
    ) -> Result<TypeId, Issue> {
        self.depth(depth)?;
        if a == b {
            return Ok(a);
        }
        let below = self.probe(a, b)?;
        if below == Status::Proven {
            return Ok(a);
        }
        let above = self.probe(b, a)?;
        if above == Status::Proven {
            return Ok(b);
        }
        // An exposed member exposes only itself, so this recurses one level
        let (left, right) = (self.exposed(a), self.exposed(b));
        if left.len() > 1 || right.len() > 1 {
            let bottom = self.db.bottom();
            let mut met = bottom;
            for &x in &left {
                for &y in &right {
                    let pair = self.meet_at(x, y, exact, depth + 1)?;
                    met = match (met == bottom, pair == bottom) {
                        (_, true) => met,
                        (true, false) => pair,
                        (false, false) => self.lub(met, pair),
                    };
                }
            }
            return Ok(met);
        }
        // A literal is one value, so one that isn't below a type is outside it,
        // whatever the type is: a protocol its class doesn't conform to, too
        let literal = self.db.literal(a).is_some() || self.db.literal(b).is_some();
        let disjoint = below == Status::Contradicted
            && above == Status::Contradicted
            && (literal
                || self.class_like(a)?
                    && self.class_like(b)?
                    && (self.final_outside(a, b) || self.final_outside(b, a))
                || self.disjoint_apart(a, b)
                || self.disjoint_carried(a, b, depth));
        match (disjoint, self.ctx.settings.sound_bodies()) {
            (true, _) => Ok(self.db.bottom()),
            (false, false) => {
                *exact = false;
                Ok(self.db.unknown())
            }
            (false, true) => {
                Err(Residual::Unsupported("a meet of types neither ordered nor disjoint").into())
            }
        }
    }

    /// Whether two types' classes reach a common class `C` whose upcast
    /// arguments are disjoint at some carried binder of `C`. Unknown when
    /// either has no class, or an ancestor search can't finish.
    fn disjoint_carried(&self, a: TypeId, b: TypeId, depth: usize) -> bool {
        if self.depth(depth).is_err() || self.spend().is_err() {
            return false;
        }
        let (Ok(Some(start_a)), Ok(Some(start_b))) = (self.start(a), self.start(b)) else {
            return false;
        };
        let mut seen = FxHashSet::default();
        let found = self.preorder(start_a, &mut FxHashSet::default(), 0, &mut |visited| {
            let Visited::Nominal(anc_a) = visited else {
                return Ok(None);
            };
            let decl = anc_a.declaration;
            if !seen.insert(decl) {
                return Ok(None);
            }
            let binders = self.decl_binders(decl);
            if !binders
                .iter()
                .any(|b| b.carried != crate::typeck::types::Carried::None)
            {
                return Ok(None);
            }
            let Ok(Some(anc_b)) =
                self.ancestor(start_b.clone(), decl, &mut FxHashSet::default(), 0)
            else {
                return Ok(None);
            };
            if self.disjoint_carried_args(anc_a, &anc_b, depth) {
                return Ok(Some(()));
            }
            Ok(None)
        });
        matches!(found, Ok(Some(())))
    }

    /// Whether two applications `a` and `b` of the same declaration are
    /// disjoint at some carried binder of that declaration.
    pub(super) fn disjoint_carried_args(&self, a: &Nominal, b: &Nominal, depth: usize) -> bool {
        debug_assert_eq!(a.declaration, b.declaration);
        if self.depth(depth).is_err() || self.spend().is_err() {
            return false;
        }
        let binders = self.decl_binders(a.declaration);
        for (binder, (&arg_a, &arg_b)) in binders.iter().zip(a.arguments.iter().zip(&b.arguments)) {
            if binder.carried == crate::typeck::types::Carried::None {
                continue;
            }
            let (Ok(arg_a), Ok(arg_b)) = (self.reify(arg_a), self.reify(arg_b)) else {
                continue;
            };
            let apart = match binder.kind {
                Kind::Type => self.disjoint_types_at(arg_a, arg_b, depth + 1),
                Kind::Schema => self.disjoint_schemas(arg_a, arg_b, depth + 1),
            };
            if apart {
                return true;
            }
        }
        false
    }

    /// Whether a type is a literal or an instance of a class. A class has values
    /// outside every class it doesn't reach, its own instances or those of a
    /// subclass inheriting only it, so it isn't below one. That doesn't make the
    /// two disjoint: a subclass of both is in each.
    pub(super) fn class_like(&self, ty: TypeId) -> Result<bool, Issue> {
        if self.db.literal(ty).is_some() {
            return Ok(true);
        }
        // A metatype's values are `Type`'s
        Ok(match self.widened_head(self.closed(ty))? {
            Head::Nominal(nominal) => {
                self.db.declaration(nominal.declaration).source.kind == DeclKind::Class
            }
            _ => false,
        })
    }

    /// Whether two types' classes have unrelated nearest disjoint ancestors.
    /// Unknown when either has none.
    fn disjoint_apart(&self, a: TypeId, b: TypeId) -> bool {
        let (Ok(Some(a)), Ok(Some(b))) = (self.start(a), self.start(b)) else {
            return false;
        };
        self.db.disjoint_apart(a.declaration, b.declaration)
    }

    /// Whether `actual` is an instance of a final class that doesn't reach
    /// `expected`'s class. A final class has no subclasses but those declared
    /// with it, so none of its values is also an instance of another class,
    /// however that class is applied. Unknown when either has no class, or the
    /// ancestor search can't finish.
    pub(super) fn final_outside(&self, actual: TypeId, expected: TypeId) -> bool {
        let (Ok(Some(actual)), Ok(Some(expected))) = (self.start(actual), self.start(expected))
        else {
            return false;
        };
        self.db.declaration(actual.declaration).source.is_final
            && self.reaches(&actual, expected.declaration) == Some(false)
    }
}
