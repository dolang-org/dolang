//! Argument and comprehension-item gathering, grouping, and `Rule::arguments`.

use std::mem;

use super::{
    super::{Eval, Flow, problem::Misfit},
    Rule, actual,
    call::{Lambda, Params, Prepared},
};
use crate::{
    diag::Span,
    typeck::{
        cfg::{Expr, ExprKind, Item},
        elab::Designated,
        solver::{CallArgument, OriginKind, Provenance, Term},
        types::{
            Database, DeclId, Element, Kind, Literal, Multiplicity, Rest, SymbolId, Type, TypeId,
        },
    },
};
impl<'s, 'a, 'p> Rule<'s, 'a, 'p> {
    /// A call's arguments, or a collection's items, as often as each is passed,
    /// with the span each is diagnosed at: its own or its group's
    pub(super) fn arguments(
        &mut self,
        values: &'p Values,
        spread: Option<DeclId>,
    ) -> (Vec<(Multiplicity, CallArgument)>, Vec<Span>) {
        let rule = self;
        // A spread's schema is the least its value spreads as, solved before the
        // rest, which can't show that an unsolved schema supplies what's expected
        let spreads: Vec<Term> = values
            .values
            .iter()
            .filter_map(|placed| match placed.value {
                Value::Spread(ty, span) => {
                    let schema = rule.solver.infer_kind(Kind::Schema, Rest::All);
                    spread_into(rule, spread, ty, schema, span);
                    Some(schema)
                }
                _ => None,
            })
            .collect();
        if !spreads.is_empty() {
            rule.solver.quiesce();
        }
        let mut solved = Vec::new();
        for schema in spreads {
            if let Term::Infer(id) = schema {
                let _ = rule.solver.default(id);
            }
            let reified = rule.solver.reify(schema).ok();
            solved.push((reified.map_or(schema, |ty| rule.closed(ty)), reified));
        }
        let mut spreads = solved.into_iter();
        let unknown_schema = rule.db.unknown_of(Kind::Schema);
        let mut groups: Vec<Option<Joined>> = values.groups.iter().map(|_| None).collect();
        // Each argument, or a group whose arguments go where its first item is
        let mut entries = Vec::new();
        let symbol = |key| rule.db.intern(Type::Literal(Literal::Sym(key)));
        for placed in &values.values {
            let multiplicity = placed.multiplicity;
            // A spread gives its schema's items, unless it's passed once, so
            // that none is an inclusion the solver can't repeat or leave out
            let mut flat = Vec::new();
            if let Value::Spread(_, span) = placed.value {
                let (term, schema) = spreads.next().expect("a schema for each spread");
                if multiplicity == Multiplicity::Required {
                    let argument = CallArgument::Spread(term);
                    entries.push(Entry::Argument(multiplicity, argument, span));
                    continue;
                }
                let schema = schema.unwrap_or(unknown_schema);
                atoms(rule.db, schema, multiplicity, &mut flat);
            }
            if let Some(group) = placed.group {
                let joined = group_entry(&mut groups, &mut entries, group);
                match placed.value {
                    Value::Pos(ty, _) => joined.positional.add(rule, Part::Closed(ty)),
                    Value::Key(key, ty, _) => joined.keyed(rule, symbol(key), Part::Closed(ty)),
                    Value::Pair(key, ty, _) => {
                        joined.keyed(rule, rule.db.regular(key), Part::Closed(ty))
                    }
                    Value::Lambda(at, ref lambda, span) => {
                        let term = Part::Term(rule.lambda(lambda, span));
                        match at {
                            ItemAt::Positional => joined.positional.add(rule, term),
                            ItemAt::Keyword(key) => joined.keyed(rule, symbol(key), term),
                            ItemAt::Pair(key, _) => joined.keyed(rule, rule.db.regular(key), term),
                        }
                    }
                    Value::Held(at, index, _) => {
                        let term = Part::Term(rule.hold(&values.held[index], true));
                        match at {
                            ItemAt::Positional => joined.positional.add(rule, term),
                            ItemAt::Keyword(key) => joined.keyed(rule, symbol(key), term),
                            ItemAt::Pair(key, _) => joined.keyed(rule, rule.db.regular(key), term),
                        }
                    }
                    Value::Spread(..) => {
                        for (_, atom) in flat {
                            joined.atom(rule, atom);
                        }
                    }
                    Value::Alike(ref alternatives, _) => {
                        for alternative in alternatives {
                            let term = rule.positional(values, alternative, true);
                            joined.positional.add(rule, Part::Term(term));
                        }
                    }
                }
                continue;
            }
            let arguments = match placed.value {
                Value::Pos(ty, span) => {
                    vec![(
                        multiplicity,
                        CallArgument::Positional(rule.closed(ty)),
                        span,
                    )]
                }
                Value::Key(key, ty, span) => {
                    vec![(
                        multiplicity,
                        CallArgument::Keyword(key, rule.closed(ty)),
                        span,
                    )]
                }
                // A key passed is exact, as a keyword's is
                Value::Pair(key, ty, span) => {
                    let key = rule.closed(rule.db.regular(key));
                    let argument = CallArgument::Pair(key, rule.closed(ty));
                    vec![(multiplicity, argument, span)]
                }
                Value::Lambda(at, ref lambda, span) => {
                    let term = rule.lambda(lambda, span);
                    let argument = match at {
                        ItemAt::Positional => CallArgument::Positional(term),
                        ItemAt::Keyword(key) => CallArgument::Keyword(key, term),
                        ItemAt::Pair(key, _) => {
                            CallArgument::Pair(rule.closed(rule.db.regular(key)), term)
                        }
                    };
                    vec![(multiplicity, argument, span)]
                }
                Value::Held(at, index, span) => {
                    let term = rule.hold(&values.held[index], false);
                    let argument = match at {
                        ItemAt::Positional => CallArgument::Positional(term),
                        ItemAt::Keyword(key) => CallArgument::Keyword(key, term),
                        ItemAt::Pair(key, _) => {
                            CallArgument::Pair(rule.closed(rule.db.regular(key)), term)
                        }
                    };
                    vec![(multiplicity, argument, span)]
                }
                Value::Alike(_, span) => {
                    let term = rule.positional(values, &placed.value, false);
                    vec![(multiplicity, CallArgument::Positional(term), span)]
                }
                Value::Spread(_, span) => flat
                    .into_iter()
                    .map(|(multiplicity, atom)| {
                        let argument = match atom {
                            Atom::Positional(ty) => CallArgument::Positional(rule.closed(ty)),
                            Atom::Keyed(key, ty) => {
                                CallArgument::Pair(rule.closed(key), rule.closed(ty))
                            }
                            Atom::Unknown => CallArgument::Spread(rule.closed(unknown_schema)),
                        };
                        (multiplicity, argument, span)
                    })
                    .collect(),
            };
            for (multiplicity, argument, span) in arguments {
                entries.push(Entry::Argument(multiplicity, argument, span));
            }
        }
        let mut arguments = Vec::new();
        let mut spans = Vec::new();
        for entry in entries {
            match entry {
                Entry::Argument(multiplicity, argument, span) => {
                    arguments.push((multiplicity, argument));
                    spans.push(span);
                }
                Entry::Group(group) => {
                    let joined = groups[group].as_ref().expect("a group's items");
                    for argument in joined.arguments(rule) {
                        arguments.push((Multiplicity::Repeated, argument));
                        spans.push(values.groups[group]);
                    }
                }
            }
        }
        (arguments, spans)
    }
}
/// An evaluated item of an argument list or collection
pub(super) enum Value {
    Pos(TypeId, Span),
    Key(SymbolId, TypeId, Span),
    Pair(TypeId, TypeId, Span),
    Spread(TypeId, Span),
    /// A `do` block that the rule types, positional or keyed
    Lambda(ItemAt, Lambda, Span),
    /// An argument held back until the call's parameters give it an expectation,
    /// by its index into [`Values::held`]
    Held(ItemAt, usize, Span),
    /// One positional item of an `if`'s branches, which are alike: one of these,
    /// each a positional [`Value::Pos`], [`Value::Lambda`] or [`Value::Held`]
    Alike(Vec<Value>, Span),
}

