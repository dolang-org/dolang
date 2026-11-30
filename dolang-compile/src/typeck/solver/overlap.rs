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

use super::{
    schema::{KeyedAtom, Shape, Slot, range},
    *,
};
use crate::typeck::r#type::Case;

/// What is found of a family's cases
pub(crate) struct Overlaps {
    /// The types of each case's items that tell it from another case, as its
    /// body writes them
    pub(crate) discriminants: Vec<Vec<TypeId>>,
    /// Each two cases that nothing separates, the earlier first
    pub(crate) overlapping: Vec<(usize, usize, Option<Hint>)>,
    /// Each case no schema fits, with the literal key of a required item of it
    /// that has no value, if it is keyed
    pub(crate) empty: Vec<(usize, Option<TypeId>)>,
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
struct Lanes {
    shape: Shape,
    /// The positional items, and whether they are all of them: no opaque has
    /// positional items
    positional: Vec<schema::Atom>,
    closed: bool,
    /// Whether no opaque has keyed items
    keyed: bool,
}

impl Solver<'_> {
    /// What separates the cases of `family` from one another
    pub(crate) fn overlaps(&self, family: DeclId) -> Overlaps {
        let cases = &self.db.declaration(family).cases;
        let lanes: Vec<Option<Lanes>> = cases
            .iter()
            .map(|case| self.case_lanes(case).ok())
            .collect();
        let mut found = Overlaps {
            discriminants: vec![Vec::new(); cases.len()],
            overlapping: Vec::new(),
            empty: Vec::new(),
        };
        for (index, lanes) in lanes.iter().enumerate() {
            if let Some(lanes) = lanes
                && let Some(key) = self.vacant(lanes)
            {
                found.empty.push((index, key));
            }
        }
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
                let mut separated =
                    self.counted(a, b) | self.positioned(a, b, &mut of_a, &mut of_b);
                separated |= self.keyed_apart(a, b, &mut of_a, &mut of_b);
                separated |= self.keyed_apart(b, a, &mut of_b, &mut of_a);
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

    /// A case's body flattened, each of the case's binders dynamic
    fn case_lanes(&self, case: &Case) -> Result<Lanes, Issue> {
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
        self.include(body, Multiplicity::Required, 0, None, &mut shape, 0)?;
        let mut positional = Vec::new();
        let mut closed = true;
        for slot in &shape.positional {
            match *slot {
                Slot::Atom(atom) => positional.push(atom),
                Slot::Opaque(index) => closed &= !shape.opaque[index].positional(),
            }
        }
        let keyed = !shape.opaque.iter().any(|opaque| opaque.keyed());
        Ok(Lanes {
            shape,
            positional,
            closed,
            keyed,
        })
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

    /// Whether two item types share no value
    fn apart(&self, a: Term, b: Term) -> bool {
        match (self.reify(a), self.reify(b)) {
            (Ok(a), Ok(b)) => self.disjoint_types(a, b),
            _ => false,
        }
    }

    /// Whether no count of positional items fits both cases
    fn counted(&self, a: &Lanes, b: &Lanes) -> bool {
        let counts = |lanes: &Lanes| {
            let ranges = lanes.positional.iter().map(|atom| range(atom.multiplicity));
            ranges.fold((0, Some(0)), |(low, high), (least, most)| {
                (low + least, high.zip(most).map(|(high, most)| high + most))
            })
        };
        let ((a_low, a_high), (b_low, b_high)) = (counts(a), counts(b));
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
        for (x, y) in leading(a).into_iter().zip(leading(b)) {
            if self.apart(x.ty, y.ty) {
                separated = true;
                of_a.extend(written(x.ty));
                of_b.extend(written(y.ty));
            }
        }
        separated
    }

    /// The single required item of each literal key of a case, with the key
    fn required<'a>(&self, lanes: &'a Lanes) -> Vec<(TypeId, &'a KeyedAtom)> {
        let keys: Vec<Option<TypeId>> = (lanes.shape.keyed.iter())
            .map(|atom| self.literal_type(atom.key).ok().flatten())
            .collect();
        (lanes.shape.keyed.iter().zip(&keys))
            .filter_map(|(atom, &key)| {
                let key = key?;
                let single = keys.iter().filter(|&&other| other == Some(key)).count() == 1;
                (single && atom.multiplicity == Multiplicity::Required).then_some((key, atom))
            })
            .collect()
    }

    /// The items of a case that an item with the literal key `key` may land on:
    /// those of the key, or the domains that admit it. `None` if that can't be
    /// told.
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
        Some(match literals.is_empty() {
            true => domains,
            false => literals,
        })
    }

    /// Whether a literal key that `a` requires separates it from `b`: no item of
    /// `b` takes the key, or each that may has a value apart from `a`'s. The
    /// key's item of a schema that fits `a` is an item of `b` only if `b` takes
    /// it, on one of those.
    fn keyed_apart(
        &self,
        a: &Lanes,
        b: &Lanes,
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
            if landing.iter().all(|y| self.apart(x.value, y.value)) {
                separated = true;
                // A key that `b` doesn't take separates by its presence alone
                if !landing.is_empty() {
                    of_a.extend(written(x.value));
                    of_b.extend(landing.iter().filter_map(|y| written(y.value)));
                }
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
