//! Canonicalization, projections, keyed promotion, mapping reduction, and `Repeat`.

use dolang_util::sort::SortDyn;

use super::{
    Argument, BoundRef, Database, DeclId, DeclKind, Element, FieldAccess, Intrinsic, Kind, Literal,
    Mapping, Multiplicity, Projected, Promoted, Promotion, REPEAT_LIMIT, Restriction, SchemaItem,
    Type, TypeId, UnionMember,
};

impl Database {
    /// A type's canonical outer form, which interning gives it: a quantifier
    /// without binders is its body, and an application of the `Union`, `Keys`,
    /// `Values` or `Entries` intrinsic is a union of its projection, and one of
    /// `Deletable` or `Clearable` a restricted schema, which leaves the dynamic
    /// schema as it is. One of `Fields` or `MutFields` is a member schema, which
    /// is the dynamic schema for the dynamic type. One of `Repeat` is a
    /// repeated schema, reduced once its count is exact (see
    /// [`Self::reduce_repeat`]). A union is
    /// flattened, with its members sorted and deduplicated, and each projection of
    /// a schema among them is evaluated as far as the schema is known (see
    /// [`Self::project`]), a projection of `{...S}` being one of `S`. A union
    /// with `Top` is `Top`, and one with a single member is it. A mapping whose
    /// packs are known is reduced, and the identity over one pack is the pack
    /// (see [`Self::reduce_map`]). A schema's key that is a fresh literal is its
    /// regular twin, since a key never decays. Children are
    /// assumed canonical already.
    pub(crate) fn normalize(&self, ty: Type) -> Type {
        let fresh = |key: TypeId| matches!(self.ty(key), Type::Fresh(_));
        let ty = match ty {
            Type::Schema(items)
                if items.iter().any(|item| match item.element {
                    Element::Keyed { key, .. } => fresh(key),
                    Element::Map(ref mapping) => mapping.key.is_some_and(fresh),
                    _ => false,
                }) =>
            {
                let items = items.iter().map(|item| SchemaItem {
                    multiplicity: item.multiplicity,
                    element: match item.element {
                        Element::Keyed { key, value } => Element::Keyed {
                            key: self.regular(key),
                            value,
                        },
                        Element::Map(ref mapping) => Element::Map(Mapping {
                            packs: mapping.packs.clone(),
                            key: mapping.key.map(|key| self.regular(key)),
                            value: mapping.value,
                        }),
                        ref element => element.clone(),
                    },
                });
                Type::Schema(items.collect())
            }
            ty => ty,
        };
        match ty {
            Type::Quantified { binders, body } if binders.is_empty() => self.ty(body).clone(),
            // A mapping whose packs are known is the schema it stands for. Alone,
            // the schema is it; among other items, the item includes it.
            Type::Schema(items)
                if items
                    .iter()
                    .any(|item| matches!(item.element, Element::Map(_))) =>
            {
                if let [
                    SchemaItem {
                        element: Element::Map(mapping),
                        ..
                    },
                ] = &items[..]
                {
                    return match self.reduce_map(mapping) {
                        Some(reduced) => reduced,
                        None => Type::Schema(items),
                    };
                }
                let items = items.iter().map(|item| match &item.element {
                    Element::Map(mapping) => match self.reduce_map(mapping) {
                        Some(reduced) => SchemaItem {
                            multiplicity: item.multiplicity,
                            element: Element::Include(self.intern(reduced)),
                        },
                        None => item.clone(),
                    },
                    _ => item.clone(),
                });
                Type::Schema(items.collect())
            }
            Type::Apply { base, args, kind } => {
                if let Some((meta, class, args)) = self.written_metatype(base, &args) {
                    let base = self.intern(match meta {
                        true => Type::Meta(class),
                        false => Type::Impl(class),
                    });
                    return match args.is_empty() {
                        true => self.ty(base).clone(),
                        false => Type::Apply {
                            base,
                            args: args.to_vec().into(),
                            kind,
                        },
                    };
                }
                if let Some(restricted) = self.restriction(base, &args) {
                    return self.normalize(restricted);
                }
                if let Some(fields) = self.fields(base, &args) {
                    return self.normalize(fields);
                }
                if let Some(repeat) = self.repeat(base, &args) {
                    return self.normalize(repeat);
                }
                match self.projection(base, &args) {
                    Some(members) => self.normalize(Type::Union(members.into())),
                    None => Type::Apply { base, args, kind },
                }
            }
            // Removing items of the dynamic schema leaves it
            Type::Restricted { schema, .. } if matches!(self.ty(schema), Type::Unknown(_)) => {
                self.ty(schema).clone()
            }
            Type::Repeat { item, count } => match self.reduce_repeat(item, count) {
                Some(reduced) => reduced,
                None => Type::Repeat { item, count },
            },
            // The dynamic type's members are the dynamic schema
            Type::Fields { target, .. } if matches!(self.ty(target), Type::Unknown(_)) => {
                Type::Unknown(Kind::Schema)
            }
            Type::Union(members) => {
                let mut normalized = Vec::new();
                let mut pending: Vec<UnionMember> = members.iter().rev().copied().collect();
                while let Some(member) = pending.pop() {
                    match member {
                        UnionMember::Type(id) => match self.ty(id) {
                            Type::Top => return Type::Top,
                            Type::Union(nested) => normalized.extend_from_slice(nested),
                            _ => normalized.push(member),
                        },
                        _ => {
                            // A projection of `{...S}` is the same projection of `S`
                            if let Type::Schema(items) = self.ty(member.id())
                                && let [
                                    SchemaItem {
                                        multiplicity: Multiplicity::Required,
                                        element: Element::Include(inner),
                                    },
                                ] = items[..]
                            {
                                pending.push(member.with(inner));
                                continue;
                            }
                            match self.project(member) {
                                Projected::Reduced(members) => {
                                    pending.extend(members.into_iter().rev())
                                }
                                Projected::Pending | Projected::Conflict => normalized.push(member),
                            }
                        }
                    }
                }
                normalized.sort_unstable_dyn();
                normalized.dedup();
                // A fresh literal is its regular twin's, which is kept
                let regular: Vec<TypeId> = normalized
                    .iter()
                    .filter_map(|member| match *member {
                        UnionMember::Type(id) if matches!(self.ty(id), Type::Literal(_)) => {
                            Some(id)
                        }
                        _ => None,
                    })
                    .collect();
                if !regular.is_empty() {
                    normalized.retain(|member| match *member {
                        UnionMember::Type(id) if matches!(self.ty(id), Type::Fresh(_)) => {
                            !regular.contains(&self.regular(id))
                        }
                        _ => true,
                    });
                }
                match normalized.as_slice() {
                    [UnionMember::Type(id)] => self.ty(*id).clone(),
                    _ => Type::Union(normalized.into()),
                }
            }
            ty => ty,
        }
    }

