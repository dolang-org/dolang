//! Generic application, omitted-argument completion, defaults, and bounds
//! during population.

use std::{fmt::Write, slice};

use super::{
    super::{Fill, sig},
    BinderKind, BinderRef, DeclId, DeclKind, Group, Kind, Populate, Ref, SiteId, Span, Type,
    TypeExpr, TypeId, TypeKey, TypeParam,
    diag::{BareGeneric, CyclicDefault, MissingTypeArgs},
    rest_items,
};
use crate::typeck::types::{Argument, Database, Element, Multiplicity, SchemaItem};

impl<'t, 'u> Populate<'t, 'u> {
    /// A type declaration applied to type arguments, or named without any, by the
    /// name it is written with and the span of the whole
    pub(super) fn apply(
        &mut self,
        group: Group<'_>,
        decl: DeclId,
        args: Option<&[TypeParam]>,
        (head, span): (&Ref, Span),
        depth: usize,
    ) -> TypeId {
        let tables = self.tables;
        let result = match tables.decl(decl).kind {
            DeclKind::Class | DeclKind::Protocol => Kind::Type,
            _ => {
                tables
                    .alias_kind(decl)
                    .expect("every alias has a kind")
                    .kind
            }
        };
        let base = self.db.intern(Type::Decl(decl));
        let full: Vec<_> = tables
            .lifted(decl)
            .expect("every declaration is lifted")
            .iter()
            .map(|binder| self.binder(group, binder))
            .collect();
        let written = tables.written_binders(decl, 0);
        let binder = |slot| BinderRef { decl, sig: 0, slot };
        let application = |db: &Database, full: Vec<Argument>| match full.is_empty() {
            true => base,
            false => db.intern(Type::Apply {
                base,
                args: full.into(),
                kind: result,
            }),
        };
        let positional = |full: Vec<TypeId>| full.into_iter().map(Argument::Positional).collect();

        if written.len() == 0 {
            // Arguments to what takes none are already diagnosed
            if args.is_some_and(|args| !args.is_empty()) {
                return self.unknown(result);
            }
            return application(self.db, positional(full));
        }
        let args = match args {
            Some(args) => args,
            None => {
                if written
                    .clone()
                    .any(|written| !written.default && !matches!(written.kind, BinderKind::Rest(_)))
                {
                    let name = tables.quote(group.unit, *head);
                    self.report(group.unit, BareGeneric { span, name });
                    return self.unknown(result);
                }
                &[]
            }
        };
        let fills = tables.fill(group.unit, decl, args);
        // An item where a schema's shorthand is expected, or an inclusion where a
        // schema is required, is already diagnosed, and leaves the type unknown
        if fills
            .iter()
            .any(|fill| matches!(fill, Fill::Unfit | Fill::Included(_)))
        {
            return self.unknown(result);
        }

        // Where the arguments after an expansion go is not known until its pack is,
        // so they stay as written
        if fills
            .iter()
            .any(|fill| matches!(fill, Fill::Unknown | Fill::Expand(None)))
        {
            let mut out = positional(full);
            for arg in args {
                let kind_of = |ty: &TypeExpr| tables.kind_of(ty).unwrap_or(Kind::Type);
                out.push(match arg {
                    TypeParam::Pos { quant: None, ty } => {
                        Argument::Positional(self.intern(group, ty, kind_of(ty), depth))
                    }
                    TypeParam::Key {
                        quant: None,
                        key: TypeKey::Sym(name),
                        ty,
                        ..
                    } => Argument::Keyword(
                        self.db.intern_symbol(tables.name(group.unit, *name)),
                        self.intern(group, ty, kind_of(ty), depth),
                    ),
                    _ => {
                        let items = self.items(group, slice::from_ref(arg), true, depth);
                        Argument::Expand(match &items[..] {
                            [
                                SchemaItem {
                                    multiplicity: Multiplicity::Required,
                                    element: Element::Include(schema),
                                },
                            ] => *schema,
                            _ => self.schema(items),
                        })
                    }
                });
            }
            return application(self.db, out);
        }

        let count = written.len();
        let mut given: Vec<Option<TypeId>> = vec![None; count];
        let mut items: Vec<Option<Vec<SchemaItem>>> = vec![None; count];
        // `Foo[T]` for `Foo[{*T}]`, or `Foo[K, V]` for `Foo[{*(K): V}]`
        let mut shorthand = Vec::new();
        let short = tables.shorthand(decl);
        for (arg, fill) in args.iter().zip(fills) {
            match fill {
                Fill::Binder(slot) => {
                    let ty = arg.plain().expect("only a plain argument fills a binder");
                    given[slot] = Some(self.intern(group, ty, self.kind(binder(slot)), depth));
                }
                Fill::Item(slot) => {
                    if let (TypeParam::Pos { quant: None, ty }, Some(_)) = (arg, short) {
                        shorthand.push(self.intern(group, ty, Kind::Type, depth));
                        items[slot].get_or_insert_default();
                        continue;
                    }
                    let item = self.items(group, slice::from_ref(arg), true, depth);
                    items[slot].get_or_insert_default().extend(item);
                }
                Fill::Expand(Some(slot)) => {
                    let more = self.items(group, slice::from_ref(arg), true, depth);
                    items[slot].get_or_insert_default().extend(more);
                }
                // Already diagnosed
                Fill::Excess | Fill::UnknownKeyword => {}
                Fill::Unfit | Fill::Included(_) => unreachable!(),
                Fill::Unknown | Fill::Expand(None) => unreachable!(),
            }
        }
        let short = short.unwrap_or(0);
        match shorthand[..] {
            [] => {}
            [ty] => items[short].get_or_insert_default().insert(
                0,
                Self::item(Multiplicity::Repeated, Element::Positional(ty)),
            ),
            [key, value, ..] => items[short].get_or_insert_default().insert(
                0,
                Self::item(Multiplicity::Repeated, Element::Keyed { key, value }),
            ),
        }

        self.complete(group, decl, full, given, items, span)
    }