impl Value {
    /// Whether it's one positional item that an `if`'s branches can join
    fn joins(&self) -> bool {
        matches!(
            self,
            Self::Pos(..)
                | Self::Lambda(ItemAt::Positional, ..)
                | Self::Held(ItemAt::Positional, ..)
                | Self::Alike(..)
        )
    }

    /// Its alternatives, if it's [`Value::Alike`], and otherwise itself
    fn alternatives(self) -> Vec<Value> {
        match self {
            Self::Alike(values, _) => values,
            value => vec![value],
        }
    }
}

/// Where a `do` block the rule types, or an argument held back, goes
#[derive(Clone, Copy)]
pub(super) enum ItemAt {
    Positional,
    Keyword(SymbolId),
    /// Under an evaluated key, with the key's span
    Pair(TypeId, Span),
}
/// An evaluated item, and how often it occurs
pub(super) struct Placed {
    pub(super) value: Value,
    pub(super) multiplicity: Multiplicity,
    /// The outermost `for` it's in, by index into [`Values::groups`]. The items of
    /// a `for` join into one repeated item of each kind.
    pub(super) group: Option<usize>,
}

/// The evaluated items of an argument list or collection
#[derive(Default)]
pub(super) struct Values {
    pub(super) values: Vec<Placed>,
    /// Each outermost `for`'s span
    pub(super) groups: Vec<Span>,
    /// Whether a value isn't produced, so neither is the whole
    pub(super) never: bool,
    /// Whether it has a comprehension
    pub(super) comprehension: bool,
    /// The arguments held back, in order
    pub(super) held: Vec<Prepared>,
}

