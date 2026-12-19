//! Typing destructuring patterns by the schema `S` of the `Unpack[S]` a value
//! reaches: the proxy the destructured value's `(unpack)` returns.
//!
//! The pattern is matched against `S` as the runtime binds it. Positional items
//! are distributed by count: with `k` items, the first `k` slots are filled in
//! order, defaulted slots past them take their defaults, and items beyond every
//! slot go to a positional rest or are an error. A keyed slot takes the first item
//! with its key, and keyed items no slot takes go to a keyed rest or are an
//! error.
//!
//! Every way of filling `S`'s multiplicities that the pattern accepts is a
//! possibility. A slot's type is the join over the possibilities, and the rest
//! unpacks as a tail schema admitting what each possibility leaves. A pattern
//! with no possibility is impossible. A possible pattern may still fail to
//! match a value, as `S` may admit other fillings too.
//!
//! A rest is `Unpack`'s `Pos` for a `*name` rest, its `Key` for a `**name` rest
//! and its `Rest` otherwise, with the tail in place of `S`. The supertype edge that reaches `Unpack` is open
//! over its declaring class's binders: matching its `S` against the tail solves
//! them again, and the rest's argument is instantiated with the solution; a
//! binder `S` doesn't mention keeps its argument. A rest that this doesn't give,
//! or that isn't within its binder's bound for the tail, is the binder's default
//! for the tail, which by default destructures the same way. Without binders to
//! solve again, as for a value of an `Unpack` type itself, the rest is its
//! argument with the tail in place of each occurrence of `S`, so an `(unpack)`
//! can return `Unpack[S, Rest: R[S]]` and leave rests that are `R[tail]`.

use std::ops::ControlFlow;

use bitvec::{bitbox, boxed::BitBox};

use super::{
    schema::{Opacity, Shape, Slot},
    *,
};
use crate::{RestKind, typeck::r#type::BinderOrigin};

/// A destructuring pattern, as the walk sees it
#[derive(Debug)]
pub(crate) struct PatternShape {
    /// Each positional slot, by whether it has a default. Defaulted slots follow
    /// the others.
    pub(crate) positional: Vec<bool>,
    /// Each keyed slot's key, and whether it has a default
    pub(crate) keyed: Vec<(TypeId, bool)>,
    /// Each rest's kind
    pub(crate) rests: Vec<RestKind>,
}

impl PatternShape {
    /// Whether a rest takes leftover positional items
    fn positional_rest(&self) -> bool {
        self.rests.iter().any(|&kind| kind != RestKind::Key)
    }

    /// Whether a rest takes leftover keyed items
    fn keyed_rest(&self) -> bool {
        self.rests.iter().any(|&kind| kind != RestKind::Pos)
    }
}

/// A pattern walked against a value's schemas
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unpacked {
    /// Each positional slot's type, then each keyed slot's. A slot that's never
    /// filled is bottom: its default gives its type.
    pub(crate) slots: Vec<TypeId>,
    /// Each rest's type
    pub(crate) rests: Vec<TypeId>,
    /// Whether any possibility matches
    pub(crate) possible: bool,
    /// Why the pattern may fail to match a value, for the first member it may
    /// fail for. Dynamic schemas never reject.
    pub(crate) rejection: Option<Rejection>,
}

/// A member of a value that a pattern may fail to match
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rejection {
    /// The schema the member unpacks as, or the member if it can't be reified
    pub(crate) schema: TypeId,
    pub(crate) reason: Reason,
}

/// Why a pattern may fail to match a schema, by an example the schema admits
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The most positional items the schema admits short of what the pattern
    /// requires
    Fewer(usize),
    /// This many positional items, more than the pattern takes
    More(usize),
    /// No item with this key, which the pattern requires
    Lacks(TypeId),
    /// An item with this key, which the pattern doesn't take
    Extra(TypeId),
}

/// The items a pattern leaves, by lane
#[derive(Debug, Default, PartialEq, Eq)]
struct Tail {
    positional: Vec<SchemaItem>,
    keyed: Vec<SchemaItem>,
}

impl Tail {
    /// The schema of what a rest of `kind` takes
    fn schema(&self, db: &Database, kind: RestKind) -> TypeId {
        let mut items = Vec::new();
        if kind != RestKind::Key {
            items.extend(self.positional.iter().cloned());
        }
        if kind != RestKind::Pos {
            items.extend(self.keyed.iter().cloned());
        }
        db.intern(Type::Schema(items.into()))
    }
}

/// A schema's items, reified and flattened
struct Atoms {
    positional: Vec<(Multiplicity, TypeId)>,
    keyed: Vec<(Multiplicity, TypeId, TypeId)>,
    /// Whether a dynamic schema is among the positional atoms
    dynamic_positional: bool,
    /// Whether a dynamic schema is among the keyed atoms
    dynamic_keyed: bool,
}

