//! Whether the cases of a schema family exclude one another.
//!
//! A schema fits at most one case of a family when each two cases are disjoint,
//! and they are when some component separates them. A component is the items
//! under a literal key, a leading positional item, or the count of positional
//! items. Only what a value's own form tells apart separates: a key's presence,
//! a count, or types that share no value, as literals and unrelated classes do
//! ([`Solver::disjoint_types`]). A case's binders separate nothing, so each
//! stands for the dynamic type or schema.
//!
//! Each case is flattened into lanes as schema inclusion flattens its sides
//! (see `schema.rs`). What can't be flattened, or decided, separates nothing.
//!
//! A family is inductive if a case includes the family again. Such a family's
//! cases have only positional items, and a case includes the family as its
//! last item only, so each case is a sequence of items that may go on as any
//! case of the family does. The arguments the family is included with tell
//! nothing apart and aren't read. Two cases overlap if one sequence of items
//! fits both, which is found by following both at once ([`Solver::followed`]).
//! A case that goes on needs a case that doesn't for a schema to fit it.

use super::{
    schema::{self, KeyedAtom, Shape, Slot, range},
    *,
};
use crate::typeck::types::Case;

/// What is found of a family's cases
pub(crate) struct Overlaps {
    /// The types of each case's items that tell it from another case, as its
    /// body writes them
    pub(crate) discriminants: Vec<Vec<TypeId>>,
    /// Each two cases that nothing separates, the earlier first
    pub(crate) overlapping: Vec<(usize, usize, Option<Hint>)>,
    /// Each case no schema fits, and why
    pub(crate) empty: Vec<(usize, Vacancy)>,
    /// Whether a case includes the family
    pub(crate) inductive: bool,
    /// Each case of an inductive family that isn't of a form it may have. Its
    /// other cases are then not looked at.
    pub(crate) unadmitted: Vec<(usize, Unadmitted)>,
}

/// Why no schema fits a case
#[derive(Clone, Copy)]
pub(crate) enum Vacancy {
    /// A required item of it has no value, with the item's literal key, if it
    /// is keyed
    Item(Option<TypeId>),
    /// It includes its family, no case of which a schema fits is without it
    Endless,
}

/// What a case of an inductive family may not have
#[derive(Clone, Copy)]
pub(crate) enum Unadmitted {
    /// A keyed item, or an inclusion that may have one
    Keyed,
    /// An inclusion of the family that isn't its last item
    NotLast,
}

/// A literal key the case `requires` requires and the case `allows` may lack,
/// where a schema with it fits both
#[derive(Clone, Copy)]
pub(crate) struct Hint {
    pub(crate) key: TypeId,
    pub(crate) requires: usize,
    pub(crate) allows: usize,
}

/// A case's lanes
pub(super) struct Lanes {
    shape: Shape,
    /// The positional items, and whether they are all of them: no opaque has
    /// positional items
    positional: Vec<schema::Atom>,
    closed: bool,
    /// Whether no opaque has keyed items
    keyed: bool,
    /// Whether it includes its family after its items
    tail: bool,
    /// Whether it includes its family elsewhere than after its items, which
    /// are then not flattened
    misplaced: bool,
}

impl Lanes {
    /// A flattened schema's lanes. `tail` and `misplaced` say where a case
    /// includes its family, if it does.
    fn new(shape: Shape, tail: bool, misplaced: bool) -> Self {
        let mut positional = Vec::new();
        let mut closed = true;
        for slot in &shape.positional {
            match *slot {
                Slot::Atom(atom) => positional.push(atom),
                Slot::Opaque(index) => closed &= !shape.opaque[index].positional(),
            }
        }
        let keyed = !shape.opaque.iter().any(|opaque| opaque.keyed());
        Self {
            shape,
            positional,
            closed,
            keyed,
            tail,
            misplaced,
        }
    }