impl Values {
    pub(super) fn lambdas(&self) -> impl Iterator<Item = &Lambda> {
        self.values.iter().flat_map(|placed| {
            let values = match &placed.value {
                Value::Alike(values, _) => &values[..],
                value => std::slice::from_ref(value),
            };
            values.iter().filter_map(|value| match value {
                Value::Lambda(_, lambda, _) => Some(lambda),
                _ => None,
            })
        })
    }
}

/// Where items are gathered: how often they occur, relative to the `if` branch
/// they're in, unless they're in a `for`
#[derive(Clone, Copy)]
struct Place {
    pub(super) multiplicity: Multiplicity,
    pub(super) group: Option<usize>,
    /// Whether they're in a comprehension, where a value that isn't produced
    /// occurs zero times
    pub(super) comprehension: bool,
}

/// What items are gathered against
struct Gathering<'p> {
    /// What each positional or keyed item is expected to be
    params: Option<&'p Params>,
    /// Whether a `do` block among them is left for the rule to type
    contextual: bool,
    /// Whether an item whose parameter isn't known yet is held back, to be
    /// released toward what the call's rule expects of it (see
    /// [`Flow::release`])
    hold: bool,
    /// The next positional item's position, or, unless `exact`, the least it
    /// can be
    position: usize,
    exact: bool,
}

impl Gathering<'_> {
    /// What the next positional item is expected to be. Past the parameters that
    /// take one item each, every item is expected to be the rest's, wherever
    /// exactly it lands.
    fn expected(&self) -> Option<TypeId> {
        let params = self.params?;
        match params.positional.get(self.position) {
            Some(&ty) if self.exact => ty,
            Some(_) => None,
            None => params.rest,
        }
    }

    /// Count a positional item. One in a comprehension may not occur.
    fn advance(&mut self, place: Place) {
        if !place.comprehension {
            self.position += 1;
        }
    }
}

/// A `for`'s items in a call, each kind joined into one repeated item
#[derive(Default)]
struct Joined {
    positional: Slot,
    /// By literal key
    keyed: Vec<(TypeId, Slot)>,
    /// Every other key, and its values
    pair: Option<(TypeId, Slot)>,
    /// Whether it spreads a schema whose items aren't known
    unknown: bool,
}

/// Values joined into one: their closed types' join, so that a mismatch names it,
/// and the terms of `do` blocks, which only a variable can join
#[derive(Default)]
struct Slot {
    closed: Option<TypeId>,
    terms: Vec<Term>,
}

/// A value joined into a [`Slot`]
#[derive(Clone, Copy)]
enum Part {
    Closed(TypeId),
    Term(Term),
}

