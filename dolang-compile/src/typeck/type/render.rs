//! Rendering types as text, for judgments, diagnostics and traces.
//!
//! The environment a type is rendered in answers questions of fact about it, as
//! [`Names`]; a [`Style`] decides what of it is shown.

use std::{
    borrow::Cow,
    cell::Cell,
    convert::Infallible,
    fmt::{self, Write},
};

use dolang_util::sort::SortDyn;
use rustc_hash::FxHashMap;

use super::{
    Argument, Binder, BinderOrigin, Binding, BoundRef, Database, DeclId, DeclKind, Element,
    FieldAccess, Function, Intrinsic, Kind, Literal, Mapping, MemberKey, Multiplicity, Rest,
    Restriction, SchemaItem, Type, TypeId, UnionMember, Variance,
};

/// What the environment a type is rendered in knows about it
pub(crate) trait Names {
    /// A declaration's qualified name, including a signature declaration's
    fn declaration(&self, id: DeclId) -> Cow<'_, str>;
    /// The collection a declaration's applications are written as, if any
    fn collection(&self, id: DeclId) -> Option<Collection>;
    /// Whether `decl`'s binders are in scope, so its rigids are named bare
    fn in_scope(&self, _decl: DeclId) -> bool {
        false
    }
    /// How source at the site a type is written for names a declaration, if it
    /// can (see [`Style::Source`])
    fn spelled(&self, _id: DeclId) -> Option<Cow<'_, str>> {
        None
    }
    /// How source at that site names a `std` item a type is written with
    /// though no declaration of it refers there, such as `Value` or `Unknown`
    fn builtin(&self, name: &'static str) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(name))
    }
}

/// A declaration's name and the collection its applications are written as
pub(crate) type Label = (Box<str>, Option<Collection>);

/// The names of a database's declarations, owned, by [`DeclId`]
pub(crate) struct Labels(Box<[Label]>);

impl FromIterator<Label> for Labels {
    fn from_iter<I: IntoIterator<Item = Label>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl Names for Labels {
    fn declaration(&self, id: DeclId) -> Cow<'_, str> {
        Cow::Borrowed(&self.0[id.index()].0)
    }

    fn collection(&self, id: DeclId) -> Option<Collection> {
        self.0[id.index()].1
    }
}

/// A class whose applications have a literal form
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Collection {
    /// `(A, B)`
    Tuple,
    /// `(k: A, B)`
    Pack,
}

/// What a rendered type shows
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// Everything, as interned
    Full,
    /// As a reader would write it: a rigid by its binder's name, an omitted
    /// channel's by its role, and a function's channels left out where they're
    /// omitted channels' or `Value`, as a function type written outside a
    /// signature takes. Lifted arguments are left out.
    Reader,
    /// As [`Style::Reader`], but with every function's channels shown, to tell
    /// apart types only they do
    Channels,
    /// As [`Style::Reader`], but as an annotation at some site writes it: a
    /// declaration as [`Names::spelled`] says the site names it, a rigid by its
    /// binder's name alone, and an erased argument as what bounds it where it
    /// varies. A type with a part no annotation can write has no rendering.
    Source,
}

/// A type as the subject of a diagnostic's sentence
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Shown {
    Type(String),
    /// The rigid of a function's omitted channel, which no type names
    Channel {
        /// The function's declaration
        owner: String,
        input: bool,
        bound: Option<String>,
    },
}

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Shown::Type(ty) => write!(f, "`{ty}`"),
            Shown::Channel {
                owner,
                input,
                bound,
            } => {
                let role = if *input { "input" } else { "output" };
                write!(f, "the {role} of `{owner}`")?;
                match bound {
                    Some(bound) => write!(f, " (`{bound}`)"),
                    None => Ok(()),
                }
            }
        }
    }
}

impl Database {
    /// A member's name as a class body writes it: a special one in parentheses
    pub(crate) fn member_name(&self, key: MemberKey) -> String {
        let name = self.symbol(key.name);
        match key.special {
            true => format!("({name})"),
            false => name.to_owned(),
        }
    }

    /// A closed type
    pub(crate) fn render(&self, ty: TypeId, names: &dyn Names, style: Style) -> String {
        self.render_in(ty, &[], names, style)
    }

    /// A closed type of the declaration `decl`, its binders named as the
    /// declaration names them, unless its lifted binders are already applied.
    /// Binders it has before the declaration's, as a constructor has its
    /// class's, are named as any quantifier's are.
    pub(crate) fn render_declared(
        &self,
        decl: DeclId,
        ty: TypeId,
        names: &dyn Names,
        style: Style,
    ) -> String {
        let sources = &self.declaration(decl).binders;
        let mut declared: Vec<String> = sources
            .iter()
            .map(|binder| self.symbol(binder.name).to_owned())
            .collect();
        match self.ty(ty) {
            Type::Quantified { binders, body } => {
                if binders.len() < declared.len() {
                    let lifted = sources
                        .iter()
                        .take_while(|binder| binder.origin == BinderOrigin::Lifted)
                        .count();
                    if binders.len() + lifted != declared.len() {
                        return self.render(ty, names, style);
                    }
                    declared.drain(..lifted);
                }
                let renderer = Renderer::new(self, names, style);
                let naming = Naming {
                    names: &[],
                    depth: 0,
                    groups: None,
                };
                let mut out = String::new();
                renderer.quantified(binders, *body, &declared, naming, &mut out);
                out
            }
            _ => self.render(ty, names, style),
        }
    }

