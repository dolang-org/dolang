//! Pattern unpacking, correlation columns, and pattern-item mapping.

use std::collections::VecDeque;

use super::{
    super::{
        At, Flow, State,
        problem::{Misfit, Problem},
        state::Group,
    },
    actual,
};
use crate::{
    diag::Span,
    typeck::{
        cfg::{PatternItem, PatternKey},
        elab::Designated,
        solver::{Gas, OriginKind, PatternShape, Reason, Term, Unpacked},
        r#type::{DeclId, Element, Kind, Literal, Multiplicity, SchemaItem, Type, TypeId},
    },
};
impl Flow<'_, '_> {
    /// A pattern's items as the walk sees them, with each constant key evaluated
    pub(in super::super) fn pattern_shape(
        &mut self,
        at: At,
        state: &mut State,
        items: &[PatternItem],
    ) -> PatternShape {
        let mut pattern = PatternShape {
            positional: Vec::new(),
            keyed: Vec::new(),
            rests: Vec::new(),
        };
        for item in items {
            match item.key {
                PatternKey::Pos => pattern.positional.push(item.default),
                PatternKey::Key(key) => {
                    let key = self.db.intern(Type::Literal(Literal::Sym(key)));
                    pattern.keyed.push((key, item.default));
                }
                PatternKey::ConstKey(ref key) => {
                    // A constant, without operands
                    let key = self.eval(at, state, &mut VecDeque::new(), key);
                    pattern.keyed.push((self.db.regular(key), item.default));
                }
                PatternKey::Rest(kind) => pattern.rests.push(kind),
            }
        }
        pattern
    }

