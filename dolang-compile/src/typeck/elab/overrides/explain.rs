//! Contradiction explanation and signature span mapping for override checks.

use rustc_hash::FxHashMap;

use super::{
    super::surface::{Member, Name, ParamKind},
    Check, Decl, Scoped,
};
use crate::{
    RestKind,
    diag::Span,
    typeck::{
        solver::{Contradicted, Contradiction, Node, Step},
        types::{
            DeclId, Element, Literal, Member as Declared, MemberKey, Multiplicity, Scope, Style,
            Type, TypeId, UnitSpan,
        },
    },
};

/// A provided member and the member it must match, as a diagnostic names them
pub(super) struct Matched {
    /// The provided member, as the headline names it
    pub(super) subject: String,
    /// The required member, qualified by its class
    pub(super) required: String,
    /// Each member's methods, which name its parameters and binders
    pub(super) provided_methods: Vec<Accessor>,
    pub(super) required_methods: Vec<Accessor>,
    /// Whether each judgment relates the provided member to another of the
    /// required member's overloads
    pub(super) overloads: bool,
}

/// What of a member fails to match, and where the provided and required members
/// declare that part of them, in whichever units
#[derive(PartialEq)]
pub(super) struct Explained {
    pub(super) note: String,
    pub(super) provided: Option<UnitSpan>,
    pub(super) required: Option<UnitSpan>,
}

/// A member's method, as its role names what of it a note is about
#[derive(Clone, Copy)]
pub(super) struct Accessor {
    pub(super) decl: DeclId,
    /// The method's role, if a property's accessor: "getter's" or "setter's"
    role: Option<&'static str>,
}

impl Check<'_, '_> {
    /// Where each member the class declares is named, by its name and whether it
    /// is an instance member
    pub(super) fn member_spans(&self) -> FxHashMap<(MemberKey, bool), Span> {
        let (db, tables, unit) = (self.db, self.tables, self.unit);
        let mut spans = FxHashMap::default();
        for member in &self.class.members {
            match *member {
                Member::Field(ref field) => {
                    for &name in &field.names {
                        let key = MemberKey {
                            name: db.intern_symbol(tables.name(unit, name)),
                            special: false,
                            private: !field.public,
                        };
                        spans
                            .entry((key, field.scope == Scope::Instance))
                            .or_insert(name.span);
                    }
                }
                Member::Method { decl, sig } => {
                    let method = tables.method(decl, sig);
                    let key = MemberKey {
                        name: db.intern_symbol(tables.name(unit, method.name)),
                        special: method.special.is_some(),
                        private: !method.public && method.special.is_none(),
                    };
                    let instance = method.scope == Scope::Instance;
                    spans.entry((key, instance)).or_insert(method.name.span);
                }
            }
        }
        spans
    }

    /// The methods declaring `class`'s member `key` of `scope`: a method, or
    /// a property's setter and getter. It's a method if the flag is set.
    pub(super) fn methods(
        &self,
        class: DeclId,
        key: MemberKey,
        scope: Scope,
    ) -> (Vec<Accessor>, bool) {
        let members = &self.db.declaration(class).members;
        let declared = members.iter().find_map(|(member, declared)| {
            let of = match *declared {
                Declared::Field { scope, .. }
                | Declared::Method { scope, .. }
                | Declared::Property { scope, .. }
                | Declared::Decorated { scope, .. } => scope,
            };
            (*member == key && of == scope).then_some(declared)
        });
        match declared {
            Some(&Declared::Method { decl, .. }) => (vec![Accessor { decl, role: None }], true),
            Some(&Declared::Property { getter, setter, .. }) => {
                let setter = setter.map(|decl| Accessor {
                    decl,
                    role: Some("setter's"),
                });
                let getter = getter.map(|decl| Accessor {
                    decl,
                    role: Some("getter's"),
                });
                (setter.into_iter().chain(getter).collect(), false)
            }
            _ => (Vec::new(), false),
        }
    }