impl Slot {
    fn add(&mut self, rule: &Rule<'_, '_, '_>, part: Part) {
        match part {
            Part::Closed(ty) => {
                self.closed = Some(match self.closed {
                    Some(joined) => rule.solver.lub(joined, ty),
                    None => ty,
                });
            }
            Part::Term(term) => self.terms.push(term),
        }
    }

    /// Its values' join, if any value reaches it
    fn term(&self, rule: &mut Rule<'_, '_, '_>) -> Option<Term> {
        let closed = self.closed.map(|ty| rule.closed(ty));
        if self.terms.is_empty() {
            return closed;
        }
        let var = rule.solver.infer();
        for &term in closed.iter().chain(&self.terms) {
            rule.constrain(term, var, Provenance::relayed());
        }
        Some(var)
    }
}

impl Joined {
    fn keyed(&mut self, rule: &Rule<'_, '_, '_>, key: TypeId, value: Part) {
        if let Type::Literal(_) = rule.db.ty(key) {
            let index = match self.keyed.iter().position(|&(other, _)| other == key) {
                Some(index) => index,
                None => {
                    self.keyed.push((key, Slot::default()));
                    self.keyed.len() - 1
                }
            };
            self.keyed[index].1.add(rule, value);
            return;
        }
        let (keys, values) = self.pair.get_or_insert_with(|| (key, Slot::default()));
        *keys = rule.solver.lub(*keys, key);
        values.add(rule, value);
    }

    fn atom(&mut self, rule: &Rule<'_, '_, '_>, atom: Atom) {
        match atom {
            Atom::Positional(ty) => self.positional.add(rule, Part::Closed(ty)),
            Atom::Keyed(key, value) => self.keyed(rule, key, Part::Closed(value)),
            Atom::Unknown => self.unknown = true,
        }
    }

    /// Its repeated arguments
    fn arguments(&self, rule: &mut Rule<'_, '_, '_>) -> Vec<CallArgument> {
        let mut arguments: Vec<_> = self
            .positional
            .term(rule)
            .map(CallArgument::Positional)
            .into_iter()
            .collect();
        for (key, slot) in &self.keyed {
            let value = slot.term(rule).expect("a value for each key");
            arguments.push(CallArgument::Pair(rule.closed(*key), value));
        }
        if let Some((key, slot)) = &self.pair {
            let value = slot.term(rule).expect("a value for each key");
            arguments.push(CallArgument::Pair(rule.closed(*key), value));
        }
        if self.unknown {
            let unknown = rule.db.unknown_of(Kind::Schema);
            arguments.push(CallArgument::Spread(rule.closed(unknown)));
        }
        arguments
    }
}

/// An argument of a call, or where a group's go
enum Entry {
    Argument(Multiplicity, CallArgument, Span),
    Group(usize),
}

/// A group's joined items, entered where its first item is
fn group_entry<'g>(
    groups: &'g mut [Option<Joined>],
    entries: &mut Vec<Entry>,
    group: usize,
) -> &'g mut Joined {
    groups[group].get_or_insert_with(|| {
        entries.push(Entry::Group(group));
        Joined::default()
    })
}

/// An item of a solved schema, flattened
#[derive(Clone, Copy)]
pub(super) enum Atom {
    Positional(TypeId),
    Keyed(TypeId, TypeId),
    /// A schema whose items aren't known
    Unknown,
}

/// A solved schema's items included `multiplicity` times, flattened, so that none
/// is an inclusion that the solver can't repeat or make optional
pub(super) fn atoms(
    db: &Database,
    schema: TypeId,
    multiplicity: Multiplicity,
    atoms: &mut Vec<(Multiplicity, Atom)>,
) {
    let Type::Schema(items) = db.ty(schema) else {
        atoms.push((multiplicity, Atom::Unknown));
        return;
    };
    for item in items.iter() {
        let multiplicity = multiplicity.compose(item.multiplicity);
        match item.element {
            Element::Positional(ty) => atoms.push((multiplicity, Atom::Positional(ty))),
            Element::Keyed { key, value } => atoms.push((multiplicity, Atom::Keyed(key, value))),
            Element::Include(schema) => self::atoms(db, schema, multiplicity, atoms),
            Element::Map(_) => atoms.push((multiplicity, Atom::Unknown)),
        }
    }
}
/// Whether to hold an item back: if it takes an expectation that its position
/// doesn't give yet, as a collection literal, range, call or template does. A
/// call that can't use its context is finished once it's prepared (see
/// [`Flow::held_call`]).
fn hold(gathering: &Gathering<'_>, expected: Option<TypeId>, value: &Expr) -> bool {
    gathering.hold && expected.is_none() && takes_expectation(value)
}

