//! Schema inclusion.
//!
//! A schema admits item sequences. Positional items are distributed by count,
//! as the runtime binds positional arguments: each required item takes one,
//! optional items take what is left over from left to right, and a repeated
//! item takes the rest. Keyed items are unordered across keys; within a key, a
//! literal key takes as many items as it admits, in order, as a named parameter
//! does, and a domain takes the rest. Positional and keyed items are
//! independent.
//!
//! A parameter list binds by count, so on the actual side it fills only as
//! counting does. Other schemas may fill their multiplicities any way that
//! fits, and the schema a value holds may also be taken by any filling of the
//! expected side: where counting is refuted, a filling still fits when its
//! types prove some path ([`Fill`]). At a call, a rest takes the items left
//! over in its lanes, which its schema holds as values.
//!
//! Both sides are flattened into lanes of atoms, splicing inclusions, except
//! for a call's rest whose items are all known, which stays whole, as does a
//! schema family's application, which the items left over must fit. Schemas
//! that can't be exposed stay opaque: the same rigid on both sides pairs up, an
//! actual rigid otherwise stands for its bound, and the dynamic schema leaves
//! the lanes it occupies unchecked but for the required items that lead the
//! positional lane, whose positions it can't change. Inclusion holds when every way of filling
//! the actual side's multiplicities fits the expected side; each actual atom
//! must then fit every expected atom its items can land on.
//!
//! Where items are bound as arguments, those whose places are forced relate
//! first, one by one, and are set aside (`Solver::peel`): a required item
//! leading the actual side's positional lane lands on the expected side's
//! first, a required item ending each lane on the other's last, and a literal
//! key's required items on the expected side's items of that key. When each
//! side is then left a single opaque, the two relate directly; otherwise what
//! is left relates as a whole, as follows.
//!
//! A variable without a counterpart takes what the other side has left: on the
//! expected side, the actual items left over become its lower bound, and on
//! the actual side, the expected items left over become its upper bound.
//!
//! A keyed item that may be absent and whose value is the bottom type admits
//! no items, so on the actual side it has nothing to fit.
//!
//! Where the expected side has several keyed domains, as a lookup's
//! `{*(K): V, ...}` does, an item belongs to the narrowest domain that admits
//! its key, as a literal key owns its items, rather than to any domain that
//! would take it: otherwise a domain of every key would leave the others
//! nothing to check. A domain counts the items it owns as a literal key does,
//! so `{(Str): V}` takes exactly one item with a `Str` key.

use dolang_util::sort::SortDyn;

use bitvec::{bitbox, boxed::BitBox};

use super::*;

/// How many ways of filling the actual side's multiplicities are tried before
/// an alignment is given up
const COMBINATIONS: usize = 4096;