    /// Complete an application of a type declaration from the arguments given for
    /// its binders, after those it is lifted over. Omitted arguments take defaults,
    /// which see the arguments before them.
    pub(super) fn complete(
        &mut self,
        group: Group<'_>,
        decl: DeclId,
        mut full: Vec<TypeId>,
        given: Vec<Option<TypeId>>,
        mut items: Vec<Option<Vec<SchemaItem>>>,
        span: Span,
    ) -> TypeId {
        let tables = self.tables;
        let result = match tables.decl(decl).kind {
            DeclKind::Class | DeclKind::Protocol => Kind::Type,
            _ => {
                tables
                    .alias_kind(decl)
                    .expect("every alias has a kind")
                    .kind
            }
        };
        let written: Vec<_> = tables.written_binders(decl, 0).collect();
        let count = written.len();
        let binder = |slot| BinderRef { decl, sig: 0, slot };
        let lifted = full.len();
        let mut placeholder = full.clone();
        placeholder.extend((0..count).map(|slot| self.unknown(self.kind(binder(slot)))));
        let mut missing = Vec::new();
        for slot in 0..count {
            let kind = self.kind(binder(slot));
            let ty = if let Some(ty) = given[slot] {
                ty
            } else if let Some(items) = items[slot].take() {
                // A lone expansion of a schema fills the pack with it as is, so
                // `Foo[...S]` is `Foo` applied to `S` rather than to `{...S}`
                match items[..] {
                    [
                        SchemaItem {
                            element: Element::Include(schema),
                            ..
                        },
                    ] => schema,
                    _ => self.schema(items),
                }
            } else if let Some(default) = self.default(binder(slot)) {
                self.db.substitute(default, &placeholder)
            } else if let BinderKind::Rest(_) = written[slot].kind {
                self.schema(Vec::new())
            } else {
                missing.push(slot);
                self.unknown(kind)
            };
            placeholder[lifted + slot] = ty;
            full.push(ty);
        }
        if !missing.is_empty() {
            let owner = tables.decl(decl).unit;
            let mut names = missing
                .iter()
                .take(3)
                .map(|&slot| format!("`{}`", tables.str(owner, written[slot].name)))
                .collect::<Vec<_>>()
                .join(", ");
            if missing.len() > 3 {
                let _ = write!(names, ", and {} more", missing.len() - 3);
            }
            self.report(group.unit, MissingTypeArgs { span, names });
        }
        let base = self.db.intern(Type::Decl(decl));
        if full.is_empty() {
            return base;
        }
        let args: Vec<_> = full.into_iter().map(Argument::Positional).collect();
        self.db.intern(Type::Apply {
            base,
            args: args.into(),
            kind: result,
        })
    }