    /// A schema's top-level item as a diagnostic names it: quoted without the
    /// schema's braces, and called positional if it is
    pub(crate) fn schema_item(
        &self,
        schema: TypeId,
        index: usize,
        names: &dyn Names,
        style: Style,
    ) -> Option<String> {
        let Type::Schema(items) = self.ty(schema) else {
            return None;
        };
        let item = items.get(index)?;
        let positional = matches!(item.element, Element::Positional(_));
        let single = self.intern(Type::Schema(vec![item.clone()].into()));
        let rendered = self.render(single, names, style);
        let inner = rendered.strip_prefix('{')?.strip_suffix('}')?;
        Some(match positional {
            true => format!("positional `{inner}`"),
            false => format!("`{inner}`"),
        })
    }

    /// A closed type as the subject of a diagnostic's sentence: an omitted
    /// channel's rigid is described, unless `style` shows everything
    pub(crate) fn subject(&self, ty: TypeId, names: &dyn Names, style: Style) -> Shown {
        if style != Style::Full
            && let Type::Rigid { decl, slot, .. } = *self.ty(ty)
            && let Some(input) = self.channel(decl, slot)
        {
            let bound = match self.ty(self.declaration(decl).ty) {
                Type::Quantified { binders, .. } => binders[usize::from(slot)].bound,
                _ => None,
            };
            return Shown::Channel {
                owner: names.declaration(decl).into_owned(),
                input,
                bound: bound.map(|bound| {
                    let bound = self.substitute(bound, &self.rigids(decl));
                    self.render(bound, names, style)
                }),
            };
        }
        Shown::Type(self.render(ty, names, style))
    }

    /// The closed types a diagnostic sets against each other, with every channel
    /// shown if nothing else tells them apart
    pub(crate) fn pair(
        &self,
        found: TypeId,
        expected: TypeId,
        names: &dyn Names,
        style: Style,
    ) -> (Shown, Shown) {
        let pair = (
            self.subject(found, names, style),
            self.subject(expected, names, style),
        );
        match style {
            Style::Reader if pair.0 == pair.1 => self.pair(found, expected, names, Style::Channels),
            _ => pair,
        }
    }

    /// Whether `decl`'s binder `slot` stands for an omitted channel, and if so
    /// whether its input
    fn channel(&self, decl: DeclId, slot: u16) -> Option<bool> {
        let declaration = self.declaration(decl);
        let Type::Quantified { binders, .. } = self.ty(declaration.ty) else {
            return None;
        };
        if binders.get(usize::from(slot))?.binding != Binding::Implicit {
            return None;
        }
        let source = declaration.binders.get(usize::from(slot))?;
        Some(self.symbol(source.name) == "<")
    }

    /// A type with the binders of the group it is interpreted in named by `binders`
    pub(crate) fn render_in(
        &self,
        ty: TypeId,
        binders: &[String],
        names: &dyn Names,
        style: Style,
    ) -> String {
        let renderer = Renderer::new(self, names, style);
        let naming = Naming {
            names: binders,
            depth: 0,
            groups: None,
        };
        let mut out = String::new();
        renderer.render_into(ty, naming, &mut out);
        out
    }

    /// A type with the binders of its group named by `binders`, as an
    /// annotation writes it (see [`Style::Source`]), if one can. Braces are a
    /// schema, never a type, so a schema has none.
    pub(crate) fn written(
        &self,
        ty: TypeId,
        binders: &[String],
        names: &dyn Names,
    ) -> Option<String> {
        if matches!(self.ty(ty), Type::Schema(_)) {
            return None;
        }
        let renderer = Renderer::new(self, names, Style::Source);
        // What it's written as is what the site's binding holds
        renderer.position.set(Variance::Covariant);
        let naming = Naming {
            names: binders,
            depth: 0,
            groups: None,
        };
        let mut out = String::new();
        renderer.render_into(ty, naming, &mut out);
        (!renderer.unwritable.get()).then_some(out)
    }

    /// `ty` with each function's channel left out where it's an implicit binder of
    /// the group `depth` groups out, as `implicit` says of its slot
    pub(crate) fn without_channels(
        &self,
        ty: TypeId,
        implicit: &dyn Fn(u16) -> bool,
        depth: u32,
    ) -> TypeId {
        self.without_channels_inner(ty, implicit, depth, &mut FxHashMap::default())
    }

    fn without_channels_inner(
        &self,
        ty: TypeId,
        implicit: &dyn Fn(u16) -> bool,
        depth: u32,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
    ) -> TypeId {
        if self.open_groups(ty) <= depth {
            return ty;
        }
        if let Some(&result) = memo.get(&(ty, depth)) {
            return result;
        }
        let mut changed = false;
        let Ok(mut node) = self.ty(ty).map_children(|child, groups| {
            let next = self.without_channels_inner(child, implicit, depth + groups, memo);
            changed |= next != child;
            Ok::<_, Infallible>(next)
        });
        if let Type::Function(function) = &mut node {
            for channel in [&mut function.input, &mut function.output] {
                if let Some(id) = *channel
                    && let Type::Bound { reference, .. } = *self.ty(id)
                    && u32::from(reference.depth) == depth
                    && implicit(reference.slot)
                {
                    *channel = None;
                    changed = true;
                }
            }
        }
        let result = if changed { self.intern(node) } else { ty };
        memo.insert((ty, depth), result);
        result
    }
}