    /// The types a pattern's items unpack from a value, diagnosed at `span`,
    /// with the columns correlating them (see [`Group`]); `None` if the pattern
    /// can't match it. What its `(unpack)` gives must be
    /// an `Unpack[S]`. In a strict unit, an `irrefutable` pattern must match
    /// every value `S` admits.
    /// The pattern is walked against `S` (see [`Solver::unpack_pattern`]), giving
    /// a rest `Unpack[tail]`. Where `S` can't be found, every item is optional and
    /// the pattern admits any others, giving a const key or a rest `Unknown`.
    ///
    /// Each alternative of a union is sent `(unpack)` on its own, and walked on
    /// its own for a column, so the columns don't depend on how the solver joins
    /// what they give.
    pub(in super::super) fn unpack(
        &mut self,
        at: At,
        state: &mut State,
        items: &[PatternItem],
        value: TypeId,
        span: Span,
        irrefutable: bool,
    ) -> Option<(Vec<TypeId>, Group)> {
        let unknown = self.db.unknown();
        let bottom = self.db.bottom();
        let original = value;
        if value == bottom {
            return Some((vec![value; items.len()], Group::default()));
        }
        let Some(unpack) = self.designated(Designated::Unpack) else {
            return Some((vec![unknown; items.len()], Group::default()));
        };
        // A refutable pattern fails to match a value with no `(unpack)` rather
        // than raising, so it unpacks only the rest; those values stay in the
        // leftover, as no shape is guaranteed of them
        let value = match irrefutable {
            true => value,
            false => self.unpackable(value, span),
        };
        if value == bottom {
            return Some((vec![value; items.len()], Group::default()));
        }
        // What's unpacked is what the value's `(unpack)` gives
        let each = self.send_special_each(at, state, value, "unpack", span);
        let value = match &each {
            Some(each) => self.lub_all(each.iter().map(|&(_, given)| given)),
            None => self.send_special(at, state, value, "unpack", span),
        };
        if value == bottom {
            // Each alternative's column is impossible until its `(unpack)` gives
            // something, so the links made here survive joining a later pass's
            let group = Group {
                columns: match &each {
                    Some(each) => vec![vec![bottom; items.len() + 1].into(); each.len()],
                    None => Vec::new(),
                },
            };
            return Some((vec![value; items.len()], group));
        }
        let check = actual(OriginKind::Misfit(Misfit::Unpackable), span);
        let pattern = self.pattern_shape(at, state, items);
        if let Some(unpacked) = self
            .solver(&Gas::default())
            .unpack_pattern(value, unpack, &pattern)
        {
            self.conclude(at, span, None, |_, rule| {
                let target = rule.term(|holes| {
                    let unknown = holes.db.unknown();
                    let schema = holes.schema(vec![
                        super::item(Multiplicity::Repeated, Element::Positional(unknown)),
                        super::item(
                            Multiplicity::Repeated,
                            Element::Keyed {
                                key: unknown,
                                value: unknown,
                            },
                        ),
                    ]);
                    holes.apply(unpack, vec![schema, unknown, unknown, unknown])
                });
                rule.constrain(rule.closed(value), target, check.clone());
                Vec::new()
            });
            if !unpacked.possible {
                return None;
            }
            if irrefutable
                && let Some(severity) = self.settings().irrefutable().severity()
                && self.observing()
                && let Some(rejection) = unpacked.rejection
            {
                let schema = self.shown(rejection.schema);
                let (missing, example) = format_reason(
                    rejection.reason,
                    |key| self.shown(key),
                    (
                        "may have",
                        "may have no item keyed",
                        "may have an item keyed",
                    ),
                    ("item", "items"),
                );
                let whole = match self.db.ty(original) {
                    Type::Union(_) => "a member",
                    _ => "it",
                };
                let note = format!("{whole} unpacks as `{schema}`, which {example}");
                let found = self.subject(original);
                self.problem(Problem::Unguaranteed {
                    span,
                    found,
                    missing,
                    note,
                    severity,
                });
            }
            let types = item_order(items, &pattern, &unpacked);
            let group = match each {
                Some(each) => self.columns(items, &pattern, unpack, &each),
                None => Group::default(),
            };
            return Some((types, group));
        }
        self.turns_on(span, (original, span));
        self.gap(span, "a pattern against a schema that can't be found");
        let types = self.conclude(at, span, None, |_, rule| {
            let vars: Vec<Option<Term>> = items
                .iter()
                .map(|item| match item.key {
                    PatternKey::Pos | PatternKey::Key(_) => Some(rule.solver.infer()),
                    PatternKey::ConstKey(_) | PatternKey::Rest(_) => None,
                })
                .collect();
            let target = rule.term(|holes| {
                let mut schema: Vec<SchemaItem> = items
                    .iter()
                    .zip(&vars)
                    .filter_map(|(item, var)| {
                        let hole = holes.hole((*var)?, Kind::Type);
                        let element = match item.key {
                            PatternKey::Key(key) => Element::Keyed {
                                key: holes.db.intern(Type::Literal(Literal::Sym(key))),
                                value: hole,
                            },
                            _ => Element::Positional(hole),
                        };
                        Some(super::item(Multiplicity::Optional, element))
                    })
                    .collect();
                let unknown = holes.db.unknown();
                schema.push(super::item(
                    Multiplicity::Repeated,
                    Element::Positional(unknown),
                ));
                schema.push(super::item(
                    Multiplicity::Repeated,
                    Element::Keyed {
                        key: unknown,
                        value: unknown,
                    },
                ));
                let schema = holes.schema(schema);
                holes.apply(unpack, vec![schema, unknown, unknown, unknown])
            });
            rule.constrain(rule.closed(value), target, check.clone());
            vars.into_iter()
                .map(|var| var.unwrap_or(rule.closed(unknown)))
                .collect()
        });
        Some((types, Group::default()))
    }

    /// The members of `value` with an `(unpack)`, reporting the rest, which a
    /// refutable pattern never matches, as the unit's settings say
    fn unpackable(&mut self, value: TypeId, span: Span) -> TypeId {
        let bottom = self.db.bottom();
        let mut alternatives = Vec::new();
        if !self.expand(value, &mut alternatives) {
            alternatives = vec![Some(value)];
        } else if alternatives.contains(&None) {
            return value;
        }
        let (mut kept, mut never) = (bottom, bottom);
        for alternative in alternatives.into_iter().flatten() {
            match self.lacks_special(alternative, "unpack", span) {
                true => never = self.lub(never, alternative),
                false => kept = self.lub(kept, alternative),
            }
        }
        if never == bottom {
            return value;
        }
        if let Some(severity) = self.settings().unmatchable().severity()
            && self.observing()
        {
            let found = self.subject(never);
            self.problem(Problem::NeverUnpacks {
                span,
                found,
                severity,
            });
        }
        kept
    }