    /// The body of a pipe placeholder: its nominee applied to the placeholder's
    /// binders in order, or `Unknown` without one
    pub(super) fn pipe(&mut self, group: Group<'_>, placeholder: DeclId) -> TypeId {
        let Some(nominee) = self.tables.nominated[&placeholder] else {
            return self.unknown(Kind::Type);
        };
        let mut given = vec![None; self.tables.binder_count(nominee, 0)];
        for (slot, filled) in sig::positional(self.tables, nominee)
            .into_iter()
            .enumerate()
            .take(self.tables.binder_count(placeholder, 0))
        {
            let binder = BinderRef {
                decl: placeholder,
                sig: 0,
                slot,
            };
            given[filled] = Some(self.binder(group, binder));
        }
        let items = vec![None; given.len()];
        let span = self
            .tables
            .decl(placeholder)
            .name_span()
            .expect("a designated declaration is named");
        self.complete(group, nominee, Vec::new(), given, items, span)
    }

    /// A binder's default, interned in its declaration's group
    pub(super) fn default(&mut self, binder: BinderRef) -> Option<TypeId> {
        let tables = self.tables;
        // A typelib's binder's default is installed with its declaration, after
        // the binders it is lifted over
        if !tables.decl(binder.decl).is_sourced() {
            let decl = (tables.sig_decl((binder.decl, binder.sig))).unwrap_or(binder.decl);
            let Type::Quantified { binders, .. } = self.db.ty(self.db.declaration(decl).ty) else {
                return None;
            };
            let lifted = tables.lifted(binder.decl).map_or(0, |lifted| lifted.len());
            return binders.get(lifted + binder.slot)?.default;
        }
        let written = &tables.binders(binder.decl, binder.sig)[binder.slot];
        let default = written.default?;
        match self.defaults.get(&binder) {
            Some(Some(ty)) => return Some(*ty),
            // A default that refers to its own binder through an application, such
            // as `:Rest @ Foo[S] = Foo[S]`, whose omitted `Rest` is this default
            // again. Tying the knot is #1756; until then, it is an error.
            Some(None) => {
                let unit = tables.decl(binder.decl).unit;
                let span = tables.site(default).ty.span();
                let name = tables.name(unit, written.name).to_owned();
                self.report(unit, CyclicDefault { span, name });
                return Some(self.unknown(self.kind(binder)));
            }
            None => {}
        }
        self.defaults.insert(binder, None);
        let unit = tables.decl(binder.decl).unit;
        let group = self.scope(Some((binder.decl, binder.sig)), unit);
        let pattern = self.pattern.take();
        let ty = self.site(group, default, self.kind(binder), 0);
        self.pattern = pattern;
        self.defaults.insert(binder, Some(ty));
        Some(ty)
    }

    /// A binder's bound. A variadic binder's bound may bound each item rather than
    /// the whole pack.
    pub(super) fn bound(&mut self, group: Group<'_>, binder: BinderRef, site: SiteId) -> TypeId {
        let (group, ty) = self.enter(group, site);
        let kind = self.kind(binder);
        let written = &self.tables.binders(binder.decl, binder.sig)[binder.slot];
        let unit = self.tables.decl(binder.decl).unit;
        let group = Group { unit, ..group };
        match written.kind {
            BinderKind::Rest(rest) if self.tables.kind_of(ty) != Some(Kind::Schema) => {
                let item = self.intern(group, ty, Kind::Type, 0);
                let items = rest_items(rest, item, self.sym());
                self.schema(items)
            }
            _ => self.intern(group, ty, kind, 0),
        }
    }
}
