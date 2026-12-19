//! Item projections: `IndexItem[S, K]`, `AssignItem[S, K]` and
//! `InsertItem[S, K]`, and the restrictions `Deletable[S, K]` and
//! `Clearable[S]`.
//!
//! A key selects items of a schema's keyed view (see [`Database::promoted`]),
//! where each position is keyed by its index. Each member of the key goes to the
//! literal item it is, if there is one. Otherwise it goes to the literal items
//! lying inside it and to the domains that own it, as an actual keyed item goes
//! to an expected schema's domains (see [`Solver::owning`]). An `Int` key
//! selects every fixed position, as it selects every varying one: an index out
//! of range is a runtime error, as an array's is. A negative literal counts from
//! the end of the positions, so before varying ones it may be any fixed one as
//! far back as it counts. `IndexItem` joins the selected values, what a read may
//! give, and `AssignItem` meets them, what a write must fit. A key member the
//! schema doesn't admit whole is unadmitted, as a literal index past the fixed
//! positions is. A keyed domain alongside positions that may hold an index
//! conflicts with them.
//!
//! `InsertItem` meets the values as `AssignItem` does, where each item its key
//! selects is keyed and repeated, as one more of it must be. `Deletable` is its
//! schema where each item its key selects is keyed and admits none, and
//! `Clearable` where every item admits none. Inserting or removing a position
//! shifts the positions after it, so it's admitted only past the fixed
//! positions, where every position is optional or a rest and all have the same
//! value, so that each fits where it moves. An insertion also needs a rest, or
//! the last position could move past the end. `PushItem` meets the values of
//! the positions past the fixed ones, any of which an appended position may
//! be, and needs a rest for the same reason.
//!
//! A rigid or skolem key is known only by its bounds, including those its
//! projections imply (see [`Database::implied_bounds`]), so it selects a value
//! only where every item one of them selects has that value. Otherwise an
//! `IndexItem` by it stays unevaluated, and is related by widening its key
//! toward the bound. Its restriction holds where it holds for a bound.
//!
//! A write relates to each value its key selects, so it needs no meet of them.
//! Elsewhere the meet is taken without intersection types: of two values, one
//! below the other gives the lower, and two that can't share a value give the
//! bottom type. Any other meet is the dynamic type, or unresolved for a strict
//! unit's solver.

use super::*;
use crate::typeck::r#type::Promoted;

/// How an item a key selects occurs in its schema
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Occurrence {
    /// A position, keyed by its index
    Position(Shift),
    /// A keyed item
    Keyed(Multiplicity),
    /// An item of the dynamic schema, or of an included one
    Unknown,
}

/// Which changes shifting the positions after a position admits
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shift {
    /// Whether the position is fixed, and so required
    fixed: bool,
    delete: bool,
    insert: bool,
}

impl Shift {
    /// A fixed position's, which no change admits
    const FIXED: Self = Self {
        fixed: true,
        delete: false,
        insert: false,
    };

    /// A varying position's: removing one moves each after it to the one
    /// before, which fits where every varying position is optional or a rest
    /// and has the same value. Inserting one also needs a rest, which the last
    /// position may move into.
    fn varying(promoted: &Promoted) -> Self {
        let delete = promoted.varying.windows(2).all(|pair| pair[0] == pair[1])
            && !promoted
                .varying_multiplicity
                .contains(&Multiplicity::Required);
        Self {
            fixed: false,
            delete,
            insert: delete
                && promoted
                    .varying_multiplicity
                    .contains(&Multiplicity::Repeated),
        }
    }
}

/// An item a key selects
#[derive(Clone, Copy, Debug)]
enum Selected {
    /// An item, with the key selecting it: its literal key if it has one, else
    /// the key's member
    Item {
        value: TypeId,
        occurrence: Occurrence,
        key: TypeId,
    },
    /// What a rigid member of the key selects, as its bounds do
    Rigid(TypeId),
}

/// A change to the items a key selects
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    /// Adding one more of each, as `InsertItem` does
    Insert,
    /// Removing each, as `Deletable` requires
    Delete,
}