struct Renderer<'a> {
    db: &'a Database,
    names: &'a dyn Names,
    style: Style,
    /// The variance of the position of the type rendered next, which
    /// [`Style::Source`] writes an erased argument by. Rendering a type takes it,
    /// leaving its parts invariant unless they're given another.
    position: Cell<Variance>,
    /// Whether [`Style::Source`] met a part no annotation can write
    unwritable: Cell<bool>,
}

impl<'a> Renderer<'a> {
    fn new(db: &'a Database, names: &'a dyn Names, style: Style) -> Self {
        Self {
            db,
            names,
            style,
            position: Cell::new(Variance::Invariant),
            unwritable: Cell::new(false),
        }
    }

    /// Whether a declaration's name names a type
    fn typed(&self, id: DeclId) -> bool {
        matches!(
            self.db.declaration(id).source.kind,
            DeclKind::Class | DeclKind::Protocol | DeclKind::OpaqueAlias | DeclKind::Alias
        )
    }

    /// Marks the type unwritable if it's rendered as source
    fn unwritable(&self) {
        if self.style == Style::Source {
            self.unwritable.set(true);
        }
    }

    /// Renders `ty` at a position of variance `variance` within the current
    /// type's, `here`
    fn at(
        &self,
        here: Variance,
        variance: Variance,
        ty: TypeId,
        naming: Naming<'_>,
        out: &mut String,
    ) {
        self.position.set(here.compose(variance));
        self.render_into(ty, naming, out);
    }

    /// The class a projecting intrinsic is applied as: its designated declaration,
    /// or its bare name where none is designated
    fn head(&self, intrinsic: Intrinsic, naming: Naming<'_>, out: &mut String) {
        match self.db.intrinsic(intrinsic) {
            Some(ty) => self.render_into(ty, naming, out),
            None => {
                let _ = write!(out, "{intrinsic:?}");
            }
        }
    }

    /// A `std` item's name, as source at the site spells it under
    /// [`Style::Source`]
    fn builtin(&self, name: &'static str, out: &mut String) {
        if self.style != Style::Source {
            return out.push_str(name);
        }
        match self.names.builtin(name) {
            Some(spelled) => out.push_str(&spelled),
            None => {
                self.unwritable();
                out.push_str(name)
            }
        }
    }

    /// A metatype or implementation of a class or its application, rendered by
    /// `render_instance` without interning it
    fn metatype(
        &self,
        meta: bool,
        naming: Naming<'_>,
        out: &mut String,
        render_instance: impl FnOnce(&mut String),
    ) {
        let intrinsic = match meta {
            true => Intrinsic::Meta,
            false => Intrinsic::Impl,
        };
        let Some(base) = self.db.intrinsic(intrinsic) else {
            self.unwritable();
            out.push_str(match meta {
                true => "<type ",
                false => "<impl ",
            });
            self.position.set(Variance::Invariant);
            render_instance(out);
            out.push('>');
            return;
        };
        self.render_into(base, naming, out);
        out.push('[');
        self.position.set(Variance::Invariant);
        render_instance(out);
        out.push(']');
    }

    fn render_decl(&self, id: DeclId, out: &mut String) {
        // A function's own type, which its name has, names no type
        if self.style == Style::Source {
            match self.names.spelled(id) {
                Some(name) if self.typed(id) => out.push_str(&name),
                _ => {
                    self.unwritable();
                    out.push_str(&self.names.declaration(id));
                }
            }
        } else {
            out.push_str(&self.names.declaration(id));
        }
    }

    fn render_apply(
        &self,
        base: TypeId,
        args: &[Argument],
        here: Variance,
        naming: Naming<'_>,
        out: &mut String,
    ) {
        let db = self.db;
        if let Type::Decl(id) = db.ty(base)
            && self.collection(*id, args, naming, out)
        {
            return;
        }
        self.render_into(base, naming, out);
        self.render_apply_args(db.ty(base), args, here, naming, out);
    }

    fn render_apply_decl(
        &self,
        id: DeclId,
        args: &[Argument],
        naming: Naming<'_>,
        out: &mut String,
    ) {
        if self.collection(id, args, naming, out) {
            return;
        }
        self.render_decl(id, out);
        let base = Type::Decl(id);
        self.render_apply_args(&base, args, Variance::Invariant, naming, out);
    }

