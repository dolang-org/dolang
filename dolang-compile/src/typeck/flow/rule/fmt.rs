//! Binary concatenation, string interpolation, and format-template rules.

use dolang_util::sort::SortDyn;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    super::{Eval, Flow, problem::Misfit},
    Rule, checked_item,
    gather::{ItemAt, Placed, Value, Values, takes_expectation},
    item,
};
use crate::{
    diag::Span,
    typeck::{
        cfg::{Expr, ExprKind, FmtSpec},
        elab::Designated,
        solver::{Gas, ItemPlace, Provenance, Term},
        r#type::{Argument, DeclId, Element, Intrinsic, Kind, Literal, Multiplicity, Type, TypeId},
    },
};
/// A template held back: its interpolated values, and the schema its holes
/// give, unrefined. Its holes are known before its expectation is, so it's
/// previewed as `Fmt[Never, S]`, with no values yet.
pub(super) struct PreparedFmt {
    pub(super) class: DeclId,
    pub(super) values: Values,
    pub(super) schema: TypeId,
    pub(super) preview: TypeId,
    pub(super) span: Span,
}
impl Flow<'_, '_> {
    /// The one application of `class` to a single argument that `expected` is, or
    /// that is a member of it, seen through aliases: the application, and its
    /// argument
    fn applied(&self, class: DeclId, expected: TypeId) -> Option<(TypeId, TypeId)> {
        let (ty, arguments) = self.application(class, expected)?;
        match arguments[..] {
            [arg] => Some((ty, arg)),
            _ => None,
        }
    }

    /// The one application of `class` that `expected` is, or that is a member of
    /// it, seen through aliases: the application, and its arguments
    fn application(&self, class: DeclId, expected: TypeId) -> Option<(TypeId, Vec<TypeId>)> {
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let applied = |ty: TypeId| match solver.exposed_nominal(ty)? {
            (decl, arguments) if decl == class => Some((ty, arguments)),
            _ => None,
        };
        let mut alternatives = Vec::new();
        if !self.expand(expected, &mut alternatives) {
            return applied(expected);
        }
        let mut found = alternatives.into_iter().flatten().filter_map(applied);
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    /// A designated format class applied to its arguments. Synthetic standard
    /// declarations with no binders still describe the unparameterized class.
    pub(super) fn fmt_application(&self, role: Designated, args: Vec<TypeId>) -> TypeId {
        let Some(class) = self.designated(role) else {
            return self.db.unknown();
        };
        if self.tables.binder_count(class, 0) == 0 {
            return self.designated_type(role);
        }
        self.db.intern(Type::Apply {
            base: self.db.intern(Type::Decl(class)),
            args: args.into_iter().map(Argument::Positional).collect(),
            kind: Kind::Type,
        })
    }

    /// The arguments of the unique expected template, including in a union
    pub(super) fn fmt_arguments(&self, expected: Option<TypeId>) -> Option<(TypeId, TypeId)> {
        let class = self.designated(Designated::Fmt)?;
        match self.application(class, expected?)?.1[..] {
            [value, schema] => Some((value, schema)),
            _ => None,
        }
    }

    /// The values' type of the unique expected template, including in a union
    pub(super) fn fmt_value(&self, expected: Option<TypeId>) -> Option<TypeId> {
        self.fmt_arguments(expected).map(|(value, _)| value)
    }

    /// Refine only holes of a cached template, preserving its actual key set.
    pub(super) fn contextual_fmt(&self, preview: TypeId, expected: Option<TypeId>) -> TypeId {
        let Some((values, schema)) = self.fmt_arguments(Some(preview)) else {
            return preview;
        };
        let refined = self.contextual_schema(schema, expected);
        if refined == schema {
            return preview;
        }
        self.fmt_application(Designated::Fmt, vec![values, refined])
    }

    /// A template's hole schema with each hole's type refined from the expected
    /// template's schema, keeping its key set; unchanged without one
    pub(super) fn contextual_schema(&self, schema: TypeId, expected: Option<TypeId>) -> TypeId {
        let Some((_, expected)) = self.fmt_arguments(expected) else {
            return schema;
        };
        let Type::Schema(items) = self.db.ty(schema) else {
            return schema;
        };
        let mut position = 0;
        let mut refined = Vec::new();
        for source in items.iter() {
            let (place, value) = match source.element {
                Element::Positional(value) => {
                    position += 1;
                    (ItemPlace::Position(position - 1), value)
                }
                Element::Keyed { key, value } => (ItemPlace::Key(key), value),
                Element::Include(_) | Element::Map(_) => return schema,
            };
            let value = self
                .solver(&Gas::default())
                .landing_item(expected, place)
                .unwrap_or(value);
            let element = match place {
                ItemPlace::Position(_) => Element::Positional(value),
                ItemPlace::Key(key) => Element::Keyed { key, value },
            };
            refined.push(item(source.multiplicity, element));
        }
        self.db.intern(Type::Schema(refined.into()))
    }

    /// The schema of a template's holes, before an expectation refines them:
    /// one required item for each distinct hole. Numeric names are positions
    /// only for the contiguous prefix from zero; names after a gap stay integer
    /// keys. A hole takes any value, dynamically outside a sound body.
    pub(super) fn fmt_holes(&self, parts: &[Expr]) -> TypeId {
        let mut holes = FxHashMap::default();
        let mut positional = FxHashSet::default();
        for part in parts {
            if let ExprKind::FmtParam { name, .. } = &part.kind {
                let key = self.db.intern(Type::Literal(name.clone()));
                holes.entry(key).or_insert(name.clone());
                if let Literal::Int(index) = name {
                    positional.insert(*index);
                }
            }
        }
        let prefix = (0..).take_while(|index| positional.contains(index)).count();
        let mut items = Vec::new();
        let mut keyed = Vec::new();
        let value = match self.settings().sound_bodies() {
            true => self.db.top(),
            false => self.db.unknown(),
        };
        // Keep the schema's keyed items in TypeId order.
        let mut holes: Vec<_> = holes.into_iter().collect();
        holes.sort_unstable_by_key_dyn(&mut |(key, _)| *key);
        for (key, name) in holes {
            let element = match name {
                Literal::Int(index) if index < prefix as i128 => {
                    items.push((
                        index,
                        item(Multiplicity::Required, Element::Positional(value)),
                    ));
                    continue;
                }
                // A number after a gap is an integer key
                _ => Element::Keyed { key, value },
            };
            keyed.push(item(Multiplicity::Required, element));
        }
        items.sort_by_key_dyn(&mut |(index, _)| *index);
        let mut schema: Vec<_> = items.into_iter().map(|(_, item)| item).collect();
        schema.extend(keyed);
        self.db.intern(Type::Schema(schema.into()))
    }
}
impl Eval<'_, '_, '_> {
    /// A binary string: each interpolated part must be binary
    pub(in super::super) fn bin_concat(&mut self, parts: &[Expr]) -> TypeId {
        let values: Vec<_> = parts
            .iter()
            .map(|part| (self.eval(part), part.span))
            .collect();
        let bin = self.flow.designated(Designated::Bin);
        let result = self.flow.designated_type(Designated::Bin);
        let bin = bin.map(|decl| self.flow.db.intern(Type::Decl(decl)));
        self.flow
            .fits(self.at, &values, bin, Misfit::Binary, result)
    }