/// Where a member's `Unpack` came from, to find its rests by
enum Source {
    /// A supertype edge, with the class declaring it as reached
    Edge { owner: Nominal, supertype: TypeId },
    /// The member's own `Unpack[S, Rest: R, Pos: P, Key: K]`, by `S`, `R`, `P`
    /// and `K`
    Applied {
        schema: TypeId,
        rest: TypeId,
        pos: TypeId,
        key: TypeId,
    },
}

/// A lane's walk: its slots' types and its tail
type Lane = (Vec<TypeId>, Vec<SchemaItem>);

/// One member's walk
struct Walk {
    slots: Vec<TypeId>,
    tail: Tail,
    /// Each rest's type, unless it's the default
    rests: Vec<Option<TypeId>>,
}

/// A lane's walk, `None` if it's impossible, and why it may fail to match
type LaneWalk = (Option<Lane>, Option<Reason>);

/// `Unpack`'s `Rest` binder slot
const REST_SLOT: usize = 1;

/// `Unpack`'s `Pos` binder slot
const POS_SLOT: usize = 2;

/// `Unpack`'s `Key` binder slot
const KEY_SLOT: usize = 3;

/// The `Unpack` binder slot typing a rest of `kind`
fn rest_slot(kind: RestKind) -> usize {
    match kind {
        RestKind::Pos => POS_SLOT,
        RestKind::Key => KEY_SLOT,
        RestKind::Mixed => REST_SLOT,
    }
}

/// Whether a pattern's slot is filled, for a parameter list bound against an
/// argument schema
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    /// Every argument list the schema admits fills it
    Present,
    /// None does: its default gives it
    Absent,
    /// Some do
    Maybe,
}

/// A parameter list walked against an argument schema (see [`Solver::bind_schema`])
#[derive(Debug)]
pub(crate) struct Bound {
    /// Each positional slot's type, then each keyed slot's, bottom where absent
    pub(crate) slots: Vec<TypeId>,
    /// Whether each slot is filled, in the order of `slots`
    pub(crate) presence: Vec<Presence>,
    /// The schema each rest takes
    pub(crate) rests: Vec<TypeId>,
    /// Why the parameters may not take an argument list the schema admits; with
    /// no walk, why they take none
    pub(crate) rejection: Option<Reason>,
    /// Whether any argument list the schema admits is taken
    pub(crate) possible: bool,
}