    /// What of a member fails to match, by the contradiction's path: the
    /// first part of the member's type the path enters, with the provided and
    /// required members' types of it, or the item one has that the other can't
    /// take. The path's root relates the required member's type below the
    /// provided one's if `reversed`. The judgment is of the required member's
    /// `overload`, if it has several.
    pub(super) fn cause(
        &self,
        matched: &Matched,
        required: &str,
        overload: Option<usize>,
        cause: &Contradicted,
        reversed: bool,
    ) -> Option<Explained> {
        let names = Scoped {
            db: self.db,
            tables: self.tables,
            unit: self.unit,
            scope: vec![self.id],
        };
        let path = &cause.path;
        // Each type as the provided member's and the required member's, by
        // whether a node's actual side is the required member's
        let pair = |sides: (TypeId, TypeId), flipped: bool| {
            let (provided, required) = match flipped {
                false => sides,
                true => (sides.1, sides.0),
            };
            self.db.pair(provided, required, &names, Style::Reader)
        };
        let both = |node: &Node| match node.sides {
            Some((Some(actual), Some(expected))) => Some((actual, expected)),
            _ => None,
        };
        // Where each member declares a part of its signature, found by `find`
        // in the first of its methods `getter` admits: a property's getter, if
        // set, or any method
        let spans = |getter: bool, find: &dyn Fn(&Decl<'_>, usize) -> Option<Span>| {
            let side = |methods: &[Accessor], overload| {
                let mut admitted = methods
                    .iter()
                    .filter(|method| !getter || matches!(method.role, None | Some("getter's")));
                admitted.find_map(|method| {
                    let (decl, sig) = self.local(method.decl, overload)?;
                    let span = find(decl, sig)?;
                    Some(UnitSpan {
                        unit: decl.unit,
                        span,
                    })
                })
            };
            (
                side(&matched.provided_methods, None),
                side(&matched.required_methods, overload),
            )
        };
        let mut flipped = reversed;
        // Members a protocol judged structurally requires, outermost first
        let mut within = Vec::new();
        let component = |within: &[String], label: String| match within.is_empty() {
            true => label,
            false => format!("{}, {label}", within.join(", ")),
        };
        for (index, node) in path.iter().enumerate() {
            let Some(step) = &node.step else {
                continue;
            };
            flipped ^= step.reverses();
            // Within a member a protocol requires, a part is of the member's
            // type, which neither member declares
            let declared = within.is_empty();
            let (label, (provided, required_span)) = match *step {
                Step::Member { key, .. } => {
                    within.push(format!("member `{}`", self.db.member_name(key)));
                    continue;
                }
                Step::Parameters if index + 1 == path.len() => {
                    let mut explained =
                        self.arity(matched, required, node, cause.contradiction, flipped)?;
                    // The item is the list's that has it: the required member's
                    // if passed in excess, else the provided one's
                    let (actual, expected) = both(node)?;
                    let (schema, item, excess) = match cause.contradiction {
                        Contradiction::Excess(item) => (actual, item, true),
                        Contradiction::Missing(item) => (expected, item, false),
                        _ => return Some(explained),
                    };
                    if declared {
                        let (provided, required) = spans(false, &|decl, sig| {
                            let param = self.param(decl, sig, schema, item)?;
                            param_name(&param)
                        });
                        match excess {
                            true => explained.required = required,
                            false => explained.provided = provided,
                        }
                    }
                    return Some(explained);
                }
                Step::Item(item) | Step::Key(item)
                    if matches!(path[index - 1].step, Some(Step::Parameters)) =>
                {
                    // The item is the actual side's, a positional one at the
                    // same ordinal on either side, so the provided member names
                    // it as the headline's member does
                    let (schema, _) = both(&path[index - 1])?;
                    let methods = matched.provided_methods.iter();
                    let label = self.parameter(
                        methods.chain(&matched.required_methods),
                        schema,
                        item,
                        &names,
                    );
                    let found = spans(false, &|decl, sig| {
                        let param = self.param(decl, sig, schema, item)?;
                        param.annot.or_else(|| param_name(&param))
                    });
                    (label, found)
                }
                // A property's value is returned by its getter, as a field's
                // is related to one
                Step::Return => {
                    let methods = matched.provided_methods.iter();
                    let label = match methods
                        .chain(&matched.required_methods)
                        .any(|method| method.role.is_some())
                    {
                        true => "getter's return type".to_owned(),
                        false => "return type".to_owned(),
                    };
                    let found = spans(true, &|decl, sig| {
                        let [_, _, ret] = self.annotations(decl, sig);
                        ret.or_else(|| decl.name_span())
                    });
                    (label, found)
                }
                Step::Input | Step::Output => {
                    let input = matches!(step, Step::Input);
                    let found = spans(false, &|decl, sig| {
                        let [input_span, output_span, _] = self.annotations(decl, sig);
                        let span = match input {
                            true => input_span,
                            false => output_span,
                        };
                        span.or_else(|| decl.name_span())
                    });
                    let label = match input {
                        true => "input",
                        false => "output",
                    };
                    (label.to_owned(), found)
                }
                Step::InstantiationBound(binder) => {
                    // A fresh variable instantiates the actual side's binder,
                    // and what it's solved as must be below its bound
                    let (methods, overload) = match flipped {
                        false => (&matched.provided_methods, None),
                        true => (&matched.required_methods, overload),
                    };
                    let method = methods.first().map(|method| method.decl);
                    let (_, Some(bound)) = node.sides? else {
                        return None;
                    };
                    let found = path[index + 1..]
                        .iter()
                        .find_map(|node| node.sides.and_then(|(actual, _)| actual))?;
                    let (bound, found) = (
                        self.db.render(bound, &names, Style::Reader),
                        self.db.render(found, &names, Style::Reader),
                    );
                    let name = method.and_then(|method| self.binder_name(method, binder));
                    let label = match name {
                        Some(name) => format!("binder `{name}`"),
                        None => format!("binder {}", binder + 1),
                    };
                    let label = component(&within, label);
                    // The binder's bound, or else its name, as its member
                    // declares it
                    let span = method
                        .zip(name)
                        .filter(|_| declared)
                        .and_then(|(method, name)| {
                            let (decl, sig) = self.local(method, overload)?;
                            let span = self.binder_span(decl, sig, name)?;
                            Some(UnitSpan {
                                unit: decl.unit,
                                span,
                            })
                        });
                    let (provided, required_span) = match flipped {
                        false => (span, None),
                        true => (None, span),
                    };
                    return Some(Explained {
                        note: format!(
                            "{label}: bound `{bound}` here, but {required} passes `{found}`"
                        ),
                        provided,
                        required: required_span,
                    });
                }
                _ => continue,
            };
            let (provided_ty, expected) = pair(both(node)?, flipped);
            let label = component(&within, label);
            let (provided, required_span) = match declared {
                true => (provided, required_span),
                false => (None, None),
            };
            return Some(Explained {
                note: format!("{label}: {provided_ty} here, but {expected} in {required}"),
                provided,
                required: required_span,
            });
        }
        // A member that isn't a function, as a field, shows its type whole
        let root = both(path.first()?)?;
        let function =
            |ty: TypeId| matches!(self.db.ty(ty), Type::Function(_) | Type::Quantified { .. });
        if function(root.0) || function(root.1) {
            return None;
        }
        let (provided, expected) = pair(root, reversed);
        Some(Explained {
            note: format!("{provided} here, but {expected} in {required}"),
            provided: None,
            required: None,
        })
    }