    /// What a written `Meta[C[A]]` or `Impl[C[A]]` stands for, when its argument
    /// is a populated class's application: whether it's `Meta`, the class, and
    /// its arguments. Anything else, such as a binder, stays as written.
    pub(super) fn written_metatype(
        &self,
        base: TypeId,
        args: &[Argument],
    ) -> Option<(bool, DeclId, &[Argument])> {
        let meta = match Some(base) {
            ty if ty == self.intrinsic(Intrinsic::Meta) => true,
            ty if ty == self.intrinsic(Intrinsic::Impl) => false,
            _ => return None,
        };
        let [Argument::Positional(instance)] = *args else {
            return None;
        };
        let (class, args) = self.decl_head(instance)?;
        let declaration = self.try_declaration(class)?;
        let generic = matches!(self.ty(declaration.ty), Type::Quantified { .. });
        (declaration.source.kind == DeclKind::Class && generic != args.is_empty())
            .then_some((meta, class, args))
    }

    /// The restricted schema an application of `Deletable` or `Clearable` stands
    /// for
    fn restriction(&self, base: TypeId, args: &[Argument]) -> Option<Type> {
        let (schema, restriction) = if self.intrinsic(Intrinsic::Deletable) == Some(base) {
            let [Argument::Positional(schema), Argument::Positional(key)] = *args else {
                return None;
            };
            (schema, Restriction::Deletable(key))
        } else if self.intrinsic(Intrinsic::Clearable) == Some(base) {
            let [Argument::Positional(schema)] = *args else {
                return None;
            };
            (schema, Restriction::Clearable)
        } else {
            return None;
        };
        Some(Type::Restricted {
            schema,
            restriction,
        })
    }

    /// The member schema an application of `Fields` or `MutFields` stands for
    fn fields(&self, base: TypeId, args: &[Argument]) -> Option<Type> {
        let access = if self.intrinsic(Intrinsic::Fields) == Some(base) {
            FieldAccess::Read
        } else if self.intrinsic(Intrinsic::MutFields) == Some(base) {
            FieldAccess::Write
        } else {
            return None;
        };
        let [Argument::Positional(target)] = *args else {
            return None;
        };
        Some(Type::Fields { target, access })
    }