impl Change {
    /// Whether an item occurring so admits the change
    fn admits(self, occurrence: Occurrence) -> bool {
        match (self, occurrence) {
            (_, Occurrence::Unknown) => true,
            (Self::Insert, Occurrence::Position(shift)) => shift.insert,
            (Self::Delete, Occurrence::Position(shift)) => shift.delete,
            (Self::Insert, Occurrence::Keyed(multiplicity)) => {
                multiplicity == Multiplicity::Repeated
            }
            (Self::Delete, Occurrence::Keyed(multiplicity)) => {
                multiplicity != Multiplicity::Required
            }
        }
    }

    /// The contradiction of a key selecting an item that doesn't admit it. A
    /// fixed position is required; any other position refuses by shifting.
    fn refused(self, occurrence: Occurrence, key: TypeId) -> Contradiction {
        match (self, occurrence) {
            (Self::Delete, Occurrence::Position(Shift { fixed: true, .. })) => {
                Contradiction::Required(key)
            }
            (_, Occurrence::Position(_)) => Contradiction::Shifted(key),
            (Self::Insert, _) => Contradiction::Unrepeatable(key),
            (Self::Delete, _) => Contradiction::Required(key),
        }
    }
}

impl Solver<'_> {
    /// A closed union with its item projections evaluated, or `None` if it has
    /// none
    pub(super) fn evaluate_items(&self, ty: TypeId) -> Result<Option<TypeId>, Issue> {
        let Type::Union(members) = self.db.ty(ty) else {
            return Ok(None);
        };
        if !members.iter().any(|member| member.solved()) {
            return Ok(None);
        }
        let variance = |intrinsic| self.schema_variance(intrinsic);
        let members = members
            .iter()
            .map(|&member| match member {
                UnionMember::IndexItem(schema, key) => Ok(UnionMember::Type(self.item(
                    schema,
                    key,
                    false,
                    variance(Intrinsic::IndexItem),
                )?)),
                UnionMember::AssignItem(schema, key) => Ok(UnionMember::Type(self.item(
                    schema,
                    key,
                    true,
                    variance(Intrinsic::AssignItem),
                )?)),
                UnionMember::InsertItem(schema, key) => {
                    self.changed(schema, key, Change::Insert)?;
                    Ok(UnionMember::Type(self.item(
                        schema,
                        key,
                        true,
                        variance(Intrinsic::InsertItem),
                    )?))
                }
                UnionMember::PushItem(schema) => {
                    let mut met = self.db.top();
                    for value in self.pushed(schema)? {
                        met = self.meet(met, value)?;
                    }
                    Ok(UnionMember::Type(met))
                }
                _ => Ok(member),
            })
            .collect::<Result<Vec<_>, Issue>>()?;
        Ok(Some(self.db.intern(Type::Union(members.into()))))
    }

    /// A union holding a skolem with its item projections evaluated, or `None`
    /// if it can't be. A skolem key is known only by its bounds, so it selects
    /// a value where every item one of its bounds selects has that value. What
    /// remains must be closed.
    pub(super) fn evaluate_skolem_items(&self, view: TypeView) -> Result<Option<TypeId>, Issue> {
        let Type::Union(members) = self.db.ty(view.ty) else {
            return Ok(None);
        };
        let mut replaced = Vec::with_capacity(members.len());
        for &member in members.iter() {
            let (Some(key), Some(schema)) = (member.key(), member.projected()) else {
                replaced.push(member);
                continue;
            };
            let Term::Skolem(id) = self.resolve(view.child(key))? else {
                replaced.push(member);
                continue;
            };
            let Ok(schema) = self.reify(view.child(schema)) else {
                return Ok(None);
            };
            let variance = member.intrinsic().map_or(Variance::Invariant, |intrinsic| {
                self.schema_variance(intrinsic)
            });
            let Ok(value) = self.bounded_item(schema, Abstract::Skolem(id), variance) else {
                return Ok(None);
            };
            if let UnionMember::InsertItem(..) = member {
                match self.bounded_change(schema, Abstract::Skolem(id), Change::Insert) {
                    Ok(()) => {}
                    Err(Issue::Residual(_)) => return Ok(None),
                    Err(issue) => return Err(issue),
                }
            }
            // A closed value means the same in the view's environment
            replaced.push(UnionMember::Type(value));
        }
        let replaced = self.db.intern(Type::Union(replaced.into()));
        Ok(self.reify(view.child(replaced)).ok())
    }

    /// A closed restriction's schema, if the restriction holds
    pub(super) fn restricted(
        &self,
        schema: TypeId,
        restriction: Restriction,
    ) -> Result<TypeId, Issue> {
        match restriction {
            Restriction::Deletable(key) => self.changed(schema, key, Change::Delete)?,
            Restriction::Clearable => self.clearable(schema)?,
        }
        Ok(schema)
    }

    /// A restriction by a skolem key with its schema, if it holds, or `None` if
    /// it can't be evaluated. A skolem key is known only by its bounds, so the
    /// restriction holds where it holds for one of them.
    pub(super) fn evaluate_skolem_restriction(
        &self,
        view: TypeView,
    ) -> Result<Option<TypeId>, Issue> {
        let Type::Restricted {
            schema,
            restriction: Restriction::Deletable(key),
        } = *self.db.ty(view.ty)
        else {
            return Ok(None);
        };
        let Term::Skolem(id) = self.resolve(view.child(key))? else {
            return Ok(None);
        };
        let Ok(schema) = self.reify(view.child(schema)) else {
            return Ok(None);
        };
        match self.bounded_change(schema, Abstract::Skolem(id), Change::Delete) {
            Ok(()) => Ok(Some(schema)),
            Err(Issue::Residual(_)) => Ok(None),
            Err(issue) => Err(issue),
        }
    }

    /// Check that each item of a schema a key selects admits a change
    pub(super) fn changed(&self, schema: TypeId, key: TypeId, change: Change) -> Result<(), Issue> {
        let variance = self.schema_variance(match change {
            Change::Insert => Intrinsic::InsertItem,
            Change::Delete => Intrinsic::Deletable,
        });
        for selected in self.selected_items(schema, key, variance)? {
            match selected {
                Selected::Item {
                    occurrence, key, ..
                } => {
                    if !change.admits(occurrence) {
                        return Err(Issue::Contradiction(change.refused(occurrence, key)));
                    }
                }
                Selected::Rigid(member) => {
                    self.bounded_change(schema, Abstract::Rigid(member), change)?
                }
            }
        }
        Ok(())
    }

    /// Check that each item of a schema a rigid or skolem key selects admits a
    /// change: those one of its bounds selects all do. Otherwise, why the first
    /// bound's don't.
    fn bounded_change(&self, schema: TypeId, key: Abstract, change: Change) -> Result<(), Issue> {
        let mut first = None;
        for (bound, _) in self.abstract_bounds(key) {
            let checked = self
                .reify(bound)
                .map_err(Issue::from)
                .and_then(|bound| self.changed(schema, bound, change));
            match checked {
                Ok(()) => return Ok(()),
                Err(issue) => {
                    first.get_or_insert(issue);
                }
            }
        }
        Err(first.unwrap_or_else(|| Residual::Unsupported("a key without a bound").into()))
    }

    /// Check that every item of a schema admits none, through its inclusions.
    /// A position's key is its index. An included schema that isn't known may
    /// hold anything.
    fn clearable(&self, schema: TypeId) -> Result<(), Issue> {
        let variance = self.schema_variance(Intrinsic::Clearable);
        let Some(promoted) = self.keyed_view(schema, variance)? else {
            return Ok(());
        };
        if !promoted.fixed.is_empty() {
            let first = self.db.intern(Type::Literal(Literal::Int(0)));
            return Err(Issue::Contradiction(Contradiction::Required(first)));
        }
        let required = promoted
            .keyed
            .iter()
            .find(|&&(multiplicity, _, _)| multiplicity == Multiplicity::Required);
        if let Some(&(_, key, _)) = required {
            let key = self.db.regular(key);
            return Err(Issue::Contradiction(Contradiction::Required(key)));
        }
        if promoted
            .opaque
            .iter()
            .any(|&opaque| !matches!(self.db.ty(opaque), Type::Unknown(_)))
        {
            return Err(Residual::Unsupported("a schema including a schema not yet known").into());
        }
        Ok(())
    }

    /// The value a rigid or skolem key selects from a schema: that of every item
    /// one of its bounds selects, where they all have it. Otherwise, why the
    /// first bound selects none.
    fn bounded_item(
        &self,
        schema: TypeId,
        key: Abstract,
        variance: Variance,
    ) -> Result<TypeId, Issue> {
        let mut first = None;
        for (bound, _) in self.abstract_bounds(key) {
            match self.selected_by_bound(schema, bound, variance) {
                Ok(value) => return Ok(value),
                Err(issue) => {
                    first.get_or_insert(issue);
                }
            }
        }
        Err(first.unwrap_or_else(|| Residual::Unsupported("a key without a bound").into()))
    }

    /// The value every item of a schema a bound selects has
    fn selected_by_bound(
        &self,
        schema: TypeId,
        bound: Term,
        variance: Variance,
    ) -> Result<TypeId, Issue> {
        let bound = self.reify(bound)?;
        let joined = self.item(schema, bound, false, variance)?;
        if joined != self.item(schema, bound, true, variance)? {
            return Err(Residual::Unsupported("a bounded key selecting different values").into());
        }
        Ok(joined)
    }

    /// The join, or with `meet` the meet, of the values of a schema's items a key
    /// selects. `variance` is how the projection takes the schema, as in
    /// [`Self::keyed_view`]
    fn item(
        &self,
        schema: TypeId,
        key: TypeId,
        meet: bool,
        variance: Variance,
    ) -> Result<TypeId, Issue> {
        let values = self.selected(schema, key, variance)?;
        if !meet {
            let members = values.into_iter().map(UnionMember::Type).collect();
            return Ok(self.db.intern(Type::Union(members)));
        }
        let mut met = self.db.top();
        for value in values {
            met = self.meet(met, value)?;
        }
        Ok(met)
    }

    /// The values of the positions of a closed schema that an appended position
    /// may be: those past its fixed positions, which need a rest
    pub(super) fn pushed(&self, schema: TypeId) -> Result<Vec<TypeId>, Issue> {
        let variance = self.schema_variance(Intrinsic::PushItem);
        let Some(promoted) = self.keyed_view(schema, variance)? else {
            return Ok(vec![self.db.unknown()]);
        };
        // An included schema not yet known may hold any position
        if let Some(&opaque) = promoted.opaque.first() {
            return match self.db.ty(opaque) {
                Type::Unknown(_) => Ok(vec![self.db.unknown()]),
                _ => Err(Residual::Unsupported("a schema including a schema not yet known").into()),
            };
        }
        if !promoted
            .varying_multiplicity
            .contains(&Multiplicity::Repeated)
        {
            return Err(Issue::Contradiction(Contradiction::Unextendable));
        }
        Ok(promoted.varying)
    }

    /// The values of a schema's items a key selects
    pub(super) fn selected(
        &self,
        schema: TypeId,
        key: TypeId,
        variance: Variance,
    ) -> Result<Vec<TypeId>, Issue> {
        // A read of a schema family reads whichever case it is. A case the key
        // selects nothing of is left out, as an optional item that's absent
        // is, unless every case is.
        if let Some(cases) = self.family_cases(schema, variance) {
            let mut values = Vec::new();
            let mut refused = None;
            for case in cases {
                match self.selected(case, key, variance) {
                    Ok(selected) => values.extend(selected),
                    Err(issue @ Issue::Contradiction(_)) => {
                        refused.get_or_insert(issue);
                    }
                    Err(issue) => return Err(issue),
                }
            }
            return match refused {
                Some(issue) if values.is_empty() => Err(issue),
                _ => Ok(values),
            };
        }
        self.selected_items(schema, key, variance)?
            .into_iter()
            .map(|selected| match selected {
                Selected::Item { value, .. } => Ok(value),
                // A rigid key is known only by its bounds. Where each item one
                // of them selects has the same value, the rigid selects that
                // value too.
                Selected::Rigid(member) => {
                    self.bounded_item(schema, Abstract::Rigid(member), variance)
                }
            })
            .collect()
    }

    /// A closed schema's keyed view, through its transparent declarations, or
    /// `None` for the dynamic schema. `variance` is how the projection taking
    /// the view takes the schema, which permits approximating it (see
    /// [`Self::exposed_schema`]).
    pub(super) fn keyed_view(
        &self,
        schema: TypeId,
        variance: Variance,
    ) -> Result<Option<Promoted>, Issue> {
        let schema = self.exposed_schema(schema, variance)?.unwrap_or(schema);
        if let Type::Unknown(_) = self.db.ty(schema) {
            return Ok(None);
        }
        match self.db.promoted(schema) {
            Promotion::Promoted(promoted) => {
                self.check_index_domains(&promoted)?;
                Ok(Some(promoted))
            }
            Promotion::Pending => {
                Err(Residual::Unsupported("a schema whose keyed view is pending").into())
            }
            Promotion::Conflict => Err(Issue::Contradiction(Contradiction::Conflict)),
        }
    }

    /// Check that no keyed domain alongside a keyed view's positions may hold
    /// one of their indexes, an `Int`, as a domain like `Value` does. Literals
    /// conflict in the view itself (see [`Database::promoted`]). The dynamic
    /// type's values are unknown, so as a domain it doesn't conflict.
    fn check_index_domains(&self, promoted: &Promoted) -> Result<(), Issue> {
        if promoted.fixed.is_empty() && promoted.varying.is_empty() {
            return Ok(());
        }
        let int = self
            .db
            .intrinsic(Intrinsic::Int)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Int))?;
        for &(_, key, _) in &promoted.keyed {
            for member in self.union_members(key) {
                let UnionMember::Type(member) = member else {
                    return Err(Residual::Unsupported("a key with projections").into());
                };
                if self.db.literal(member).is_some()
                    || matches!(self.db.ty(member), Type::Unknown(_))
                {
                    continue;
                }
                let holds = self.probe(int, member)?;
                let inside = self.probe(member, int)?;
                match (holds, inside) {
                    (Status::Proven, _) | (_, Status::Proven) => {
                        return Err(Issue::Contradiction(Contradiction::Conflict));
                    }
                    (Status::Contradicted, Status::Contradicted) => {}
                    _ => {
                        return Err(Residual::Unsupported(
                            "a key domain that may or may not hold an index",
                        )
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    /// The items of a schema a key selects
    fn selected_items(
        &self,
        schema: TypeId,
        key: TypeId,
        variance: Variance,
    ) -> Result<Vec<Selected>, Issue> {
        let unknown = |key| Selected::Item {
            value: self.db.unknown(),
            occurrence: Occurrence::Unknown,
            key,
        };
        let Some(promoted) = self.keyed_view(schema, variance)? else {
            return Ok(vec![unknown(key)]);
        };
        // An included schema not yet known may hold any item
        if let Some(&opaque) = promoted.opaque.first() {
            return match self.db.ty(opaque) {
                Type::Unknown(_) => Ok(vec![unknown(key)]),
                _ => Err(Residual::Unsupported("a schema including a schema not yet known").into()),
            };
        }
        let mut literals: Vec<(TypeId, TypeId, Occurrence)> = promoted
            .fixed
            .iter()
            .enumerate()
            .map(|(i, &value)| {
                (
                    self.db.intern(Type::Literal(Literal::Int(i as i128))),
                    value,
                    Occurrence::Position(Shift::FIXED),
                )
            })
            .collect();
        let mut domains: Vec<(TypeId, TypeId, Occurrence)> = Vec::new();
        if !promoted.varying.is_empty() {
            let int = self
                .db
                .intrinsic(Intrinsic::Int)
                .ok_or(Residual::MissingIntrinsic(Intrinsic::Int))?;
            let shift = Occurrence::Position(Shift::varying(&promoted));
            domains.extend(promoted.varying.iter().map(|&value| (int, value, shift)));
        }
        for &(multiplicity, key, value) in &promoted.keyed {
            let occurrence = Occurrence::Keyed(multiplicity);
            match self.db.literal(key) {
                Some(_) => literals.push((self.db.regular(key), value, occurrence)),
                None => domains.push((key, value, occurrence)),
            }
        }
        let keys: Vec<TypeId> = domains.iter().map(|&(key, _, _)| key).collect();
        let mut selected = Vec::new();
        for member in self.union_members(key) {
            let UnionMember::Type(member) = member else {
                return Err(Residual::Unsupported("a key with projections").into());
            };
            if self.rigid(member)?.is_some() {
                selected.push(Selected::Rigid(member));
                continue;
            }
            let member = self.db.regular(member);
            // A literal owns its own item
            if let Some(&(key, value, occurrence)) =
                literals.iter().find(|&&(key, _, _)| key == member)
            {
                selected.push(Selected::Item {
                    value,
                    occurrence,
                    key,
                });
                continue;
            }
            if self.db.literal(member).is_none() {
                for &(key, value, occurrence) in &literals {
                    match self.probe(key, member)? {
                        Status::Proven => selected.push(Selected::Item {
                            value,
                            occurrence,
                            key,
                        }),
                        Status::Contradicted => {}
                        Status::Unresolved => {
                            return Err(Residual::Unsupported(
                                "a literal item a key may or may not select",
                            )
                            .into());
                        }
                    }
                }
            }
            // An index of no particular position may be any of them
            let mut whole = !promoted.fixed.is_empty()
                && self
                    .db
                    .intrinsic(Intrinsic::Int)
                    .is_some_and(|int| int == member);
            // A negative index counts from the end of the positions. Past fixed
            // positions alone, it's one of them; before varying ones, which the
            // `Int` domain holds, it may be any fixed one as far back as it
            // counts, since the varying ones may be fewer.
            if let Some(&Literal::Int(i)) = self.db.literal(member)
                && i < 0
                && !(promoted.fixed.is_empty() && promoted.varying.is_empty())
            {
                let fixed = promoted.fixed.len();
                let back = usize::try_from(i.unsigned_abs()).unwrap_or(usize::MAX);
                let counted = match promoted.varying.is_empty() {
                    true => fixed.checked_sub(back).map_or(0..0, |at| at..at + 1),
                    false => fixed.saturating_sub(back)..fixed,
                };
                for &value in &promoted.fixed[counted] {
                    whole = true;
                    selected.push(Selected::Item {
                        value,
                        occurrence: Occurrence::Position(Shift::FIXED),
                        key: member,
                    });
                }
            }
            for (d, admits) in self.owning(member, &keys)? {
                whole |= admits;
                let (_, value, occurrence) = domains[d];
                selected.push(Selected::Item {
                    value,
                    occurrence,
                    key: member,
                });
            }
            if !whole {
                let view = self.closed(member);
                if self.db.literal(member).is_some()
                    || matches!(self.head(view)?, Head::Nominal(_) | Head::Meta(_))
                {
                    return Err(Issue::Contradiction(Contradiction::Unadmitted(member)));
                }
                return Err(Residual::Unsupported("a key the schema may or may not admit").into());
            }
        }
        Ok(selected)
    }

    /// The meet of two closed types, where it needs no intersection: the lower
    /// of two that are ordered, and otherwise the dynamic type, or unresolved for
    /// a strict unit's solver. Unions meet member by member, so `Str | Int` and
    /// `Str | Bin` meet in `Str`, and need an intersection only where a pair of
    /// their members does. Two classes neither below the other share the
    /// values of a subclass of both, so they meet in the bottom type only when
    /// one is a literal, or final and doesn't reach the other, or when their
    /// nearest disjoint ancestors are unrelated.
    pub(super) fn meet(&self, a: TypeId, b: TypeId) -> Result<TypeId, Issue> {
        self.meet_tracked(a, b, &mut true)
    }

    /// [`Self::meet`], clearing `exact` where it falls back to the dynamic type
    pub(super) fn meet_tracked(
        &self,
        a: TypeId,
        b: TypeId,
        exact: &mut bool,
    ) -> Result<TypeId, Issue> {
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
                    let pair = self.meet_tracked(x, y, exact)?;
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
                || self.disjoint_apart(a, b));
        match (disjoint, self.settings.sound_bodies()) {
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