    fn render_apply_args(
        &self,
        base: &Type,
        args: &[Argument],
        here: Variance,
        naming: Naming<'_>,
        out: &mut String,
    ) {
        let db = self.db;
        // Lifted arguments are marked
        let lifted = match base {
            Type::Decl(id) => db
                .declaration(*id)
                .binders
                .iter()
                .take_while(|binder| binder.origin == BinderOrigin::Lifted)
                .count(),
            _ => 0,
        };
        let binders: &[Binder] = match base {
            Type::Decl(id) => match db.ty(db.declaration(*id).ty) {
                Type::Quantified { binders, .. } if binders.len() == args.len() => binders,
                _ => &[],
            },
            _ => &[],
        };
        // A keyword binder's argument is named, and trailing arguments equal
        // to their binders' defaults are left out
        let mut shown = args.len();
        if let Some(given) = args
            .iter()
            .map(|arg| match *arg {
                Argument::Positional(ty) => Some(ty),
                _ => None,
            })
            .collect::<Option<Vec<TypeId>>>()
        {
            while shown > lifted
                && let Some(default) = binders.get(shown - 1).and_then(|b| b.default)
                && if db.open_groups(default) == 0 {
                    default == given[shown - 1]
                } else {
                    db.substitute(default, &given) == given[shown - 1]
                }
            {
                shown -= 1;
            }
        }
        // The argument for a lone positional schema binder is written as its
        // only item's element when that item repeats
        let mut positional = binders
            .iter()
            .enumerate()
            .skip(lifted)
            .filter(|(_, binder)| !matches!(binder.binding, Binding::Keyword(_)));
        let schema = match (positional.next(), positional.next()) {
            (Some((index, binder)), None)
                if binder.kind == Kind::Schema && binder.binding == Binding::Positional =>
            {
                Some(index)
            }
            _ => None,
        };
        let mut shown_args = Vec::new();
        for (index, arg) in args.iter().enumerate().take(shown) {
            let mut out = String::new();
            if index < lifted {
                match self.style {
                    Style::Full => out.push('^'),
                    Style::Reader | Style::Channels | Style::Source => continue,
                }
            }
            let binder = binders.get(index);
            let variance = binder.map_or(Variance::Invariant, |binder| binder.variance);
            let within = here.compose(variance);
            match arg {
                Argument::Positional(ty) => match binder.map(|binder| binder.binding) {
                    Some(Binding::Keyword(name)) => {
                        let _ = write!(out, "{}: ", db.symbol(name));
                        self.at(here, variance, *ty, naming, &mut out)
                    }
                    Some(Binding::Rest(_)) if index >= lifted => {
                        if let Some(items) = self.flat(*ty) {
                            shown_args.extend(self.arguments(&items, within, naming));
                            continue;
                        }
                        // A pack that isn't written out, such as a binder,
                        // expands into the arguments
                        self.expansion(*ty, naming, &mut out)
                    }
                    _ if schema == Some(index)
                        && let Some(element) = self.repeated(*ty) =>
                    {
                        match element {
                            Element::Keyed { key, value } => {
                                self.at(here, variance, key, naming, &mut out);
                                out.push_str(", ");
                                self.at(here, variance, value, naming, &mut out);
                            }
                            Element::Positional(ty) | Element::Include(ty) => {
                                self.at(here, variance, ty, naming, &mut out)
                            }
                            Element::Map(_) => unreachable!("a mapping is required"),
                        }
                    }
                    _ => self.at(here, variance, *ty, naming, &mut out),
                },
                Argument::Keyword(name, ty) => {
                    let _ = write!(out, "{}: ", db.symbol(*name));
                    self.render_into(*ty, naming, &mut out);
                }
                Argument::Expand(ty) => {
                    // Items that would read as plain arguments stay in
                    // their schema
                    if let Some(items) = self.flat(*ty)
                        && !items.iter().any(|item| self.plain(item))
                    {
                        let invariant = Variance::Invariant;
                        shown_args.extend(self.arguments(&items, invariant, naming));
                        continue;
                    }
                    self.expansion(*ty, naming, &mut out);
                }
            }
            shown_args.push(out);
        }
        // Nothing is shown of only lifted arguments
        if lifted > 0 && shown == lifted && self.style != Style::Full {
            return;
        }
        // Nor of only defaults
        if shown == 0 {
            return;
        }
        out.push('[');
        out.push_str(&shown_args.join(", "));
        out.push(']');
    }