    /// The repeated schema an application of `Repeat` stands for
    fn repeat(&self, base: TypeId, args: &[Argument]) -> Option<Type> {
        if self.intrinsic(Intrinsic::Repeat) != Some(base) {
            return None;
        }
        let [Argument::Positional(item), Argument::Positional(count)] = *args else {
            return None;
        };
        Some(Type::Repeat { item, count })
    }

    /// The schema `Repeat[item, count]` stands for, if its count is exact: a
    /// constant up to [`REPEAT_LIMIT`] gives that many required positions of
    /// `item`, and the dynamic count the dynamic schema. Any other count stays,
    /// as `Int`, a union of counts, or a variable may stand for several, and
    /// only where the schema is used covariantly may the solver take it as any
    /// count, `{*item}` (see `Solver::exposed_schema`).
    fn reduce_repeat(&self, item: TypeId, count: TypeId) -> Option<Type> {
        if let Type::Unknown(_) = self.ty(count) {
            return Some(Type::Unknown(Kind::Schema));
        }
        let &Literal::Int(n) = self.literal(count)? else {
            return None;
        };
        let n = usize::try_from(n).ok().filter(|&n| n <= REPEAT_LIMIT)?;
        let position = SchemaItem {
            multiplicity: Multiplicity::Required,
            element: Element::Positional(item),
        };
        Some(Type::Schema(vec![position; n].into()))
    }

    /// The union members an application of a projecting intrinsic stands for, one
    /// for each schema argument
    fn projection(&self, base: TypeId, args: &[Argument]) -> Option<Vec<UnionMember>> {
        for (intrinsic, member) in [
            (
                Intrinsic::IndexItem,
                UnionMember::IndexItem as fn(TypeId, TypeId) -> UnionMember,
            ),
            (Intrinsic::AssignItem, UnionMember::AssignItem),
            (Intrinsic::InsertItem, UnionMember::InsertItem),
        ] {
            if self.intrinsic(intrinsic) == Some(base) {
                return match *args {
                    [Argument::Positional(schema), Argument::Positional(key)] => {
                        Some(vec![member(schema, key)])
                    }
                    _ => None,
                };
            }
        }
        let member = [
            (
                Intrinsic::Union,
                UnionMember::Expand as fn(TypeId) -> UnionMember,
            ),
            (Intrinsic::Keys, UnionMember::Keys),
            (Intrinsic::IndexKeys, UnionMember::IndexKeys),
            (Intrinsic::Values, UnionMember::Values),
            (Intrinsic::Entries, UnionMember::Entries),
            (Intrinsic::PushItem, UnionMember::PushItem),
        ]
        .into_iter()
        .find(|&(intrinsic, _)| self.intrinsic(intrinsic) == Some(base))?
        .1;
        args.iter()
            .map(|arg| match *arg {
                Argument::Positional(schema) | Argument::Expand(schema) => Some(member(schema)),
                Argument::Keyword(..) => None,
            })
            .collect()
    }