    /// A note on a parameter one member's list has and the other's can't take,
    /// where the list is at `node`, flipped if its actual side is the required
    /// member's
    fn arity(
        &self,
        matched: &Matched,
        required: &str,
        node: &Node,
        contradiction: Contradiction,
        flipped: bool,
    ) -> Option<Explained> {
        let names = &Scoped {
            db: self.db,
            tables: self.tables,
            unit: self.unit,
            scope: vec![self.id],
        };
        let (actual, expected) = match node.sides? {
            (Some(actual), Some(expected)) => (actual, expected),
            _ => return None,
        };
        let subject = &matched.subject;
        let item =
            |schema: TypeId, index: usize| self.db.schema_item(schema, index, names, Style::Reader);
        let note = match (contradiction, flipped) {
            // The required member is called with an item the provided one
            // doesn't take
            (Contradiction::Excess(index), true) => {
                let item = item(actual, index)?;
                format!("{required} passes {item}, which {subject} doesn't take")
            }
            // The provided member requires an item the required one may not be
            // called with
            (Contradiction::Missing(index), true) => {
                let item = item(expected, index)?;
                format!("{subject} requires {item}, which {required} may not pass")
            }
            _ => return None,
        };
        Some(Explained {
            note,
            provided: None,
            required: None,
        })
    }