    fn render_into(&self, ty: TypeId, naming: Naming<'_>, out: &mut String) {
        let db = self.db;
        let here = self.position.replace(Variance::Invariant);
        match db.ty(ty) {
            Type::Top => self.builtin("Value", out),
            Type::Unknown(Kind::Type) => self.builtin("Unknown", out),
            Type::Unknown(Kind::Schema) => {
                self.unwritable();
                out.push_str("Unknown{}")
            }
            Type::Unsupported {
                kind: Kind::Type, ..
            } => {
                self.unwritable();
                out.push_str("Unsupported")
            }
            Type::Unsupported {
                kind: Kind::Schema, ..
            } => {
                self.unwritable();
                out.push_str("Unsupported{}")
            }
            // Freshness is the checker's concern, not the reader's
            Type::Literal(literal) | Type::Fresh(literal) => {
                let _ = match literal {
                    Literal::Nil => write!(out, "nil"),
                    Literal::Bool(value) => write!(out, "{value}"),
                    Literal::Int(value) => write!(out, "{value}"),
                    // `$` would interpolate
                    Literal::Str(value) => {
                        write!(out, "{}", format!("{value:?}").replace('$', "\\$"))
                    }
                    Literal::Sym(sym) => write!(out, ":{}:", db.symbol(*sym)),
                };
            }
            Type::Decl(id) => self.render_decl(*id, out),
            &Type::Meta(id) | &Type::Impl(id) => {
                let meta = matches!(db.ty(ty), Type::Meta(_));
                self.metatype(meta, naming, out, |out| self.render_decl(id, out));
            }
            // Where it varies, an erased argument is written as what bounds it
            Type::Star(_) if self.style == Style::Source => match here {
                Variance::Covariant => self.builtin("Value", out),
                Variance::Contravariant => self.builtin("Never", out),
                Variance::Invariant => {
                    self.unwritable();
                    out.push('*')
                }
            },
            Type::Star(_) => out.push('*'),
            Type::Rigid { decl, slot, .. } => self.rigid(*decl, *slot, out),
            Type::Bound { reference, .. } => match naming.name(*reference) {
                Some(name) => out.push_str(name),
                None => {
                    self.unwritable();
                    let _ = write!(out, "#{}.{}", reference.depth, reference.slot);
                }
            },
            Type::Apply { base, args, .. } => {
                // A metatype's or implementation's application is spelled
                // around its class's
                if let &Type::Meta(id) | &Type::Impl(id) = db.ty(*base) {
                    let meta = matches!(db.ty(*base), Type::Meta(_));
                    self.metatype(meta, naming, out, |out| {
                        self.render_apply_decl(id, args, naming, out)
                    });
                    return;
                }
                self.render_apply(*base, args, here, naming, out);
            }
            // Its signatures, any of which it's called as
            Type::Overloaded { overloads, .. } => {
                self.unwritable();
                for (index, &overload) in overloads.iter().enumerate() {
                    if index != 0 {
                        out.push_str(" & ");
                    }
                    out.push('(');
                    self.render_into(overload, naming, out);
                    out.push(')');
                }
            }
            Type::Union(members) => {
                if members.is_empty() {
                    self.builtin("Never", out);
                }
                // Members are interned in ID order, which isn't stable across runs
                let mut rendered: Vec<String> = members
                    .iter()
                    .map(|member| {
                        let mut out = String::new();
                        match member {
                            // A function's result would take the members after it
                            UnionMember::Type(ty)
                                if matches!(
                                    db.ty(*ty),
                                    Type::Function(_) | Type::Quantified { .. }
                                ) =>
                            {
                                out.push('(');
                                self.at(here, Variance::Covariant, *ty, naming, &mut out);
                                out.push(')');
                            }
                            UnionMember::Type(ty) => {
                                self.at(here, Variance::Covariant, *ty, naming, &mut out)
                            }
                            UnionMember::Expand(ty) => {
                                out.push_str("...");
                                self.render_into(*ty, naming, &mut out);
                            }
                            UnionMember::Keys(ty)
                            | UnionMember::IndexKeys(ty)
                            | UnionMember::Values(ty)
                            | UnionMember::Entries(ty)
                            | UnionMember::PushItem(ty) => {
                                let head = match member {
                                    UnionMember::Keys(_) => Intrinsic::Keys,
                                    UnionMember::IndexKeys(_) => Intrinsic::IndexKeys,
                                    UnionMember::Values(_) => Intrinsic::Values,
                                    UnionMember::PushItem(_) => Intrinsic::PushItem,
                                    _ => Intrinsic::Entries,
                                };
                                self.head(head, naming, &mut out);
                                out.push_str("[...");
                                self.render_into(*ty, naming, &mut out);
                                out.push(']');
                            }
                            UnionMember::IndexItem(schema, key)
                            | UnionMember::AssignItem(schema, key)
                            | UnionMember::InsertItem(schema, key) => {
                                let head = match member {
                                    UnionMember::IndexItem(..) => Intrinsic::IndexItem,
                                    UnionMember::AssignItem(..) => Intrinsic::AssignItem,
                                    _ => Intrinsic::InsertItem,
                                };
                                self.head(head, naming, &mut out);
                                out.push('[');
                                self.render_into(*schema, naming, &mut out);
                                out.push_str(", ");
                                self.render_into(*key, naming, &mut out);
                                out.push(']');
                            }
                        }
                        out
                    })
                    .collect();
                rendered.sort_dyn();
                out.push_str(&rendered.join(" | "));
            }
            // A function takes its parameters and ambient channels
            // contravariantly, and gives its result covariantly
            Type::Function(func) => {
                let params = here.compose(Function::PARAMS_VARIANCE);
                if let Some(param) = self.lone_param(func, params, naming) {
                    out.push_str(&param);
                    out.push_str(" -> ");
                    self.at(here, Function::RESULT_VARIANCE, func.result, naming, out);
                    return;
                }
                out.push('(');
                self.items(func.params, Keys::Sym, params, naming, out);
                for (sigil, channel) in [('<', func.input), ('>', func.output)] {
                    if let Some(channel) = channel
                        && !self.omits(channel)
                    {
                        if !out.ends_with('(') {
                            out.push_str(", ");
                        }
                        out.push(sigil);
                        self.at(here, Function::PARAMS_VARIANCE, channel, naming, out);
                    }
                }
                out.push(')');
                out.push_str(" -> ");
                self.at(here, Function::RESULT_VARIANCE, func.result, naming, out);
            }
            Type::Schema(_) => {
                out.push('{');
                self.items(ty, Keys::Value, here, naming, out);
                out.push('}');
            }
            Type::Quantified { binders, body } => {
                self.position.set(here);
                self.quantified(binders, *body, &[], naming, out)
            }
            Type::Restricted {
                schema,
                restriction,
            } => {
                let head = match restriction {
                    Restriction::Deletable(_) => Intrinsic::Deletable,
                    Restriction::Clearable => Intrinsic::Clearable,
                };
                self.head(head, naming, out);
                out.push('[');
                self.render_into(*schema, naming, out);
                if let Some(key) = restriction.key() {
                    out.push_str(", ");
                    self.render_into(key, naming, out);
                }
                out.push(']');
            }
            Type::Fields { target, access } => {
                let head = match access {
                    FieldAccess::Read => Intrinsic::Fields,
                    FieldAccess::Write => Intrinsic::MutFields,
                };
                self.head(head, naming, out);
                out.push('[');
                self.render_into(*target, naming, out);
                out.push(']');
            }
            Type::Repeat { item, count } => {
                self.head(Intrinsic::Repeat, naming, out);
                out.push('[');
                self.render_into(*item, naming, out);
                out.push_str(", ");
                self.render_into(*count, naming, out);
                out.push(']');
            }
        }
    }