#[derive(Clone, Copy, Debug)]
pub(super) struct Atom {
    pub(super) multiplicity: Multiplicity,
    pub(super) ty: Term,
    /// The top-level item it came from, for diagnostics
    pub(super) item: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct KeyedAtom {
    pub(super) multiplicity: Multiplicity,
    pub(super) key: Term,
    pub(super) value: Term,
    item: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Opacity {
    Unknown,
    /// A rigid, as its closed view, or a skolem
    Rigid(Term),
    Infer(InferVarId),
    /// A mapping over packs some of which are being inferred. It relates to a
    /// mapping of the same pattern pack by pack; on the expected side, one
    /// without such a counterpart chooses its packs from the actual side's
    /// items ([`Solver::invert`]).
    Mapped(Term),
    /// A schema that stays whole: a parameter list's rest whose items are all
    /// known, at a call, or a schema family's application. On the expected
    /// side it takes the items left over in its lanes, as the values a rest
    /// holds or what must fit a case of the family.
    Rest(Term),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Opaque {
    pub(super) opacity: Opacity,
    /// Whether it admits positional items, keyed items, or both
    lanes: Rest,
    pub(super) item: usize,
}

impl Opaque {
    pub(super) fn positional(&self) -> bool {
        self.lanes != Rest::Keyed
    }

    pub(super) fn keyed(&self) -> bool {
        self.lanes != Rest::Positional
    }
}

/// What an expected schema variable takes from the actual side
#[derive(Clone, Copy, Debug)]
pub(super) enum Collected {
    Atom(Atom),
    Keyed(KeyedAtom),
    /// The dynamic schema, with the top-level item it came from
    Unknown(usize),
    /// A schema term included whole, with the top-level item it came from. A
    /// split rebuilds a side with these ([`Solver::split`]), and a schema
    /// family's application that ends the actual side is left over whole
    /// ([`Solver::tail`]); nothing else collects them.
    Include(Term, usize),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Slot {
    Atom(Atom),
    /// An index into [`Shape::opaque`]. Every opaque has a slot here, whatever
    /// its lanes, so pairs keep their positional order.
    Opaque(usize),
}

#[derive(Clone, Default, Debug)]
pub(super) struct Shape {
    pub(super) positional: Vec<Slot>,
    pub(super) keyed: Vec<KeyedAtom>,
    pub(super) opaque: Vec<Opaque>,
}

/// The inclusive range of a multiplicity's counts; `None` is unbounded
pub(super) fn range(multiplicity: Multiplicity) -> (usize, Option<usize>) {
    match multiplicity {
        Multiplicity::Required => (1, Some(1)),
        Multiplicity::Optional => (0, Some(1)),
        Multiplicity::Repeated => (0, None),
    }
}

/// Where an item sits in a schema: at a position, or under a key
#[derive(Clone, Copy, Debug)]
pub(crate) enum ItemPlace {
    Position(usize),
    Key(TypeId),
}

/// A schema chosen from a variable's upper bounds
#[derive(Clone, Copy, Debug)]
pub(super) enum UpperSchema {
    /// Below every bound
    Solved(TypeId),
    /// The schema any solution would have to be, where none exists
    Refuted(TypeId),
}

impl Solver<'_> {
    /// Choose a closed shape from schema upper bounds. This is deliberately
    /// limited to required literal items; it does not invent schema
    /// intersections. The shape comes from a bound whose items are all
    /// required, positional or literal-keyed: every solution is below it, so it
    /// has exactly those items, and its values are their meets with what they
    /// land on in the other bounds. Where no solution exists, the candidate is
    /// [`UpperSchema::Refuted`]: when an item lands nowhere, or the candidate
    /// fails a bound and no meet that built it fell back to the dynamic type.
    pub(super) fn upper_schema(&self, upper: &[TypeId]) -> Result<UpperSchema, Residual> {
        let shape = upper
            .iter()
            .find_map(|&ty| match self.db.ty(ty) {
                Type::Schema(items)
                    if items.iter().all(|item| {
                        item.multiplicity == Multiplicity::Required
                            && match item.element {
                                Element::Positional(_) => true,
                                Element::Keyed { key, .. } => self.db.literal(key).is_some(),
                                Element::Include(_) | Element::Map(_) => false,
                            }
                    }) =>
                {
                    Some(items)
                }
                _ => None,
            })
            .ok_or(Residual::Inference)?;
        let unknown = self.db.unknown();
        let (mut exact, mut unadmitted) = (true, false);
        let mut position = 0;
        let mut items = Vec::new();
        for source in shape.iter() {
            let (place, mut value) = match source.element {
                Element::Positional(value) => {
                    position += 1;
                    (ItemPlace::Position(position - 1), value)
                }
                Element::Keyed { key, value } => (ItemPlace::Key(key), value),
                Element::Include(_) | Element::Map(_) => unreachable!("a closed literal shape"),
            };
            for &bound in upper {
                if matches!(self.db.ty(bound), Type::Unknown(_)) {
                    exact = false;
                    continue;
                }
                let landed = match self.landing_values(bound, place) {
                    Ok(landed) => landed,
                    Err(Issue::Contradiction(_)) => {
                        unadmitted = true;
                        continue;
                    }
                    Err(Issue::Residual(_)) => return Err(Residual::Inference),
                };
                for landed in landed {
                    if landed == unknown {
                        exact = false;
                        continue;
                    }
                    value = if value == unknown {
                        landed
                    } else {
                        self.meet_tracked(value, landed, &mut exact)
                            .map_err(|_| Residual::Inference)?
                    };
                }
            }
            let element = match place {
                ItemPlace::Position(_) => Element::Positional(value),
                ItemPlace::Key(key) => Element::Keyed { key, value },
            };
            items.push(SchemaItem {
                multiplicity: Multiplicity::Required,
                element,
            });
        }
        let candidate = self.db.intern(Type::Schema(items.into()));
        if unadmitted {
            return Ok(UpperSchema::Refuted(candidate));
        }
        let mut refuted = false;
        for &bound in upper {
            match self
                .probe(candidate, bound)
                .map_err(|_| Residual::Inference)?
            {
                Status::Proven => {}
                Status::Contradicted if exact => refuted = true,
                Status::Contradicted | Status::Unresolved => return Err(Residual::Inference),
            }
        }
        Ok(if refuted {
            UpperSchema::Refuted(candidate)
        } else {
            UpperSchema::Solved(candidate)
        })
    }

    /// The meet of the values of a closed schema's items that an item at a place
    /// lands on (see [`Self::landing_values`])
    pub(crate) fn landing_item(&self, schema: TypeId, place: ItemPlace) -> Result<TypeId, Issue> {
        let mut met = self.db.top();
        for value in self.landing_values(schema, place)? {
            met = self.meet(met, value)?;
        }
        Ok(met)
    }

    /// The values of a closed schema's items that an item at a place may land
    /// on, as relating schemas matches them: a position lands on the positional
    /// items that may sit at its index, and a key on the items of that literal
    /// key, or without any, on the domains that own it. Unlike a projection's selection, a
    /// position is no `Int` key. A schema family's item lands in whichever case
    /// it is, as a read of it does.
    fn landing_values(&self, schema: TypeId, place: ItemPlace) -> Result<Vec<TypeId>, Issue> {
        if let Some(cases) = self.family_cases(schema, Variance::Invariant) {
            let mut values = Vec::new();
            let mut refused = None;
            for case in cases {
                match self.landing_values(case, place) {
                    Ok(landed) => values.extend(landed),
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
        let mut shape = Shape::default();
        let term = self.closed(schema);
        self.include(term, Multiplicity::Required, 0, None, &mut shape, 0)?;
        // An included schema not yet known may hold any item in its lanes
        let lanes = |opaque: &&Opaque| match place {
            ItemPlace::Position(_) => opaque.positional(),
            ItemPlace::Key(_) => opaque.keyed(),
        };
        if let Some(opaque) = shape.opaque.iter().find(lanes) {
            return match opaque.opacity {
                Opacity::Unknown => Ok(vec![self.db.unknown()]),
                _ => Err(Residual::Unsupported("a schema including a schema not yet known").into()),
            };
        }
        let mut values = Vec::new();
        let key = match place {
            ItemPlace::Position(index) => {
                // The indexes an item may cover run from the fewest items
                // before it to one short of the most items through it
                let (mut fewest, mut most) = (0, Some(0));
                for slot in &shape.positional {
                    let Slot::Atom(atom) = slot else {
                        continue;
                    };
                    let (min, max) = range(atom.multiplicity);
                    let through = most.zip(max).map(|(most, max)| most + max);
                    if fewest <= index && through.is_none_or(|through| index < through) {
                        values.push(self.reify(atom.ty)?);
                    }
                    fewest += min;
                    most = through;
                }
                let index = i128::try_from(index).map_err(|_| Residual::Inference)?;
                self.db.intern(Type::Literal(Literal::Int(index)))
            }
            ItemPlace::Key(key) => {
                let key = self.db.regular(key);
                let mut domains = Vec::new();
                for atom in &shape.keyed {
                    let (ty, value) = (self.reify(atom.key)?, atom.value);
                    match self.db.literal(ty) {
                        Some(_) if self.db.regular(ty) == key => values.push(self.reify(value)?),
                        Some(_) => {}
                        None => domains.push((ty, value)),
                    }
                }
                // A literal key owns its items
                if values.is_empty() {
                    let keys: Vec<TypeId> = domains.iter().map(|&(key, _)| key).collect();
                    for (d, _) in self.owning(key, &keys)? {
                        values.push(self.reify(domains[d].1)?);
                    }
                }
                key
            }
        };
        if values.is_empty() {
            return Err(Issue::Contradiction(Contradiction::Unadmitted(key)));
        }
        Ok(values)
    }

    /// Relate two exposed schemas: their forced items one by one, then what is
    /// left of them.
    pub(super) fn schemas(
        &self,
        av: TypeView,
        xs: &[SchemaItem],
        bv: TypeView,
        ys: &[SchemaItem],
        expected: Term,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        if let Some(shape) = rest_shape(ys) {
            return self.rest_shaped(av, xs, bv, shape, expected, obligation);
        }
        let fill = match self.relation(obligation) {
            Relation::Subtype { fill, .. } | Relation::Case { fill, .. } => fill,
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => Fill::Arguments,
        };
        let mut b = Shape::default();
        if fill == Fill::Arguments {
            self.parameters(bv, ys, &mut b)?;
        } else {
            self.flatten(bv, ys, None, None, &mut b, 0)?;
        }
        let mut a = Shape::default();
        self.flatten(av, xs, None, None, &mut a, 0)?;
        self.drop_vacuous(&mut a)?;
        // Nothing is known of what a family's application holds but that it
        // fits a case, so it only goes whole to a rest that ends the expected
        // side, after required items that take as many
        if a.opaque
            .iter()
            .any(|opaque| matches!(opaque.opacity, Opacity::Rest(_)))
        {
            let ends = |shape: &Shape| match (&shape.opaque[..], shape.positional.last()) {
                ([only], Some(Slot::Opaque(_))) if shape.keyed.is_empty() => {
                    matches!(only.opacity, Opacity::Rest(_))
                }
                _ => false,
            };
            let required = |slot: &Slot| matches!(slot, Slot::Atom(atom) if atom.multiplicity == Multiplicity::Required);
            let fixed = b.positional.len().saturating_sub(1);
            if ends(&a)
                && ends(&b)
                && a.positional.len() > fixed
                && a.positional[..fixed].iter().all(required)
                && b.positional[..fixed].iter().all(required)
            {
                return self.collect(&a, &b, &[0], obligation);
            }
            // One that includes itself is otherwise read as any number of
            // its cases' own items
            if !self.read_families(&mut a)? {
                return Err(Residual::Unsupported(
                    "a schema family included in the schema being checked",
                )
                .into());
            }
        }
        // A side that is only one variable or rigid is that opaque, as `{...X}`
        // is `X`, so it relates to the whole of the other side, itself reduced
        // the same way. A side that is a bare rigid or skolem already stands
        // here as `{...X}` ([`Self::abstract_schema`]), so its opaque relates
        // by pairing instead: as itself, it would only come back.
        let sides = self.relation(obligation).sides();
        let bare = |side: Option<Term>| -> Result<bool, Issue> {
            let Some(side) = side else {
                return Ok(false);
            };
            Ok(match self.head(side)? {
                Head::Skolem(_) => true,
                Head::Structural(view) => self.rigid(view.ty)?.is_some(),
                _ => false,
            })
        };
        let (bare_a, bare_b) = (bare(sides.map(|(a, _)| a))?, bare(sides.map(|(_, b)| b))?);
        let rigid = |sole: &(Term, usize)| !matches!(sole.0, Term::Infer(_));
        let sole_a = self.sole(&a).filter(|sole| !(bare_a && rigid(sole)));
        let sole_b = self.sole(&b).filter(|sole| !(bare_b && rigid(sole)));
        if let Some((actual, item)) = sole_a {
            let expected = sole_b.map_or(expected, |(expected, _)| expected);
            self.derive(obligation, actual, expected, Step::Item(item));
            return Ok(());
        }
        if let (Some((expected, item)), Some((actual, _))) =
            (sole_b, self.relation(obligation).sides())
        {
            self.derive(obligation, actual, expected, Step::Item(item));
            return Ok(());
        }
        let mut pairs = self.pair(&a, &b)?;
        // A bare actual rigid or skolem the other side doesn't hold relates
        // through its bounds, as it would anywhere else, rather than standing
        // for a variable across from it
        if bare_a
            && pairs.is_empty()
            && let Some((actual, _)) = sides
        {
            let of = match self.head(actual)? {
                Head::Skolem(id) => Abstract::Skolem(id),
                Head::Structural(view) => Abstract::Rigid(view.ty),
                _ => unreachable!("a bare side is a rigid or skolem"),
            };
            let b = self.head(expected)?;
            if self.by_bounds(of, &b, expected, obligation)?.is_break() {
                return Ok(());
            }
        }
        self.cross(&a, &b, &mut pairs, obligation)?;
        // Mappings paired by pattern relate pack by pack
        for &(i, j) in &pairs {
            match (a.opaque[i].opacity, b.opaque[j].opacity) {
                (Opacity::Mapped(x), Opacity::Mapped(y) | Opacity::Rigid(y))
                | (Opacity::Rigid(x), Opacity::Mapped(y)) => {
                    self.derive(obligation, x, y, Step::Item(a.opaque[i].item));
                }
                _ => {}
            }
        }
        // An actual mapping without a counterpart, like an actual variable, waits
        // for its packs to be decided elsewhere
        if a.opaque.iter().enumerate().any(|(i, o)| {
            matches!(o.opacity, Opacity::Mapped(_)) && !pairs.iter().any(|&(x, _)| x == i)
        }) {
            return Err(Residual::Inference.into());
        }
        // Every actual rigid without a counterpart stands for its bound
        let paired: FxHashSet<Term> = pairs
            .iter()
            .filter_map(|&(i, _)| match a.opaque[i].opacity {
                Opacity::Rigid(ty) => Some(ty),
                _ => None,
            })
            .collect();
        let paired_variables: FxHashSet<InferVarId> = pairs
            .iter()
            .filter_map(|&(i, _)| match a.opaque[i].opacity {
                Opacity::Infer(id) => Some(id),
                _ => None,
            })
            .collect();
        let peel = |a: &mut Shape, b: &mut Shape| {
            if fill == Fill::Contents {
                Ok(Vec::new())
            } else {
                self.peel(a, b)
            }
        };
        let derive_all = |peeled: Vec<(Term, Term, usize)>| {
            for (actual, expected, item) in peeled {
                self.derive(obligation, actual, expected, Step::Item(item));
            }
        };
        // What is left of each side beside the pairs may be a single opaque,
        // which then stands for the rest of the schema on its side. An actual
        // rigid relates there as itself, before it would stand for its bound.
        let (mut peeled_a, mut peeled_b) = (a.clone(), b.clone());
        let peeled = peel(&mut peeled_a, &mut peeled_b)?;
        if let Some((actual, expected, item)) = self.lone(&peeled_a, &peeled_b, &pairs) {
            derive_all(peeled);
            self.derive(obligation, actual, expected, Step::Item(item));
            return Ok(());
        }
        if self.split(&a, &b, &pairs, obligation)? {
            return Ok(());
        }
        if a.opaque
            .iter()
            .any(|o| matches!(o.opacity, Opacity::Rigid(ty) if !paired.contains(&ty)))
        {
            a = Shape::default();
            self.flatten(av, xs, None, Some(&paired), &mut a, 0)?;
            self.drop_vacuous(&mut a)?;
            derive_all(peel(&mut a, &mut b)?);
        } else {
            (a, b) = (peeled_a, peeled_b);
            derive_all(peeled);
        }
        // Nothing but itself is known to be admitted by an expected rigid
        let b_paired: FxHashSet<usize> = pairs.iter().map(|&(_, j)| j).collect();
        if b.opaque
            .iter()
            .enumerate()
            .any(|(j, o)| matches!(o.opacity, Opacity::Rigid(_)) && !b_paired.contains(&j))
        {
            return Err(Issue::Contradiction(Contradiction::Rigid));
        }
        let collectors: Vec<usize> = (0..b.opaque.len())
            .filter(|j| {
                matches!(
                    b.opaque[*j].opacity,
                    Opacity::Infer(_) | Opacity::Mapped(_) | Opacity::Rest(_)
                ) && !b_paired.contains(j)
            })
            .collect();
        // A variable without a counterpart takes what the other side has left.
        // Where the actual side has several, how to split what is left between
        // them waits for all but one to be decided elsewhere.
        let unpaired: Vec<usize> = (0..a.opaque.len())
            .filter(|&i| {
                matches!(a.opaque[i].opacity, Opacity::Infer(id) if !paired_variables.contains(&id))
            })
            .collect();
        match unpaired[..] {
            [] => {}
            [only] if collectors.is_empty() => return self.remainder(&a, &b, only, obligation),
            _ => return Err(Residual::Inference.into()),
        }
        if !collectors.is_empty() {
            return self.collect(&a, &b, &collectors, obligation);
        }
        let open = |shape: &Shape, lane: fn(&Opaque) -> bool| {
            shape
                .opaque
                .iter()
                .any(|o| o.opacity == Opacity::Unknown && lane(o))
        };
        if !open(&a, Opaque::positional) && !open(&b, Opaque::positional) {
            self.positional(&a, &b, obligation)?;
        } else {
            self.prefix(&a, &b, obligation)?;
        }
        self.keyed(
            &a.keyed,
            &b.keyed,
            open(&a, Opaque::keyed),
            open(&b, Opaque::keyed),
            None,
            obligation,
        )
    }

    /// Relate schemas where the expected side has variables, mappings over
    /// packs being inferred, or rests without a counterpart: one in any lanes,
    /// or one positional and one keyed. A positional one must end its lane,
    /// after required or optional items, and a keyed one takes the keyed items
    /// that the expected side doesn't name. What a variable takes becomes its
    /// lower bound, decides a mapping's packs, or is the values a rest holds.
    fn collect(
        &self,
        a: &Shape,
        b: &Shape,
        collectors: &[usize],
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let (positional, keyed) = match *collectors {
            [only] => {
                let var = b.opaque[only];
                (
                    var.positional().then_some(only),
                    var.keyed().then_some(only),
                )
            }
            [x, y] => {
                let (p, k) = match (b.opaque[x].lanes, b.opaque[y].lanes) {
                    (Rest::Positional, Rest::Keyed) => (x, y),
                    (Rest::Keyed, Rest::Positional) => (y, x),
                    _ => return Err(Residual::Inference.into()),
                };
                (Some(p), Some(k))
            }
            _ => return Err(Residual::Inference.into()),
        };
        let (mut taken, overflow) = self.gather(a, b, positional, keyed, obligation)?;
        if positional == keyed {
            taken.extend(overflow);
            return self.consume(b.opaque[collectors[0]], taken, obligation);
        }
        if let Some(p) = positional {
            self.consume(b.opaque[p], taken, obligation)?;
        }
        if let Some(k) = keyed {
            self.consume(b.opaque[k], overflow, obligation)?;
        }
        Ok(())
    }

    /// Give `var`, an expected variable, mapping or rest, the items it takes
    fn consume(
        &self,
        var: Opaque,
        collected: Vec<Collected>,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let step = || {
            Step::Rest(
                collected
                    .iter()
                    .map(|collected| match *collected {
                        Collected::Atom(atom) => atom.item,
                        Collected::Keyed(atom) => atom.item,
                        Collected::Unknown(item) | Collected::Include(_, item) => item,
                    })
                    .collect(),
            )
        };
        match var.opacity {
            Opacity::Infer(id) => {
                let taken = self.synthetic(&collected);
                self.derive(obligation, taken, Term::Infer(id), step());
                Ok(())
            }
            Opacity::Rest(rest) => {
                // A family's application left over alone is what the rest
                // takes, as `{...X}` is `X`
                if let [Collected::Include(term, _)] = collected[..] {
                    self.derive(obligation, term, rest, Step::Follows);
                    return Ok(());
                }
                let taken = self.synthetic(&collected);
                self.derive(obligation, taken, rest, step());
                Ok(())
            }
            Opacity::Mapped(mapping) => self.invert(mapping, &collected, var, obligation),
            _ => unreachable!("only variables, mappings and rests are collected into"),
        }
    }

    /// The actual items that land on the expected opaques at `positional` and
    /// `keyed`, in those lanes, relating the rest
    fn gather(
        &self,
        a: &Shape,
        b: &Shape,
        positional: Option<usize>,
        keyed: Option<usize>,
        obligation: ObligationId,
    ) -> Result<(Vec<Collected>, Vec<Collected>), Issue> {
        let unknown = |shape: &Shape, lane: fn(&Opaque) -> bool| {
            shape
                .opaque
                .iter()
                .any(|o| o.opacity == Opacity::Unknown && lane(o))
        };
        if unknown(b, Opaque::positional) || unknown(b, Opaque::keyed) {
            // What the expected variables take beside the dynamic schema can't
            // be told, so they may be anything
            for o in [positional, keyed].into_iter().flatten() {
                if let Opacity::Infer(id) = b.opaque[o].opacity {
                    self.state_mut(id).mark(VariableFlags::DYNAMIC);
                }
            }
            return Err(Residual::Inference.into());
        }
        let mut taken = Vec::new();
        if let Some(variable) = positional {
            taken = self.tail(a, b, variable, obligation)?;
        } else if !unknown(a, Opaque::positional) {
            self.positional(a, b, obligation)?;
        }
        let mut overflow = Vec::new();
        if keyed.is_some() {
            // A domain could take the same items
            for y in &b.keyed {
                if !self.literal(y.key)? {
                    return Err(Residual::Inference.into());
                }
            }
            let mut atoms = Vec::new();
            self.keyed(
                &a.keyed,
                &b.keyed,
                unknown(a, Opaque::keyed),
                false,
                Some(&mut atoms),
                obligation,
            )?;
            overflow.extend(atoms.into_iter().map(Collected::Keyed));
            // The dynamic schema's keyed items, unless the same opaque takes it
            // positionally
            if positional != keyed
                && let Some(o) = a
                    .opaque
                    .iter()
                    .find(|o| o.opacity == Opacity::Unknown && o.keyed())
            {
                overflow.push(Collected::Unknown(o.item));
            }
        } else {
            self.keyed(
                &a.keyed,
                &b.keyed,
                unknown(a, Opaque::keyed),
                false,
                None,
                obligation,
            )?;
        }
        Ok((taken, overflow))
    }

    /// The actual positional items left over for the expected opaque at
    /// `variable`, which ends the expected positional lane, once the required
    /// and optional items before it take theirs by count, relating those
    fn tail(
        &self,
        a: &Shape,
        b: &Shape,
        variable: usize,
        obligation: ObligationId,
    ) -> Result<Vec<Collected>, Issue> {
        let mut fixed = Vec::new();
        let mut last = false;
        for slot in &b.positional {
            match *slot {
                Slot::Atom(atom) if !last && atom.multiplicity != Multiplicity::Repeated => {
                    fixed.push(atom);
                }
                Slot::Opaque(index) if index == variable => last = true,
                Slot::Opaque(index) if !b.opaque[index].positional() => {}
                _ => return Err(Residual::Inference.into()),
            }
        }
        let mut atoms = Vec::new();
        for slot in &a.positional {
            match *slot {
                Slot::Atom(atom) => atoms.push(Collected::Atom(atom)),
                Slot::Opaque(index) if a.opaque[index].opacity == Opacity::Unknown => {
                    atoms.push(Collected::Unknown(a.opaque[index].item));
                }
                Slot::Opaque(index) if !a.opaque[index].positional() => {}
                Slot::Opaque(index) => match a.opaque[index].opacity {
                    Opacity::Rest(term) => {
                        atoms.push(Collected::Include(term, a.opaque[index].item));
                    }
                    _ => return Err(Residual::Inference.into()),
                },
            }
        }
        let required = |x: &Collected| matches!(x, Collected::Atom(x) if x.multiplicity == Multiplicity::Required);
        // Required items take as many leading required ones
        if fixed
            .iter()
            .all(|y| y.multiplicity == Multiplicity::Required)
        {
            if atoms.len() >= fixed.len() && atoms[..fixed.len()].iter().all(required) {
                for (x, y) in atoms.iter().zip(&fixed) {
                    let Collected::Atom(x) = x else {
                        unreachable!("a required atom")
                    };
                    self.derive(obligation, x.ty, y.ty, Step::Item(x.item));
                }
                return Ok(atoms.split_off(fixed.len()));
            }
            if atoms.iter().all(required) {
                let missing = fixed[atoms.len()].item;
                return Err(Issue::Contradiction(Contradiction::Missing(missing)));
            }
        }
        if atoms.iter().any(|x| matches!(x, Collected::Include(..))) {
            return Err(Residual::Unsupported(
                "a schema family included in the schema being checked",
            )
            .into());
        }
        // Otherwise how many the fixed items take varies. The left over items
        // are those after the first `fixed.len()`, with `lo..=hi` still to
        // drop: an item that may be dropped or not may be left over, and one
        // whose count varies leaves the number to drop varying.
        let (mut lo, mut hi) = (fixed.len(), fixed.len());
        let mut left = Vec::new();
        let mut uncovered = false;
        for &x in &atoms {
            if hi == 0 {
                left.push(x);
                continue;
            }
            match x {
                Collected::Atom(atom) => match atom.multiplicity {
                    Multiplicity::Required if lo > 0 => {
                        lo -= 1;
                        hi -= 1;
                    }
                    Multiplicity::Required => {
                        left.push(Collected::Atom(Atom {
                            multiplicity: Multiplicity::Optional,
                            ..atom
                        }));
                        hi -= 1;
                    }
                    Multiplicity::Optional => {
                        if lo == 0 {
                            left.push(x);
                        }
                        lo = lo.saturating_sub(1);
                    }
                    Multiplicity::Repeated => {
                        left.push(x);
                        lo = 0;
                    }
                },
                Collected::Unknown(_) => {
                    uncovered = true;
                    left.push(x);
                    lo = 0;
                }
                Collected::Keyed(_) => unreachable!("a positional item"),
                Collected::Include(..) => unreachable!("nothing collects an inclusion"),
            }
        }
        let leading: Vec<Atom> = atoms
            .iter()
            .map_while(|x| match *x {
                Collected::Atom(atom) => Some(atom),
                _ => None,
            })
            .collect();
        if uncovered {
            // Beside the dynamic schema, only leading required items pair up
            let required = |atom: &&Atom| atom.multiplicity == Multiplicity::Required;
            for (x, y) in leading
                .iter()
                .take_while(required)
                .zip(fixed.iter().take_while(required))
            {
                self.derive(obligation, x.ty, y.ty, Step::Item(x.item));
            }
        } else {
            // Those left over land on a catch-all
            fixed.push(Atom {
                multiplicity: Multiplicity::Repeated,
                ty: self.closed(self.db.top()),
                item: b.opaque[variable].item,
            });
            self.align(&leading, &fixed, obligation)?;
        }
        Ok(left)
    }

    /// Relate schemas where the actual side has one variable without a
    /// counterpart, and the expected side has no variables, mappings or rests
    /// of its own to collect into. The actual side's other items take theirs,
    /// and the variable is bounded above by what the expected side has left:
    /// the positional items between those the actual side's leading and
    /// trailing items take, and the keyed items of keys the actual side doesn't
    /// name, with every key domain. Only its upper bound is derived, since its
    /// greatest solution is the one that fits.
    fn remainder(
        &self,
        a: &Shape,
        b: &Shape,
        variable: usize,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let var = a.opaque[variable];
        let Opacity::Infer(id) = var.opacity else {
            unreachable!("only variables are bounded by a remainder")
        };
        let unknown = |shape: &Shape, lane: fn(&Opaque) -> bool| {
            shape
                .opaque
                .iter()
                .any(|o| o.opacity == Opacity::Unknown && lane(o))
        };
        let mut left = Vec::new();
        // Beside the dynamic schema in its lane, what the variable takes can't
        // be told, so it may be anything
        let dynamic = || {
            self.state_mut(id).mark(VariableFlags::DYNAMIC);
            Err(Residual::Inference.into())
        };
        if var.positional() {
            if unknown(a, Opaque::positional) || unknown(b, Opaque::positional) {
                return dynamic();
            }
            left = self.positional_remainder(a, b, variable, obligation)?;
        } else if !unknown(a, Opaque::positional) && !unknown(b, Opaque::positional) {
            self.positional(a, b, obligation)?;
        } else {
            self.prefix(a, b, obligation)?;
        }
        if var.keyed() {
            if unknown(a, Opaque::keyed) || unknown(b, Opaque::keyed) {
                return dynamic();
            }
            left.extend(self.keyed_remainder(a, b, obligation)?);
        } else {
            self.keyed(
                &a.keyed,
                &b.keyed,
                unknown(a, Opaque::keyed),
                unknown(b, Opaque::keyed),
                None,
                obligation,
            )?;
        }
        let left = self.synthetic(&left);
        self.derive(obligation, Term::Infer(id), left, Step::Item(var.item));
        Ok(())
    }

    /// The expected positional atoms left for the actual variable at
    /// `variable`, relating the actual atoms around it. Each of those must be
    /// required, as must the expected atoms they land on: a leading run of
    /// required atoms takes the first positions and a trailing run the last,
    /// whatever the count.
    fn positional_remainder(
        &self,
        a: &Shape,
        b: &Shape,
        variable: usize,
        obligation: ObligationId,
    ) -> Result<Vec<Collected>, Issue> {
        let (mut before, mut after) = (Vec::new(), Vec::new());
        let mut seen = false;
        for slot in &a.positional {
            match *slot {
                Slot::Atom(atom) if seen => after.push(atom),
                Slot::Atom(atom) => before.push(atom),
                Slot::Opaque(index) if index == variable => seen = true,
                Slot::Opaque(index) if !a.opaque[index].positional() => {}
                Slot::Opaque(_) => return Err(Residual::Inference.into()),
            }
        }
        let mut ys = Vec::new();
        for slot in &b.positional {
            match *slot {
                Slot::Atom(atom) => ys.push(atom),
                Slot::Opaque(index) if !b.opaque[index].positional() => {}
                Slot::Opaque(_) => return Err(Residual::Inference.into()),
            }
        }
        if before
            .iter()
            .chain(&after)
            .any(|x| x.multiplicity != Multiplicity::Required)
        {
            return Err(Residual::Alignment.into());
        }
        let fixed = before.len() + after.len();
        let most = ys
            .iter()
            .try_fold(0, |total, y| Some(total + range(y.multiplicity).1?));
        if let Some(most) = most
            && most < fixed
        {
            let excess = before.iter().chain(&after).nth(most).unwrap();
            return Err(Issue::Contradiction(Contradiction::Excess(excess.item)));
        }
        if ys.len() < fixed {
            return Err(Residual::Alignment.into());
        }
        let (leading, rest) = ys.split_at(before.len());
        let (middle, trailing) = rest.split_at(rest.len() - after.len());
        if leading
            .iter()
            .chain(trailing)
            .any(|y| y.multiplicity != Multiplicity::Required)
        {
            return Err(Residual::Alignment.into());
        }
        for (x, y) in before.iter().zip(leading).chain(after.iter().zip(trailing)) {
            self.derive(obligation, x.ty, y.ty, Step::Item(x.item));
        }
        Ok(middle.iter().map(|&y| Collected::Atom(y)).collect())
    }

    /// The expected keyed atoms left for an actual variable, relating the
    /// actual atoms. Each actual atom must be required and have a literal key.
    /// A key it names takes exactly as many required expected literals, in
    /// order, and isn't left; other keys go to the expected domains, which are
    /// left whole, as is every literal of a key the actual side doesn't name.
    fn keyed_remainder(
        &self,
        a: &Shape,
        b: &Shape,
        obligation: ObligationId,
    ) -> Result<Vec<Collected>, Issue> {
        for x in &a.keyed {
            if !self.literal(x.key)? {
                return Err(Residual::Inference.into());
            }
            if x.multiplicity != Multiplicity::Required {
                return Err(Residual::Alignment.into());
            }
        }
        let mut literal = Vec::with_capacity(b.keyed.len());
        for y in &b.keyed {
            literal.push(self.literal(y.key)?);
        }
        let mut named = vec![false; b.keyed.len()];
        let mut grouped = vec![false; a.keyed.len()];
        let mut unnamed = Vec::new();
        for i in 0..a.keyed.len() {
            if grouped[i] {
                continue;
            }
            let key = a.keyed[i].key;
            let mut xs = Vec::new();
            for (j, x) in a.keyed.iter().enumerate().skip(i) {
                if !grouped[j] && self.same(x.key, key)? {
                    grouped[j] = true;
                    xs.push(*x);
                }
            }
            let mut ys = Vec::new();
            for (j, y) in b.keyed.iter().enumerate() {
                if literal[j] && self.same(y.key, key)? {
                    ys.push(j);
                }
            }
            if ys.is_empty() {
                unnamed.extend(xs);
                continue;
            }
            if ys.len() != xs.len()
                || ys
                    .iter()
                    .any(|&j| b.keyed[j].multiplicity != Multiplicity::Required)
            {
                return Err(Residual::Alignment.into());
            }
            for (x, &j) in xs.iter().zip(&ys) {
                named[j] = true;
                self.derive(obligation, x.value, b.keyed[j].value, Step::Item(x.item));
            }
        }
        let domains: Vec<KeyedAtom> = b
            .keyed
            .iter()
            .zip(&literal)
            .filter(|&(_, &literal)| !literal)
            .map(|(y, _)| *y)
            .collect();
        self.keyed(&unnamed, &domains, false, false, None, obligation)?;
        Ok(b.keyed
            .iter()
            .zip(&named)
            .filter(|&(_, &named)| !named)
            .map(|(y, _)| Collected::Keyed(*y))
            .collect())
    }

    /// Decide the packs of `mapping` from the items it must admit. Each item
    /// takes a fresh variable for each pack and fits the pattern over them, and
    /// each pack is exactly its variables, in the items' order and with their
    /// multiplicities and keys. `var` is the mapping's opaque. The variables are
    /// created once per obligation and lanes, which tell apart a positional and
    /// a keyed mapping of the same obligation.
    ///
    /// Obligations inverting mappings over the same packs, for as many items,
    /// share the variables, since they stand for the same items. Otherwise a
    /// pack bounded by a mapping over itself, as `Us @ {...P[Us]}` is, would
    /// never settle: each inversion gives the pack a lower bound of its
    /// variables, which its bound is inverted for again.
    ///
    /// The mapping's view is kept with them, so that reducing the obligation
    /// again derives the same judgments. Its head is found again with the
    /// variables solved since substituted into a new environment, which would
    /// make each derived judgment a new one, and each bound it gives a
    /// variable a second, equal one.
    fn invert(
        &self,
        mapping: Term,
        collected: &[Collected],
        var: Opaque,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let item = var.item;
        let Head::Structural(view) = self.head(mapping)? else {
            unreachable!("a mapping is structural")
        };
        let Some(map) = self.db.mapping(view.ty) else {
            unreachable!("a mapping is a map")
        };
        let packs = &map.packs;
        let count = packs.len() * collected.len();
        let (environment, view) = match self.inversion_of(obligation, var.lanes) {
            // The view it was first found as means the same, since solved
            // variables are followed through it
            Some(inversion) if inversion.mapping.ty == view.ty => {
                (inversion.variables, inversion.mapping)
            }
            Some(inversion) => (inversion.variables, view),
            None => {
                let key = PackItems {
                    packs: packs
                        .iter()
                        .map(|&pack| {
                            let pack = view.child(pack);
                            self.resolve(pack).unwrap_or(pack)
                        })
                        .collect(),
                    lanes: var.lanes,
                    count,
                    scope: self.scope(&[mapping])?,
                };
                let environment = self.pack_items_of(&key).unwrap_or_else(|| {
                    let group = (0..count)
                        .map(|_| self.fresh(Kind::Type, Rest::All, key.scope))
                        .collect();
                    self.intern_environment(self.empty_environment(), group)
                });
                let inversion = Inversion {
                    variables: environment,
                    mapping: view,
                };
                self.record_inversion(obligation, var.lanes, key, inversion);
                (environment, view)
            }
        };
        let variables = self.frame(environment).group.clone();
        if variables.len() != count {
            debug_assert!(false, "an inversion's items changed in count");
            return Err(Residual::Inference.into());
        }
        let variables: Vec<&[Term]> = variables.chunks(packs.len().max(1)).collect();
        for (collected, own) in collected.iter().zip(&variables) {
            let environment = self.intern_environment(view.environment, own.to_vec());
            let fits = self.view(map.value, environment);
            match *collected {
                Collected::Atom(atom) => {
                    self.derive(obligation, atom.ty, fits, Step::Item(atom.item));
                }
                // A keyed pattern's key decides its packs' items too
                Collected::Keyed(atom) => {
                    if let Some(key) = map.key {
                        let key = self.view(key, environment);
                        self.derive(obligation, atom.key, key, Step::Key(atom.item));
                    }
                    self.derive(obligation, atom.value, fits, Step::Item(atom.item));
                }
                Collected::Unknown(_) => {}
                Collected::Include(..) => unreachable!("nothing collects an inclusion"),
            }
        }
        for (index, &pack) in packs.iter().enumerate() {
            let items: Vec<Collected> = collected
                .iter()
                .zip(&variables)
                .map(|(collected, own)| match *collected {
                    Collected::Atom(atom) => Collected::Atom(Atom {
                        ty: own[index],
                        ..atom
                    }),
                    // A keyed pattern's packs are positional
                    Collected::Keyed(atom) if map.key.is_some() => Collected::Atom(Atom {
                        multiplicity: atom.multiplicity,
                        ty: own[index],
                        item: atom.item,
                    }),
                    Collected::Keyed(atom) => Collected::Keyed(KeyedAtom {
                        value: own[index],
                        ..atom
                    }),
                    Collected::Unknown(item) => Collected::Unknown(item),
                    Collected::Include(..) => unreachable!("nothing collects an inclusion"),
                })
                .collect();
            let exact = self.synthetic(&items);
            let pack = view.child(pack);
            self.derive(obligation, exact, pack, Step::Item(item));
            self.derive(obligation, pack, exact, Step::Item(item));
        }
        Ok(())
    }

    /// A schema term of collected items, built around their solver terms since
    /// canonical schemas can't hold them
    pub(super) fn synthetic(&self, collected: &[Collected]) -> Term {
        let mut group = Vec::new();
        let mut slot = |mut term: Term, kind| {
            // An item that only refers to an environment is what it refers
            // to, so that a schema collected from another, as each step of a
            // fold over a schema family does, isn't a longer way to its items
            while let Term::View(view) = term
                && let Type::Bound { reference, kind } = *self.db.ty(view.ty)
            {
                term = self.lookup(view.environment, reference.depth, reference.slot, kind);
            }
            group.push(term);
            self.db.intern(Type::Bound {
                reference: BoundRef::new(0, group.len() - 1),
                kind,
            })
        };
        let items: Vec<_> = collected
            .iter()
            .map(|collected| match *collected {
                Collected::Atom(atom) => SchemaItem {
                    multiplicity: atom.multiplicity,
                    element: Element::Positional(slot(atom.ty, Kind::Type)),
                },
                Collected::Keyed(atom) => SchemaItem {
                    multiplicity: atom.multiplicity,
                    element: Element::Keyed {
                        key: slot(atom.key, Kind::Type),
                        value: slot(atom.value, Kind::Type),
                    },
                },
                Collected::Unknown(_) => SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Include(self.db.unknown_schema()),
                },
                Collected::Include(term, _) => SchemaItem {
                    multiplicity: Multiplicity::Required,
                    element: Element::Include(slot(term, Kind::Schema)),
                },
            })
            .collect();
        let schema = self.db.intern(Type::Schema(items.into()));
        let environment = self.intern_environment(self.empty_environment(), group);
        self.view(schema, environment)
    }

    /// The schema that only includes `term`, `{...X}`, built around it
    pub(super) fn included(&self, term: Term) -> Term {
        self.synthetic(&[Collected::Include(term, 0)])
    }

    /// Whether a schema is a rest shape, which relates each inclusion to itself
    /// whole ([`Self::rest_shaped`])
    pub(super) fn rest_shaped_schema(&self, ys: &[SchemaItem]) -> bool {
        rest_shape(ys).is_some()
    }

    /// Include a schema in one whose items are all repeated: at most one
    /// positional and one keyed. Each of `xs`'s items must fit the matching
    /// repeated item, whatever its multiplicity, and each inclusion must fit
    /// the whole expected schema.
    /// Whether `pack`, a positional rigid or skolem pack, is below `expected`
    /// because each of its items is: `expected` is a rest-shaped schema whose
    /// repeated positional item is a union expanding the same pack, as
    /// `{...Ts}` is below `{*Union[...Ts]}`
    pub(super) fn expands_into(&self, pack: Term, expected: &Head) -> Result<bool, Issue> {
        let Head::Structural(view) = expected else {
            return Ok(false);
        };
        let Type::Schema(items) = self.db.ty(view.ty) else {
            return Ok(false);
        };
        let Some(RestShape {
            positional: Some(item),
            ..
        }) = rest_shape(items)
        else {
            return Ok(false);
        };
        let item = view.child(item);
        let Head::Structural(union) = self.head(item)? else {
            return Ok(false);
        };
        let Type::Union(members) = self.db.ty(union.ty) else {
            return Ok(false);
        };
        for &member in members.iter() {
            let UnionMember::Expand(mut expanded) = member else {
                continue;
            };
            // `Union[...Ts]` expands `{...Ts}`
            if let Type::Schema(items) = self.db.ty(expanded)
                && let [
                    SchemaItem {
                        multiplicity: Multiplicity::Required,
                        element: Element::Include(included),
                    },
                ] = items[..]
            {
                expanded = included;
            }
            if self.same(pack, union.child(expanded))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn rest_shaped(
        &self,
        av: TypeView,
        xs: &[SchemaItem],
        bv: TypeView,
        RestShape { positional, keyed }: RestShape,
        expected: Term,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let mut items = Vec::with_capacity(xs.len());
        for (index, item) in xs.iter().enumerate() {
            let vacuous = match item.element {
                Element::Positional(ty) => self.vacuous(item.multiplicity, &[av.child(ty)])?,
                Element::Keyed { key, value } => {
                    self.vacuous(item.multiplicity, &[av.child(key), av.child(value)])?
                }
                Element::Include(_) | Element::Map(_) => false,
            };
            if !vacuous {
                items.push((index, item));
            }
        }
        for &(index, item) in &items {
            let admitted = match item.element {
                Element::Positional(_) => positional.is_some(),
                Element::Keyed { .. } => keyed.is_some(),
                Element::Include(_) | Element::Map(_) => true,
            };
            if !admitted {
                return Err(Issue::Contradiction(Contradiction::Excess(index)));
            }
        }
        for (index, item) in items {
            match (&item.element, positional, keyed) {
                (&Element::Positional(ty), Some(p), _) => {
                    self.derive(obligation, av.child(ty), bv.child(p), Step::Item(index));
                }
                (&Element::Keyed { key, value }, _, Some((k, v))) => {
                    self.derive(obligation, av.child(key), bv.child(k), Step::Key(index));
                    self.derive(obligation, av.child(value), bv.child(v), Step::Item(index));
                }
                // A mapping's items fit one by one, since it would relate as a
                // schema including it, which is this one
                (Element::Include(_) | Element::Map(_), _, _)
                    if let Some(view) = self.mapped(av, &item.element)?
                        && let Some(mapping) = self.db.mapping(view.ty) =>
                {
                    let term = Term::View(view);
                    let packs = &mapping.packs;
                    // Where the expected side takes any value, only the lanes the
                    // mapping occupies and the keys it keeps from its packs
                    // matter, not whether its pattern keeps the order of its
                    // packs' items
                    let any = |term: Term| -> Result<bool, Issue> {
                        Ok(matches!(self.head(term)?, Head::Structural(view)
                            if view.ty == self.db.top() || matches!(self.db.ty(view.ty), Type::Unknown(_))))
                    };
                    let lanes = self.mapping_lanes(view, mapping)?;
                    let takes_positional = match (lanes, positional) {
                        (Rest::Keyed, _) => true,
                        (_, Some(p)) => any(bv.child(p))?,
                        (_, None) => false,
                    };
                    let takes_keyed = match (lanes, keyed) {
                        (Rest::Positional, _) => true,
                        (_, Some((_, v))) => any(bv.child(v))?,
                        (_, None) => false,
                    };
                    if takes_positional && takes_keyed {
                        // A keyed pattern's keys are its key over its packs' items
                        if let (Some(key), Some((k, _))) = (mapping.key, keyed) {
                            let keys = self.db.mapped(Mapping {
                                packs: packs.clone(),
                                key: None,
                                value: key,
                            });
                            let keys = view.child(keys);
                            let domain = self.db.intern(Type::Schema(
                                vec![SchemaItem {
                                    multiplicity: Multiplicity::Repeated,
                                    element: Element::Positional(k),
                                }]
                                .into(),
                            ));
                            self.derive(obligation, keys, bv.child(domain), Step::Key(index));
                        } else if let (Rest::All | Rest::Keyed, Some((k, _))) = (lanes, keyed) {
                            let top = self.db.top();
                            let keys = self.db.intern(Type::Schema(
                                vec![
                                    SchemaItem {
                                        multiplicity: Multiplicity::Repeated,
                                        element: Element::Positional(top),
                                    },
                                    SchemaItem {
                                        multiplicity: Multiplicity::Repeated,
                                        element: Element::Keyed { key: k, value: top },
                                    },
                                ]
                                .into(),
                            ));
                            for &pack in packs.iter() {
                                let step = Step::Key(index);
                                self.derive(obligation, view.child(pack), bv.child(keys), step);
                            }
                        }
                        continue;
                    }
                    let mut shape = Shape::default();
                    let keep = FxHashSet::default();
                    self.include(term, item.multiplicity, index, Some(&keep), &mut shape, 0)?;
                    for slot in &shape.positional {
                        match (*slot, positional) {
                            (Slot::Atom(atom), Some(p)) => {
                                self.derive(obligation, atom.ty, bv.child(p), Step::Item(index));
                            }
                            (Slot::Atom(_), None) => {
                                return Err(Issue::Contradiction(Contradiction::Excess(index)));
                            }
                            (Slot::Opaque(o), _) if shape.opaque[o].opacity == Opacity::Unknown => {
                            }
                            // Its packs are decided elsewhere
                            (Slot::Opaque(_), _) => return Err(Residual::Inference.into()),
                        }
                    }
                    for atom in &shape.keyed {
                        let Some((k, v)) = keyed else {
                            return Err(Issue::Contradiction(Contradiction::Excess(index)));
                        };
                        self.derive(obligation, atom.key, bv.child(k), Step::Key(index));
                        self.derive(obligation, atom.value, bv.child(v), Step::Item(index));
                    }
                }
                (&Element::Include(schema), _, _) => {
                    self.derive(obligation, av.child(schema), expected, Step::Item(index));
                }
                (Element::Map(_), _, _) => unreachable!("a mapping is one"),
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    /// Flatten a parameter list into `shape` as a call binds it. A rest whose
    /// items are all known stays whole ([`Opacity::Rest`]); one with opaque
    /// parts is spliced, so a rigid in it pairs with one passed through.
    fn parameters(
        &self,
        view: TypeView,
        items: &[SchemaItem],
        shape: &mut Shape,
    ) -> Result<(), Issue> {
        // The schema an item includes, a mapping's being the schema of it alone
        let included = |item: &SchemaItem| match item.element {
            Element::Include(schema) => Some(schema),
            Element::Map(ref mapping) => Some(self.db.mapped(mapping.clone())),
            _ => None,
        };
        // Whether an item may take positional items
        let positional = |item: &SchemaItem| -> Result<bool, Issue> {
            Ok(match item.element {
                Element::Positional(_) => true,
                Element::Keyed { .. } => false,
                Element::Include(_) | Element::Map(_) => {
                    let schema = included(item).expect("an inclusion");
                    self.lanes(view.child(schema), 1)? != Rest::Keyed
                }
            })
        };
        // Whether an item may take keyed items beside a literal key's, as a
        // domain or an inclusion may
        let keyed = |item: &SchemaItem| -> Result<bool, Issue> {
            Ok(match item.element {
                Element::Positional(_) => false,
                Element::Keyed { key, .. } => !self.literal(view.child(key))?,
                Element::Include(_) | Element::Map(_) => {
                    let schema = included(item).expect("an inclusion");
                    self.lanes(view.child(schema), 1)? != Rest::Positional
                }
            })
        };
        for (index, item) in items.iter().enumerate() {
            if item.multiplicity == Multiplicity::Required
                && let Some(schema) = included(item)
            {
                let term = view.child(schema);
                let mut inner = Shape::default();
                self.include(term, Multiplicity::Required, index, None, &mut inner, 1)?;
                let lanes = match (!inner.positional.is_empty(), !inner.keyed.is_empty()) {
                    _ if !inner.opaque.is_empty() => None,
                    (true, false) => Some(Rest::Positional),
                    (false, true) => Some(Rest::Keyed),
                    (true, true) => Some(Rest::All),
                    (false, false) => None,
                };
                // A positional rest ends its lane, and a keyed rest is the only
                // item besides literal keys to take keyed items
                let rest = match lanes {
                    Some(lanes) => {
                        let mut later = false;
                        if lanes != Rest::Keyed {
                            for item in &items[index + 1..] {
                                later |= positional(item)?;
                            }
                        }
                        let mut other = false;
                        if lanes != Rest::Positional {
                            for (i, item) in items.iter().enumerate() {
                                other |= i != index && keyed(item)?;
                            }
                        }
                        !later && !other
                    }
                    None => false,
                };
                if let (true, Some(lanes)) = (rest, lanes) {
                    shape.positional.push(Slot::Opaque(shape.opaque.len()));
                    shape.opaque.push(Opaque {
                        opacity: Opacity::Rest(term),
                        lanes,
                        item: index,
                    });
                    continue;
                }
            }
            self.flatten(
                view,
                std::slice::from_ref(item),
                Some(index),
                None,
                shape,
                0,
            )?;
        }
        Ok(())
    }

    /// Flatten items into `shape`. `item` is the top-level item they belong to,
    /// if they are nested. With `keep`, a rigid or skolem outside it is replaced
    /// by its bound; otherwise every one is opaque.
    pub(super) fn flatten(
        &self,
        view: TypeView,
        items: &[SchemaItem],
        item: Option<usize>,
        keep: Option<&FxHashSet<Term>>,
        shape: &mut Shape,
        depth: usize,
    ) -> Result<(), Issue> {
        self.depth(depth)?;
        for (index, schema_item) in items.iter().enumerate() {
            self.spend()?;
            let index = item.unwrap_or(index);
            let multiplicity = schema_item.multiplicity;
            match schema_item.element {
                Element::Positional(ty) => shape.positional.push(Slot::Atom(Atom {
                    multiplicity,
                    ty: view.child(ty),
                    item: index,
                })),
                Element::Keyed { key, value } => shape.keyed.push(KeyedAtom {
                    multiplicity,
                    key: view.child(key),
                    value: view.child(value),
                    item: index,
                }),
                Element::Include(schema) => {
                    self.include(
                        view.child(schema),
                        multiplicity,
                        index,
                        keep,
                        shape,
                        depth + 1,
                    )?;
                }
                Element::Map(ref mapping) if multiplicity == Multiplicity::Required => {
                    self.include_map(view, mapping, index, keep, shape, depth + 1)?;
                }
                Element::Map(_) => {
                    return Err(
                        Residual::Unsupported("an optional or repeated included mapping").into(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Whether an item with `multiplicity` and these types can only be absent:
    /// it admits a count of zero, and one of its types is the bottom type
    /// itself. A variable that may yet be solved to it doesn't count.
    fn vacuous(&self, multiplicity: Multiplicity, types: &[Term]) -> Result<bool, Issue> {
        if multiplicity == Multiplicity::Required {
            return Ok(false);
        }
        for &ty in types {
            if matches!(self.head(ty)?, Head::Structural(view) if view.ty == self.db.bottom()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Drop the items of an actual side that can only be absent
    /// ([`Self::vacuous`]): no list of actual items provides one. A required
    /// item of the bottom type stays, as the schema it makes uninhabited.
    pub(super) fn drop_vacuous(&self, shape: &mut Shape) -> Result<(), Issue> {
        let mut positional = Vec::with_capacity(shape.positional.len());
        for &slot in &shape.positional {
            if let Slot::Atom(atom) = slot
                && self.vacuous(atom.multiplicity, &[atom.ty])?
            {
                continue;
            }
            positional.push(slot);
        }
        let mut keyed = Vec::with_capacity(shape.keyed.len());
        for &atom in &shape.keyed {
            if !self.vacuous(atom.multiplicity, &[atom.key, atom.value])? {
                keyed.push(atom);
            }
        }
        (shape.positional, shape.keyed) = (positional, keyed);
        Ok(())
    }

    /// The lanes the cases of a schema family have items in, as written. One
    /// that includes itself has only positional items.
    fn family_lanes(&self, family: DeclId) -> Rest {
        if self.inductive(family) {
            return Rest::Positional;
        }
        let cases = self.db.declaration(family).cases.iter();
        let lanes = cases.fold((false, false), |(positional, keyed), case| {
            let body = match self.db.ty(case.body) {
                Type::Quantified { body, .. } => *body,
                _ => case.body,
            };
            let (p, k) = self.db.schema_lanes(body);
            (positional | p, keyed | k)
        });
        match lanes {
            (true, false) => Rest::Positional,
            (false, true) => Rest::Keyed,
            _ => Rest::All,
        }
    }

    /// Replace each schema family `shape` includes that includes itself by
    /// what a read of it reads (see [`Self::inductive_read`]): any number of
    /// its cases' own items, which every schema of it is below. Only an actual
    /// side may be read so. Whether one was replaced.
    pub(super) fn read_families(&self, shape: &mut Shape) -> Result<bool, Issue> {
        let mut read = false;
        let mut opaque = Vec::with_capacity(shape.opaque.len());
        for slot in &mut shape.positional {
            let Slot::Opaque(index) = *slot else {
                continue;
            };
            let included = shape.opaque[index];
            let item = match included.opacity {
                Opacity::Rest(term) => match self.head(term)? {
                    Head::Nominal(family) if self.inductive(family.declaration) => {
                        self.inductive_read(family.declaration)
                    }
                    _ => None,
                },
                _ => None,
            };
            let item = item.and_then(|schema| match self.db.ty(schema) {
                Type::Schema(items) => match items[..] {
                    [
                        SchemaItem {
                            multiplicity,
                            element: Element::Positional(ty),
                        },
                    ] => Some((multiplicity, ty)),
                    _ => None,
                },
                _ => None,
            });
            *slot = match item {
                Some((multiplicity, ty)) => {
                    read = true;
                    Slot::Atom(Atom {
                        multiplicity,
                        ty: self.closed(ty),
                        item: included.item,
                    })
                }
                None => {
                    opaque.push(included);
                    Slot::Opaque(opaque.len() - 1)
                }
            };
        }
        shape.opaque = opaque;
        Ok(read)
    }

    /// Flatten an included schema into `shape`
    pub(super) fn include(
        &self,
        term: Term,
        multiplicity: Multiplicity,
        item: usize,
        keep: Option<&FxHashSet<Term>>,
        shape: &mut Shape,
        depth: usize,
    ) -> Result<(), Issue> {
        self.depth(depth)?;
        let view = match self.head(term)? {
            Head::Structural(view) => view,
            Head::Infer(id) if multiplicity == Multiplicity::Required => {
                shape.positional.push(Slot::Opaque(shape.opaque.len()));
                shape.opaque.push(Opaque {
                    opacity: Opacity::Infer(id),
                    lanes: self.variable(id).lanes,
                    item,
                });
                return Ok(());
            }
            Head::Infer(_) => return Err(Residual::Inference.into()),
            Head::Skolem(id) => {
                let Some(bound) = self.standing_bound(Abstract::Skolem(id)) else {
                    return Err(Residual::Unsupported("an included skolem without a bound").into());
                };
                let binding = Some(self.skolem(id).binding);
                return self.include_rigid(
                    term,
                    bound,
                    binding,
                    multiplicity,
                    item,
                    keep,
                    shape,
                    depth,
                );
            }
            // A schema family's application stays whole: on the expected side
            // it takes the items left over, which must fit one of its cases
            Head::Nominal(family)
                if multiplicity == Multiplicity::Required
                    && !self.db.declaration(family.declaration).cases.is_empty() =>
            {
                shape.positional.push(Slot::Opaque(shape.opaque.len()));
                shape.opaque.push(Opaque {
                    opacity: Opacity::Rest(term),
                    lanes: self.family_lanes(family.declaration),
                    item,
                });
                return Ok(());
            }
            Head::Nominal(_) | Head::Meta(_) | Head::Impl(_) => {
                return Err(Residual::Unsupported("a class included in a schema").into());
            }
        };
        let opaque = |shape: &mut Shape, opacity, lanes| {
            shape.positional.push(Slot::Opaque(shape.opaque.len()));
            shape.opaque.push(Opaque {
                opacity,
                lanes,
                item,
            });
        };
        match self.db.ty(view.ty) {
            Type::Unknown(_) => {
                opaque(shape, Opacity::Unknown, Rest::All);
                Ok(())
            }
            Type::Unsupported { .. } => Err(UNREPRESENTED.into()),
            Type::Schema(items) if multiplicity == Multiplicity::Required => {
                self.flatten(view, items, Some(item), keep, shape, depth + 1)
            }
            // A single item takes on the multiplicity; several would correlate
            // their counts, which lanes can't express
            Type::Schema(items) => {
                let mut inner = Shape::default();
                self.flatten(view, items, Some(item), keep, &mut inner, depth + 1)?;
                match (&inner.positional[..], &inner.keyed[..]) {
                    ([Slot::Atom(atom)], []) => shape.positional.push(Slot::Atom(Atom {
                        multiplicity: multiplicity.compose(atom.multiplicity),
                        ..*atom
                    })),
                    ([], [atom]) => shape.keyed.push(KeyedAtom {
                        multiplicity: multiplicity.compose(atom.multiplicity),
                        ..*atom
                    }),
                    _ => {
                        return Err(
                            Residual::Unsupported("a repeated inclusion of several items").into(),
                        );
                    }
                }
                Ok(())
            }
            Type::Rigid { .. } => {
                let binding = self.rigid(view.ty)?.map(|binder| binder.binding);
                let Some(bound) = self.standing_bound(Abstract::Rigid(view.ty)) else {
                    return Err(Residual::Unsupported("an included rigid without a bound").into());
                };
                let rigid = self.closed(view.ty);
                self.include_rigid(
                    rigid,
                    bound,
                    binding,
                    multiplicity,
                    item,
                    keep,
                    shape,
                    depth,
                )
            }
            // A repeated schema interning didn't reduce may stand for several
            // counts, so it's opaque as a rigid is: on the actual side, one
            // without a counterpart stands for any count, and on the expected
            // side, nothing but itself is known to fit it
            &Type::Repeat { item: repeated, .. } => {
                let any = Term::View(TypeView {
                    ty: self.any_count(repeated),
                    environment: view.environment,
                });
                let repeat = Term::View(view);
                self.include_rigid(repeat, any, None, multiplicity, item, keep, shape, depth)
            }
            _ => Err(Residual::Unsupported("this kind of included schema").into()),
        }
    }

    /// Flatten an included mapping into `shape`: its pattern viewed with the
    /// corresponding items of its packs as its group, item by item. Over a
    /// single pack, the dynamic schema stays dynamic, and an opaque rigid or
    /// skolem becomes the mapping over it alone.
    fn include_map(
        &self,
        view: TypeView,
        mapping: &Mapping,
        item: usize,
        keep: Option<&FxHashSet<Term>>,
        shape: &mut Shape,
        depth: usize,
    ) -> Result<(), Issue> {
        let packs = &mapping.packs;
        let mut flattened = Vec::new();
        for &pack in packs.iter() {
            let mut inner = Shape::default();
            self.include(
                view.child(pack),
                Multiplicity::Required,
                item,
                None,
                &mut inner,
                depth + 1,
            )?;
            flattened.push(inner);
        }
        let mapped = |pattern: TypeId, items: Vec<Term>| {
            self.view(pattern, self.intern_environment(view.environment, items))
        };
        // The pattern's item over the packs' items, keyed by its own key where it
        // has one, and otherwise by theirs
        let push = |shape: &mut Shape, multiplicity, key: Option<Term>, items: Vec<Term>| {
            let value = mapped(mapping.value, items.clone());
            match (mapping.key, key) {
                (Some(pattern), _) => shape.keyed.push(KeyedAtom {
                    multiplicity,
                    key: mapped(pattern, items),
                    value,
                    item,
                }),
                (None, Some(key)) => shape.keyed.push(KeyedAtom {
                    multiplicity,
                    key,
                    value,
                    item,
                }),
                (None, None) => shape.positional.push(Slot::Atom(Atom {
                    multiplicity,
                    ty: value,
                    item,
                })),
            }
        };
        let lanes = |lanes| match mapping.key {
            Some(_) => Rest::Keyed,
            None => lanes,
        };
        if let [inner] = &flattened[..] {
            for slot in &inner.positional {
                match *slot {
                    Slot::Atom(atom) => push(shape, atom.multiplicity, None, vec![atom.ty]),
                    Slot::Opaque(index) => {
                        let opaque = inner.opaque[index];
                        let opacity = match opaque.opacity {
                            Opacity::Unknown => Opacity::Unknown,
                            Opacity::Infer(id) => {
                                Opacity::Mapped(self.mapping(view, mapping, &[Term::Infer(id)]))
                            }
                            // Its pack is decided once the inner one is
                            Opacity::Mapped(_) => return Err(Residual::Inference.into()),
                            Opacity::Rest(_) => {
                                return Err(Residual::Unsupported(
                                    "a mapping over a schema family",
                                )
                                .into());
                            }
                            Opacity::Rigid(rigid) => {
                                let term = self.mapping(view, mapping, &[rigid]);
                                if keep.is_some_and(|keep| !keep.contains(&term)) {
                                    let bound = self.erased_pack(view, mapping, 0, rigid)?;
                                    let term = self.mapping(view, mapping, &[bound]);
                                    self.include(
                                        term,
                                        Multiplicity::Required,
                                        item,
                                        keep,
                                        shape,
                                        depth + 1,
                                    )?;
                                    continue;
                                }
                                Opacity::Rigid(term)
                            }
                        };
                        shape.positional.push(Slot::Opaque(shape.opaque.len()));
                        shape.opaque.push(Opaque {
                            opacity,
                            lanes: lanes(opaque.lanes),
                            ..opaque
                        });
                    }
                }
            }
            for atom in &inner.keyed {
                push(shape, atom.multiplicity, Some(atom.key), vec![atom.value]);
            }
            return Ok(());
        }
        // Several packs map item by item only once their items are all known.
        // While some are being inferred, the mapping stays whole.
        let opaques = || flattened.iter().flat_map(|inner| &inner.opaque);
        let inferred = |o: &Opaque| matches!(o.opacity, Opacity::Infer(_) | Opacity::Mapped(_));
        if opaques().next().is_some() && opaques().all(inferred) {
            let mut found = None;
            for o in opaques().filter(|o| matches!(o.opacity, Opacity::Infer(_))) {
                found = Some(match found {
                    Some(seen) if seen != o.lanes => Rest::All,
                    _ => o.lanes,
                });
            }
            let Some(found) = found else {
                return Err(Residual::Inference.into());
            };
            let packs: Vec<Term> = packs.iter().map(|&pack| view.child(pack)).collect();
            shape.positional.push(Slot::Opaque(shape.opaque.len()));
            shape.opaque.push(Opaque {
                opacity: Opacity::Mapped(self.mapping(view, mapping, &packs)),
                lanes: lanes(found),
                item,
            });
            return Ok(());
        }
        // Packs some of which are rigids or skolems map as their bounds do,
        // where `keep` leaves the mapping out, as a single pack does
        if let Some(keep) = keep
            && opaques().any(|o| matches!(o.opacity, Opacity::Rigid(_)))
        {
            let terms: Vec<Term> = packs.iter().map(|&pack| view.child(pack)).collect();
            if !keep.contains(&self.mapping(view, mapping, &terms)) {
                let mut bounds = Vec::with_capacity(terms.len());
                for (index, (inner, term)) in flattened.iter().zip(terms).enumerate() {
                    if inner.opaque.is_empty() {
                        bounds.push(term);
                        continue;
                    }
                    let (Some((rigid, _)), [opaque]) = (self.sole(inner), &inner.opaque[..]) else {
                        return Err(Residual::Unsupported(
                            "a mapping over a pack with a rigid among other items",
                        )
                        .into());
                    };
                    if !matches!(opaque.opacity, Opacity::Rigid(_)) {
                        return Err(Residual::Inference.into());
                    }
                    let index = u16::try_from(index).expect("a mapping's packs fit a group");
                    bounds.push(self.erased_pack(view, mapping, index, rigid)?);
                }
                let term = self.mapping(view, mapping, &bounds);
                return self.include(
                    term,
                    Multiplicity::Required,
                    item,
                    Some(keep),
                    shape,
                    depth + 1,
                );
            }
        }
        // Otherwise packs each known or a rigid or skolem alone stand together
        // as the mapping over them, as a single pack's rigid does, relating to a
        // mapping of the same pattern pack by pack
        if opaques().next().is_some() {
            let mut found = None;
            for inner in &flattened {
                let [opaque] = inner.opaque[..] else {
                    if inner.opaque.is_empty() {
                        continue;
                    }
                    found = None;
                    break;
                };
                if !matches!(opaque.opacity, Opacity::Rigid(_)) || self.sole(inner).is_none() {
                    found = None;
                    break;
                }
                found = Some(match found {
                    Some(seen) if seen != opaque.lanes => Rest::All,
                    _ => opaque.lanes,
                });
            }
            let Some(found) = found else {
                return Err(
                    Residual::Unsupported("a mapping over several packs not all known").into(),
                );
            };
            let packs: Vec<Term> = packs.iter().map(|&pack| view.child(pack)).collect();
            shape.positional.push(Slot::Opaque(shape.opaque.len()));
            shape.opaque.push(Opaque {
                opacity: Opacity::Rigid(self.mapping(view, mapping, &packs)),
                lanes: lanes(found),
                item,
            });
            return Ok(());
        }
        let first = &flattened[0];
        if flattened.iter().any(|inner| {
            inner.positional.len() != first.positional.len()
                || inner.keyed.len() != first.keyed.len()
        }) {
            return Err(Issue::Contradiction(Contradiction::MappedPacks));
        }
        for index in 0..first.positional.len() {
            let atoms: Vec<Atom> = flattened
                .iter()
                .map(|inner| match inner.positional[index] {
                    Slot::Atom(atom) => atom,
                    Slot::Opaque(_) => unreachable!("no pack has an opaque"),
                })
                .collect();
            if atoms
                .iter()
                .any(|atom| atom.multiplicity != atoms[0].multiplicity)
            {
                return Err(Issue::Contradiction(Contradiction::MappedPacks));
            }
            let items = atoms.iter().map(|atom| atom.ty).collect();
            push(shape, atoms[0].multiplicity, None, items);
        }
        for index in 0..first.keyed.len() {
            let atoms: Vec<KeyedAtom> = flattened.iter().map(|inner| inner.keyed[index]).collect();
            for atom in &atoms[1..] {
                if atom.multiplicity != atoms[0].multiplicity {
                    return Err(Issue::Contradiction(Contradiction::MappedPacks));
                }
                if !self.same(atom.key, atoms[0].key)? {
                    return Err(Residual::Unsupported("mapped packs whose keys may differ").into());
                }
            }
            let items = atoms.iter().map(|atom| atom.value).collect();
            push(shape, atoms[0].multiplicity, Some(atoms[0].key), items);
        }
        Ok(())
    }

    /// A mapping's pattern, viewed in `view`'s environment, over `packs` alone,
    /// closed where it can be so the same mapping on both sides of a judgment is
    /// the same term
    pub(super) fn mapping(&self, view: TypeView, mapping: &Mapping, packs: &[Term]) -> Term {
        let references: Vec<TypeId> = (0..packs.len())
            .map(|slot| {
                self.db.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: Kind::Schema,
                })
            })
            .collect();
        // The packs' group is outside the pattern's own
        let shift = |pattern| {
            self.db
                .shift(pattern, 1, 1)
                .expect("inserting a group removes none")
        };
        let map = self.db.mapped(Mapping {
            packs: references.into(),
            key: mapping.key.map(shift),
            value: shift(mapping.value),
        });
        let packs = packs
            .iter()
            .map(|&pack| self.resolve(pack).unwrap_or(pack))
            .collect();
        let term = self.view(map, self.intern_environment(view.environment, packs));
        self.reify(term).map_or(term, |ty| self.closed(ty))
    }

    /// What a rigid or skolem pack of a mapping in `view` stands for, where the
    /// mapping is read: a pack the mapping over which every instance's is
    /// below. That's its bound where the pattern uses the pack's item
    /// covariantly, or not at all, and its bound with each item the bottom
    /// type where it uses it contravariantly. A pattern using it both ways has
    /// none.
    pub(super) fn erased_pack(
        &self,
        view: TypeView,
        mapping: &Mapping,
        slot: u16,
        rigid: Term,
    ) -> Result<Term, Issue> {
        let bound = self.opaque_bound(rigid)?;
        match self.db.pattern_variance(mapping, slot) {
            None | Some(Variance::Covariant) => Ok(bound),
            Some(Variance::Contravariant) => {
                let bottom = Mapping {
                    packs: vec![mapping.packs[0]].into(),
                    key: None,
                    value: self.db.bottom(),
                };
                Ok(self.mapping(view, &bottom, &[bound]))
            }
            Some(Variance::Invariant) => Err(Residual::Unsupported(
                "a mapping over a rigid that its pattern doesn't preserve the order of",
            )
            .into()),
        }
    }

    /// The bound of a rigid or skolem an opaque stands for
    fn opaque_bound(&self, rigid: Term) -> Result<Term, Issue> {
        let bound = match self.head(rigid)? {
            Head::Skolem(id) => self.standing_bound(Abstract::Skolem(id)),
            Head::Structural(view) if self.rigid(view.ty)?.is_some() => {
                self.standing_bound(Abstract::Rigid(view.ty))
            }
            _ => {
                return Err(Residual::Unsupported("a mapping over a mapping over a rigid").into());
            }
        };
        bound.ok_or_else(|| Residual::Unsupported("an included rigid without a bound").into())
    }

    /// Relate mappings of the same pattern pack by pack, at the pattern's
    /// variance in each, when some pack isn't an exposed schema to map item by
    /// item, as a generic signature's own mapping is in its instantiation.
    /// Returns whether they relate so.
    pub(super) fn mappings(
        &self,
        a: TypeView,
        b: TypeView,
        obligation: ObligationId,
    ) -> Result<bool, Issue> {
        if !self.same_pattern(Term::View(a), Term::View(b))? {
            return Ok(false);
        }
        let (Some(x), Some(y)) = (self.db.mapping(a.ty), self.db.mapping(b.ty)) else {
            unreachable!("both are mappings")
        };
        let (xs, ys) = (&x.packs, &y.packs);
        let mut exposed = true;
        for pack in xs
            .iter()
            .map(|&x| a.child(x))
            .chain(ys.iter().map(|&y| b.child(y)))
        {
            exposed = matches!(self.head(pack)?,
                Head::Structural(view) if matches!(self.db.ty(view.ty), Type::Schema(_))
                    && self.db.mapping(view.ty).is_none());
            if !exposed {
                break;
            }
        }
        // A pack whose items the pattern doesn't use relates only by its count
        let variances: Option<Vec<_>> = (0..xs.len())
            .map(|index| {
                let index = u16::try_from(index).expect("a mapping's packs fit a group");
                self.db.pattern_variance(x, index)
            })
            .collect();
        let (false, Some(variances)) = (exposed, variances) else {
            return Ok(false);
        };
        for (index, variance) in variances.into_iter().enumerate() {
            let (x, y) = (a.child(xs[index]), b.child(ys[index]));
            if variance != Variance::Contravariant {
                let step = Step::Argument {
                    index,
                    reversed: false,
                };
                self.derive(obligation, x, y, step);
            }
            if variance != Variance::Covariant {
                let step = Step::Argument {
                    index,
                    reversed: true,
                };
                self.derive(obligation, y, x, step);
            }
        }
        Ok(true)
    }

    /// Flatten an included rigid or skolem into `shape`: opaque, or its bound if
    /// `keep` leaves it out. A `*` or `**` binder's sigil gives its lanes, which
    /// its bound stays within and may map over the binder itself. Any other's
    /// are read from its bound, which may narrow a `...` binder's.
    #[expect(clippy::too_many_arguments, reason = "an inclusion's parts")]
    fn include_rigid(
        &self,
        rigid: Term,
        bound: Term,
        binding: Option<Binding>,
        multiplicity: Multiplicity,
        item: usize,
        keep: Option<&FxHashSet<Term>>,
        shape: &mut Shape,
        depth: usize,
    ) -> Result<(), Issue> {
        if keep.is_some_and(|keep| !keep.contains(&rigid)) {
            return self.include(bound, multiplicity, item, keep, shape, depth + 1);
        }
        if multiplicity != Multiplicity::Required {
            return Err(Residual::Unsupported("an optional or repeated included rigid").into());
        }
        let lanes = match binding {
            Some(Binding::Rest(lanes @ (Rest::Positional | Rest::Keyed))) => lanes,
            _ => self.lanes(bound, depth + 1)?,
        };
        shape.positional.push(Slot::Opaque(shape.opaque.len()));
        shape.opaque.push(Opaque {
            opacity: Opacity::Rigid(rigid),
            lanes,
            item,
        });
        Ok(())
    }

    /// The schema of just the mapping an item is, `{...P}` viewed in `view`'s
    /// environment, if it's one: a mapped inclusion, or the inclusion of such a
    /// schema
    fn mapped(&self, view: TypeView, element: &Element) -> Result<Option<TypeView>, Issue> {
        Ok(match *element {
            Element::Map(ref mapping) => Some(TypeView {
                ty: self.db.mapped(mapping.clone()),
                ..view
            }),
            Element::Include(schema) => match self.head(view.child(schema))? {
                Head::Structural(view) if self.db.mapping(view.ty).is_some() => Some(view),
                _ => None,
            },
            _ => None,
        })
    }

    /// The lanes a mapping's items are in: keyed for a keyed pattern, and
    /// otherwise its packs'
    fn mapping_lanes(&self, view: TypeView, mapping: &Mapping) -> Result<Rest, Issue> {
        if mapping.key.is_some() {
            return Ok(Rest::Keyed);
        }
        let mut lanes = None;
        for &pack in mapping.packs.iter() {
            let pack = self.lanes(view.child(pack), 1)?;
            lanes = Some(match lanes {
                Some(seen) if seen != pack => Rest::All,
                _ => pack,
            });
        }
        Ok(lanes.expect("a mapping has a pack"))
    }

    /// Which lanes the schemas below a bound can occupy
    fn lanes(&self, bound: Term, depth: usize) -> Result<Rest, Issue> {
        let mut shape = Shape::default();
        self.include(bound, Multiplicity::Required, 0, None, &mut shape, depth)?;
        let mut positional = shape
            .positional
            .iter()
            .any(|slot| matches!(slot, Slot::Atom(_)));
        let mut keyed = !shape.keyed.is_empty();
        for opaque in &shape.opaque {
            positional |= opaque.positional();
            keyed |= opaque.keyed();
        }
        Ok(match (positional, keyed) {
            (true, false) => Rest::Positional,
            (false, true) => Rest::Keyed,
            _ => Rest::All,
        })
    }

    /// The one opaque a shape holds, with nothing else, when it is a variable or
    /// a rigid, as `(term, item)`: the schema is then that opaque. A mapping over
    /// a rigid exposes as this same schema, so it isn't one.
    fn sole(&self, shape: &Shape) -> Option<(Term, usize)> {
        let [only] = shape.opaque[..] else {
            return None;
        };
        if !shape.keyed.is_empty()
            || shape
                .positional
                .iter()
                .any(|slot| matches!(slot, Slot::Atom(_)))
        {
            return None;
        }
        match only.opacity {
            Opacity::Infer(id) => Some((Term::Infer(id), only.item)),
            Opacity::Rigid(Term::View(view)) if self.db.mapping(view.ty).is_some() => None,
            Opacity::Rigid(rigid) => Some((rigid, only.item)),
            _ => None,
        }
    }

    /// The opaques left alone on each side once forced items are peeled, as
    /// `(actual, expected, item)`: with no atoms left, the one opaque on each side
    /// not in `pairs`, at the same place among the pairs, where both are rigids or
    /// variables and not both rigids. Each then holds what the other's pairs
    /// don't, as `{...X}` is `X`.
    fn lone(&self, a: &Shape, b: &Shape, pairs: &[(usize, usize)]) -> Option<(Term, Term, usize)> {
        let atoms = |shape: &Shape| {
            !shape.keyed.is_empty()
                || shape
                    .positional
                    .iter()
                    .any(|slot| matches!(slot, Slot::Atom(_)))
        };
        if atoms(a) || atoms(b) {
            return None;
        }
        let unpaired = |shape: &Shape, paired: &dyn Fn(usize) -> bool| -> Option<(usize, usize)> {
            let mut found = None;
            let mut before = 0;
            for index in 0..shape.opaque.len() {
                if paired(index) {
                    before += 1;
                } else if found.replace((index, before)).is_some() {
                    return None;
                }
            }
            found
        };
        let (i, rank) = unpaired(a, &|i| pairs.iter().any(|&(x, _)| x == i))?;
        let (j, other) = unpaired(b, &|j| pairs.iter().any(|&(_, y)| y == j))?;
        if rank != other {
            return None;
        }
        let term = |opacity| match opacity {
            Opacity::Infer(id) => Some(Term::Infer(id)),
            Opacity::Rigid(rigid) => Some(rigid),
            _ => None,
        };
        let (x, y) = (a.opaque[i], b.opaque[j]);
        if matches!(
            (x.opacity, y.opacity),
            (Opacity::Rigid(_), Opacity::Rigid(_))
        ) {
            return None;
        }
        Some((term(x.opacity)?, term(y.opacity)?, x.item))
    }

    /// Relate the items whose landing is forced, as the runtime binds arguments,
    /// and remove them from both sides, leaving the opaques. A required actual
    /// atom at the head of its lane lands on the expected head, which a
    /// repeated one keeps taking; an optional or repeated expected head takes
    /// it only where no required atom follows. A `def`'s parameters are always
    /// in that order and bind from the left, but an overload may describe an
    /// implementation that takes its arguments otherwise, as `(*stages, final)`
    /// does, where counting decides. A required atom ending each lane lands on
    /// the other. Within a literal key,
    /// required actual items take the expected side's items of that key in
    /// order, provided nothing that might hold the key comes before them: the
    /// first item of a key binds a named parameter. Returns the relations, each
    /// with the actual item it comes from, for the caller to derive.
    fn peel(&self, a: &mut Shape, b: &mut Shape) -> Result<Vec<(Term, Term, usize)>, Issue> {
        let mut peeled = Vec::new();
        // The positional slots that take positions
        let lane = |shape: &Shape| -> Vec<usize> {
            (0..shape.positional.len())
                .filter(|&s| match shape.positional[s] {
                    Slot::Atom(_) => true,
                    Slot::Opaque(index) => shape.opaque[index].positional(),
                })
                .collect()
        };
        let xs = lane(a);
        let ys = lane(b);
        let atom = |shape: &Shape, s: usize| match shape.positional[s] {
            Slot::Atom(atom) => Some(atom),
            Slot::Opaque(_) => None,
        };
        let required = |atom: Option<Atom>| {
            atom.is_some_and(|atom| atom.multiplicity == Multiplicity::Required)
        };
        let mut a_drop = FxHashSet::default();
        let mut b_drop = FxHashSet::default();
        let (mut i, mut j) = (0, 0);
        while i < xs.len() && j < ys.len() {
            let (Some(x), Some(y)) = (atom(a, xs[i]), atom(b, ys[j])) else {
                break;
            };
            if x.multiplicity != Multiplicity::Required {
                break;
            }
            if y.multiplicity != Multiplicity::Required
                && ys[j + 1..].iter().any(|&s| required(atom(b, s)))
            {
                break;
            }
            peeled.push((x.ty, y.ty, x.item));
            a_drop.insert(xs[i]);
            i += 1;
            if y.multiplicity != Multiplicity::Repeated {
                b_drop.insert(ys[j]);
                j += 1;
            }
        }
        let (mut m, mut n) = (xs.len(), ys.len());
        while m > i && n > j && required(atom(a, xs[m - 1])) && required(atom(b, ys[n - 1])) {
            let (Some(x), Some(y)) = (atom(a, xs[m - 1]), atom(b, ys[n - 1])) else {
                unreachable!("required atoms")
            };
            peeled.push((x.ty, y.ty, x.item));
            m -= 1;
            n -= 1;
            a_drop.insert(xs[m]);
            b_drop.insert(ys[n]);
        }
        let retain = |shape: &mut Shape, drop: &FxHashSet<usize>| {
            let mut s = 0;
            shape.positional.retain(|_| {
                s += 1;
                !drop.contains(&(s - 1))
            });
        };
        retain(a, &a_drop);
        retain(b, &b_drop);
        let a_literal = self.literals(&a.keyed)?;
        let b_literal = self.literals(&b.keyed)?;
        // Literal keys are the same exactly when their literal types are, so
        // each side's are grouped by it, in item order
        let group = |literals: &[Option<TypeId>]| {
            let mut groups: FxHashMap<TypeId, Vec<usize>> = FxHashMap::default();
            for (i, literal) in literals.iter().enumerate() {
                if let Some(literal) = *literal {
                    groups.entry(literal).or_default().push(i);
                }
            }
            groups
        };
        let a_groups = group(&a_literal);
        let b_groups = group(&b_literal);
        // The first item of each side that might hold any key
        let a_block = a
            .opaque
            .iter()
            .filter(|o| o.keyed())
            .map(|o| o.item)
            .chain(
                a.keyed
                    .iter()
                    .zip(&a_literal)
                    .filter(|&(_, literal)| literal.is_none())
                    .map(|(x, _)| x.item),
            )
            .min()
            .unwrap_or(usize::MAX);
        let b_block = b
            .opaque
            .iter()
            .filter(|o| o.keyed() && matches!(o.opacity, Opacity::Rigid(_) | Opacity::Unknown))
            .map(|o| o.item)
            .min()
            .unwrap_or(usize::MAX);
        let mut a_drop = vec![false; a.keyed.len()];
        let mut b_drop = vec![false; b.keyed.len()];
        for (start, literal) in a_literal.iter().enumerate() {
            let Some(literal) = *literal else {
                continue;
            };
            let xs = &a_groups[&literal];
            // Each group is taken at its first item
            if xs[0] != start {
                continue;
            }
            let ys = b_groups.get(&literal).map_or(&[][..], Vec::as_slice);
            if ys.iter().any(|&j| b.keyed[j].item >= b_block) {
                continue;
            }
            let mut next = 0;
            for &i in xs {
                let x = a.keyed[i];
                let Some(&j) = ys.get(next) else {
                    break;
                };
                let y = b.keyed[j];
                if x.multiplicity != Multiplicity::Required
                    || x.item >= a_block
                    || y.multiplicity != Multiplicity::Required
                        && ys[next + 1..]
                            .iter()
                            .any(|&j| b.keyed[j].multiplicity == Multiplicity::Required)
                {
                    break;
                }
                peeled.push((x.value, y.value, x.item));
                a_drop[i] = true;
                if y.multiplicity != Multiplicity::Repeated {
                    b_drop[j] = true;
                    next += 1;
                }
            }
        }
        let mut drop = a_drop.into_iter();
        a.keyed.retain(|_| !drop.next().unwrap());
        let mut drop = b_drop.into_iter();
        b.keyed.retain(|_| !drop.next().unwrap());
        Ok(peeled)
    }

    /// Each keyed atom's key's literal type, if it's a literal
    fn literals(&self, atoms: &[KeyedAtom]) -> Result<Vec<Option<TypeId>>, Issue> {
        atoms
            .iter()
            .map(|atom| self.literal_type(atom.key))
            .collect()
    }

    /// Pair the same rigid or variable on both sides, in order, and a mapping
    /// over a pack being inferred with one of the same pattern. Returns pairs of
    /// opaque indices, actual first.
    fn pair(&self, a: &Shape, b: &Shape) -> Result<Vec<(usize, usize)>, Issue> {
        let mut pairs = Vec::new();
        let mut used = FxHashSet::default();
        for (i, x) in a.opaque.iter().enumerate() {
            if x.opacity == Opacity::Unknown {
                continue;
            }
            for (j, y) in b.opaque.iter().enumerate() {
                if used.contains(&j) {
                    continue;
                }
                let paired = match (x.opacity, y.opacity) {
                    (Opacity::Mapped(x), Opacity::Mapped(y) | Opacity::Rigid(y))
                    | (Opacity::Rigid(x), Opacity::Mapped(y)) => self.same_pattern(x, y)?,
                    // A mapping over a skolem has no closed form to compare
                    (Opacity::Rigid(x), Opacity::Rigid(y)) => x == y || self.same(x, y)?,
                    (x, y) => x == y,
                };
                if paired {
                    used.insert(j);
                    pairs.push((i, j));
                    break;
                }
            }
        }
        if !pairs.is_sorted_by_key(|&(_, j)| j) {
            // Rigid positional packs in another order can't line up, whatever
            // they stand for: one's items come before the other's
            let rigid = |o: &Opaque| matches!(o.opacity, Opacity::Rigid(_)) && o.positional();
            for (n, &(i, j)) in pairs.iter().enumerate() {
                for &(k, l) in &pairs[n + 1..] {
                    if l < j
                        && [&a.opaque[i], &a.opaque[k], &b.opaque[j], &b.opaque[l]]
                            .into_iter()
                            .all(rigid)
                    {
                        let (x, y) = (a.opaque[i].item, a.opaque[k].item);
                        return Err(Issue::Contradiction(Contradiction::Reordered(x, y)));
                    }
                }
            }
            // Only keyed packs out of order: their order is all that's wrong
            let keyed = |o: &Opaque| !o.positional();
            let keyed_only = pairs.iter().enumerate().all(|(n, &(i, j))| {
                pairs[n + 1..].iter().all(|&(k, l)| {
                    l > j
                        || [&a.opaque[i], &a.opaque[k], &b.opaque[j], &b.opaque[l]]
                            .into_iter()
                            .all(keyed)
                })
            });
            return Err(match keyed_only {
                true => Residual::KeyedOrder,
                false => Residual::Alignment,
            }
            .into());
        }
        Ok(pairs)
    }

    /// Whether two terms are mappings of the same pattern over as many packs
    fn same_pattern(&self, a: Term, b: Term) -> Result<bool, Issue> {
        let (Head::Structural(a), Head::Structural(b)) = (self.head(a)?, self.head(b)?) else {
            return Ok(false);
        };
        let (Some(x), Some(y)) = (self.db.mapping(a.ty), self.db.mapping(b.ty)) else {
            return Ok(false);
        };
        if x.packs.len() != y.packs.len() || x.key.is_some() != y.key.is_some() {
            return Ok(false);
        }
        if let (Some(xk), Some(yk)) = (x.key, y.key)
            && !self.same_scoped(a.child(xk), 1, b.child(yk), 1, 0)?
        {
            return Ok(false);
        }
        Ok(self.same_scoped(a.child(x.value), 1, b.child(y.value), 1, 0)?)
    }

    /// Pair a variable with a rigid or skolem across from it, each without a
    /// counterpart, when both sides have their opaques in the same places, as a
    /// quantified signature related to its own instantiation does. The variable
    /// stands for the rigid, so it is bounded by it.
    fn cross(
        &self,
        a: &Shape,
        b: &Shape,
        pairs: &mut Vec<(usize, usize)>,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        if a.opaque.len() != b.opaque.len() {
            return Ok(());
        }
        let mut crossed = false;
        for (index, (x, y)) in a.opaque.iter().zip(&b.opaque).enumerate() {
            if x.lanes != y.lanes || pairs.iter().any(|&(i, j)| i == index || j == index) {
                continue;
            }
            let (actual, expected) = match (x.opacity, y.opacity) {
                (Opacity::Infer(id), Opacity::Rigid(rigid)) => (Term::Infer(id), rigid),
                (Opacity::Rigid(rigid), Opacity::Infer(id)) => (rigid, Term::Infer(id)),
                _ => continue,
            };
            self.derive(obligation, actual, expected, Step::Item(x.item));
            pairs.push((index, index));
            crossed = true;
        }
        if crossed {
            pairs.sort_dyn();
            if !pairs.is_sorted_by_key(|&(_, j)| j) {
                return Err(Residual::Alignment.into());
            }
        }
        Ok(())
    }

    /// Split a variable that may hold a keyed rigid across from it. Where one
    /// side has a single unpaired keyed rigid, whatever other unpaired opaques
    /// are beside it, and the other side's only unpaired opaque is a variable
    /// that admits keyed items, the variable is the rigid beside a fresh
    /// remainder: `{...R, ...?Rem}`. The rest of the two sides then relates
    /// with the remainder in the variable's place and without the rigid. What
    /// the remainder takes is only what the variable must hold besides the
    /// rigid, so it defaults to the least it allows (see
    /// [`Solver::fresh_remainder`]). `false` where there's nothing to split, or
    /// a side holds a mapping or a call's rest.
    fn split(
        &self,
        a: &Shape,
        b: &Shape,
        pairs: &[(usize, usize)],
        obligation: ObligationId,
    ) -> Result<bool, Issue> {
        let unpaired = |shape: &Shape, actual: bool| -> Vec<usize> {
            (0..shape.opaque.len())
                .filter(|&i| {
                    !pairs
                        .iter()
                        .any(|&(x, y)| if actual { x == i } else { y == i })
                })
                .collect()
        };
        let (unpaired_a, unpaired_b) = (unpaired(a, true), unpaired(b, false));
        let rigid = |shape: &Shape, unpaired: &[usize]| {
            let mut rigids = unpaired.iter().copied().filter(|&i| {
                matches!(shape.opaque[i].opacity, Opacity::Rigid(_))
                    && shape.opaque[i].lanes == Rest::Keyed
            });
            match (rigids.next(), rigids.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        };
        let holder = |shape: &Shape, unpaired: &[usize]| match *unpaired {
            [only] => match shape.opaque[only].opacity {
                Opacity::Infer(_) if shape.opaque[only].keyed() => Some(only),
                _ => None,
            },
            _ => None,
        };
        // Whether the rigid is on the actual side, its index, and the variable's
        let (actual_rigid, r, v) = match (
            rigid(a, &unpaired_a),
            holder(b, &unpaired_b),
            rigid(b, &unpaired_b),
            holder(a, &unpaired_a),
        ) {
            (Some(r), Some(v), _, _) => (true, r, v),
            (_, _, Some(r), Some(v)) => (false, r, v),
            _ => return Ok(false),
        };
        let (rigid_shape, var_shape) = if actual_rigid { (a, b) } else { (b, a) };
        let Opacity::Rigid(rigid) = rigid_shape.opaque[r].opacity else {
            unreachable!("a split's rigid is rigid")
        };
        let var = var_shape.opaque[v];
        let Opacity::Infer(id) = var.opacity else {
            unreachable!("a split's holder is a variable")
        };
        let variable = Term::Infer(id);
        let rest = match self.split_of(obligation) {
            Some(rest) => rest,
            None => {
                let scope = self.scope(&[rigid, variable])?;
                let rest = self.fresh_remainder(var.lanes, scope);
                self.record_split(obligation, rest);
                rest
            }
        };
        let (Some(reduced_a), Some(reduced_b)) = (
            self.split_side(
                a,
                actual_rigid.then_some(r),
                (!actual_rigid).then_some((v, rest)),
            ),
            self.split_side(
                b,
                (!actual_rigid).then_some(r),
                actual_rigid.then_some((v, rest)),
            ),
        ) else {
            return Ok(false);
        };
        let item = rigid_shape.opaque[r].item;
        let whole = self.synthetic(&[
            Collected::Include(rigid, item),
            Collected::Include(rest, item),
        ]);
        #[cfg(feature = "debug")]
        trace!(
            self,
            "split {} around {}: {} <: {}",
            self.render(variable),
            self.render(rigid),
            self.render(reduced_a),
            self.render(reduced_b)
        );
        if actual_rigid {
            self.derive(obligation, whole, variable, Step::Item(item));
        } else {
            self.derive(obligation, variable, whole, Step::Item(item));
        }
        self.derive(obligation, reduced_a, reduced_b, Step::Item(item));
        Ok(true)
    }

    /// A shape as a schema term, without the opaque at `skip` and with the
    /// opaque at `replace` swapped for its term. `None` where it holds a
    /// mapping or a call's rest.
    fn split_side(
        &self,
        shape: &Shape,
        skip: Option<usize>,
        replace: Option<(usize, Term)>,
    ) -> Option<Term> {
        let mut items = Vec::new();
        for slot in &shape.positional {
            items.push(match *slot {
                Slot::Atom(atom) => Collected::Atom(atom),
                Slot::Opaque(index) if Some(index) == skip => continue,
                Slot::Opaque(index) => {
                    let opaque = shape.opaque[index];
                    match (replace, opaque.opacity) {
                        (Some((at, term)), _) if at == index => {
                            Collected::Include(term, opaque.item)
                        }
                        (_, Opacity::Rigid(term)) => Collected::Include(term, opaque.item),
                        (_, Opacity::Infer(id)) => Collected::Include(Term::Infer(id), opaque.item),
                        (_, Opacity::Unknown) => Collected::Unknown(opaque.item),
                        (_, Opacity::Mapped(_) | Opacity::Rest(_)) => return None,
                    }
                }
            });
        }
        items.extend(shape.keyed.iter().map(|&atom| Collected::Keyed(atom)));
        Some(self.synthetic(&items))
    }

    /// Relate the positional lanes, segment by segment between paired opaques
    fn positional(&self, a: &Shape, b: &Shape, obligation: ObligationId) -> Result<(), Issue> {
        let segments = |shape: &Shape| {
            let mut segments = vec![Vec::new()];
            for slot in &shape.positional {
                match *slot {
                    Slot::Atom(atom) => segments.last_mut().unwrap().push(atom),
                    Slot::Opaque(index) if shape.opaque[index].positional() => {
                        segments.push(Vec::new());
                    }
                    Slot::Opaque(_) => {}
                }
            }
            segments
        };
        let xs = segments(a);
        let ys = segments(b);
        assert_eq!(xs.len(), ys.len(), "positional opaques pair up");
        let last = ys.len() - 1;
        for (index, (x, y)) in xs.iter().zip(&ys).enumerate() {
            // Counts are distributed over the whole lane, so only the final
            // segment may vary in length
            if index != last
                && y.iter()
                    .any(|atom| atom.multiplicity != Multiplicity::Required)
            {
                return Err(Residual::Alignment.into());
            }
            self.align(x, y, obligation)?;
        }
        Ok(())
    }

    /// Relate positional lanes beside the dynamic schema. Each side's leading
    /// required atoms take the first positions whatever it holds, so they pair
    /// up in order, and a closed side must have room for the other's.
    fn prefix(&self, a: &Shape, b: &Shape, obligation: ObligationId) -> Result<(), Issue> {
        let leading = |shape: &Shape| {
            let mut atoms = Vec::new();
            for slot in &shape.positional {
                match *slot {
                    Slot::Atom(atom) if atom.multiplicity == Multiplicity::Required => {
                        atoms.push(atom)
                    }
                    Slot::Opaque(index) if !shape.opaque[index].positional() => {}
                    _ => break,
                }
            }
            atoms
        };
        // The most items a lane without positional opaques holds
        let most = |shape: &Shape| {
            let mut total = 0;
            for slot in &shape.positional {
                match *slot {
                    Slot::Atom(atom) => total += range(atom.multiplicity).1?,
                    Slot::Opaque(index) if !shape.opaque[index].positional() => {}
                    Slot::Opaque(_) => return None,
                }
            }
            Some(total)
        };
        let xs = leading(a);
        let ys = leading(b);
        if let Some(most) = most(a)
            && let Some(missing) = ys.get(most)
        {
            return Err(Issue::Contradiction(Contradiction::Missing(missing.item)));
        }
        if let Some(most) = most(b)
            && let Some(excess) = xs.get(most)
        {
            return Err(Issue::Contradiction(Contradiction::Excess(excess.item)));
        }
        for (x, y) in xs.iter().zip(&ys) {
            self.derive(obligation, x.ty, y.ty, Step::Item(x.item));
        }
        Ok(())
    }

    /// Align positional atoms by count, trying every way of filling the actual
    /// atoms' multiplicities, and derive each atom's type below every expected
    /// atom its items can land on. An actual parameter list fills only as it
    /// binds by count.
    fn align(&self, xs: &[Atom], ys: &[Atom], obligation: ObligationId) -> Result<(), Issue> {
        let required = ys
            .iter()
            .filter(|y| y.multiplicity == Multiplicity::Required)
            .count();
        let optional = ys
            .iter()
            .filter(|y| y.multiplicity == Multiplicity::Optional)
            .count();
        let repeated = ys
            .iter()
            .filter(|y| y.multiplicity == Multiplicity::Repeated)
            .count();
        // Enough to fill every expected atom and overflow once more
        let cap = required + optional + 2;
        let choices: Vec<usize> = xs
            .iter()
            .map(|x| match x.multiplicity {
                Multiplicity::Required => 1,
                Multiplicity::Optional => 2,
                Multiplicity::Repeated => cap + 1,
            })
            .collect();
        let combinations = choices.iter().try_fold(1usize, |n, &c| {
            n.checked_mul(c).filter(|&n| n <= COMBINATIONS)
        });
        if combinations.is_none() {
            return Err(Residual::Limit.into());
        }
        // Advance to the next combination, if there is one
        let advance = |digits: &mut [usize]| {
            for (digit, &choice) in digits.iter_mut().zip(&choices) {
                *digit += 1;
                if *digit < choice {
                    return true;
                }
                *digit = 0;
            }
            false
        };
        let fill = match self.relation(obligation) {
            Relation::Subtype { fill, .. } | Relation::Case { fill, .. } => fill,
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => Fill::Arguments,
        };
        let mut decided = FxHashMap::default();
        let mut pairs = FxHashSet::default();
        let mut digits = vec![0; xs.len()];
        loop {
            self.spend()?;
            let counts: Vec<usize> = xs
                .iter()
                .zip(&digits)
                .map(|(x, &digit)| match x.multiplicity {
                    Multiplicity::Required => 1,
                    _ => digit,
                })
                .collect();
            // A parameter list fills an optional item before any later optional
            // or repeated one
            let unbound = fill == Fill::Parameters
                && xs.iter().zip(&counts).enumerate().any(|(i, (x, &count))| {
                    x.multiplicity == Multiplicity::Optional
                        && count == 0
                        && xs[i + 1..]
                            .iter()
                            .zip(&counts[i + 1..])
                            .any(|(later, &count)| {
                                later.multiplicity != Multiplicity::Required && count > 0
                            })
                });
            if unbound {
                if advance(&mut digits) {
                    continue;
                }
                break;
            }
            let counted = self.count(xs, &counts, ys, required, optional, repeated);
            // The items a value holds fit when any filling of the expected side
            // fits them, which counting may miss: it suffices that its types
            // prove a path when counting is refuted, as one contradicted pair
            // refutes it
            let contents = fill == Fill::Contents;
            let refuted = contents
                && match &counted {
                    Err(Issue::Contradiction(_)) => true,
                    Err(_) => false,
                    Ok(found) => {
                        let mut refuted = false;
                        for &(i, j) in found {
                            if self.decide(&mut decided, xs, ys, i, j)? == Status::Contradicted {
                                refuted = true;
                                break;
                            }
                        }
                        refuted
                    }
                };
            if !(refuted && self.filled(&mut decided, xs, &counts, ys)?) {
                pairs.extend(counted?);
            }
            if !advance(&mut digits) {
                break;
            }
        }
        for (i, j) in pairs {
            self.derive(obligation, xs[i].ty, ys[j].ty, Step::Item(xs[i].item));
        }
        Ok(())
    }

    /// The pairs of actual and expected atoms that one filling of the actual
    /// atoms, with `counts` items each, lands on by count
    fn count(
        &self,
        xs: &[Atom],
        counts: &[usize],
        ys: &[Atom],
        required: usize,
        optional: usize,
        repeated: usize,
    ) -> Result<Vec<(usize, usize)>, Issue> {
        let n: usize = counts.iter().sum();
        if n < required {
            let missing = ys
                .iter()
                .filter(|y| y.multiplicity == Multiplicity::Required)
                .nth(n)
                .unwrap();
            return Err(Issue::Contradiction(Contradiction::Missing(missing.item)));
        }
        let filled = optional.min(n - required);
        let extra = n - required - filled;
        if extra > 0 && repeated == 0 {
            let (excess, _) = owner(counts, required + optional);
            return Err(Issue::Contradiction(Contradiction::Excess(xs[excess].item)));
        }
        if extra > 0 && repeated > 1 {
            return Err(Residual::Alignment.into());
        }
        let mut pairs = Vec::new();
        let mut position = 0;
        let mut optionals = 0;
        for (j, y) in ys.iter().enumerate() {
            let take = match y.multiplicity {
                Multiplicity::Required => 1,
                Multiplicity::Optional => {
                    optionals += 1;
                    usize::from(optionals <= filled)
                }
                Multiplicity::Repeated => extra,
            };
            for p in position..position + take {
                pairs.push((owner(counts, p).0, j));
            }
            position += take;
        }
        Ok(pairs)
    }

    /// Whether some filling of the expected atoms takes one filling of the
    /// actual atoms, with `counts` items each, with every item proven to fit
    /// where it lands
    fn filled(
        &self,
        decided: &mut FxHashMap<(usize, usize), Status>,
        xs: &[Atom],
        counts: &[usize],
        ys: &[Atom],
    ) -> Result<bool, Issue> {
        // The expected atoms that may take the next item, skipping those that
        // need not take any
        let close = |states: &mut BitBox| {
            let mut j = 0;
            while j < ys.len() {
                if states[j] && ys[j].multiplicity != Multiplicity::Required {
                    states.set(j + 1, true);
                }
                j += 1;
            }
        };
        // Include the terminal state; iter_ones preserves ascending work order.
        let mut states = bitbox![0; ys.len() + 1];
        states.set(0, true);
        close(&mut states);
        for (i, &count) in counts.iter().enumerate() {
            for _ in 0..count {
                let mut next = bitbox![0; ys.len() + 1];
                for j in states.iter_ones().filter(|&j| j < ys.len()) {
                    if self.decide(decided, xs, ys, i, j)? != Status::Proven {
                        continue;
                    }
                    next.set(
                        match ys[j].multiplicity {
                            Multiplicity::Repeated => j,
                            _ => j + 1,
                        },
                        true,
                    );
                }
                close(&mut next);
                if next.not_any() {
                    return Ok(false);
                }
                states = next;
            }
        }
        Ok(states[ys.len()])
    }

    /// Whether an actual atom's type fits an expected atom's, decided without
    /// adding bounds; unresolved while either involves a variable
    fn decide(
        &self,
        decided: &mut FxHashMap<(usize, usize), Status>,
        xs: &[Atom],
        ys: &[Atom],
        i: usize,
        j: usize,
    ) -> Result<Status, Issue> {
        if let Some(&status) = decided.get(&(i, j)) {
            return Ok(status);
        }
        let status = match (self.reify(xs[i].ty), self.reify(ys[j].ty)) {
            (Ok(x), Ok(y)) => self.probe(x, y)?,
            _ => Status::Unresolved,
        };
        decided.insert((i, j), status);
        Ok(status)
    }

    /// Relate keyed items. `open_actual` and `open_expected` say that the dynamic
    /// schema occupies that side's keyed lane: the actual side may then have
    /// more keys than it shows, and the expected side admits anything. With
    /// `overflow`, the items that no literal key claims go there instead of to a
    /// domain, as do domain items, after counting toward the literal keys they
    /// may hold, and the items of a key past those its literal admits.
    ///
    /// A domain's multiplicity counts its items as a literal's does: a required
    /// or optional domain takes at most one item, and a required one with none
    /// is missing. One beside a literal of a key it admits is residual.
    fn keyed(
        &self,
        xs: &[KeyedAtom],
        ys: &[KeyedAtom],
        open_actual: bool,
        open_expected: bool,
        mut overflow: Option<&mut Vec<KeyedAtom>>,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        // An actual atom that may be absent and fits no value admits no items
        let bottom = self.db.bottom();
        let mut admitting = Vec::with_capacity(xs.len());
        for x in xs {
            let vacuous = x.multiplicity != Multiplicity::Required
                && matches!(self.head(x.value)?, Head::Structural(view) if view.ty == bottom);
            if !vacuous {
                admitting.push(*x);
            }
        }
        let xs = &admitting[..];
        let (literals, domains): (Vec<_>, Vec<_>) = ys
            .iter()
            .map(|y| Ok((self.literal(y.key)?, y)))
            .collect::<Result<Vec<_>, Issue>>()?
            .into_iter()
            .partition(|(literal, _)| *literal);
        let literals: Vec<&KeyedAtom> = literals.into_iter().map(|(_, y)| y).collect();
        let domains: Vec<&KeyedAtom> = domains.into_iter().map(|(_, y)| y).collect();
        // Several domains own items by their keys, so each key must be known
        if domains.len() > 1 {
            for domain in &domains {
                if let Head::Infer(_) = self.head(domain.key)? {
                    return Err(Residual::Inference.into());
                }
            }
        }
        // The literals of each key, in order
        let mut chains: Vec<Vec<&KeyedAtom>> = Vec::new();
        for &y in &literals {
            let mut found = None;
            for (index, chain) in chains.iter().enumerate() {
                if self.same(chain[0].key, y.key)? {
                    found = Some(index);
                    break;
                }
            }
            match found {
                Some(index) => chains[index].push(y),
                None => chains.push(vec![y]),
            }
        }
        // A bounded domain counts its items, which a literal of a key it admits
        // could take some of first
        for domain in &domains {
            if domain.multiplicity == Multiplicity::Repeated {
                continue;
            }
            for chain in &chains {
                if self.admits(domain.key, chain[0].key)? {
                    return Err(Residual::Unsupported(
                        "a bounded key domain beside a literal it admits",
                    )
                    .into());
                }
            }
        }
        let mut claimed = vec![false; xs.len()];
        // The actual domains that may hold a key an expected literal takes, so
        // that no expected domain is sure of their items
        let mut overlaps = vec![false; xs.len()];
        let bounded = domains
            .iter()
            .any(|d| d.multiplicity != Multiplicity::Repeated);
        for (i, x) in xs.iter().enumerate() {
            if !bounded || self.literal(x.key)? {
                continue;
            }
            for chain in &chains {
                if self.admits(x.key, chain[0].key)? {
                    overlaps[i] = true;
                    break;
                }
            }
        }
        for chain in &chains {
            let y = match chain[..] {
                [y] => y,
                _ => {
                    self.chain(
                        xs,
                        chain,
                        &domains,
                        open_actual,
                        open_expected,
                        overflow.is_some(),
                        &mut claimed,
                        obligation,
                    )?;
                    continue;
                }
            };
            // The actual side's own literals of the key take its first items,
            // so a domain of that side holds the key only once they're full
            let mut own = Some(0);
            for x in xs {
                if self.literal(x.key)? && self.same(x.key, y.key)? {
                    let (_, hi) = range(x.multiplicity);
                    own = own.zip(hi).map(|(a, b)| a + b);
                }
            }
            // The actual atoms with items of the key, in order, each with the
            // fewest and most items of the key before it
            let mut contributing = Vec::new();
            let (mut low, mut high) = (0, Some(0));
            for (i, x) in xs.iter().enumerate() {
                let is_literal = self.literal(x.key)?;
                let contributes = match is_literal {
                    true => self.same(x.key, y.key)?,
                    false => self.admits(x.key, y.key)?,
                };
                if !contributes {
                    continue;
                }
                match (is_literal, own) {
                    (true, _) => contributing.push((x, Some(low), high)),
                    (false, Some(own)) => contributing.push((x, Some(low.max(own)), high)),
                    // Never, beside a repeated literal
                    (false, None) => contributing.push((x, None, high)),
                }
                // A domain may or may not hold the key, as many times as its
                // multiplicity admits
                let (lo, hi) = match is_literal {
                    true => {
                        claimed[i] = true;
                        range(x.multiplicity)
                    }
                    false => (0, range(x.multiplicity).1),
                };
                low += lo;
                high = high.zip(hi).map(|(a, b)| a + b);
            }
            let (min, max) = range(y.multiplicity);
            let excess =
                !open_expected && max.is_some_and(|max| high.is_none_or(|high| high > max));
            // More items of the key than the literal admits go to a repeated
            // domain beside it that admits the key
            let mut absorbing = Vec::new();
            if excess && overflow.is_none() {
                for domain in &domains {
                    if domain.multiplicity == Multiplicity::Repeated
                        && self.admits(domain.key, y.key)?
                    {
                        absorbing.push(*domain);
                    }
                }
            }
            // The literal takes the first items of the key, as many as it admits,
            // and the domains take the rest
            for &(x, before_low, before_high) in &contributing {
                if before_low.is_some_and(|low| max.is_none_or(|max| low < max)) {
                    self.derive(obligation, x.value, y.value, Step::Item(x.item));
                }
                let (_, hi) = range(x.multiplicity);
                let past = before_high.zip(hi).map(|(a, b)| a + b);
                if max.is_some_and(|max| past.is_none_or(|past| past > max)) {
                    for d in &absorbing {
                        self.derive(obligation, x.value, d.value, Step::Item(x.item));
                    }
                    // Past the literal, or perhaps so
                    if let Some(overflow) = overflow.as_deref_mut()
                        && self.literal(x.key)?
                    {
                        let multiplicity = match max {
                            Some(max) if before_low.is_none_or(|low| low >= max) => x.multiplicity,
                            _ if x.multiplicity == Multiplicity::Repeated => x.multiplicity,
                            _ => Multiplicity::Optional,
                        };
                        overflow.push(KeyedAtom { multiplicity, ..*x });
                    }
                }
            }
            if open_expected {
                continue;
            }
            if low < min && !open_actual {
                return Err(Issue::Contradiction(Contradiction::Missing(y.item)));
            }
            if excess && absorbing.is_empty() && overflow.is_none() {
                let (last, _, _) = contributing.last().unwrap();
                return Err(Issue::Contradiction(Contradiction::Excess(last.item)));
            }
        }
        // The fewest and most items each domain owns, and the first actual
        // item that may take it past its count
        let mut counts = vec![(0, Some(0)); domains.len()];
        let mut excess = vec![None; domains.len()];
        for (i, x) in xs.iter().enumerate() {
            if claimed[i] {
                continue;
            }
            if let Some(overflow) = overflow.as_deref_mut() {
                overflow.push(*x);
                continue;
            }
            let (reached, sole) = match domains[..] {
                [] if open_expected => continue,
                [] if self.literal(x.key)? || self.nominal_head(x.key)? => {
                    return Err(Issue::Contradiction(Contradiction::Excess(x.item)));
                }
                [] => {
                    return Err(
                        Residual::Unsupported("a key no domain of a closed schema owns").into(),
                    );
                }
                [domain] => {
                    self.derive(obligation, x.key, domain.key, Step::Key(x.item));
                    self.derive(obligation, x.value, domain.value, Step::Item(x.item));
                    (vec![0], Some(0))
                }
                [_, _, ..] => self.owners(x, &domains, open_expected, obligation)?,
            };
            let (lo, hi) = range(x.multiplicity);
            for d in reached {
                let (low, high) = &mut counts[d];
                if sole == Some(d) && !overlaps[i] {
                    *low += lo;
                }
                *high = high.zip(hi).map(|(a, b)| a + b);
                let (_, max) = range(domains[d].multiplicity);
                if excess[d].is_none() && max.is_some_and(|max| high.is_none_or(|high| high > max))
                {
                    excess[d] = Some(x.item);
                }
            }
        }
        if open_expected {
            return Ok(());
        }
        for (d, domain) in domains.iter().enumerate() {
            if let Some(item) = excess[d] {
                return Err(Issue::Contradiction(Contradiction::Excess(item)));
            }
            let (min, _) = range(domain.multiplicity);
            if counts[d].0 < min && !open_actual {
                return Err(Issue::Contradiction(Contradiction::Missing(domain.item)));
            }
        }
        Ok(())
    }

    /// Relate the items of a key that several expected literals share. They fill
    /// the literals in order, as positional items do, and then a repeated domain
    /// beside them that admits the key.
    #[allow(clippy::too_many_arguments)]
    fn chain(
        &self,
        xs: &[KeyedAtom],
        chain: &[&KeyedAtom],
        domains: &[&KeyedAtom],
        open_actual: bool,
        open_expected: bool,
        overflowing: bool,
        claimed: &mut [bool],
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        // The dynamic schema's items of the key could come before any shown
        if open_actual {
            return Err(Residual::Alignment.into());
        }
        let key = chain[0].key;
        let mut atoms = Vec::new();
        for (i, x) in xs.iter().enumerate() {
            let multiplicity = match self.literal(x.key)? {
                true if self.same(x.key, key)? => {
                    claimed[i] = true;
                    x.multiplicity
                }
                false if self.admits(x.key, key)? => match x.multiplicity {
                    Multiplicity::Repeated => Multiplicity::Repeated,
                    _ => Multiplicity::Optional,
                },
                _ => continue,
            };
            atoms.push(Atom {
                multiplicity,
                ty: x.value,
                item: x.item,
            });
        }
        let mut slots: Vec<Atom> = chain
            .iter()
            .map(|y| Atom {
                multiplicity: y.multiplicity,
                ty: y.value,
                item: y.item,
            })
            .collect();
        let item = chain.last().unwrap().item;
        if chain
            .iter()
            .all(|y| y.multiplicity != Multiplicity::Repeated)
        {
            if open_expected {
                slots.push(Atom {
                    multiplicity: Multiplicity::Repeated,
                    ty: self.closed(self.db.top()),
                    item,
                });
            } else if !overflowing {
                let mut absorbing = Vec::new();
                for domain in domains {
                    if domain.multiplicity == Multiplicity::Repeated
                        && self.admits(domain.key, key)?
                    {
                        absorbing.push(domain);
                    }
                }
                match absorbing[..] {
                    [] => {}
                    [domain] => slots.push(Atom {
                        multiplicity: Multiplicity::Repeated,
                        ty: domain.value,
                        item: domain.item,
                    }),
                    _ => return Err(Residual::Alignment.into()),
                }
            }
        }
        self.align(&atoms, &slots, obligation)
    }

    /// Give an actual keyed atom to the expected domains that own its keys. Each
    /// member of its key goes to the narrowest domain that admits it, and to any
    /// domain lying inside it, which owns part of it; its value must fit each.
    /// Returns the domains it reaches, and the one that owns its whole key, if
    /// any, which is sure to take its items.
    fn owners(
        &self,
        x: &KeyedAtom,
        domains: &[&KeyedAtom],
        open_expected: bool,
        obligation: ObligationId,
    ) -> Result<(Vec<usize>, Option<usize>), Issue> {
        let keys: Vec<TypeId> = domains
            .iter()
            .map(|domain| self.reify(domain.key))
            .collect::<Result<_, _>>()?;
        let mut reached = Vec::new();
        // `None` before any member, then the domain owning every member whole
        let mut sole = None;
        for member in self.union_members(self.reify(x.key)?) {
            let UnionMember::Type(member) = member else {
                return Err(Residual::Unsupported("a key with projections").into());
            };
            let owning = self.owning(member, &keys)?;
            let only = match owning[..] {
                [(d, true)] => Some(d),
                _ => None,
            };
            sole = match sole {
                None => Some(only),
                Some(sole) if sole == only => Some(sole),
                Some(_) => Some(None),
            };
            if owning.is_empty() {
                let view = self.closed(member);
                if open_expected {
                    continue;
                }
                if self.literal(view)? || self.nominal_head(view)? {
                    return Err(Issue::Contradiction(Contradiction::Excess(x.item)));
                }
                return Err(
                    Residual::Unsupported("a key no domain of a closed schema owns").into(),
                );
            }
            for (d, _) in owning {
                let item = Step::Item(x.item);
                self.derive(obligation, x.value, domains[d].value, item);
                if !reached.contains(&d) {
                    reached.push(d);
                }
            }
        }
        Ok((reached, sole.flatten()))
    }

    /// The domains among `keys` that own a key: the narrowest that admits it
    /// whole, and any lying inside it, which owns part of it. Each is given with
    /// whether it admits the key whole. A domain lies inside a key only if the key
    /// isn't a literal. None own a key no domain overlaps.
    pub(super) fn owning(&self, key: TypeId, keys: &[TypeId]) -> Result<Vec<(usize, bool)>, Issue> {
        let literal = self.db.literal(key).is_some();
        let mut overlapping = Vec::new();
        for (d, &domain) in keys.iter().enumerate() {
            let whole = self.probe(key, domain)?;
            if whole == Status::Proven {
                overlapping.push((d, true));
                continue;
            }
            let inside = match literal {
                true => Status::Contradicted,
                false => self.probe(domain, key)?,
            };
            match (whole, inside) {
                (_, Status::Proven) => overlapping.push((d, false)),
                (Status::Contradicted, Status::Contradicted) => {}
                _ => {
                    return Err(Residual::Unsupported(
                        "a key that may or may not overlap a domain",
                    )
                    .into());
                }
            }
        }
        let mut owning = Vec::new();
        for &(d, whole) in &overlapping {
            // A strictly narrower domain admitting the whole key owns it instead.
            // Domains each below the other, as the dynamic type is below any, both
            // own it.
            let mut narrowed = false;
            for &(e, whole) in &overlapping {
                narrowed = whole
                    && keys[e] != keys[d]
                    && self.probe(keys[e], keys[d])? == Status::Proven
                    && self.probe(keys[d], keys[e])? != Status::Proven;
                if narrowed {
                    break;
                }
            }
            if !narrowed {
                owning.push((d, whole));
            }
        }
        Ok(owning)
    }

    /// Whether a key is a single literal
    fn literal(&self, key: Term) -> Result<bool, Issue> {
        Ok(self.literal_type(key)?.is_some())
    }

    /// A key's literal type, if it's a literal
    pub(super) fn literal_type(&self, key: Term) -> Result<Option<TypeId>, Issue> {
        Ok(match self.head(key)? {
            Head::Structural(view) if matches!(self.db.ty(view.ty), Type::Literal(_)) => {
                Some(view.ty)
            }
            _ => None,
        })
    }

    fn nominal_head(&self, term: Term) -> Result<bool, Issue> {
        Ok(matches!(self.head(term)?, Head::Nominal(_) | Head::Meta(_)))
    }

    /// Whether a key domain admits a literal key, decided without adding bounds
    pub(super) fn admits(&self, domain: Term, literal: Term) -> Result<bool, Issue> {
        match self.probe(self.reify(literal)?, self.reify(domain)?)? {
            Status::Proven => Ok(true),
            Status::Contradicted => Ok(false),
            Status::Unresolved => {
                Err(Residual::Unsupported("a literal key a domain may or may not admit").into())
            }
        }
    }
}

/// The atom whose items include position `p`, and the position within it
fn owner(counts: &[usize], mut p: usize) -> (usize, usize) {
    for (i, &count) in counts.iter().enumerate() {
        if p < count {
            return (i, p);
        }
        p -= count;
    }
    unreachable!("position past the actual items")
}

/// The element types of a schema whose items are all repeated, at most one
/// positional and one keyed
struct RestShape {
    positional: Option<TypeId>,
    /// The key and value types
    keyed: Option<(TypeId, TypeId)>,
}

fn rest_shape(ys: &[SchemaItem]) -> Option<RestShape> {
    let (mut positional, mut keyed) = (None, None);
    for item in ys {
        match (item.multiplicity, &item.element) {
            (Multiplicity::Repeated, &Element::Positional(ty)) if positional.is_none() => {
                positional = Some(ty);
            }
            (Multiplicity::Repeated, &Element::Keyed { key, value }) if keyed.is_none() => {
                keyed = Some((key, value));
            }
            _ => return None,
        }
    }
    Some(RestShape { positional, keyed })
}