    /// What a projection member of a union stands for, as far as its schema is
    /// known, or `None` to keep it. `Union[...S]` expands only a schema of
    /// positional items into their types, and projects an included schema the same
    /// way in turn, so a known item is reduced beside a pack. `Values` folds each
    /// item's value, ignoring its multiplicity, and projects an included schema
    /// the same way in turn. `Keys` and `Entries` fold the schema's keyed view
    /// (see [`Self::promoted`]): `Keys` takes each key, a fixed position's
    /// being its index, or `Int` for all positions if one varies; `IndexKeys` takes each
    /// keyed item's key, and `Int` for any positions, since an `Int` selects
    /// them all; `Entries` takes each `Tuple[key, value]`. A schema not yet
    /// known keeps the projection, and the dynamic schema projects to the
    /// dynamic type. `Entries` stays whole without a designated `Tuple`,
    /// `IndexKeys` of a schema with positions without a designated `Int`, and
    /// `Keys` and `Entries` with a varying position without one.
    pub(crate) fn project(&self, member: UnionMember) -> Projected {
        let Some(schema) = member.projected() else {
            return Projected::Pending;
        };
        // A mapping not yet reduced keeps the projection, and a mapping among
        // other items projects as the schema of it alone
        if self.mapping(schema).is_some() {
            return Projected::Pending;
        }
        let included = |element: &Element| match *element {
            Element::Include(inner) => Some(inner),
            Element::Map(ref mapping) => Some(self.mapped(mapping.clone())),
            _ => None,
        };
        if let UnionMember::Expand(_) = member {
            let Type::Schema(items) = self.ty(schema) else {
                return Projected::Pending;
            };
            return items
                .iter()
                .map(|item| match item.element {
                    Element::Positional(ty) => Some(UnionMember::Type(ty)),
                    Element::Include(_) | Element::Map(_) => {
                        included(&item.element).map(|inner| member.with(inner))
                    }
                    Element::Keyed { .. } => None,
                })
                .collect::<Option<_>>()
                .map_or(Projected::Pending, Projected::Reduced);
        }
        let items = match self.ty(schema) {
            Type::Unknown(_) => {
                return Projected::Reduced(vec![UnionMember::Type(self.fixed.unknown)]);
            }
            // Selecting by a key, or meeting values, takes the solver
            _ if member.solved() => return Projected::Pending,
            Type::Schema(items) => items,
            _ => return Projected::Pending,
        };
        if let UnionMember::Values(_) = member {
            let members = items
                .iter()
                .map(|item| match item.element {
                    Element::Include(_) | Element::Map(_) => {
                        member.with(included(&item.element).expect("an inclusion"))
                    }
                    Element::Positional(ty) | Element::Keyed { value: ty, .. } => {
                        UnionMember::Type(ty)
                    }
                })
                .collect();
            return Projected::Reduced(members);
        }
        let promoted = match self.promoted(schema) {
            Promotion::Promoted(promoted) => promoted,
            Promotion::Pending => return Projected::Pending,
            Promotion::Conflict => return Projected::Conflict,
        };
        let int = self.intrinsic(Intrinsic::Int);
        let index = |i: usize| self.intern(Type::Literal(Literal::Int(i as i128)));
        let mut members = Vec::new();
        match member {
            UnionMember::Keys(_) => {
                // A varying position's `Int` covers the fixed ones' indexes
                match (promoted.varying.is_empty(), int) {
                    (true, _) => members
                        .extend((0..promoted.fixed.len()).map(|i| UnionMember::Type(index(i)))),
                    (false, Some(int)) => members.push(UnionMember::Type(int)),
                    (false, None) => return Projected::Pending,
                }
                members.extend(
                    promoted
                        .keyed
                        .iter()
                        .map(|&(_, key, _)| UnionMember::Type(key)),
                );
            }
            UnionMember::IndexKeys(_) => {
                // An `Int` selects every position, as an index does
                if !promoted.fixed.is_empty() || !promoted.varying.is_empty() {
                    let Some(int) = int else {
                        return Projected::Pending;
                    };
                    members.push(UnionMember::Type(int));
                }
                members.extend(
                    promoted
                        .keyed
                        .iter()
                        .map(|&(_, key, _)| UnionMember::Type(key)),
                );
            }
            _ => {
                let mut pairs: Vec<(TypeId, TypeId)> = promoted
                    .fixed
                    .iter()
                    .enumerate()
                    .map(|(i, &value)| (index(i), value))
                    .collect();
                if !promoted.varying.is_empty() {
                    let Some(int) = int else {
                        return Projected::Pending;
                    };
                    pairs.extend(promoted.varying.iter().map(|&value| (int, value)));
                }
                pairs.extend(promoted.keyed.iter().map(|&(_, key, value)| (key, value)));
                for (key, value) in pairs {
                    let Some(entry) = self.entry(key, value) else {
                        return Projected::Pending;
                    };
                    members.push(UnionMember::Type(entry));
                }
            }
        }
        members.extend(promoted.opaque.iter().map(|&inner| member.with(inner)));
        Projected::Reduced(members)
    }

    /// A schema's keyed view, which a collection indexes: each position is keyed
    /// by its index, through inclusions. The positions before the first that may
    /// be missing or repeated have fixed indexes; the rest vary, as do those
    /// after an included schema not yet known. Such a schema stays opaque, unless
    /// it's alongside positions or a key that may be an index, since the view
    /// depends on its positions: then the view is pending.
    ///
    /// A key that may be the index of a position conflicts with it: an `Int`
    /// literal that a position may have, counting a negative one from the end,
    /// or a domain of `Int` alongside positions. So does a union with such a
    /// member. Whether any other domain holds an index takes subtyping, which
    /// the solver decides when it selects items.
    pub(crate) fn promoted(&self, schema: TypeId) -> Promotion {
        let mut promoted = Promoted::default();
        let mut varies = false;
        let mut pending = false;
        if !self.promote_into(
            schema,
            Multiplicity::Required,
            &mut promoted,
            &mut varies,
            &mut pending,
        ) {
            return Promotion::Pending;
        }
        let positions = !promoted.fixed.is_empty() || !promoted.varying.is_empty();
        let collides = |key| self.collides(key, promoted.fixed.len(), !promoted.varying.is_empty());
        if promoted.keyed.iter().any(|&(_, key, _)| collides(key)) {
            return Promotion::Conflict;
        }
        if pending
            && (positions
                || promoted
                    .keyed
                    .iter()
                    .any(|&(_, key, _)| self.collides(key, 0, true)))
        {
            return Promotion::Pending;
        }
        Promotion::Promoted(promoted)
    }

