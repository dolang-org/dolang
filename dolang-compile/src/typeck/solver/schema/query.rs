//! Schema query APIs: choosing an upper-bound schema and landing items.

use super::*;

impl Solver<'_> {
    /// Choose a closed shape from schema upper bounds. This is deliberately
    /// limited to required literal items; it does not invent schema
    /// intersections. The shape comes from a bound whose items are all
    /// required, positional or literal-keyed: every solution is below it, so it
    /// has exactly those items, and its values are their meets with what they
    /// land on in the other bounds. Where no solution exists, the candidate is
    /// [`UpperSchema::Refuted`]: when an item lands nowhere, or the candidate
    /// fails a bound and no meet that built it fell back to the dynamic type.
    pub(in crate::typeck::solver) fn upper_schema(
        &self,
        upper: &[TypeId],
    ) -> Result<UpperSchema, Residual> {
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
}