    /// A quantified type, its last binders named by `declared` and the others
    /// made up. Its implicit channels are left out, as they were written, and so
    /// are its implicit binders.
    fn quantified(
        &self,
        binders: &[Binder],
        body: TypeId,
        declared: &[String],
        naming: Naming<'_>,
        out: &mut String,
    ) {
        let db = self.db;
        let here = self.position.replace(Variance::Invariant);
        let body = if binders
            .iter()
            .any(|binder| binder.binding == Binding::Implicit)
        {
            let implicit = |slot: u16| binders[usize::from(slot)].binding == Binding::Implicit;
            db.without_channels(body, &implicit, 0)
        } else {
            body
        };
        if binders.is_empty() {
            return self.at(here, Variance::Covariant, body, naming, out);
        }
        let offset = binders.len() - declared.len();
        let (mut next_type, mut next_schema) = (1, 1);
        let mut listed = Vec::new();
        let names = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                let name = match binder.binding {
                    Binding::Implicit => return None,
                    _ if slot >= offset => declared[slot - offset].clone(),
                    Binding::Keyword(name) => db.symbol(name).to_owned(),
                    // A schema binder is named as a schema, each kind counted apart
                    _ => loop {
                        let (prefix, next) = match binder.kind {
                            Kind::Type => ("T", &mut next_type),
                            Kind::Schema => ("S", &mut next_schema),
                        };
                        let name = format!("{prefix}{next}");
                        *next += 1;
                        if !naming.taken(&name) && !declared.contains(&name) {
                            break name;
                        }
                    },
                };
                let sigil = match binder.binding {
                    Binding::Keyword(_) => ":",
                    Binding::Rest(Rest::All) => "...",
                    Binding::Rest(Rest::Positional) => "*",
                    Binding::Rest(Rest::Keyed) => "**",
                    _ => "",
                };
                listed.push((slot, format!("{sigil}{name}")));
                Some(name)
            })
            .collect();
        let group = Group {
            depth: naming.depth + 1,
            names,
            outer: naming.groups,
        };
        let within = naming.within(&group);
        if !listed.is_empty() {
            out.push_str("@[");
            for (index, (slot, name)) in listed.into_iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                out.push_str(&name);
                // A bound or default may refer to the group's own binders
                let binder = &binders[slot];
                if let Some(bound) = binder.bound {
                    out.push_str(" @ ");
                    self.render_into(bound, within, out);
                }
                if let Some(default) = binder.default {
                    out.push_str(" = ");
                    self.render_into(default, within, out);
                }
            }
            out.push_str("] ");
        }
        self.at(here, Variance::Covariant, body, within, out);
    }

    /// A rigid: everything shows its slot; a reader sees its binder's name, or
    /// for an omitted channel's, its role
    fn rigid(&self, decl: DeclId, slot: u16, out: &mut String) {
        let db = self.db;
        let owner = self.names.declaration(decl);
        if self.style == Style::Full {
            let _ = write!(out, "{owner}.#{slot}");
        } else if let Some(input) = db.channel(decl, slot) {
            self.unwritable();
            let role = if input { "input" } else { "output" };
            let _ = write!(out, "({role} of {owner})");
        } else if let Some(binder) = db.declaration(decl).binders.get(usize::from(slot)) {
            let name = db.symbol(binder.name);
            // A rigid is only seen while its declaration is checked, within it
            match self.style == Style::Source || self.names.in_scope(decl) {
                true => out.push_str(name),
                false => {
                    let _ = write!(out, "{owner}.{name}");
                }
            }
        } else {
            self.unwritable();
            let _ = write!(out, "{owner}.#{slot}");
        }
    }

    /// A function's only parameter, rendered at `position`, if it can go
    /// without `()`: it takes one positional item and shows no channel, and the
    /// item's type is written compactly. Anything else, such as a union or a
    /// tuple, would need parentheses that read just as the list's do.
    fn lone_param(
        &self,
        func: &Function,
        position: Variance,
        naming: Naming<'_>,
    ) -> Option<String> {
        if [func.input, func.output]
            .into_iter()
            .flatten()
            .any(|channel| !self.omits(channel))
        {
            return None;
        }
        let items = self.flat(func.params)?;
        let [item] = items.as_slice() else {
            return None;
        };
        let (Multiplicity::Required, &Element::Positional(ty)) = (item.multiplicity, &item.element)
        else {
            return None;
        };
        match self.db.ty(ty) {
            Type::Function(_) | Type::Quantified { .. } => return None,
            Type::Union(members) if !members.is_empty() => return None,
            _ => {}
        }
        let mut out = String::new();
        self.at(position, Variance::Covariant, ty, naming, &mut out);
        // A collection's literal would read as the list, and signatures and a
        // metatype with no class to spell it are written with spaces
        (!out.starts_with(['(', '<'])).then_some(out)
    }

    /// Whether a function's channel is left out (see [`Style::Reader`])
    fn omits(&self, channel: TypeId) -> bool {
        let db = self.db;
        matches!(self.style, Style::Reader | Style::Source)
            && match *db.ty(channel) {
                Type::Rigid { decl, slot, .. } => db.channel(decl, slot).is_some(),
                _ => channel == db.top(),
            }
    }

    /// An application of a collection class in its literal form, if it has one
    fn collection(
        &self,
        id: DeclId,
        args: &[Argument],
        naming: Naming<'_>,
        out: &mut String,
    ) -> bool {
        let Some(collection) = self.names.collection(id) else {
            return false;
        };
        let [Argument::Positional(arg)] = *args else {
            return false;
        };
        let Some(items) = self.flat(arg) else {
            return false;
        };
        let keyed = items
            .iter()
            .any(|item| matches!(item.element, Element::Keyed { .. }));
        let (open, close) = match collection {
            Collection::Tuple => match *items {
                _ if keyed => return false,
                // A lone item would be grouping
                [ref item] if item.multiplicity == Multiplicity::Required => match item.element {
                    Element::Positional(_) => ("(", ",)"),
                    _ => return false,
                },
                _ => ("(", ")"),
            },
            // Only an explicitly keyed item makes parentheses a `Pack`
            Collection::Pack if keyed => ("(", ")"),
            Collection::Pack => return false,
        };
        out.push_str(open);
        let here = self.position.replace(Variance::Invariant);
        self.item_list(&items, Keys::Sym, here, naming, out);
        out.push_str(close);
        true
    }

    /// The element of a literal schema's only item, if it repeats and isn't an
    /// inclusion
    fn repeated(&self, ty: TypeId) -> Option<Element> {
        match self.flat(ty)?.as_slice() {
            [item]
                if item.multiplicity == Multiplicity::Repeated
                    && !matches!(item.element, Element::Include(_)) =>
            {
                Some(item.element.clone())
            }
            _ => None,
        }
    }

    /// A schema expanded among type arguments: a mapping as its pattern
    fn expansion(&self, ty: TypeId, naming: Naming<'_>, out: &mut String) {
        out.push_str("...");
        match self.db.mapping(ty) {
            Some(mapping) => self.pattern(mapping, naming, out),
            None => self.render_into(ty, naming, out),
        }
    }

    /// A literal schema's items, with the items of the literal schemas it
    /// includes in place of their inclusions
    fn flat(&self, ty: TypeId) -> Option<Vec<SchemaItem>> {
        let Type::Schema(items) = self.db.ty(ty) else {
            return None;
        };
        let mut flat = Vec::with_capacity(items.len());
        for item in items.iter() {
            if item.multiplicity == Multiplicity::Required
                && let Element::Include(included) = item.element
                && let Some(included) = self.flat(included)
            {
                flat.extend(included);
            } else {
                flat.push(item.clone());
            }
        }
        Some(flat)
    }

    /// A pack's items as the type arguments that give them, keyed by symbols as in
    /// parentheses
    fn arguments(
        &self,
        items: &[SchemaItem],
        position: Variance,
        naming: Naming<'_>,
    ) -> Vec<String> {
        let mut args = Vec::new();
        let mut rest = items;
        while let [item, after @ ..] = rest {
            // `*, **` together are `...`
            if let [next, after @ ..] = after
                && self.any_positional(item)
                && self.any_keyed(next, Keys::Sym) == Some(true)
            {
                args.push("...".to_owned());
                rest = after;
                continue;
            }
            let mut out = String::new();
            self.item(item, Keys::Sym, position, naming, &mut out);
            args.push(out);
            rest = after;
        }
        args
    }

    /// A mapping's pattern, as written: each item is named by its pack
    fn pattern(&self, mapping: &Mapping, naming: Naming<'_>, out: &mut String) {
        let group = Group {
            depth: naming.depth + 1,
            names: mapping
                .packs
                .iter()
                .map(|&pack| {
                    let mut out = String::new();
                    self.render_into(pack, naming, &mut out);
                    Some(out)
                })
                .collect(),
            outer: naming.groups,
        };
        let naming = naming.within(&group);
        if let Some(key) = mapping.key {
            out.push('(');
            self.render_into(key, naming, out);
            out.push_str("): ");
        }
        self.render_into(mapping.value, naming, out);
    }

    /// The items of a schema, or what stands for one, in a list keyed by `keys`,
    /// at a position of variance `position`
    fn items(
        &self,
        ty: TypeId,
        keys: Keys,
        position: Variance,
        naming: Naming<'_>,
        out: &mut String,
    ) {
        match self.flat(ty) {
            Some(items) => self.item_list(&items, keys, position, naming, out),
            None => {
                out.push_str("...");
                self.at(position, Variance::Covariant, ty, naming, out);
            }
        }
    }

    /// A list's items, written with the shorthands of a list keyed by `keys`
    fn item_list(
        &self,
        items: &[SchemaItem],
        keys: Keys,
        position: Variance,
        naming: Naming<'_>,
        out: &mut String,
    ) {
        let mut rest = items;
        let mut first = true;
        while let [item, after @ ..] = rest {
            if !first {
                out.push_str(", ");
            }
            first = false;
            // `*, **` together are `...`
            if let [next, after @ ..] = after
                && self.any_positional(item)
                && self.any_keyed(next, keys) == Some(true)
            {
                out.push_str("...");
                rest = after;
                continue;
            }
            self.item(item, keys, position, naming, out);
            rest = after;
        }
    }

    /// Whether `item` is written as a plain type argument: a lone type, or one keyed
    /// by a symbol
    fn plain(&self, item: &SchemaItem) -> bool {
        match (item.multiplicity, &item.element) {
            (Multiplicity::Required, Element::Positional(_)) => true,
            (Multiplicity::Required, Element::Keyed { key, .. }) => {
                matches!(self.db.ty(*key), Type::Literal(Literal::Sym(_)))
            }
            _ => false,
        }
    }

    /// Whether `item` is `*Value`
    fn any_positional(&self, item: &SchemaItem) -> bool {
        item.multiplicity == Multiplicity::Repeated
            && item.element == Element::Positional(self.db.top())
    }

    /// Whether `item` is `**V` in a list keyed by `keys`, and if so whether `V`
    /// is `Value`
    fn any_keyed(&self, item: &SchemaItem, keys: Keys) -> Option<bool> {
        let db = self.db;
        let key = match keys {
            Keys::Value => Some(db.top()),
            Keys::Sym => db.intrinsic(Intrinsic::Sym),
        };
        match (item.multiplicity, &item.element) {
            (Multiplicity::Repeated, &Element::Keyed { key: k, value }) if Some(k) == key => {
                Some(value == db.top())
            }
            _ => None,
        }
    }

    fn item(
        &self,
        item: &SchemaItem,
        keys: Keys,
        position: Variance,
        naming: Naming<'_>,
        out: &mut String,
    ) {
        let db = self.db;
        let co = Variance::Covariant;
        // A repeat of the list's own keys is written `**V`, or `**` for any value
        if let Some(any) = self.any_keyed(item, keys) {
            out.push_str("**");
            if !any && let Element::Keyed { value, .. } = item.element {
                self.at(position, co, value, naming, out);
            }
            return;
        }
        if self.any_positional(item) {
            out.push('*');
            return;
        }
        out.push_str(match item.multiplicity {
            Multiplicity::Required => "",
            Multiplicity::Optional => "?",
            Multiplicity::Repeated => "*",
        });
        match item.element {
            Element::Positional(ty) => self.at(position, co, ty, naming, out),
            Element::Keyed { key, value } => {
                match db.ty(key) {
                    Type::Literal(Literal::Sym(sym)) => out.push_str(db.symbol(*sym)),
                    // A string or integer can't be taken for a symbol, but
                    // `true`, `nil` and names would be
                    Type::Literal(Literal::Str(_) | Literal::Int(_)) => {
                        self.render_into(key, naming, out)
                    }
                    _ => {
                        out.push('(');
                        self.at(position, co, key, naming, out);
                        out.push(')');
                    }
                }
                out.push_str(": ");
                self.at(position, co, value, naming, out);
            }
            Element::Include(ty) => {
                out.push_str("...");
                match db.mapping(ty) {
                    Some(mapping) => self.pattern(mapping, naming, out),
                    None => self.at(position, co, ty, naming, out),
                }
            }
            Element::Map(ref mapping) => {
                out.push_str("...");
                self.pattern(mapping, naming, out);
            }
        }
    }
}

