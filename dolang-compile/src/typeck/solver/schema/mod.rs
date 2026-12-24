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

use super::*;

mod collect;
mod flatten;
mod lanes;
mod query;

use lanes::OpenLanes;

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
        let fill = self.relation(obligation).fill();
        let mut b = Shape::default();
        if fill == Fill::Arguments {
            self.parameters(bv, ys, &mut b)?;
        } else {
            self.flatten(bv, ys, None, None, &mut b, 0)?;
        }
        let mut a = Shape::default();
        self.flatten(av, xs, None, None, &mut a, 0)?;
        self.drop_vacuous(&mut a)?;
        if self.match_rest_families(&mut a, &b, obligation)?.is_break() {
            return Ok(());
        }
        let (bare_a, bare_b) = self.bare_sides(obligation)?;
        if self.sole_opaque_shortcut(&a, &b, bare_a, bare_b, expected, obligation) {
            return Ok(());
        }
        let mut pairs = self.pair(&a, &b)?;
        // A bare actual rigid or skolem the other side doesn't hold relates
        // through its bounds, as it would anywhere else, rather than standing
        // for a variable across from it
        if bare_a
            && pairs.is_empty()
            && let Some((actual, _)) = self.relation(obligation).sides()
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
        let paired_variables: FxHashSet<InferVarId> = pairs
            .iter()
            .filter_map(|&(i, _)| match a.opaque[i].opacity {
                Opacity::Infer(id) => Some(id),
                _ => None,
            })
            .collect();
        if self
            .peel_or_expand_rigids((av, xs), &mut a, &mut b, &pairs, fill, obligation)?
            .is_break()
        {
            return Ok(());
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
        self.relate_open_lanes(&a, &b, obligation)
    }

    /// Handle included schema-family rests on the actual side: either pass a
    /// trailing rest whole into a matching expected rest, or expand self-
    /// inductive families into any count of their own items.
    fn match_rest_families(
        &self,
        a: &mut Shape,
        b: &Shape,
        obligation: ObligationId,
    ) -> Result<ControlFlow<()>, Issue> {
        if !a
            .opaque
            .iter()
            .any(|opaque| matches!(opaque.opacity, Opacity::Rest(_)))
        {
            return Ok(Continue(()));
        }
        let ends = |shape: &Shape| match (&shape.opaque[..], shape.positional.last()) {
            ([only], Some(Slot::Opaque(_))) if shape.keyed.is_empty() => {
                matches!(only.opacity, Opacity::Rest(_))
            }
            _ => false,
        };
        let required = |slot: &Slot| matches!(slot, Slot::Atom(atom) if atom.multiplicity == Multiplicity::Required);
        let fixed = b.positional.len().saturating_sub(1);
        if ends(a)
            && ends(b)
            && a.positional.len() > fixed
            && a.positional[..fixed].iter().all(required)
            && b.positional[..fixed].iter().all(required)
        {
            self.collect(a, b, &[0], obligation)?;
            return Ok(Break(()));
        }
        // One that includes itself is otherwise read as any number of
        // its cases' own items
        if !self.read_families(a)? {
            return Err(Residual::Unsupported(
                "a schema family included in the schema being checked",
            )
            .into());
        }
        Ok(Continue(()))
    }

    /// Whether each side of `obligation` is a bare rigid or skolem
    fn bare_sides(&self, obligation: ObligationId) -> Result<(bool, bool), Issue> {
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
        Ok((bare(sides.map(|(a, _)| a))?, bare(sides.map(|(_, b)| b))?))
    }

    /// A side that is only one variable or rigid is that opaque, as `{...X}`
    /// is `X`, so it relates to the whole of the other side, itself reduced
    /// the same way. A side that is a bare rigid or skolem already stands here
    /// as `{...X}` ([`Self::abstract_schema`]), so its opaque relates by
    /// pairing instead.
    fn sole_opaque_shortcut(
        &self,
        a: &Shape,
        b: &Shape,
        bare_a: bool,
        bare_b: bool,
        expected: Term,
        obligation: ObligationId,
    ) -> bool {
        let rigid = |sole: &(Term, usize)| !matches!(sole.0, Term::Infer(_));
        let sole_a = self.sole(a).filter(|sole| !(bare_a && rigid(sole)));
        let sole_b = self.sole(b).filter(|sole| !(bare_b && rigid(sole)));
        if let Some((actual, item)) = sole_a {
            let expected = sole_b.map_or(expected, |(expected, _)| expected);
            self.derive(obligation, actual, expected, Step::Item(item));
            return true;
        }
        if let (Some((expected, item)), Some((actual, _))) =
            (sole_b, self.relation(obligation).sides())
        {
            self.derive(obligation, actual, expected, Step::Item(item));
            return true;
        }
        false
    }

    /// Peel forced items, short-circuiting if a lone opaque remains or `split`
    /// handles the sides; otherwise expand unpaired actual rigids to their
    /// bounds and peel again.
    fn peel_or_expand_rigids(
        &self,
        (av, xs): (TypeView, &[SchemaItem]),
        a: &mut Shape,
        b: &mut Shape,
        pairs: &[(usize, usize)],
        fill: Fill,
        obligation: ObligationId,
    ) -> Result<ControlFlow<()>, Issue> {
        let paired: FxHashSet<Term> = pairs
            .iter()
            .filter_map(|&(i, _)| match a.opaque[i].opacity {
                Opacity::Rigid(ty) => Some(ty),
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
        if let Some((actual, expected, item)) = self.lone(&peeled_a, &peeled_b, pairs) {
            derive_all(peeled);
            self.derive(obligation, actual, expected, Step::Item(item));
            return Ok(Break(()));
        }
        if self.split(a, b, pairs, obligation)? {
            return Ok(Break(()));
        }
        if a.opaque
            .iter()
            .any(|o| matches!(o.opacity, Opacity::Rigid(ty) if !paired.contains(&ty)))
        {
            *a = Shape::default();
            self.flatten(av, xs, None, Some(&paired), a, 0)?;
            self.drop_vacuous(a)?;
            derive_all(peel(a, b)?);
        } else {
            (*a, *b) = (peeled_a, peeled_b);
            derive_all(peeled);
        }
        Ok(Continue(()))
    }

    /// Relate the positional and keyed lanes of two shapes with no remaining
    /// unpaired variables or expected collectors
    fn relate_open_lanes(
        &self,
        a: &Shape,
        b: &Shape,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let open = |shape: &Shape, lane: fn(&Opaque) -> bool| {
            shape
                .opaque
                .iter()
                .any(|o| o.opacity == Opacity::Unknown && lane(o))
        };
        if !open(a, Opaque::positional) && !open(b, Opaque::positional) {
            self.positional(a, b, obligation)?;
        } else {
            self.prefix(a, b, obligation)?;
        }
        self.keyed(
            &a.keyed,
            &b.keyed,
            OpenLanes {
                actual: open(a, Opaque::keyed),
                expected: open(b, Opaque::keyed),
            },
            None,
            obligation,
        )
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

    /// The one opaque a shape holds, with nothing else, when it is a variable or
    /// a rigid, as `(term, item)`: the schema is then that opaque. A mapping over
    /// a rigid exposes as this same schema, so it isn't one.
    pub(super) fn sole(&self, shape: &Shape) -> Option<(Term, usize)> {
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
        self.peel_positional(a, b, &mut peeled);
        self.peel_keyed(a, b, &mut peeled)?;
        Ok(peeled)
    }

    /// Peel leading and trailing required positional items whose places are forced
    fn peel_positional(&self, a: &mut Shape, b: &mut Shape, peeled: &mut Vec<(Term, Term, usize)>) {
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
    }

    /// Peel required literal-keyed items whose landing slots are forced
    fn peel_keyed(
        &self,
        a: &mut Shape,
        b: &mut Shape,
        peeled: &mut Vec<(Term, Term, usize)>,
    ) -> Result<(), Issue> {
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
        Ok(())
    }

    /// Each keyed atom's key's literal type, if it's a literal
    pub(super) fn literals(&self, atoms: &[KeyedAtom]) -> Result<Vec<Option<TypeId>>, Issue> {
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
