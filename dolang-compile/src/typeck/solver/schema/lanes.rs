//! Positional and keyed lane alignment and matching.

use bitvec::{bitbox, boxed::BitBox};

use super::*;

/// How many ways of filling the actual side's multiplicities are tried before
/// an alignment is given up
const COMBINATIONS: usize = 4096;

/// Whether each side's keyed lane is open (contains a dynamic opaque)
#[derive(Clone, Copy, Debug)]
pub(super) struct OpenLanes {
    pub(super) actual: bool,
    pub(super) expected: bool,
}

/// Shared context while matching keyed lanes against expected literals and domains
struct KeyedContext<'a> {
    xs: &'a [KeyedAtom],
    x_literal: &'a [bool],
    domains: &'a [&'a KeyedAtom],
    open: OpenLanes,
    obligation: ObligationId,
}

impl Solver<'_> {
    /// Relate the positional lanes, segment by segment between paired opaques
    pub(super) fn positional(
        &self,
        a: &Shape,
        b: &Shape,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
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
    pub(super) fn prefix(
        &self,
        a: &Shape,
        b: &Shape,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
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
    pub(super) fn align(
        &self,
        xs: &[Atom],
        ys: &[Atom],
        obligation: ObligationId,
    ) -> Result<(), Issue> {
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
        let fill = self.relation(obligation).fill();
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
    pub(super) fn keyed(
        &self,
        xs: &[KeyedAtom],
        ys: &[KeyedAtom],
        open: OpenLanes,
        mut overflow: Option<&mut Vec<KeyedAtom>>,
        obligation: ObligationId,
    ) -> Result<(), Issue> {
        let (chains, domains) = self.partition_expected_keys(ys)?;
        let x_literal: Vec<bool> = xs
            .iter()
            .map(|x| self.literal(x.key))
            .collect::<Result<_, _>>()?;
        let mut claimed = vec![false; xs.len()];
        let ctx = KeyedContext {
            xs,
            x_literal: &x_literal,
            domains: &domains,
            open,
            obligation,
        };
        for chain in &chains {
            match chain[..] {
                [y] => self.match_single_literal(&ctx, y, &mut claimed, overflow.as_deref_mut())?,
                _ => self.match_chain(&ctx, chain, overflow.is_some(), &mut claimed)?,
            }
        }
        self.assign_domains(&ctx, &chains, &claimed, overflow)
    }

    /// Partition expected keyed atoms into grouped literal chains and domains,
    /// checking that multi-domain keys are known and no bounded domain sits
    /// beside a literal it admits.
    fn partition_expected_keys<'a>(
        &self,
        ys: &'a [KeyedAtom],
    ) -> Result<(Vec<Vec<&'a KeyedAtom>>, Vec<&'a KeyedAtom>), Issue> {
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
        Ok((chains, domains))
    }

    /// Match actual atoms contributing to a single expected literal key `y`
    fn match_single_literal(
        &self,
        ctx: &KeyedContext<'_>,
        y: &KeyedAtom,
        claimed: &mut [bool],
        mut overflow: Option<&mut Vec<KeyedAtom>>,
    ) -> Result<(), Issue> {
        // The actual side's own literals of the key take its first items,
        // so a domain of that side holds the key only once they're full
        let mut own = Some(0);
        for (i, x) in ctx.xs.iter().enumerate() {
            if ctx.x_literal[i] && self.same(x.key, y.key)? {
                let (_, hi) = range(x.multiplicity);
                own = own.zip(hi).map(|(a, b)| a + b);
            }
        }
        // The actual atoms with items of the key, in order, each with the
        // fewest and most items of the key before it
        let mut contributing = Vec::new();
        let (mut low, mut high) = (0, Some(0));
        for (i, x) in ctx.xs.iter().enumerate() {
            let is_literal = ctx.x_literal[i];
            let contributes = match is_literal {
                true => self.same(x.key, y.key)?,
                false => self.admits(x.key, y.key)?,
            };
            if !contributes {
                continue;
            }
            match (is_literal, own) {
                (true, _) => contributing.push((x, is_literal, Some(low), high)),
                (false, Some(own)) => contributing.push((x, is_literal, Some(low.max(own)), high)),
                // Never, beside a repeated literal
                (false, None) => contributing.push((x, is_literal, None, high)),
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
            !ctx.open.expected && max.is_some_and(|max| high.is_none_or(|high| high > max));
        // More items of the key than the literal admits go to a repeated
        // domain beside it that admits the key
        let mut absorbing = Vec::new();
        if excess && overflow.is_none() {
            for domain in ctx.domains {
                if domain.multiplicity == Multiplicity::Repeated
                    && self.admits(domain.key, y.key)?
                {
                    absorbing.push(*domain);
                }
            }
        }
        // The literal takes the first items of the key, as many as it admits,
        // and the domains take the rest
        for &(x, is_literal, before_low, before_high) in &contributing {
            if before_low.is_some_and(|low| max.is_none_or(|max| low < max)) {
                self.derive(ctx.obligation, x.value, y.value, Step::Item(x.item));
            }
            let (_, hi) = range(x.multiplicity);
            let past = before_high.zip(hi).map(|(a, b)| a + b);
            if max.is_some_and(|max| past.is_none_or(|past| past > max)) {
                for d in &absorbing {
                    self.derive(ctx.obligation, x.value, d.value, Step::Item(x.item));
                }
                // Past the literal, or perhaps so
                if let Some(overflow) = overflow.as_deref_mut()
                    && is_literal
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
        if ctx.open.expected {
            return Ok(());
        }
        if low < min && !ctx.open.actual {
            return Err(Issue::Contradiction(Contradiction::Missing(y.item)));
        }
        if excess && absorbing.is_empty() && overflow.is_none() {
            let (last, _, _, _) = contributing.last().unwrap();
            return Err(Issue::Contradiction(Contradiction::Excess(last.item)));
        }
        Ok(())
    }

    /// Relate the items of a key that several expected literals share. They fill
    /// the literals in order, as positional items do, and then a repeated domain
    /// beside them that admits the key.
    fn match_chain(
        &self,
        ctx: &KeyedContext<'_>,
        chain: &[&KeyedAtom],
        overflowing: bool,
        claimed: &mut [bool],
    ) -> Result<(), Issue> {
        // The dynamic schema's items of the key could come before any shown
        if ctx.open.actual {
            return Err(Residual::Alignment.into());
        }
        let key = chain[0].key;
        let mut atoms = Vec::new();
        for (i, x) in ctx.xs.iter().enumerate() {
            let multiplicity = match ctx.x_literal[i] {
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
            if ctx.open.expected {
                slots.push(Atom {
                    multiplicity: Multiplicity::Repeated,
                    ty: self.closed(self.db.top()),
                    item,
                });
            } else if !overflowing {
                let mut absorbing = Vec::new();
                for domain in ctx.domains {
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
        self.align(&atoms, &slots, ctx.obligation)
    }

    /// Assign unclaimed actual keyed items to expected domains (or overflow)
    /// and check domain min/max multiplicities.
    fn assign_domains(
        &self,
        ctx: &KeyedContext<'_>,
        chains: &[Vec<&KeyedAtom>],
        claimed: &[bool],
        mut overflow: Option<&mut Vec<KeyedAtom>>,
    ) -> Result<(), Issue> {
        // The actual domains that may hold a key an expected literal takes, so
        // that no expected domain is sure of their items
        let mut overlaps = vec![false; ctx.xs.len()];
        let bounded = ctx
            .domains
            .iter()
            .any(|d| d.multiplicity != Multiplicity::Repeated);
        for (i, x) in ctx.xs.iter().enumerate() {
            if !bounded || ctx.x_literal[i] {
                continue;
            }
            for chain in chains {
                if self.admits(x.key, chain[0].key)? {
                    overlaps[i] = true;
                    break;
                }
            }
        }
        // The fewest and most items each domain owns, and the first actual
        // item that may take it past its count
        let mut counts = vec![(0, Some(0)); ctx.domains.len()];
        let mut excess = vec![None; ctx.domains.len()];
        for (i, x) in ctx.xs.iter().enumerate() {
            if claimed[i] {
                continue;
            }
            if let Some(overflow) = overflow.as_deref_mut() {
                overflow.push(*x);
                continue;
            }
            let (reached, sole) = match ctx.domains[..] {
                [] if ctx.open.expected => continue,
                [] if ctx.x_literal[i] || self.nominal_head(x.key)? => {
                    return Err(Issue::Contradiction(Contradiction::Excess(x.item)));
                }
                [] => {
                    return Err(
                        Residual::Unsupported("a key no domain of a closed schema owns").into(),
                    );
                }
                [domain] => {
                    self.derive(ctx.obligation, x.key, domain.key, Step::Key(x.item));
                    self.derive(ctx.obligation, x.value, domain.value, Step::Item(x.item));
                    (vec![0], Some(0))
                }
                [_, _, ..] => self.owners(x, ctx.domains, ctx.open.expected, ctx.obligation)?,
            };
            let (lo, hi) = range(x.multiplicity);
            for d in reached {
                let (low, high) = &mut counts[d];
                if sole == Some(d) && !overlaps[i] {
                    *low += lo;
                }
                *high = high.zip(hi).map(|(a, b)| a + b);
                let (_, max) = range(ctx.domains[d].multiplicity);
                if excess[d].is_none() && max.is_some_and(|max| high.is_none_or(|high| high > max))
                {
                    excess[d] = Some(x.item);
                }
            }
        }
        if ctx.open.expected {
            return Ok(());
        }
        for (d, domain) in ctx.domains.iter().enumerate() {
            if let Some(item) = excess[d] {
                return Err(Issue::Contradiction(Contradiction::Excess(item)));
            }
            let (min, _) = range(domain.multiplicity);
            if counts[d].0 < min && !ctx.open.actual {
                return Err(Issue::Contradiction(Contradiction::Missing(domain.item)));
            }
        }
        Ok(())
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
    pub(in crate::typeck::solver) fn owning(
        &self,
        key: TypeId,
        keys: &[TypeId],
    ) -> Result<Vec<(usize, bool)>, Issue> {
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
    pub(super) fn literal(&self, key: Term) -> Result<bool, Issue> {
        Ok(self.literal_type(key)?.is_some())
    }

    /// A key's literal type, if it's a literal
    pub(in crate::typeck::solver) fn literal_type(
        &self,
        key: Term,
    ) -> Result<Option<TypeId>, Issue> {
        Ok(match self.head(key)? {
            Head::Structural(view) if matches!(self.db.ty(view.ty), Type::Literal(_)) => {
                Some(view.ty)
            }
            _ => None,
        })
    }

    pub(super) fn nominal_head(&self, term: Term) -> Result<bool, Issue> {
        Ok(matches!(self.head(term)?, Head::Nominal(_) | Head::Meta(_)))
    }

    /// Whether a key domain admits a literal key, decided without adding bounds
    pub(in crate::typeck::solver) fn admits(
        &self,
        domain: Term,
        literal: Term,
    ) -> Result<bool, Issue> {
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