/// The keys `**V`, `**` and `...` stand for in a rendered list: any key in a
/// schema's braces, a symbol in parentheses
#[derive(Clone, Copy)]
enum Keys {
    Value,
    Sym,
}

/// How the references of a rendered type are named
#[derive(Clone, Copy)]
struct Naming<'a> {
    /// The binders of the group the rendered type is interpreted in
    names: &'a [String],
    /// How many groups have been entered since
    depth: u16,
    /// The innermost group entered whose binders are named
    groups: Option<&'a Group<'a>>,
}

/// A group entered while rendering: a quantifier's, or a mapping's pattern's
struct Group<'a> {
    /// The depth of the group
    depth: u16,
    /// Each binder's name, if it has one
    names: Vec<Option<String>>,
    outer: Option<&'a Group<'a>>,
}

impl<'a> Naming<'a> {
    fn enter(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }

    /// Entering `group`
    fn within<'b>(self, group: &'b Group<'b>) -> Naming<'b>
    where
        'a: 'b,
    {
        Naming {
            groups: Some(group),
            ..self.enter()
        }
    }

    /// The name of a reference to the rendered type's group or an entered one
    fn name(&self, reference: BoundRef) -> Option<&str> {
        let level = self.depth.checked_sub(reference.depth)?;
        let slot = usize::from(reference.slot);
        if level == 0 {
            return self.names.get(slot).map(String::as_str);
        }
        let mut group = self.groups;
        while let Some(found) = group {
            if found.depth == level {
                return found.names.get(slot)?.as_deref();
            }
            group = found.outer;
        }
        None
    }

    /// Whether `name` already names a binder
    fn taken(&self, name: &str) -> bool {
        let mut group = self.groups;
        while let Some(found) = group {
            if found.names.iter().flatten().any(|taken| taken == name) {
                return true;
            }
            group = found.outer;
        }
        self.names.iter().any(|taken| taken == name)
    }
}