    /// An interpolation or a parameter hole: its specification's width and precision
    /// must be `Int`s
    pub(in super::super) fn fmt(&mut self, expr: &Expr) -> TypeId {
        let (value, spec, role) = match &expr.kind {
            ExprKind::FmtValue { value, spec, .. } => (Some(&**value), spec, Designated::FmtValue),
            ExprKind::FmtParam { spec, .. } => (None, spec, Designated::FmtParam),
            _ => unreachable!("an interpolation or parameter hole"),
        };
        let bottom = self.flow.db.bottom();
        let value_type = value.map(|value| self.eval(value));
        let never = value_type == Some(bottom);
        let values: Vec<_> = ([&spec.width, &spec.precision].into_iter().flatten())
            .map(|part| (self.eval(part), part.span))
            .collect();
        if never {
            return bottom;
        }
        let int = self.flow.db.intrinsic(Intrinsic::Int);
        let result = match value_type {
            Some(value) => self
                .flow
                .fmt_application(role, vec![self.flow.db.decay(value)]),
            None => self.flow.designated_type(role),
        };
        self.flow.fits(self.at, &values, int, Misfit::Int, result)
    }

    /// A template's parts evaluated in order, for a rule to check its
    /// interpolated values (see [`fmt_constraint`]): each toward `value`, the
    /// type an expectation gives them, or without it, held back if it takes an
    /// expectation. A `do` block is typed by the rule. A specification's width
    /// and precision must be `Int`s.
    pub(super) fn fmt_parts(&mut self, parts: &[Expr], value: Option<TypeId>) -> Values {
        let bottom = self.flow.db.bottom();
        let mut values = Values::default();
        for part in parts {
            let (interpolated, spec) = match &part.kind {
                ExprKind::FmtValue { value, spec, .. } => (Some(&**value), spec),
                ExprKind::FmtParam { spec, .. } => (None, spec),
                _ => {
                    values.never |= self.eval(part) == bottom;
                    continue;
                }
            };
            if let Some(interpolated) = interpolated {
                let span = interpolated.span;
                let lambda = match interpolated.kind {
                    ExprKind::Lambda(func) => self.flow.contextual(self.at, func),
                    _ => None,
                };
                let ty = match lambda {
                    Some(lambda) => Ok(Value::Lambda(ItemAt::Positional, lambda, span)),
                    None => self.eval_or_hold(
                        &mut values,
                        interpolated,
                        ItemAt::Positional,
                        value,
                        value.is_none() && takes_expectation(interpolated),
                    ),
                };
                let value = match ty {
                    Ok(value) => value,
                    Err(ty) if ty == bottom => {
                        values.never = true;
                        continue;
                    }
                    Err(ty) => Value::Pos(ty, span),
                };
                values.values.push(Placed {
                    value,
                    multiplicity: Multiplicity::Required,
                    group: None,
                });
            }
            values.never |= self.fmt_spec(spec);
        }
        values
    }