    /// The columns of a pattern's items walked against what each alternative's
    /// `(unpack)` gave, each ending with the alternative itself. An alternative
    /// it can't match has a column of bottom. None when an alternative's schema
    /// can't be found or is dynamic, or fewer than two can match.
    fn columns(
        &self,
        items: &[PatternItem],
        pattern: &PatternShape,
        unpack: DeclId,
        each: &[(TypeId, TypeId)],
    ) -> Group {
        let (unknown, bottom) = (self.db.unknown(), self.db.bottom());
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let mut columns = Vec::new();
        for &(alternative, given) in each {
            let unpacked = match given == bottom {
                true => None,
                false => match solver.unpack_pattern(given, unpack, pattern) {
                    Some(unpacked) => unpacked.possible.then_some(unpacked),
                    None => return Group::default(),
                },
            };
            let mut column = match &unpacked {
                Some(unpacked) => item_order(items, pattern, unpacked),
                None => vec![bottom; items.len()],
            };
            if column.contains(&unknown) {
                return Group::default();
            }
            column.push(match unpacked {
                Some(_) => alternative,
                None => bottom,
            });
            columns.push(column.into_boxed_slice());
        }
        let live = columns
            .iter()
            .filter(|column| column.iter().any(|&ty| ty != bottom))
            .count();
        match live {
            0 | 1 => Group::default(),
            _ => Group { columns },
        }
    }
}
/// Map each item of a pattern in source order, indexing positional slots
/// (`0..positional`), keyed slots (`positional..`), and rest slots (`0..`).
pub(in super::super) fn map_pattern_items<T>(
    items: &[PatternItem],
    positional: usize,
    mut on_slot: impl FnMut(usize) -> T,
    mut on_rest: impl FnMut(usize, crate::RestKind) -> T,
) -> Vec<T> {
    let mut next_positional = 0;
    let mut next_keyed = positional;
    let mut next_rest = 0;
    items
        .iter()
        .map(|item| match item.key {
            PatternKey::Pos => {
                let slot = next_positional;
                next_positional += 1;
                on_slot(slot)
            }
            PatternKey::Key(_) | PatternKey::ConstKey(_) => {
                let slot = next_keyed;
                next_keyed += 1;
                on_slot(slot)
            }
            PatternKey::Rest(kind) => {
                let rest = next_rest;
                next_rest += 1;
                on_rest(rest, kind)
            }
        })
        .collect()
}

/// Format a pattern/schema mismatch [`Reason`] as `(missing, example)` given
/// `(count_verb, lacks_verb, extra_verb)` and `(singular, plural)` item nouns.
pub(in super::super) fn format_reason(
    reason: Reason,
    shown: impl FnOnce(TypeId) -> String,
    verbs: (&str, &str, &str),
    noun: (&str, &str),
) -> (bool, String) {
    let counted = |count| match count {
        0 => format!("no {}", noun.1),
        1 => format!("1 {}", noun.0),
        _ => format!("{count} {}", noun.1),
    };
    match reason {
        Reason::Fewer(count) => (true, format!("{} {}", verbs.0, counted(count))),
        Reason::More(count) => (false, format!("{} {}", verbs.0, counted(count))),
        Reason::Lacks(key) => (true, format!("{} `{}`", verbs.1, shown(key))),
        Reason::Extra(key) => (false, format!("{} `{}`", verbs.2, shown(key))),
    }
}

/// An unpacked pattern's types, in the order of its items
fn item_order(items: &[PatternItem], pattern: &PatternShape, unpacked: &Unpacked) -> Vec<TypeId> {
    map_pattern_items(
        items,
        pattern.positional.len(),
        |slot| unpacked.slots[slot],
        |rest, _| unpacked.rests[rest],
    )
}