    /// A method's declaration and the signature of it a judgment relates, if
    /// declared in a unit at hand: its `overload`, if it has several, or its only
    /// signature. A method with several overloads has none of them without
    /// `overload`, as the solver chooses among them.
    fn local(&self, method: DeclId, overload: Option<usize>) -> Option<(&Decl<'_>, usize)> {
        let decl = self.tables.try_decl(method)?;
        // Its overloads' signatures, in the order the database holds them
        let overloads: Vec<usize> = (0..decl.sig_count())
            .filter(|&sig| Some(sig) != decl.primary_sig())
            .collect();
        let sig = match (overload, overloads.len()) {
            (_, 0) => decl.primary_sig()?,
            (Some(overload), _) => *overloads.get(overload)?,
            (None, 1) => overloads[0],
            (None, _) => return None,
        };
        Some((decl, sig))
    }

    /// The parameter of `decl`'s signature `sig` a parameter list's item at
    /// `index` is for
    fn param<'d>(
        &self,
        decl: &'d Decl<'_>,
        sig: usize,
        schema: TypeId,
        index: usize,
    ) -> Option<ParamView<'d>> {
        let Type::Schema(items) = self.db.ty(schema) else {
            return None;
        };
        let item = items.get(index)?;
        let params = self.params(decl, sig);
        let rest = item.multiplicity == Multiplicity::Repeated;
        let rest_of = |kinds: &[RestKind]| {
            params.iter().copied().find(|param| match *param.kind {
                ParamKind::Rest { kind, .. } => kinds.contains(&kind),
                _ => false,
            })
        };
        match (&item.element, rest) {
            (Element::Positional(_), false) => {
                // A positional item's ordinal among its list's
                let ordinal = items[..index]
                    .iter()
                    .filter(|item| matches!(item.element, Element::Positional(_)))
                    .count();
                params
                    .iter()
                    .copied()
                    .filter(|param| matches!(param.kind, ParamKind::Pos))
                    .nth(ordinal)
            }
            (Element::Positional(_), true) => rest_of(&[RestKind::Pos, RestKind::Mixed]),
            (Element::Keyed { key, .. }, _) => {
                // A keyed item exactly keyed is its key's parameter
                let named = match (self.db.ty(*key), rest) {
                    (Type::Literal(Literal::Sym(key)), false) => {
                        let key = self.db.symbol(*key);
                        params.iter().copied().find(|param| match *param.kind {
                            ParamKind::Key { key: name } => {
                                self.tables.name(decl.unit, name) == key
                            }
                            _ => false,
                        })
                    }
                    _ => None,
                };
                named.or_else(|| rest_of(&[RestKind::Key, RestKind::Mixed]))
            }
            (Element::Include(_) | Element::Map(_), _) => params
                .iter()
                .copied()
                .find(|param| matches!(param.kind, ParamKind::Rest { .. })),
        }
    }

    /// The parameters of `decl`'s signature `sig`, a def's or method's of any unit
    fn params<'d>(&self, decl: &'d Decl<'_>, sig: usize) -> Vec<ParamView<'d>> {
        (decl.header.sigs[sig].located.params.iter())
            .map(|param| ParamView {
                kind: &param.kind,
                name: param.name,
                annot: param.annot,
            })
            .collect()
    }

    /// Where `decl`'s signature `sig`, a def's or method's of any unit, annotates
    /// its input, output and return
    fn annotations(&self, decl: &Decl<'_>, sig: usize) -> [Option<Span>; 3] {
        let located = &decl.header.sigs[sig].located;
        [located.input, located.output, located.ret]
    }

    /// Where `method`'s binder `name` of signature `sig` is bounded, or else named
    fn binder_span(&self, decl: &Decl<'_>, sig: usize, name: &str) -> Option<Span> {
        let header = &decl.header.sigs[sig];
        let slot = (header.binders.iter())
            .position(|binder| self.tables.str(decl.unit, binder.name) == name)?;
        let located = header.located.binders.get(slot)?;
        Some(located.bound.unwrap_or(located.name))
    }

    /// How a note names a parameter list's item at `index`, by the first of
    /// `methods` that names it
    fn parameter<'m>(
        &self,
        methods: impl IntoIterator<Item = &'m Accessor>,
        schema: TypeId,
        index: usize,
        names: &Scoped<'_, '_>,
    ) -> String {
        let Type::Schema(items) = self.db.ty(schema) else {
            return "a parameter".to_owned();
        };
        let Some(item) = items.get(index) else {
            return "a parameter".to_owned();
        };
        // A keyed item exactly keyed names its parameter
        if let Element::Keyed { key, .. } = item.element
            && let Type::Literal(Literal::Sym(key)) = self.db.ty(key)
        {
            return format!("parameter `{}`", self.db.symbol(*key));
        }
        let declared = methods.into_iter().find_map(|method| {
            let decl = self.tables.try_decl(method.decl)?;
            let sig = decl.primary_sig()?;
            let name = self.param(decl, sig, schema, index)?.name?;
            let role = method
                .role
                .map_or_else(String::new, |role| format!("{role} "));
            Some((role, self.tables.name(decl.unit, name).to_owned()))
        });
        let rest = item.multiplicity == Multiplicity::Repeated;
        match (
            declared,
            rest || matches!(item.element, Element::Include(_) | Element::Map(_)),
        ) {
            (Some((role, name)), false) => format!("{role}parameter `{name}`"),
            (Some((role, name)), true) => format!("{role}rest `{name}`"),
            (None, _) => match self.db.schema_item(schema, index, names, Style::Reader) {
                Some(item) => format!("parameter {item}"),
                None => "a parameter".to_owned(),
            },
        }
    }

    /// The name of the binder at `index` of a method's type
    fn binder_name(&self, method: DeclId, index: usize) -> Option<&str> {
        let declaration = self.db.declaration(method);
        let Type::Quantified { binders, .. } = self.db.ty(declaration.ty) else {
            return None;
        };
        // A method's type may leave out binders it has before its own
        let declared = &declaration.binders;
        let lifted = declared.len().checked_sub(binders.len())?;
        Some(self.db.symbol(declared.get(lifted + index)?.name))
    }
}

/// A parameter as a def or method of any unit writes it
#[derive(Clone, Copy)]
struct ParamView<'d> {
    kind: &'d ParamKind,
    name: Option<Name>,
    annot: Option<Span>,
}

/// Where a parameter is named: by its key, if passed by one
fn param_name(param: &ParamView<'_>) -> Option<Span> {
    match *param.kind {
        ParamKind::Key { key } => Some(key.span),
        _ => param.name.map(|name| name.span),
    }
}