    /// Check that a format specification's width and precision are `Int`s:
    /// whether one isn't produced
    fn fmt_spec(&mut self, spec: &FmtSpec) -> bool {
        let values: Vec<_> = ([&spec.width, &spec.precision].into_iter().flatten())
            .map(|part| (self.eval(part), part.span))
            .collect();
        let int = self.flow.db.intrinsic(Intrinsic::Int);
        let unit = self.flow.db.unknown();
        self.flow.fits(self.at, &values, int, Misfit::Int, unit) == self.flow.db.bottom()
    }

    /// A template retains its values and the distinct names its consumer binds:
    /// it is `Fmt[V, S]`, where `S` holds one required item for each distinct
    /// hole (see [`Flow::fmt_holes`]). An expected template gives the holes
    /// their types, and its values' type is `V`: each interpolated value is
    /// checked against it where it's written. Otherwise `V` joins the
    /// interpolated values' types. A nested template contributes its type to
    /// `V`, not its holes to `S`.
    pub(in super::super) fn fmt_seq(
        &mut self,
        parts: &[Expr],
        span: Span,
        expected: Option<TypeId>,
    ) -> TypeId {
        let schema = self.flow.fmt_holes(parts);
        let bottom = self.flow.db.bottom();
        let class = self.flow.designated(Designated::Fmt);
        if let (Some(class), Some(value)) = (class, self.flow.fmt_value(expected)) {
            let values = self.fmt_parts(parts, Some(value));
            if values.never {
                return bottom;
            }
            let schema = self.flow.contextual_schema(schema, expected);
            return self.flow.conclude(self.at, span, None, |_, rule| {
                let value = rule.closed(value);
                vec![fmt_constraint(rule, &values, class, Some(value), schema)]
            })[0];
        }
        let mut values = Vec::new();
        let mut never = false;
        for part in parts {
            let ty = self.eval(part);
            never |= ty == bottom;
            if let ExprKind::FmtValue { .. } = part.kind {
                let value = self
                    .flow
                    .designated(Designated::FmtValue)
                    .and_then(|class| self.flow.applied(class, ty).map(|(_, value)| value))
                    .unwrap_or(self.flow.db.unknown());
                values.push(value);
            }
        }
        if never {
            return bottom;
        }
        let values = self.flow.lub_all(values);
        let preview = self
            .flow
            .fmt_application(Designated::Fmt, vec![values, schema]);
        self.flow.contextual_fmt(preview, expected)
    }
}
/// A template's term, `Fmt[V, S]`. Where its values' type `V` is expected,
/// each interpolated value is checked against it where it's written, as an
/// array's items are against an expected element type. Otherwise they decay
/// and join into `V`, which with none is `Never`.
pub(super) fn fmt_constraint<'p>(
    rule: &mut Rule<'_, '_, 'p>,
    values: &'p Values,
    class: DeclId,
    expected: Option<Term>,
    schema: TypeId,
) -> Term {
    let value = match (expected, values.values.is_empty()) {
        (Some(expected), _) => expected,
        (None, true) => rule.closed(rule.db.bottom()),
        (None, false) => rule.solver.infer(),
    };
    for placed in &values.values {
        let (term, span) = match placed.value {
            // A value checked against `V` keeps its literal type, to show it
            // where it doesn't fit; one joined decays
            Value::Pos(ty, span) => match expected {
                Some(_) => (rule.closed(ty), span),
                None => (rule.closed(rule.db.decay(ty)), span),
            },
            Value::Lambda(_, ref lambda, span) => (rule.lambda(lambda, span), span),
            Value::Held(_, index, span) => (rule.hold(&values.held[index], false), span),
            _ => unreachable!("an interpolated value"),
        };
        let provenance = match expected {
            Some(_) => checked_item(span),
            None => Provenance::relayed(),
        };
        rule.constrain(term, value, provenance);
    }
    rule.term(|holes| {
        let value = holes.hole(value, Kind::Type);
        holes.apply(class, vec![value, schema])
    })
}
