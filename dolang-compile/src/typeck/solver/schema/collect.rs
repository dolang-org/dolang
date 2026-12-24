//! Collecting schema items into expected variables/rests and inverting mappings.

use super::*;

impl Solver<'_> {
    /// Relate schemas where the expected side has variables, mappings over
    /// packs being inferred, or rests without a counterpart: one in any lanes,
    /// or one positional and one keyed. A positional one must end its lane,
    /// after required or optional items, and a keyed one takes the keyed items
    /// that the expected side doesn't name. What a variable takes becomes its
    /// lower bound, decides a mapping's packs, or is the values a rest holds.
    pub(super) fn collect(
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
                OpenLanes {
                    actual: unknown(a, Opaque::keyed),
                    expected: false,
                },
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
                OpenLanes {
                    actual: unknown(a, Opaque::keyed),
                    expected: false,
                },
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
    pub(super) fn remainder(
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
                OpenLanes {
                    actual: unknown(a, Opaque::keyed),
                    expected: unknown(b, Opaque::keyed),
                },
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
        self.keyed(
            &unnamed,
            &domains,
            OpenLanes {
                actual: false,
                expected: false,
            },
            None,
            obligation,
        )?;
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
}