    /// The least and most positional items its own items take
    fn counts(&self) -> (usize, Option<usize>) {
        let ranges = self.positional.iter().map(|atom| range(atom.multiplicity));
        ranges.fold((0, Some(0)), |(low, high), (least, most)| {
            (low + least, high.zip(most).map(|(high, most)| high + most))
        })
    }
}

/// Where following two cases at once has got to: on each side a case, the
/// slot of its positional items that is next, and whether the case is still
/// the one it began with
type Place = ((usize, usize, bool), (usize, usize, bool));

/// Options for checking whether two item types are apart
#[derive(Clone, Copy)]
struct Apart {
    dynamic: bool,
    depth: usize,
}

impl Solver<'_> {
    /// What separates the cases of `family` from one another
    pub(crate) fn overlaps(&self, family: DeclId) -> Overlaps {
        let cases = &self.db.declaration(family).cases;
        let lanes: Vec<Option<Lanes>> = cases
            .iter()
            .map(|case| self.case_lanes(family, case).ok())
            .collect();
        let inductive = lanes.iter().flatten().any(|lanes| lanes.tail);
        let mut found = Overlaps {
            discriminants: vec![Vec::new(); cases.len()],
            overlapping: Vec::new(),
            empty: Vec::new(),
            inductive,
            unadmitted: Vec::new(),
        };
        if inductive {
            for (index, lanes) in lanes.iter().enumerate() {
                let Some(lanes) = lanes else { continue };
                if lanes.misplaced {
                    found.unadmitted.push((index, Unadmitted::NotLast));
                } else if !lanes.keyed || !lanes.shape.keyed.is_empty() {
                    found.unadmitted.push((index, Unadmitted::Keyed));
                }
            }
            if !found.unadmitted.is_empty() {
                return found;
            }
        }
        for (index, lanes) in lanes.iter().enumerate() {
            if let Some(lanes) = lanes
                && let Some(key) = self.vacant(lanes)
            {
                found.empty.push((index, Vacancy::Item(key)));
            }
        }
        // A schema is finite, so one that fits a case that goes on ends with
        // one that fits a case that doesn't
        let ends = (lanes.iter().enumerate()).any(|(index, lanes)| {
            let vacant = found.empty.iter().any(|&(empty, _)| empty == index);
            !vacant && lanes.as_ref().is_none_or(|lanes| !lanes.tail)
        });
        if !ends {
            for (index, lanes) in lanes.iter().enumerate() {
                let vacant = found.empty.iter().any(|&(empty, _)| empty == index);
                if !vacant && lanes.as_ref().is_some_and(|lanes| lanes.tail) {
                    found.empty.push((index, Vacancy::Endless));
                }
            }
        }
        let live: Vec<bool> = (0..cases.len())
            .map(|index| !found.empty.iter().any(|&(empty, _)| empty == index))
            .collect();
        let empty = |index| found.empty.iter().any(|&(empty, _)| empty == index);
        let mut overlapping = Vec::new();
        for j in 0..cases.len() {
            for i in 0..j {
                // An empty case is reported as that alone
                if empty(i) || empty(j) {
                    continue;
                }
                let (Some(a), Some(b)) = (&lanes[i], &lanes[j]) else {
                    overlapping.push((i, j, None));
                    continue;
                };
                let (mut of_a, mut of_b) = (Vec::new(), Vec::new());
                let apart = Apart {
                    dynamic: false,
                    depth: 0,
                };
                let separated = if inductive {
                    !self.followed(&lanes, &live, apart, (i, j), &mut of_a, &mut of_b)
                } else {
                    let mut separated =
                        self.counted(a, b) | self.positioned(a, b, &mut of_a, &mut of_b);
                    separated |= self.keyed_apart(a, b, apart, &mut of_a, &mut of_b);
                    separated | self.keyed_apart(b, a, apart, &mut of_b, &mut of_a)
                };
                if separated {
                    found.discriminants[i].extend(of_a);
                    found.discriminants[j].extend(of_b);
                } else {
                    let hint = self
                        .optional(a, b)
                        .map(|key| (key, i, j))
                        .or_else(|| self.optional(b, a).map(|key| (key, j, i)))
                        .map(|(key, requires, allows)| Hint {
                            key,
                            requires,
                            allows,
                        });
                    overlapping.push((i, j, hint));
                }
            }
        }
        found.overlapping = overlapping;
        found
    }

    /// Whether a schema item is an inclusion of `family` or of an application
    /// of it, as written
    pub(super) fn includes_family(&self, item: &SchemaItem, family: DeclId) -> bool {
        match item.element {
            Element::Include(included) => match self.db.ty(included) {
                Type::Decl(decl) => *decl == family,
                Type::Apply { base, .. } => {
                    matches!(self.db.ty(*base), Type::Decl(decl) if *decl == family)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether a case of `family` writes an inclusion of it
    pub(super) fn inductive(&self, family: DeclId) -> bool {
        self.db.declaration(family).cases.iter().any(|case| {
            let body = match self.db.ty(case.body) {
                Type::Quantified { body, .. } => *body,
                _ => case.body,
            };
            matches!(self.db.ty(body), Type::Schema(items)
                if items.iter().any(|item| self.includes_family(item, family)))
        })
    }

    /// The case of the inductive family `family` that positional items
    /// numbering from `low` to `high` can fit, if their counts leave only one.
    /// A case that includes the family after its items takes those and at
    /// least as many more as the family's shortest case. With `more`, an
    /// application of the family follows the items and adds what it holds.
    pub(super) fn counted_case(
        &self,
        family: DeclId,
        low: usize,
        high: Option<usize>,
        more: bool,
    ) -> Option<usize> {
        let cases = &self.db.declaration(family).cases;
        let mut ranges = Vec::new();
        for case in cases.iter() {
            let lanes = self.case_lanes(family, case).ok()?;
            if !lanes.closed || lanes.misplaced || !lanes.shape.keyed.is_empty() {
                return None;
            }
            ranges.push((lanes.counts(), lanes.tail));
        }
        let shortest = ranges
            .iter()
            .filter(|&&(_, tail)| !tail)
            .map(|&((low, _), _)| low)
            .min()?;
        let (low, high) = match more {
            true => (low + shortest, None),
            false => (low, high),
        };
        let mut admitting = (0..ranges.len()).filter(|&index| {
            let ((least, most), tail) = ranges[index];
            let least = match tail {
                true => least + shortest,
                false => least,
            };
            let most = most.filter(|_| !tail);
            high.is_none_or(|high| high >= least) && most.is_none_or(|most| low <= most)
        });
        let only = admitting.next()?;
        admitting.next().is_none().then_some(only)
    }

    /// Which binders of `family` a fold threads, if the family has the one
    /// form a schema with optional or repeated items is folded over: a case
    /// of one required item, and a case of one required item that includes
    /// the family after it. A binder is threaded if the case that includes
    /// the family gives another argument for it.
    pub(super) fn threaded(&self, family: DeclId) -> Option<Vec<bool>> {
        let declaration = self.db.declaration(family);
        let [first, second] = &declaration.cases[..] else {
            return None;
        };
        let mut lanes = Vec::new();
        for case in [first, second] {
            let found = self.case_lanes(family, case).ok()?;
            let required = |atom: &schema::Atom| atom.multiplicity == Multiplicity::Required;
            if !found.closed
                || found.misplaced
                || !found.shape.keyed.is_empty()
                || !found.positional.iter().all(required)
            {
                return None;
            }
            lanes.push(found);
        }
        let (base, cons) = match (lanes[0].tail, lanes[1].tail) {
            (false, true) => (0, 1),
            (true, false) => (1, 0),
            _ => return None,
        };
        if lanes[base].positional.len() != 1 || lanes[cons].positional.len() != 1 {
            return None;
        }
        // A binder the case passes on as it is, to what it includes and to
        // what it builds, is the same for the whole schema
        let case = &declaration.cases[cons];
        let count = match self.db.ty(declaration.ty) {
            Type::Quantified { binders, .. } => binders.len(),
            _ => 0,
        };
        let passed = |ty: TypeId| -> Vec<bool> {
            let args: &[Argument] = match self.db.ty(ty) {
                Type::Apply { args, .. } => args,
                _ => &[],
            };
            (0..count)
                .map(|slot| {
                    args.get(slot).is_some_and(|argument| {
                        let (Argument::Positional(ty)
                        | Argument::Keyword(_, ty)
                        | Argument::Expand(ty)) = *argument;
                        matches!(*self.db.ty(ty), Type::Bound { reference, .. }
                            if reference.depth == 0 && usize::from(reference.slot) == slot)
                    })
                })
                .collect()
        };
        Some(match (self.db.ty(case.body), self.db.ty(case.result)) {
            (Type::Quantified { body, .. }, &Type::Quantified { body: result, .. }) => {
                let Type::Schema(items) = self.db.ty(*body) else {
                    return None;
                };
                let Some(SchemaItem {
                    element: Element::Include(included),
                    ..
                }) = items.last()
                else {
                    return None;
                };
                let (included, built) = (passed(*included), passed(result));
                (0..count)
                    .map(|slot| !(included[slot] && built[slot]))
                    .collect()
            }
            _ => vec![false; count],
        })
    }

    /// A case's body flattened, each of the case's binders dynamic. An
    /// inclusion of `family` that the body writes isn't flattened.
    pub(super) fn case_lanes(&self, family: DeclId, case: &Case) -> Result<Lanes, Issue> {
        let body = match self.db.ty(case.body) {
            Type::Quantified { binders, body } => {
                let group = binders
                    .iter()
                    .map(|binder| self.closed(self.db.unknown_of(binder.kind)))
                    .collect();
                self.view(
                    *body,
                    self.intern_environment(self.empty_environment(), group),
                )
            }
            _ => self.closed(case.body),
        };
        let mut shape = Shape::default();
        let own = |item: &SchemaItem| self.includes_family(item, family);
        let written = match self.head(body)? {
            Head::Structural(view) => match self.db.ty(view.ty) {
                Type::Schema(items) if items.iter().any(own) => Some((view, items)),
                _ => None,
            },
            _ => None,
        };
        let mut misplaced = false;
        match written {
            Some((view, items)) => {
                let (last, rest) = items.split_last().expect("an item includes the family");
                misplaced = rest.iter().any(own) || last.multiplicity != Multiplicity::Required;
                if !misplaced {
                    self.flatten(view, rest, None, None, &mut shape, 0)?;
                }
            }
            None => self.include(body, Multiplicity::Required, 0, None, &mut shape, 0)?,
        }
        Ok(Lanes::new(shape, written.is_some(), misplaced))
    }

    /// Each two of an overloaded function's overloads that nothing separates,
    /// the earlier first, given each overload's parameters as a closed schema.
    /// Overloads are apart as a family's cases are, by a key or by their
    /// positional items, which are followed together as an inductive family's
    /// are: that tells a trailing item after a repeated one apart too. A binder
    /// separates by its bounds, as its rigid in `params` has them. A parameter
    /// of the dynamic type says nothing of what it takes, so it is taken to be
    /// apart from any other: what left it dynamic is reported where it is.
    pub(crate) fn overload_overlaps(&self, params: &[TypeId]) -> Vec<(usize, usize, Option<Hint>)> {
        let lanes: Vec<Option<Lanes>> = params
            .iter()
            .map(|&params| {
                let mut shape = Shape::default();
                let required = Multiplicity::Required;
                self.include(self.closed(params), required, 0, None, &mut shape, 0)
                    .ok()?;
                Some(Lanes::new(shape, false, false))
            })
            .collect();
        let live = vec![true; lanes.len()];
        let mut overlapping = Vec::new();
        for j in 0..lanes.len() {
            for i in 0..j {
                let (Some(a), Some(b)) = (&lanes[i], &lanes[j]) else {
                    overlapping.push((i, j, None));
                    continue;
                };
                let (mut of_a, mut of_b) = (Vec::new(), Vec::new());
                let apart = Apart {
                    dynamic: true,
                    depth: 0,
                };
                let separated = !self.followed(&lanes, &live, apart, (i, j), &mut of_a, &mut of_b)
                    || self.keyed_apart(a, b, apart, &mut of_a, &mut of_b)
                    || self.keyed_apart(b, a, apart, &mut of_b, &mut of_a);
                if !separated {
                    let hint = self
                        .optional(a, b)
                        .map(|key| (key, i, j))
                        .or_else(|| self.optional(b, a).map(|key| (key, j, i)))
                        .map(|(key, requires, allows)| Hint {
                            key,
                            requires,
                            allows,
                        });
                    overlapping.push((i, j, hint));
                }
            }
        }
        overlapping
    }

    /// Whether two closed schemas share no item sequence: their positional
    /// lanes cannot align, or a required keyed item on one side has no
    /// admitting key on the other or every admitting item's value is disjoint
    /// from it. Included schema rigids expand to their bounds.
    pub(super) fn disjoint_schemas(&self, a: TypeId, b: TypeId, depth: usize) -> bool {
        if self.depth(depth).is_err() || self.spend().is_err() {
            return false;
        }
        let keep = FxHashSet::default();
        let flatten = |schema: TypeId| -> Option<Lanes> {
            let mut shape = Shape::default();
            self.include(
                self.closed(schema),
                Multiplicity::Required,
                0,
                Some(&keep),
                &mut shape,
                0,
            )
            .ok()?;
            self.drop_vacuous(&mut shape).ok()?;
            Some(Lanes::new(shape, false, false))
        };
        let (Some(a), Some(b)) = (flatten(a), flatten(b)) else {
            return false;
        };
        let lanes = [Some(a), Some(b)];
        let live = [true, true];
        let (mut of_a, mut of_b) = (Vec::new(), Vec::new());
        let apart = Apart {
            dynamic: false,
            depth,
        };
        if !self.followed(&lanes, &live, apart, (0, 1), &mut of_a, &mut of_b) {
            return true;
        }
        let (a, b) = (lanes[0].as_ref().unwrap(), lanes[1].as_ref().unwrap());
        self.keyed_apart(a, b, apart, &mut of_a, &mut of_b)
            || self.keyed_apart(b, a, apart, &mut of_b, &mut of_a)
    }

    /// Whether some sequence of positional items fits both of two cases of an
    /// inductive family, each of which may go on as any case in `live` does.
    /// It follows both at once, from each place to those an item both take
    /// leads to. A place met again leads nowhere new: a sequence is finite, so
    /// one that fits both reaches the end of both without it. Where items are
    /// apart, that of a case still the one it began with is given as telling
    /// it from the other.
    fn followed(
        &self,
        lanes: &[Option<Lanes>],
        live: &[bool],
        apart: Apart,
        (i, j): (usize, usize),
        of_a: &mut Vec<TypeId>,
        of_b: &mut Vec<TypeId>,
    ) -> bool {
        let mut seen: FxHashSet<Place> = FxHashSet::default();
        let mut pending: Vec<Place> = vec![((i, 0, true), (j, 0, true))];
        while let Some(place) = pending.pop() {
            if !seen.insert(place) {
                continue;
            }
            // What can't be decided separates nothing
            if self.spend().is_err() {
                return true;
            }
            let (a, b) = place;
            // A case that can't be flattened fits anything
            let (Some(of), Some(other)) = (&lanes[a.0], &lanes[b.0]) else {
                return true;
            };
            let slot = |lanes: &Lanes, index: usize| lanes.shape.positional.get(index).copied();
            let (x, y) = (slot(of, a.1), slot(other, b.1));
            // Where a side may go without taking an item: past an item it may
            // lack, or on to a case its family's inclusion stands for
            let free = |side: &Lanes, (case, index, own): (usize, usize, bool), slot| match slot {
                Some(Slot::Atom(atom)) if atom.multiplicity == Multiplicity::Required => vec![],
                Some(Slot::Atom(_) | Slot::Opaque(_)) => vec![(case, index + 1, own)],
                None if side.tail => (0..lanes.len())
                    .filter(|&next| live[next])
                    .map(|next| (next, 0, false))
                    .collect(),
                None => vec![],
            };
            pending.extend(free(of, a, x).into_iter().map(|a| (a, b)));
            pending.extend(free(other, b, y).into_iter().map(|b| (a, b)));
            let (Some(x), Some(y)) = (x, y) else {
                if x.is_none() && y.is_none() && !of.tail && !other.tail {
                    return true;
                }
                continue;
            };
            // An opaque without positional items takes none
            let takes = |lanes: &Lanes, slot| match slot {
                Slot::Opaque(index) => lanes.shape.opaque[index].positional(),
                Slot::Atom(_) => true,
            };
            if !takes(of, x) || !takes(other, y) {
                continue;
            }
            if let (Slot::Atom(x), Slot::Atom(y)) = (x, y)
                && self.apart(x.ty, y.ty, apart)
            {
                if a.2 {
                    of_a.extend(written(x.ty));
                }
                if b.2 {
                    of_b.extend(written(y.ty));
                }
                continue;
            }
            // A repeated item, or an opaque, may take the next too
            let after = |(case, index, own): (usize, usize, bool), slot| match slot {
                Slot::Atom(atom) if atom.multiplicity != Multiplicity::Repeated => {
                    (case, index + 1, own)
                }
                _ => (case, index, own),
            };
            pending.push((after(a, x), after(b, y)));
        }
        false
    }

    /// Whether a case has a required item of the bottom type, which nothing
    /// fits: `Some` with its literal key, if it has one
    fn vacant(&self, lanes: &Lanes) -> Option<Option<TypeId>> {
        let bottom = |term| self.reify(term).ok() == Some(self.db.bottom());
        let required = |multiplicity| multiplicity == Multiplicity::Required;
        if let Some(atom) = (lanes.shape.keyed.iter())
            .find(|atom| required(atom.multiplicity) && bottom(atom.value))
        {
            return Some(self.literal_type(atom.key).ok().flatten());
        }
        (lanes.positional.iter())
            .any(|atom| required(atom.multiplicity) && bottom(atom.ty))
            .then_some(None)
    }

    /// Whether two item types share no value. A rigid's values are its bounds',
    /// so it shares none with a type that one of its bounds shares none with.
    /// With `apart.dynamic`, the dynamic type is apart from any type.
    fn apart(&self, a: Term, b: Term, apart: Apart) -> bool {
        let (Ok(a), Ok(b)) = (self.reify(a), self.reify(b)) else {
            return false;
        };
        if apart.dynamic && [a, b].contains(&self.db.unknown()) {
            return true;
        }
        self.disjoint_types_at(a, b, apart.depth)
    }

    /// Whether no count of positional items fits both cases
    fn counted(&self, a: &Lanes, b: &Lanes) -> bool {
        let ((a_low, a_high), (b_low, b_high)) = (a.counts(), b.counts());
        let below = |high: Option<usize>, low| high.is_some_and(|high| high < low);
        a.closed && b.closed && (below(a_high, b_low) || below(b_high, a_low))
    }

    /// Whether the cases' leading required positional items, which take the
    /// first items whatever follows, are apart at some position
    fn positioned(
        &self,
        a: &Lanes,
        b: &Lanes,
        of_a: &mut Vec<TypeId>,
        of_b: &mut Vec<TypeId>,
    ) -> bool {
        let leading = |lanes: &Lanes| {
            let slots = lanes.shape.positional.iter().map_while(|slot| match *slot {
                Slot::Atom(atom) if atom.multiplicity == Multiplicity::Required => Some(atom),
                _ => None,
            });
            slots.collect::<Vec<_>>()
        };
        let mut separated = false;
        let apart = Apart {
            dynamic: false,
            depth: 0,
        };
        for (x, y) in leading(a).into_iter().zip(leading(b)) {
            if self.apart(x.ty, y.ty, apart) {
                separated = true;
                of_a.extend(written(x.ty));
                of_b.extend(written(y.ty));
            }
        }
        separated
    }

    /// Each required item of a literal key of a case, with the key
    fn required<'a>(&self, lanes: &'a Lanes) -> Vec<(TypeId, &'a KeyedAtom)> {
        lanes
            .shape
            .keyed
            .iter()
            .filter_map(|atom| {
                let key = self.literal_type(atom.key).ok().flatten()?;
                (atom.multiplicity == Multiplicity::Required).then_some((key, atom))
            })
            .collect()
    }

    /// The items of a case that an item with the literal key `key` may land on:
    /// those of the key, or the narrowest domains that own it. `None` if that
    /// can't be told.
    fn landing<'a>(&self, lanes: &'a Lanes, key: Term) -> Option<Vec<&'a KeyedAtom>> {
        let literal = self.literal_type(key).ok()??;
        let mut literals = Vec::new();
        let mut domains = Vec::new();
        for atom in &lanes.shape.keyed {
            match self.literal_type(atom.key).ok()? {
                Some(other) if other == literal => literals.push(atom),
                Some(_) => {}
                None if self.admits(atom.key, key).ok()? => domains.push(atom),
                None => {}
            }
        }
        // A literal key owns its items
        if !literals.is_empty() {
            return Some(literals);
        }
        if domains.len() <= 1 {
            return Some(domains);
        }
        let keys: Vec<TypeId> = domains
            .iter()
            .map(|atom| self.reify(atom.key))
            .collect::<Result<_, _>>()
            .ok()?;
        let owned = self.owning(literal, &keys).ok()?;
        Some(owned.into_iter().map(|(index, _)| domains[index]).collect())
    }

    /// Whether a keyed item that `a` requires separates it from `b`: no item of
    /// `b` takes the key, or each that may has a value apart from `a`'s. The
    /// key's item of a schema that fits `a` is an item of `b` only if `b` takes
    /// it, on one of those.
    fn keyed_apart(
        &self,
        a: &Lanes,
        b: &Lanes,
        apart: Apart,
        of_a: &mut Vec<TypeId>,
        of_b: &mut Vec<TypeId>,
    ) -> bool {
        if !b.keyed {
            return false;
        }
        let mut separated = false;
        for (_, x) in self.required(a) {
            let Some(landing) = self.landing(b, x.key) else {
                continue;
            };
            if landing.iter().all(|y| self.apart(x.value, y.value, apart)) {
                separated = true;
                // A key that `b` doesn't take separates by its presence alone
                if !landing.is_empty() {
                    of_a.extend(written(x.value));
                    of_b.extend(landing.iter().filter_map(|y| written(y.value)));
                }
            }
        }
        // A required domain key separates if every keyed item of `b` has
        // either a disjoint key or a disjoint value
        for x in &a.shape.keyed {
            if x.multiplicity != Multiplicity::Required
                || !matches!(self.literal_type(x.key), Ok(None))
            {
                continue;
            }
            if b.shape
                .keyed
                .iter()
                .all(|y| self.apart(x.key, y.key, apart) || self.apart(x.value, y.value, apart))
            {
                separated = true;
            }
        }
        separated
    }

    /// A literal key `a` requires that `b` has an item of that it may lack
    fn optional(&self, a: &Lanes, b: &Lanes) -> Option<TypeId> {
        self.required(a).into_iter().find_map(|(key, x)| {
            let landing = self.landing(b, x.key)?;
            let lacking = (landing.iter()).any(|y| y.multiplicity != Multiplicity::Required);
            lacking.then_some(key)
        })
    }
}

/// An item's type as its schema writes it
fn written(term: Term) -> Option<TypeId> {
    match term {
        Term::View(view) => Some(view.ty),
        _ => None,
    }
}