/// Whether an item takes an expectation, as a collection literal, range, call
/// or template does
pub(super) fn takes_expectation(value: &Expr) -> bool {
    matches!(
        value.kind,
        ExprKind::Collection { .. }
            | ExprKind::Range { .. }
            | ExprKind::Call { .. }
            | ExprKind::Fmt(_)
    )
}
impl Flow<'_, '_> {
    /// The branches of an `if` or `match` as one set of items, if they're alike:
    /// the items of every branch that has any are required, and pairwise of the
    /// same kind and key. They're required if every branch has items, and
    /// otherwise optional. A joined value is diagnosed at the `if` or `match`.
    /// Positional items join whatever they are, a `do` block or an argument held
    /// back among them, as one of either.
    fn alike(
        &self,
        branches: Vec<Vec<Placed>>,
        span: Span,
    ) -> Result<Vec<Placed>, Vec<Vec<Placed>>> {
        let required = Multiplicity::Required;
        let mut full = branches.iter().filter(|branch| !branch.is_empty());
        let Some(model) = full.next() else {
            return Ok(Vec::new());
        };
        let alike = model.iter().all(|placed| placed.multiplicity == required)
            && full.all(|branch| {
                branch.len() == model.len()
                    && branch.iter().zip(model).all(|(a, b)| {
                        a.multiplicity == required
                            && match (&a.value, &b.value) {
                                (Value::Key(k, ..), Value::Key(l, ..)) => k == l,
                                (Value::Pair(..), Value::Pair(..)) => true,
                                (a, b) => a.joins() && b.joins(),
                            }
                    })
            });
        if !alike {
            return Err(branches);
        }
        let multiplicity = match branches.iter().any(Vec::is_empty) {
            true => Multiplicity::Optional,
            false => required,
        };
        let mut full = branches.into_iter().filter(|branch| !branch.is_empty());
        let first = full.next().expect("a branch has items");
        let mut joined: Vec<Value> = first.into_iter().map(|placed| placed.value).collect();
        for branch in full {
            for (value, placed) in joined.iter_mut().zip(branch) {
                let a = mem::replace(value, Value::Alike(Vec::new(), span));
                *value = match (a, placed.value) {
                    (Value::Pos(x, _), Value::Pos(y, _)) => Value::Pos(self.lub(x, y), span),
                    (Value::Key(k, x, _), Value::Key(_, y, _)) => {
                        Value::Key(k, self.lub(x, y), span)
                    }
                    (Value::Pair(k, x, _), Value::Pair(l, y, _)) => {
                        Value::Pair(self.lub(k, l), self.lub(x, y), span)
                    }
                    (a, b) => {
                        let mut alternatives = a.alternatives();
                        alternatives.extend(b.alternatives());
                        Value::Alike(alternatives, span)
                    }
                };
            }
        }
        Ok(joined
            .into_iter()
            .map(|value| Placed {
                value,
                multiplicity,
                group: None,
            })
            .collect())
    }
}
impl Eval<'_, '_, '_> {
    /// Either prepare `expr` as a held argument in `values`, or evaluate it
    /// against `expected`. Returns `Ok(Value::Held(...))` when held, or
    /// `Err(ty)` with the evaluated type otherwise.
    pub(super) fn eval_or_hold(
        &mut self,
        values: &mut Values,
        expr: &Expr,
        item_at: ItemAt,
        expected: Option<TypeId>,
        should_hold: bool,
    ) -> Result<Value, TypeId> {
        if should_hold {
            return self.prepare(expr).map(|prepared| {
                let index = values.held.len();
                values.held.push(prepared);
                Value::Held(item_at, index, expr.span)
            });
        }
        Err(self.expect(expr, expected.map(crate::typeck::cfg::Expect::Exact)))
    }

    /// Evaluate the items of an argument list or collection in order, each
    /// expecting what `params` gives its position. With `contextual`, a `do` block
    /// among them is left for the rule to type. With `hold`, an item that takes an
    /// expectation, but whose position `params` doesn't know, is held back (see
    /// [`Flow::release`]).
    pub(super) fn values(
        &mut self,
        items: &[Item],
        params: Option<&Params>,
        contextual: bool,
        hold: bool,
    ) -> Values {
        let mut values = Values::default();
        let mut gathering = Gathering {
            params,
            contextual,
            hold,
            position: 0,
            exact: true,
        };
        let place = Place {
            multiplicity: Multiplicity::Required,
            group: None,
            comprehension: false,
        };
        let mut placed = Vec::new();
        self.gather(items, &mut gathering, place, &mut values, &mut placed);
        values.values = placed;
        values
    }

    /// Gather items into `out`, as they occur at `place`. An `if` outside every
    /// `for` gives its branches' items once each, if they're alike, and otherwise
    /// makes them optional.
    fn gather(
        &mut self,
        items: &[Item],
        gathering: &mut Gathering<'_>,
        place: Place,
        values: &mut Values,
        out: &mut Vec<Placed>,
    ) {
        let bottom = self.flow.db.bottom();
        let produced = |values: &mut Values, ty: TypeId| {
            let never = ty == bottom;
            values.never |= never && !place.comprehension;
            !never
        };
        let placed = |value| Placed {
            value,
            multiplicity: place.multiplicity,
            group: place.group,
        };
        for item in items {
            // A rule types a `do` block it's given
            let lambda = match item {
                Item::Pos(value) | Item::Key(_, value) if gathering.contextual => {
                    match value.kind {
                        ExprKind::Lambda(func) => self.flow.contextual(self.at, func),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(lambda) = lambda {
                let (item_at, value) = match item {
                    Item::Pos(value) => {
                        gathering.advance(place);
                        (ItemAt::Positional, value)
                    }
                    &Item::Key(key, ref value) => (ItemAt::Keyword(key), value),
                    _ => unreachable!("a positional or keyed item"),
                };
                out.push(placed(Value::Lambda(item_at, lambda, value.span)));
                continue;
            }
            match item {
                Item::Pos(value) => {
                    let expected = gathering.expected();
                    gathering.advance(place);
                    match self.eval_or_hold(
                        values,
                        value,
                        ItemAt::Positional,
                        expected,
                        hold(gathering, expected, value),
                    ) {
                        Ok(held) => out.push(placed(held)),
                        Err(ty) if produced(values, ty) => {
                            out.push(placed(Value::Pos(ty, value.span)));
                        }
                        Err(_) => {}
                    }
                }
                &Item::Key(key, ref value) => {
                    let expected = gathering.params.and_then(|params| {
                        params
                            .keyed
                            .iter()
                            .find_map(|&(name, ty)| (name == key).then_some(ty))
                    });
                    match self.eval_or_hold(
                        values,
                        value,
                        ItemAt::Keyword(key),
                        expected,
                        hold(gathering, expected, value),
                    ) {
                        Ok(held) => out.push(placed(held)),
                        Err(ty) if produced(values, ty) => {
                            out.push(placed(Value::Key(key, ty, value.span)));
                        }
                        Err(_) => {}
                    }
                }
                // The key is evaluated first, as its operands come first
                Item::Pair(key, value) => {
                    let key_type = self.eval(key);
                    let key_produced = produced(values, key_type);
                    let lambda = match value.kind {
                        ExprKind::Lambda(func) if key_produced && gathering.contextual => {
                            self.flow.contextual(self.at, func)
                        }
                        _ => None,
                    };
                    if let Some(lambda) = lambda {
                        let lambda =
                            Value::Lambda(ItemAt::Pair(key_type, key.span), lambda, value.span);
                        out.push(placed(lambda));
                        continue;
                    }
                    match self.eval_or_hold(
                        values,
                        value,
                        ItemAt::Pair(key_type, key.span),
                        None,
                        key_produced && hold(gathering, None, value),
                    ) {
                        Ok(held) => out.push(placed(held)),
                        Err(ty) if key_produced && produced(values, ty) => {
                            out.push(placed(Value::Pair(key_type, ty, key.span)));
                        }
                        Err(_) => {}
                    }
                }
                // What's spread is what the value's `(spread)` gives
                Item::Spread(value) => {
                    gathering.exact = false;
                    let mut ty = self.eval(value);
                    if self.flow.designated(Designated::Spread).is_some() {
                        ty = self
                            .flow
                            .send_special(self.at, self.state, ty, "spread", value.span);
                    }
                    if produced(values, ty) {
                        out.push(placed(Value::Spread(ty, value.span)));
                    }
                }
                &Item::For { ref items, span } => {
                    values.comprehension = true;
                    gathering.exact = false;
                    let group = place.group.unwrap_or_else(|| {
                        values.groups.push(span);
                        values.groups.len() - 1
                    });
                    let inner = Place {
                        multiplicity: Multiplicity::Repeated,
                        group: Some(group),
                        comprehension: true,
                    };
                    // The body may run no times, so what never returns in it
                    // doesn't end the path
                    let diverged = self.flow.step.diverged;
                    self.gather(items, gathering, inner, values, out);
                    self.flow.step.diverged = diverged;
                }
                Item::If { arms, else_ } => {
                    values.comprehension = true;
                    gathering.exact = false;
                    // A branch that never returns ends the path only if all do
                    let diverged = self.flow.step.diverged.take();
                    let mut first = None;
                    let mut converges = false;
                    let mut branch_diverged = |eval: &mut Self| {
                        let branch = eval.flow.step.diverged.take();
                        first = first.or(branch);
                        converges |= branch.is_none();
                    };
                    let branches = arms.iter().map(|(items, _)| items).chain([else_]);
                    if place.group.is_some() {
                        let inner = Place {
                            comprehension: true,
                            ..place
                        };
                        for items in branches {
                            self.gather(items, gathering, inner, values, out);
                            branch_diverged(self);
                        }
                        self.flow.step.diverged = diverged.or(first.filter(|_| !converges));
                        continue;
                    }
                    let inner = Place {
                        multiplicity: Multiplicity::Required,
                        group: None,
                        comprehension: true,
                    };
                    let mut gathered = Vec::new();
                    for items in branches {
                        let mut branch = Vec::new();
                        self.gather(items, gathering, inner, values, &mut branch);
                        branch_diverged(self);
                        gathered.push(branch);
                    }
                    self.flow.step.diverged = diverged.or(first.filter(|_| !converges));
                    let joined = match self.flow.alike(gathered, arms[0].1) {
                        Ok(joined) => joined,
                        // Join what each arm and the arms after it give
                        Err(mut gathered) => {
                            let mut joined = gathered.pop().expect("an `if` has an `else_`");
                            for (then, &(_, span)) in gathered.into_iter().zip(arms).rev() {
                                joined = match self.flow.alike(vec![then, joined], span) {
                                    Ok(joined) => joined,
                                    Err(branches) => branches
                                        .into_iter()
                                        .flatten()
                                        .map(|placed| Placed {
                                            multiplicity: Multiplicity::Optional
                                                .compose(placed.multiplicity),
                                            ..placed
                                        })
                                        .collect(),
                                };
                            }
                            joined
                        }
                    };
                    out.extend(joined.into_iter().map(|arm| Placed {
                        multiplicity: place.multiplicity.compose(arm.multiplicity),
                        ..arm
                    }));
                }
            }
        }
    }
}
/// Constrain a spread value to spread as `schema`
pub(super) fn spread_into(
    rule: &mut Rule<'_, '_, '_>,
    spread: Option<DeclId>,
    ty: TypeId,
    schema: Term,
    span: Span,
) {
    let Some(spread) = spread else {
        let unknown = rule.db.unknown_of(Kind::Schema);
        rule.constrain(rule.closed(unknown), schema, Provenance::infallible());
        return;
    };
    let target = rule.term(|holes| {
        let schema = holes.hole(schema, Kind::Schema);
        holes.apply(spread, vec![schema])
    });
    rule.constrain(
        rule.closed(ty),
        target,
        actual(OriginKind::Misfit(Misfit::Spreadable), span),
    );
}
