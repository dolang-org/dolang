//! Flattening schemas into positional/keyed lanes and expanding inclusions and mappings.

use super::*;

/// Shared context while flattening a mapped inclusion into a [`Shape`]
struct MapInclusion<'a> {
    view: TypeView,
    mapping: &'a Mapping,
    item: usize,
    keep: Option<&'a FxHashSet<Term>>,
    depth: usize,
}

impl Solver<'_> {
    /// Flatten items into `shape`. `item` is the top-level item they belong to,
    /// if they are nested. With `keep`, a rigid or skolem outside it is replaced
    /// by its bound; otherwise every one is opaque.
    pub(in crate::typeck::solver) fn flatten(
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
    pub(super) fn vacuous(
        &self,
        multiplicity: Multiplicity,
        types: &[Term],
    ) -> Result<bool, Issue> {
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
    pub(in crate::typeck::solver) fn drop_vacuous(&self, shape: &mut Shape) -> Result<(), Issue> {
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
    pub(in crate::typeck::solver) fn read_families(
        &self,
        shape: &mut Shape,
    ) -> Result<bool, Issue> {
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
    pub(in crate::typeck::solver) fn include(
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
    /// Flatten a mapped inclusion into `shape`: a single pack maps its atoms
    /// directly, multiple packs stay opaque while inferred or rigid, and known
    /// packs map item by item.
    fn include_map(
        &self,
        view: TypeView,
        mapping: &Mapping,
        item: usize,
        keep: Option<&FxHashSet<Term>>,
        shape: &mut Shape,
        depth: usize,
    ) -> Result<(), Issue> {
        let mut flattened = Vec::new();
        for &pack in mapping.packs.iter() {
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
        let ctx = MapInclusion {
            view,
            mapping,
            item,
            keep,
            depth,
        };
        if let [inner] = &flattened[..] {
            return self.include_map_single(&ctx, inner, shape);
        }
        if flattened.iter().any(|inner| !inner.opaque.is_empty()) {
            return self.include_map_opaque(&ctx, &flattened, shape);
        }
        self.include_map_known(&ctx, &flattened, shape)
    }

    /// Push one mapped item over `items` into `shape`, keyed by the mapping's
    /// own key pattern if present, else by `key`
    fn push_mapped_item(
        &self,
        ctx: &MapInclusion<'_>,
        shape: &mut Shape,
        multiplicity: Multiplicity,
        key: Option<Term>,
        items: Vec<Term>,
    ) {
        let mapped = |pattern: TypeId, items: Vec<Term>| {
            self.view(
                pattern,
                self.intern_environment(ctx.view.environment, items),
            )
        };
        let value = mapped(ctx.mapping.value, items.clone());
        match (ctx.mapping.key, key) {
            (Some(pattern), _) => shape.keyed.push(KeyedAtom {
                multiplicity,
                key: mapped(pattern, items),
                value,
                item: ctx.item,
            }),
            (None, Some(key)) => shape.keyed.push(KeyedAtom {
                multiplicity,
                key,
                value,
                item: ctx.item,
            }),
            (None, None) => shape.positional.push(Slot::Atom(Atom {
                multiplicity,
                ty: value,
                item: ctx.item,
            })),
        }
    }

    fn include_map_single(
        &self,
        ctx: &MapInclusion<'_>,
        inner: &Shape,
        shape: &mut Shape,
    ) -> Result<(), Issue> {
        let lanes = |lanes| match ctx.mapping.key {
            Some(_) => Rest::Keyed,
            None => lanes,
        };
        for slot in &inner.positional {
            match *slot {
                Slot::Atom(atom) => {
                    self.push_mapped_item(ctx, shape, atom.multiplicity, None, vec![atom.ty])
                }
                Slot::Opaque(index) => {
                    let opaque = inner.opaque[index];
                    let opacity = match opaque.opacity {
                        Opacity::Unknown => Opacity::Unknown,
                        Opacity::Infer(id) => {
                            Opacity::Mapped(self.mapping(ctx.view, ctx.mapping, &[Term::Infer(id)]))
                        }
                        // Its pack is decided once the inner one is
                        Opacity::Mapped(_) => return Err(Residual::Inference.into()),
                        Opacity::Rest(_) => {
                            return Err(
                                Residual::Unsupported("a mapping over a schema family").into()
                            );
                        }
                        Opacity::Rigid(rigid) => {
                            let term = self.mapping(ctx.view, ctx.mapping, &[rigid]);
                            if ctx.keep.is_some_and(|keep| !keep.contains(&term)) {
                                let bound = self.erased_pack(ctx.view, ctx.mapping, 0, rigid)?;
                                let term = self.mapping(ctx.view, ctx.mapping, &[bound]);
                                self.include(
                                    term,
                                    Multiplicity::Required,
                                    ctx.item,
                                    ctx.keep,
                                    shape,
                                    ctx.depth + 1,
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
            self.push_mapped_item(
                ctx,
                shape,
                atom.multiplicity,
                Some(atom.key),
                vec![atom.value],
            );
        }
        Ok(())
    }

    /// Multi-pack mapping where at least one pack still has opaque items:
    /// inferred packs stay mapped, rigid packs outside `keep` expand through
    /// their bounds, and rigid-only packs stay opaque as `Opacity::Rigid`.
    fn include_map_opaque(
        &self,
        ctx: &MapInclusion<'_>,
        flattened: &[Shape],
        shape: &mut Shape,
    ) -> Result<(), Issue> {
        let packs = &ctx.mapping.packs;
        let mapped_lanes = |found| match ctx.mapping.key {
            Some(_) => Rest::Keyed,
            None => found,
        };
        let opaques = || flattened.iter().flat_map(|inner| &inner.opaque);
        let inferred = |o: &Opaque| matches!(o.opacity, Opacity::Infer(_) | Opacity::Mapped(_));
        // Several packs map item by item only once their items are all known.
        // While some are being inferred, the mapping stays whole.
        if opaques().all(inferred) {
            let found = widen_opaque_lanes(
                opaques()
                    .filter(|o| matches!(o.opacity, Opacity::Infer(_)))
                    .map(|o| o.lanes),
            )
            .ok_or(Residual::Inference)?;
            let packs: Vec<Term> = packs.iter().map(|&pack| ctx.view.child(pack)).collect();
            shape.positional.push(Slot::Opaque(shape.opaque.len()));
            shape.opaque.push(Opaque {
                opacity: Opacity::Mapped(self.mapping(ctx.view, ctx.mapping, &packs)),
                lanes: mapped_lanes(found),
                item: ctx.item,
            });
            return Ok(());
        }
        // Packs some of which are rigids or skolems map as their bounds do,
        // where `keep` leaves the mapping out, as a single pack does
        if let Some(keep) = ctx.keep
            && opaques().any(|o| matches!(o.opacity, Opacity::Rigid(_)))
        {
            let terms: Vec<Term> = packs.iter().map(|&pack| ctx.view.child(pack)).collect();
            if !keep.contains(&self.mapping(ctx.view, ctx.mapping, &terms)) {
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
                    bounds.push(self.erased_pack(ctx.view, ctx.mapping, index, rigid)?);
                }
                let term = self.mapping(ctx.view, ctx.mapping, &bounds);
                return self.include(
                    term,
                    Multiplicity::Required,
                    ctx.item,
                    Some(keep),
                    shape,
                    ctx.depth + 1,
                );
            }
        }
        // Otherwise packs each known or a rigid or skolem alone stand together
        // as the mapping over them, as a single pack's rigid does, relating to a
        // mapping of the same pattern pack by pack
        let mut rigid_lanes = Vec::new();
        for inner in flattened {
            if inner.opaque.is_empty() {
                continue;
            }
            let [opaque] = inner.opaque[..] else {
                rigid_lanes.clear();
                break;
            };
            if !matches!(opaque.opacity, Opacity::Rigid(_)) || self.sole(inner).is_none() {
                rigid_lanes.clear();
                break;
            }
            rigid_lanes.push(opaque.lanes);
        }
        let Some(found) = widen_opaque_lanes(rigid_lanes.into_iter()) else {
            return Err(Residual::Unsupported("a mapping over several packs not all known").into());
        };
        let packs: Vec<Term> = packs.iter().map(|&pack| ctx.view.child(pack)).collect();
        shape.positional.push(Slot::Opaque(shape.opaque.len()));
        shape.opaque.push(Opaque {
            opacity: Opacity::Rigid(self.mapping(ctx.view, ctx.mapping, &packs)),
            lanes: mapped_lanes(found),
            item: ctx.item,
        });
        Ok(())
    }

    /// Multi-pack mapping where every pack's items are known: zip positional
    /// and keyed atoms across packs and emit mapped items.
    fn include_map_known(
        &self,
        ctx: &MapInclusion<'_>,
        flattened: &[Shape],
        shape: &mut Shape,
    ) -> Result<(), Issue> {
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
            self.push_mapped_item(ctx, shape, atoms[0].multiplicity, None, items);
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
            self.push_mapped_item(ctx, shape, atoms[0].multiplicity, Some(atoms[0].key), items);
        }
        Ok(())
    }

    /// A mapping's pattern, viewed in `view`'s environment, over `packs` alone,
    /// closed where it can be so the same mapping on both sides of a judgment is
    /// the same term
    pub(in crate::typeck::solver) fn mapping(
        &self,
        view: TypeView,
        mapping: &Mapping,
        packs: &[Term],
    ) -> Term {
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
    pub(in crate::typeck::solver) fn erased_pack(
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
    pub(in crate::typeck::solver) fn mappings(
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
    pub(super) fn mapped(
        &self,
        view: TypeView,
        element: &Element,
    ) -> Result<Option<TypeView>, Issue> {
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
    pub(super) fn mapping_lanes(&self, view: TypeView, mapping: &Mapping) -> Result<Rest, Issue> {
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
    pub(super) fn lanes(&self, bound: Term, depth: usize) -> Result<Rest, Issue> {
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
}

/// Widen a nonempty sequence of opaque lane masks to their common lane set
fn widen_opaque_lanes(lanes: impl Iterator<Item = Rest>) -> Option<Rest> {
    let mut found = None;
    for lane in lanes {
        found = Some(match found {
            Some(seen) if seen != lane => Rest::All,
            _ => lane,
        });
    }
    found
}