    /// Add a schema's items to its keyed view, as items of an item of
    /// `multiplicity`. Returns whether it's a schema.
    fn promote_into(
        &self,
        schema: TypeId,
        multiplicity: Multiplicity,
        promoted: &mut Promoted,
        varies: &mut bool,
        pending: &mut bool,
    ) -> bool {
        let Type::Schema(items) = self.ty(schema) else {
            return false;
        };
        for item in items.iter() {
            let multiplicity = multiplicity.compose(item.multiplicity);
            match item.element {
                Element::Positional(value) => {
                    *varies |= multiplicity != Multiplicity::Required;
                    match *varies {
                        true => {
                            promoted.varying.push(value);
                            promoted.varying_multiplicity.push(multiplicity);
                        }
                        false => promoted.fixed.push(value),
                    }
                }
                Element::Keyed { key, value } => promoted.keyed.push((multiplicity, key, value)),
                Element::Include(inner) => {
                    if !self.promote_into(inner, multiplicity, promoted, varies, pending) {
                        *pending |= !matches!(self.ty(inner), Type::Unknown(_));
                        *varies = true;
                        promoted.opaque.push(inner);
                    }
                }
                // A mapping not yet reduced is opaque
                Element::Map(ref mapping) => {
                    *pending = true;
                    *varies = true;
                    promoted.opaque.push(self.mapped(mapping.clone()));
                }
            }
        }
        true
    }

    /// Whether a key may be the index of a position, given how many positions
    /// have fixed indexes and whether more follow
    fn collides(&self, key: TypeId, fixed: usize, varying: bool) -> bool {
        match self.ty(key) {
            // A negative index counts from the end
            Type::Literal(Literal::Int(i)) | Type::Fresh(Literal::Int(i)) => {
                let fixed = i128::try_from(fixed).unwrap_or(i128::MAX);
                varying || (0..fixed).contains(i) || (-fixed..0).contains(i)
            }
            Type::Union(members) => members.iter().any(|member| match *member {
                UnionMember::Type(ty) => self.collides(ty, fixed, varying),
                _ => false,
            }),
            _ => (fixed > 0 || varying) && Some(key) == self.intrinsic(Intrinsic::Int),
        }
    }

    /// `Tuple[key, value]`, if `Tuple` is designated
    fn entry(&self, key: TypeId, value: TypeId) -> Option<TypeId> {
        let tuple = self.intrinsic(Intrinsic::Tuple)?;
        let item = |ty| SchemaItem {
            multiplicity: Multiplicity::Required,
            element: Element::Positional(ty),
        };
        let items = self.intern(Type::Schema(vec![item(key), item(value)].into()));
        Some(self.intern(Type::Apply {
            base: tuple,
            args: vec![Argument::Positional(items)].into(),
            kind: Kind::Type,
        }))
    }