impl Solver<'_> {
    /// Walk `pattern` against the schemas `ty`'s members unpack as, through
    /// `unpack`, the `Unpack` declaration. `None` when a member's schema can't be
    /// found: it isn't a class reaching `Unpack`, or its schema can't be exposed.
    pub(crate) fn unpack_pattern(
        &self,
        ty: TypeId,
        unpack: DeclId,
        pattern: &PatternShape,
    ) -> Option<Unpacked> {
        let count = pattern.positional.len() + pattern.keyed.len();
        let unknown = self.db.unknown();
        let mut walks = Vec::new();
        let mut dynamic = false;
        let mut dynamic_rests = Vec::new();
        let mut rejection = None;
        for member in self.union_members(ty) {
            let UnionMember::Type(member) = member else {
                return None;
            };
            if member == unknown {
                dynamic = true;
                continue;
            }
            let (schema, source) = self.unpack_schema(member, unpack).ok()??;
            if self.is_unknown(&self.head(schema).ok()?) {
                let schema = self.db.unknown_schema();
                dynamic_rests.push(
                    pattern
                        .rests
                        .iter()
                        .map(|&kind| {
                            self.member_rest(&source, unpack, schema, kind)
                                .or_else(|| self.default_rest(unpack, schema, kind))
                                .unwrap_or(unknown)
                        })
                        .collect::<Vec<_>>(),
                );
                continue;
            };
            let atoms = self.schema_atoms(schema).ok()??;
            let (walk, reason) = self.walk(&atoms, pattern).ok()?;
            if rejection.is_none()
                && let Some(reason) = reason
            {
                let schema = self.reify(schema).unwrap_or(member);
                rejection = Some(Rejection { schema, reason });
            }
            if let Some(mut walk) = walk {
                walk.rests = pattern
                    .rests
                    .iter()
                    .map(|&kind| {
                        let tail = walk.tail.schema(self.db, kind);
                        self.member_rest(&source, unpack, tail, kind)
                    })
                    .collect();
                walks.push(walk);
            }
        }
        if dynamic {
            return Some(Unpacked {
                slots: vec![unknown; count],
                rests: vec![unknown; pattern.rests.len()],
                possible: true,
                rejection,
            });
        }
        let mut slots = vec![self.db.bottom(); count];
        for walk in &walks {
            for (slot, &ty) in slots.iter_mut().zip(&walk.slots) {
                *slot = self.lub(*slot, ty);
            }
        }
        if !dynamic_rests.is_empty() {
            slots.fill(unknown);
        }
        let possible = !walks.is_empty() || !dynamic_rests.is_empty();
        // Rests that are all the default are the default for the joined tail
        let joined = match &walks[..] {
            [] => Tail::default(),
            [walk] => Tail {
                positional: walk.tail.positional.clone(),
                keyed: walk.tail.keyed.clone(),
            },
            _ => self.join_tails(walks.iter().map(|walk| &walk.tail)),
        };
        let fallback = |schema, kind| self.default_rest(unpack, schema, kind).unwrap_or(unknown);
        let rests = pattern
            .rests
            .iter()
            .enumerate()
            .map(|(index, &kind)| {
                if dynamic_rests.is_empty() && walks.iter().all(|walk| walk.rests[index].is_none())
                {
                    return fallback(joined.schema(self.db, kind), kind);
                }
                let mut rest = self.db.bottom();
                for walk in &walks {
                    let member = walk.rests[index]
                        .unwrap_or_else(|| fallback(walk.tail.schema(self.db, kind), kind));
                    rest = self.lub(rest, member);
                }
                for dynamic in &dynamic_rests {
                    rest = self.lub(rest, dynamic[index]);
                }
                rest
            })
            .collect();
        Some(Unpacked {
            slots,
            rests,
            possible,
            rejection,
        })
    }

    /// Walk a parameter list, as `pattern`, against an argument schema, as a
    /// call binds it. An opaque inclusion, such as a rigid pack, goes whole to
    /// the rest of its lanes. A positional one, and what follows it, goes to
    /// the positional rest in order, once the items before it fill every
    /// positional slot; a keyed one is allowed only without keyed slots.
    /// `None` if it can't be walked: a slot may take one of a pack's items.
    pub(crate) fn bind_schema(&self, schema: TypeId, pattern: &PatternShape) -> Option<Bound> {
        // Rigids stay opaque, so that a rest takes a rigid pack as it is
        let mut shape = Shape::default();
        self.include(
            self.closed(schema),
            Multiplicity::Required,
            0,
            None,
            &mut shape,
            0,
        )
        .ok()?;
        // Set aside the opaque inclusions the rests take. The positional lane is
        // walked up to the first opaque pack in it; the pack and what follows
        // it go to the positional rest in order.
        let mut keyed_includes = Vec::new();
        let mut kept = Vec::with_capacity(shape.positional.len());
        let mut suffix: Option<Vec<SchemaItem>> = None;
        let mut suffix_required = false;
        for slot in &shape.positional {
            let opaque = match *slot {
                Slot::Opaque(index) => Some(shape.opaque[index]),
                Slot::Atom(_) => None,
            };
            let pack = match opaque.map(|opaque| opaque.opacity) {
                None | Some(Opacity::Unknown) => None,
                Some(Opacity::Rigid(term) | Opacity::Mapped(term) | Opacity::Rest(term)) => {
                    Some(self.reify(term).ok()?)
                }
                Some(Opacity::Infer(_)) => return None,
            };
            let include = |ty| SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Include(ty),
            };
            match (pack, opaque) {
                (Some(ty), Some(opaque)) if !opaque.positional() => {
                    if !pattern.keyed.is_empty() || !pattern.keyed_rest() {
                        return None;
                    }
                    keyed_includes.push(include(ty));
                }
                (Some(ty), _) => suffix.get_or_insert_with(Vec::new).push(include(ty)),
                (None, _) if suffix.is_none() => kept.push(*slot),
                (None, Some(_)) => suffix.as_mut().expect("past a pack").push(SchemaItem {
                    multiplicity: Multiplicity::Repeated,
                    element: Element::Positional(self.db.unknown()),
                }),
                (None, None) => {
                    let Slot::Atom(atom) = *slot else {
                        unreachable!("an atom")
                    };
                    suffix_required |= atom.multiplicity == Multiplicity::Required;
                    suffix.as_mut().expect("past a pack").push(SchemaItem {
                        multiplicity: atom.multiplicity,
                        element: Element::Positional(self.reify(atom.ty).ok()?),
                    });
                }
            }
        }
        shape.positional = kept;
        let atoms = self.atoms(&shape).ok()??;
        // Past a pack, the walk of what precedes it continues into a rest
        let extended;
        let walked = match suffix {
            Some(_) => {
                // A slot past what precedes the pack would take one of its items
                let required = atoms
                    .positional
                    .iter()
                    .filter(|&&(multiplicity, _)| multiplicity == Multiplicity::Required)
                    .count();
                if atoms.dynamic_positional || required < pattern.positional.len() {
                    return None;
                }
                let mut rests = pattern.rests.clone();
                rests.push(RestKind::Pos);
                extended = PatternShape {
                    positional: pattern.positional.clone(),
                    keyed: pattern.keyed.clone(),
                    rests,
                };
                &extended
            }
            None => pattern,
        };
        let (walk, mut reason) = self.walk(&atoms, walked).ok()?;
        let Some(mut walk) = walk else {
            return Some(Bound {
                slots: Vec::new(),
                presence: Vec::new(),
                rests: Vec::new(),
                rejection: reason,
                possible: false,
            });
        };
        if let Some(suffix) = suffix {
            if !pattern.positional_rest() {
                // A pack's items, and anything after it, are extra
                reason = reason.or(Some(Reason::More(pattern.positional.len() + 1)));
                if suffix_required {
                    return Some(Bound {
                        slots: Vec::new(),
                        presence: Vec::new(),
                        rests: Vec::new(),
                        rejection: reason,
                        possible: false,
                    });
                }
            }
            walk.tail.positional.extend(suffix);
        }
        let bottom = self.db.bottom();
        // A positional slot is filled by every argument list if the schema's
        // required items outnumber it, as a call fills slots in order
        let required = atoms
            .positional
            .iter()
            .filter(|&&(multiplicity, _)| multiplicity == Multiplicity::Required)
            .count();
        let mut presence = Vec::with_capacity(walk.slots.len());
        for (index, &defaulted) in pattern.positional.iter().enumerate() {
            presence.push(match () {
                _ if walk.slots[index] == bottom => Presence::Absent,
                _ if !defaulted || (index < required && !atoms.dynamic_positional) => {
                    Presence::Present
                }
                _ => Presence::Maybe,
            });
        }
        // A keyed slot is filled by every argument list if the first item that
        // may have its key is a required item with that key alone
        for (index, &(key, _)) in pattern.keyed.iter().enumerate() {
            let ty = walk.slots[pattern.positional.len() + index];
            let first = atoms.keyed.iter().find(|&&(_, owner, _)| {
                !matches!(self.probe(key, owner), Ok(Status::Contradicted))
            });
            presence.push(match first {
                _ if ty == bottom => Presence::Absent,
                Some(&(Multiplicity::Required, owner, _))
                    if owner != self.db.unknown()
                        && self.db.literal(owner).is_some()
                        && matches!(self.probe(key, owner), Ok(Status::Proven)) =>
                {
                    Presence::Present
                }
                _ => Presence::Maybe,
            });
        }
        let mut tail = walk.tail;
        tail.keyed.extend(keyed_includes);
        let rests = pattern
            .rests
            .iter()
            .map(|&kind| tail.schema(self.db, kind))
            .collect();
        Some(Bound {
            slots: walk.slots,
            presence,
            rests,
            rejection: reason,
            possible: true,
        })
    }

    /// Whether `pattern` always matches a member: its schema is known and
    /// static, and the walk can't fail
    pub(super) fn guaranteed(
        &self,
        member: TypeId,
        unpack: DeclId,
        pattern: &PatternShape,
    ) -> bool {
        if member == self.db.unknown() {
            return false;
        }
        let Ok(Some((schema, _))) = self.unpack_schema(member, unpack) else {
            return false;
        };
        if self
            .head(schema)
            .map_or(true, |head| self.is_unknown(&head))
        {
            return false;
        }
        let Ok(Some(atoms)) = self.schema_atoms(schema) else {
            return false;
        };
        if atoms.dynamic_positional || atoms.dynamic_keyed {
            return false;
        }
        matches!(self.walk(&atoms, pattern), Ok((Some(_), None)))
    }

    /// The schema a member unpacks as, with where its `Unpack` came
    /// from; `None` when it can't be found
    fn unpack_schema(
        &self,
        member: TypeId,
        unpack: DeclId,
    ) -> Result<Option<(Term, Source)>, Issue> {
        let Some(start) = self.start(member)? else {
            return Ok(None);
        };
        let (found, source) = if start.declaration == unpack {
            let [schema, rest, pos, key] = start.arguments[..] else {
                return Ok(None);
            };
            let source = Source::Applied {
                schema: self.reify(schema)?,
                rest: self.reify(rest)?,
                pos: self.reify(pos)?,
                key: self.reify(key)?,
            };
            (start, source)
        } else {
            match self.unpack_edge(start, unpack, &mut FxHashSet::default(), 0)? {
                Some(found) => found,
                None => return Ok(None),
            }
        };
        let [schema, ..] = found.arguments[..] else {
            return Ok(None);
        };
        Ok(Some((schema, source)))
    }

    /// Flatten a known unpack schema into atoms for walking a pattern. A schema
    /// family it includes that includes itself is any number of what a read of
    /// it reads (see [`Self::read_families`]).
    fn schema_atoms(&self, schema: Term) -> Result<Option<Atoms>, Issue> {
        let mut shape = Shape::default();
        let keep = FxHashSet::default();
        self.include(
            schema,
            Multiplicity::Required,
            0,
            Some(&keep),
            &mut shape,
            0,
        )?;
        // A pattern's items read a schema family that includes itself
        self.read_families(&mut shape)?;
        self.atoms(&shape)
    }

    /// Walk the supertypes of `current` in MRO order, as [`Self::ancestor`] does,
    /// to the edge that reaches `unpack`: the `Unpack` found there, and the edge.
    /// Each instance of a protocol reached as several is a claim the value
    /// upholds, so the first is found even then (see [`Self::repeated`]).
    fn unpack_edge(
        &self,
        current: Nominal,
        unpack: DeclId,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
    ) -> Result<Option<(Nominal, Source)>, Issue> {
        self.depth(depth)?;
        self.spend()?;
        if !path.insert(current.declaration) {
            return Err(Residual::Recursive.into());
        }
        for supertype in self.db.declaration(current.declaration).supertypes.iter() {
            let found = match self.head(self.view(supertype.ty, current.environment))? {
                Head::Nominal(next) if next.declaration == unpack => {
                    let source = Source::Edge {
                        owner: current.clone(),
                        supertype: supertype.ty,
                    };
                    Some((next, source))
                }
                Head::Nominal(next) => self.unpack_edge(next, unpack, path, depth + 1)?,
                _ => {
                    return Err(Residual::Unsupported(
                        "an ancestor search through a structural supertype",
                    )
                    .into());
                }
            };
            if found.is_some() {
                return Ok(found);
            }
        }
        path.remove(&current.declaration);
        Ok(None)
    }

    /// A member's rest of `kind` that leaves `tail`, if it's other than the default
    fn member_rest(
        &self,
        source: &Source,
        unpack: DeclId,
        tail: TypeId,
        kind: RestKind,
    ) -> Option<TypeId> {
        let slot = rest_slot(kind);
        let rest = match *source {
            // The rest has the tail's schema in place of `S`
            Source::Applied {
                schema,
                rest,
                pos,
                key,
            } => {
                let rest = match slot {
                    POS_SLOT => pos,
                    KEY_SLOT => key,
                    _ => rest,
                };
                let closed = |ty| self.db.open_groups(ty) == 0;
                match schema == tail {
                    true => rest,
                    false if closed(schema) && closed(tail) && closed(rest) => {
                        self.db.replace_closed(rest, schema, tail)
                    }
                    false => return None,
                }
            }
            Source::Edge {
                ref owner,
                supertype,
            } => self.resolve_rest(owner, supertype, tail, slot).ok()??,
        };
        let binder = self.unpack_binders(unpack)?.get(slot)?;
        let unknown = self.db.unknown();
        let expected = self
            .db
            .binder_bound(binder, &[tail, unknown, unknown, unknown])?;
        (self.probe(rest, expected) == Ok(Status::Proven)).then_some(rest)
    }

    /// `Unpack`'s binders
    fn unpack_binders(&self, unpack: DeclId) -> Option<&[Binder]> {
        match self.db.ty(self.db.declaration(unpack).ty) {
            Type::Quantified { binders, .. } => Some(binders),
            _ => None,
        }
    }

    /// The rest of `kind` that leaves `tail` by default: its binder's default
    /// with the tail in place of `S`, after the defaults of the binders before it
    fn default_rest(&self, unpack: DeclId, tail: TypeId, kind: RestKind) -> Option<TypeId> {
        let binders = self.unpack_binders(unpack)?;
        let slot = rest_slot(kind);
        let unknown = self.db.unknown();
        let mut args = vec![tail, unknown, unknown, unknown];
        for slot in REST_SLOT..=slot {
            args[slot] = self.db.substitute(binders.get(slot)?.default?, &args);
        }
        Some(args[slot])
    }

    /// The rest at `argument` of an edge to `Unpack` once its `S` is matched against
    /// `tail`, solving the binders of the class declaring it again. Binders it is
    /// lifted over keep their arguments. `None` if the match or the binders'
    /// bounds fail.
    fn resolve_rest(
        &self,
        owner: &Nominal,
        supertype: TypeId,
        tail: TypeId,
        argument: usize,
    ) -> Result<Option<TypeId>, Issue> {
        let declaration = self.db.declaration(owner.declaration);
        let binders: &[Binder] = match self.db.ty(declaration.ty) {
            Type::Quantified { binders, .. } => binders,
            _ => &[],
        };
        // Matching `S` solves only the binders it mentions
        let mut matched = FxHashSet::default();
        match self.db.ty(supertype) {
            Type::Apply { args, .. } if let Some(&Argument::Positional(schema)) = args.first() => {
                let _ = self.db.walk(schema, |node, depth| {
                    if let Type::Bound { reference, .. } = *self.db.ty(node)
                        && u32::from(reference.depth) == depth
                    {
                        matched.insert(usize::from(reference.slot));
                    }
                    ControlFlow::<()>::Continue(())
                });
            }
            _ => matched.extend(0..binders.len()),
        }
        // Reified before the nested solver, which this one can't probe under
        let mut kept = Vec::new();
        for slot in 0..binders.len() {
            let lifted = declaration
                .binders
                .get(slot)
                .is_some_and(|source| source.origin == BinderOrigin::Lifted);
            kept.push(
                match (
                    lifted || !matched.contains(&slot),
                    owner.arguments.get(slot),
                ) {
                    (true, Some(&argument)) => Some(self.reify(argument)?),
                    _ => None,
                },
            );
        }
        let mut nested = self.nested(Nesting::Side)?;
        let mut group = Vec::new();
        for (binder, kept) in binders.iter().zip(kept) {
            group.push(match kept {
                Some(argument) => nested.closed(argument),
                None => {
                    let lanes = match binder.binding {
                        Binding::Rest(lanes) => lanes,
                        _ => Rest::All,
                    };
                    nested.infer_kind(binder.kind, lanes)
                }
            });
        }
        let environment = nested.environment(nested.empty_environment(), group.clone());
        let Head::Nominal(found) = nested.head(nested.view(supertype, environment))? else {
            return Ok(None);
        };
        let (Some(&schema), Some(&rest)) = (found.arguments.first(), found.arguments.get(argument))
        else {
            return Ok(None);
        };
        nested.constrain(nested.closed(tail), schema, Provenance::default());
        for (binder, &term) in binders.iter().zip(&group) {
            if let (Some(bound), Term::Infer(_)) = (binder.bound, term) {
                let bound = nested.view(bound, environment);
                nested.constrain(term, bound, Provenance::default());
            }
        }
        let mut outcomes = nested.solve();
        // Literals in the tail stay as they are, so that the rest fits its bound
        loop {
            let unsolved: Vec<_> = nested.unresolved().collect();
            let progress = unsolved
                .into_iter()
                .filter(|&id| nested.default_with(id, false).is_ok())
                .count();
            if progress == 0 {
                break;
            }
            outcomes = nested.solve();
        }
        if outcomes
            .iter()
            .any(|outcome| outcome.status != Status::Proven)
        {
            return Ok(None);
        }
        Ok(nested.reify(rest).ok().map(|rest| self.splice(rest)))
    }

    /// A solved rest with each required inclusion of a schema spliced in, through
    /// applications' arguments, as `{...Ts}` solved is `{...{A, B}}` for `{A, B}`
    pub(super) fn splice(&self, ty: TypeId) -> TypeId {
        match self.db.ty(ty) {
            Type::Apply { base, args, kind } => {
                let args = args
                    .iter()
                    .map(|arg| match *arg {
                        Argument::Positional(ty) => Argument::Positional(self.splice(ty)),
                        Argument::Keyword(name, ty) => Argument::Keyword(name, self.splice(ty)),
                        Argument::Expand(ty) => Argument::Expand(self.splice(ty)),
                    })
                    .collect();
                self.db.intern(Type::Apply {
                    base: *base,
                    args,
                    kind: *kind,
                })
            }
            Type::Schema(items) => {
                let mut spliced = Vec::new();
                for item in items.iter() {
                    if let (Multiplicity::Required, Element::Include(inner)) =
                        (item.multiplicity, item.element.clone())
                        && let Type::Schema(inner) = self.db.ty(self.splice(inner))
                    {
                        spliced.extend(inner.iter().cloned());
                        continue;
                    }
                    spliced.push(item.clone());
                }
                self.db.intern(Type::Schema(spliced.into()))
            }
            _ => ty,
        }
    }

    /// A shape's atoms, reified. The dynamic schema is a repeated item of
    /// `Unknown` in each lane it occupies.
    fn atoms(&self, shape: &Shape) -> Result<Option<Atoms>, Issue> {
        let unknown = self.db.unknown();
        let mut atoms = Atoms {
            positional: Vec::new(),
            keyed: Vec::new(),
            dynamic_positional: false,
            dynamic_keyed: false,
        };
        let mut open_keyed = false;
        for slot in &shape.positional {
            match *slot {
                Slot::Atom(atom) => {
                    let ty = self.reify(atom.ty)?;
                    atoms.positional.push((atom.multiplicity, ty));
                }
                Slot::Opaque(index) => {
                    let opaque = shape.opaque[index];
                    if opaque.opacity != Opacity::Unknown {
                        return Ok(None);
                    }
                    if opaque.positional() {
                        atoms.positional.push((Multiplicity::Repeated, unknown));
                        atoms.dynamic_positional = true;
                    }
                    open_keyed |= opaque.keyed();
                }
            }
        }
        for atom in &shape.keyed {
            let key = self.reify(atom.key)?;
            let value = self.reify(atom.value)?;
            atoms.keyed.push((atom.multiplicity, key, value));
        }
        if open_keyed {
            atoms.keyed.push((Multiplicity::Repeated, unknown, unknown));
            atoms.dynamic_keyed = true;
        }
        Ok(Some(atoms))
    }

    /// Walk a pattern against one schema's atoms: `None` if it's impossible,
    /// and why the pattern may fail to match, unless the lane that may fail is
    /// dynamic
    fn walk(
        &self,
        atoms: &Atoms,
        pattern: &PatternShape,
    ) -> Result<(Option<Walk>, Option<Reason>), Issue> {
        let (positional, mut reason) = self.walk_positional(&atoms.positional, pattern);
        if atoms.dynamic_positional {
            reason = None;
        }
        let Some((mut slots, positional)) = positional else {
            return Ok((None, reason));
        };
        let (keyed, keyed_reason) = self.walk_keyed(&atoms.keyed, pattern)?;
        if !atoms.dynamic_keyed {
            reason = reason.or(keyed_reason);
        }
        let Some((keyed_slots, keyed)) = keyed else {
            return Ok((None, reason));
        };
        slots.extend(keyed_slots);
        let walk = Walk {
            slots,
            tail: Tail { positional, keyed },
            rests: Vec::new(),
        };
        Ok((Some(walk), reason))
    }

    /// The positional slots' types and the positional tail. Each state is the
    /// index of the next atom that can take an item. The pattern may fail to
    /// match if the schema can end before its required slots are filled, or, with
    /// no rest, take another item once they're all filled.
    fn walk_positional(
        &self,
        atoms: &[(Multiplicity, TypeId)],
        pattern: &PatternShape,
    ) -> LaneWalk {
        let slots = pattern.positional.len();
        let required = pattern.positional.iter().filter(|&&d| !d).count();
        // Whether every atom from a state on may take no item
        let ends = |state: usize| {
            atoms[state..]
                .iter()
                .all(|&(multiplicity, _)| multiplicity != Multiplicity::Required)
        };
        // The atoms that can take the next item from a state, and the states
        // that follow
        let steps = |state: usize| {
            let mut steps = Vec::new();
            for (index, &(multiplicity, _)) in atoms.iter().enumerate().skip(state) {
                let next = match multiplicity {
                    Multiplicity::Repeated => index,
                    _ => index + 1,
                };
                steps.push((index, next));
                if multiplicity == Multiplicity::Required {
                    break;
                }
            }
            steps
        };
        // Include the terminal state; iter_ones keeps joins in ascending order.
        let mut initial = bitbox![0; atoms.len() + 1];
        initial.set(0, true);
        let mut forward: Vec<BitBox> = vec![initial];
        for step in 0..slots {
            let mut next = bitbox![0; atoms.len() + 1];
            for state in forward[step].iter_ones() {
                for (_, state) in steps(state) {
                    next.set(state, true);
                }
            }
            forward.push(next);
        }
        let fewer = (0..required).rfind(|&count| forward[count].iter_ones().any(ends));
        let more = !pattern.positional_rest()
            && forward[slots]
                .iter_ones()
                .any(|state| !steps(state).is_empty());
        let reason = match (fewer, more) {
            (Some(count), _) => Some(Reason::Fewer(count)),
            (None, true) => Some(Reason::More(slots + 1)),
            (None, false) => None,
        };
        // The states on a path the pattern accepts: with `k` items, where
        // defaults fill the slots past them or a rest takes what's left
        let mut alive = vec![bitbox![0; atoms.len() + 1]; slots + 1];
        let mut accepted = Vec::new();
        for (count, states) in forward.iter().enumerate().skip(required) {
            for state in states.iter_ones() {
                if ends(state) || (count == slots && pattern.positional_rest()) {
                    alive[count].set(state, true);
                    accepted.push(state);
                }
            }
        }
        for step in (0..slots).rev() {
            for state in forward[step].iter_ones() {
                if steps(state).iter().any(|&(_, next)| alive[step + 1][next]) {
                    alive[step].set(state, true);
                }
            }
        }
        if !alive[0][0] {
            return (None, reason);
        }
        let bottom = self.db.bottom();
        let types = (0..slots)
            .map(|step| {
                let mut ty = bottom;
                for state in alive[step].iter_ones() {
                    for (index, next) in steps(state) {
                        if alive[step + 1][next] {
                            ty = self.lub(ty, atoms[index].1);
                        }
                    }
                }
                ty
            })
            .collect();
        // The tail is the longest suffix left, whose atoms before the shortest
        // may take no item
        let first = accepted.iter().copied().min().expect("an accepted state");
        let last = accepted.iter().copied().max().expect("an accepted state");
        let tail = (first..atoms.len())
            .map(|index| {
                let (mut multiplicity, ty) = atoms[index];
                if index < last && multiplicity == Multiplicity::Required {
                    multiplicity = Multiplicity::Optional;
                }
                SchemaItem {
                    multiplicity,
                    element: Element::Positional(ty),
                }
            })
            .collect();
        (Some((types, tail)), reason)
    }

    /// The keyed slots' types and the keyed tail. A literal key takes the first
    /// item with that key, in the atoms' order: a required literal-keyed atom
    /// before it ends the search, and the first owner, if a literal-keyed atom
    /// with at most one item, leaves the tail. A domain keeps its items, since
    /// the slots can't take every key in it. The pattern may fail to match if a
    /// key it requires isn't first owned by a required literal-keyed atom, or,
    /// with no rest, if any atom is left.
    fn walk_keyed(
        &self,
        atoms: &[(Multiplicity, TypeId, TypeId)],
        pattern: &PatternShape,
    ) -> Result<LaneWalk, Issue> {
        let unknown = self.db.unknown();
        let keys: Vec<TypeId> = atoms.iter().map(|&(_, key, _)| key).collect();
        let literal = |key: TypeId| self.db.literal(key).is_some();
        let mut taken = vec![false; atoms.len()];
        let mut demoted = vec![false; atoms.len()];
        let mut types = Vec::new();
        let mut reason = None;
        for &(key, defaulted) in &pattern.keyed {
            let mut ty = self.db.bottom();
            if !literal(key) {
                let owning = self.owning(key, &keys)?;
                if !defaulted {
                    reason = reason.or(Some(Reason::Lacks(key)));
                    if owning.is_empty() {
                        return Ok((None, reason));
                    }
                }
                for (index, _) in owning {
                    ty = self.lub(ty, atoms[index].2);
                }
                types.push(ty);
                continue;
            }
            let mut owned = false;
            for (index, &(multiplicity, owner, value)) in atoms.iter().enumerate() {
                if taken[index] {
                    continue;
                }
                match self.probe(key, owner)? {
                    Status::Proven => {}
                    Status::Contradicted => continue,
                    Status::Unresolved => {
                        return Err(
                            Residual::Unsupported("a key that may or may not own an item").into(),
                        );
                    }
                }
                ty = self.lub(ty, value);
                let first = !owned;
                owned = true;
                let single = owner != unknown && literal(owner);
                if first && !defaulted && !(single && multiplicity == Multiplicity::Required) {
                    reason = reason.or(Some(Reason::Lacks(key)));
                }
                if single {
                    if multiplicity == Multiplicity::Required {
                        match first {
                            true => taken[index] = true,
                            false => demoted[index] = true,
                        }
                        break;
                    }
                    if first && multiplicity == Multiplicity::Optional {
                        taken[index] = true;
                    }
                }
            }
            if !owned && !defaulted {
                return Ok((None, reason.or(Some(Reason::Lacks(key)))));
            }
            types.push(ty);
        }
        let mut tail = Vec::new();
        for (index, &(mut multiplicity, key, value)) in atoms.iter().enumerate() {
            if taken[index] {
                continue;
            }
            if !pattern.keyed_rest() {
                reason = reason.or(Some(Reason::Extra(key)));
            }
            if demoted[index] {
                multiplicity = Multiplicity::Optional;
            }
            if multiplicity == Multiplicity::Required && !pattern.keyed_rest() {
                return Ok((None, reason));
            }
            tail.push(SchemaItem {
                multiplicity,
                element: Element::Keyed { key, value },
            });
        }
        Ok((Some((types, tail)), reason))
    }

    /// A tail admitting each of several. Positional items become one repeated
    /// item of their join, unless the tails' positional items are all the same.
    /// A literal key is required where every tail requires it; domains repeat.
    fn join_tails<'t>(&self, tails: impl Iterator<Item = &'t Tail> + Clone) -> Tail {
        let mut joined = Tail::default();
        let first = tails.clone().next().expect("a tail");
        if tails
            .clone()
            .all(|tail| tail.positional == first.positional)
        {
            joined.positional = first.positional.clone();
        } else {
            let mut ty = self.db.bottom();
            for item in tails.clone().flat_map(|tail| &tail.positional) {
                if let Element::Positional(item) = item.element {
                    ty = self.lub(ty, item);
                }
            }
            if ty != self.db.bottom() {
                joined.positional.push(SchemaItem {
                    multiplicity: Multiplicity::Repeated,
                    element: Element::Positional(ty),
                });
            }
        }
        let count = tails.clone().count();
        // Each key, how many tails require it, and the join of its values
        let mut keys: Vec<(TypeId, Multiplicity, usize, TypeId)> = Vec::new();
        for item in tails.flat_map(|tail| &tail.keyed) {
            let Element::Keyed { key, value } = item.element else {
                continue;
            };
            let required = usize::from(item.multiplicity == Multiplicity::Required);
            match keys.iter_mut().find(|entry| entry.0 == key) {
                Some(entry) => {
                    if item.multiplicity == Multiplicity::Repeated {
                        entry.1 = Multiplicity::Repeated;
                    }
                    entry.2 += required;
                    entry.3 = self.lub(entry.3, value);
                }
                None => keys.push((key, item.multiplicity, required, value)),
            }
        }
        for (key, multiplicity, required, value) in keys {
            let multiplicity = match multiplicity {
                Multiplicity::Repeated => Multiplicity::Repeated,
                _ if self.db.literal(key).is_none() => Multiplicity::Repeated,
                _ if required == count => Multiplicity::Required,
                _ => Multiplicity::Optional,
            };
            joined.keyed.push(SchemaItem {
                multiplicity,
                element: Element::Keyed { key, value },
            });
        }
        joined
    }
}