    /// The schema a mapping stands for, if its packs are known well enough: the
    /// pattern for each item of its packs, with the item's multiplicity and, unless
    /// the pattern has a key, the item's key. The dynamic pack maps to the dynamic
    /// schema. A pack's included schema not yet known stays a mapping over it, but
    /// only a single pack may have one, since several packs' items correspond only
    /// once each is known. Several packs must agree, item by item, on multiplicity
    /// and on whether, and by which key, the item is keyed; otherwise the mapping
    /// stays.
    fn reduce_map(&self, mapping: &Mapping) -> Option<Type> {
        let Mapping { packs, key, value } = mapping;
        if let [pack] = **packs {
            // The identity over one pack is the pack, as `@...Ts` is `@Ts`
            if key.is_none()
                && let Type::Bound { reference, .. } = *self.ty(*value)
                && reference == BoundRef::new(0, 0)
            {
                return Some(self.ty(pack).clone());
            }
            if let Type::Unknown(_) = self.ty(pack) {
                return Some(Type::Unknown(Kind::Schema));
            }
        }
        let mut spliced = Vec::with_capacity(packs.len());
        for &pack in packs.iter() {
            let mut items = Vec::new();
            if !self.splice(pack, Multiplicity::Required, &mut items) {
                return None;
            }
            spliced.push(items);
        }
        // The pattern's item over the packs' items' types, keyed by its own key
        // where it has one, and otherwise by theirs
        let mapped = |multiplicity, source: Option<TypeId>, types: &[TypeId]| {
            let ty = self.instantiate(*value, types);
            let element = match (key, source) {
                (Some(key), _) => Element::Keyed {
                    key: self.instantiate(*key, types),
                    value: ty,
                },
                (None, Some(key)) => Element::Keyed { key, value: ty },
                (None, None) => Element::Positional(ty),
            };
            SchemaItem {
                multiplicity,
                element,
            }
        };
        if let [items] = &spliced[..] {
            // Over just a mapping not yet known, it's already as reduced as it gets
            if let [only] = &items[..]
                && matches!(only.element, Element::Map(_))
            {
                return None;
            }
            let items = items.iter().map(|spliced| match spliced.element {
                Element::Positional(ty) => mapped(spliced.multiplicity, None, &[ty]),
                Element::Keyed { key, value } => mapped(spliced.multiplicity, Some(key), &[value]),
                // Mapping an inclusion not yet known maps over it
                Element::Include(_) | Element::Map(_) => {
                    let inner = match spliced.element {
                        Element::Include(inner) => inner,
                        _ => self.intern(Type::Schema(vec![spliced.clone()].into())),
                    };
                    let inner = Mapping {
                        packs: vec![inner].into(),
                        ..mapping.clone()
                    };
                    let element = match self.reduce_map(&inner) {
                        Some(reduced) => Element::Include(self.intern(reduced)),
                        None => Element::Map(inner),
                    };
                    SchemaItem {
                        multiplicity: spliced.multiplicity,
                        element,
                    }
                }
            });
            return Some(Type::Schema(items.collect()));
        }
        let (first, rest) = spliced.split_first()?;
        if rest.iter().any(|items| items.len() != first.len()) {
            return None;
        }
        let mut items = Vec::with_capacity(first.len());
        for (index, lead) in first.iter().enumerate() {
            let mut types = Vec::with_capacity(spliced.len());
            for items in &spliced {
                let other = &items[index];
                if other.multiplicity != lead.multiplicity {
                    return None;
                }
                match (&lead.element, &other.element) {
                    (Element::Positional(_), &Element::Positional(ty)) => types.push(ty),
                    (Element::Keyed { key, .. }, &Element::Keyed { key: other, value })
                        if *key == other =>
                    {
                        types.push(value)
                    }
                    _ => return None,
                }
            }
            let source = match lead.element {
                Element::Keyed { key, .. } => Some(key),
                _ => None,
            };
            items.push(mapped(lead.multiplicity, source, &types));
        }
        Some(Type::Schema(items.into()))
    }

    /// The mapping a schema is, if it's just one: `{...P}` for a mapped
    /// inclusion `...P`. The solver relates a mapping as this schema.
    pub(crate) fn mapping(&self, schema: TypeId) -> Option<&Mapping> {
        match self.ty(schema) {
            Type::Schema(items) => match &items[..] {
                [
                    SchemaItem {
                        element: Element::Map(mapping),
                        ..
                    },
                ] => Some(mapping),
                _ => None,
            },
            _ => None,
        }
    }

    /// The schema of just a mapped inclusion, `{...P}`
    pub(crate) fn mapped(&self, mapping: Mapping) -> TypeId {
        self.intern(Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Map(mapping),
            }]
            .into(),
        ))
    }

    /// Add a schema's items to `items` as items of an item of `multiplicity`,
    /// splicing the schemas it includes that are known. Returns whether it's a
    /// schema.
    fn splice(
        &self,
        schema: TypeId,
        multiplicity: Multiplicity,
        items: &mut Vec<SchemaItem>,
    ) -> bool {
        let Type::Schema(spliced) = self.ty(schema) else {
            return false;
        };
        for item in spliced.iter() {
            let multiplicity = multiplicity.compose(item.multiplicity);
            match item.element {
                Element::Include(inner) if self.splice(inner, multiplicity, items) => {}
                ref element => items.push(SchemaItem {
                    multiplicity,
                    element: element.clone(),
                }),
            }
        }
        true
    }
}
