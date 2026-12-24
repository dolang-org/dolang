//! What a check concluded about its units' spans, owned, with queries by position.
//!
//! Each unit's judgments are grouped by span into nodes. The spans nest like the
//! syntax tree they were copied from, so sorted by start ascending and end
//! descending, each node's parent is the innermost node before it containing it.

use std::{borrow::Cow, cmp::Reverse, fmt::Write, iter, ops::Range, sync::Arc};

use dolang_util::sort::SortDyn;

use super::{
    cfg, elab,
    flow::{self, Role},
    types::{
        BinderOrigin, Collection, Database, DeclId, Labels, Names, Shared, Style, Type, TypeId,
        Variance,
    },
};
use crate::{
    UnitId,
    diag::{Pos, Span},
};

/// A check's own database, which its judgments' types are interned in, and the
/// names of its declarations
pub(crate) struct Types {
    pub(crate) db: Arc<Shared>,
    pub(crate) labels: Labels,
}

impl Types {
    /// A type, with the binders of the group it's interpreted in named by
    /// `binders`
    pub(crate) fn render(&self, ty: TypeId, binders: &[String], style: Style) -> String {
        Database::fork(&self.db).render_in(ty, binders, &self.labels, style)
    }

    /// A declaration: its outer group's binders, each with its origin, name,
    /// variance, bound and default, then a class's supertypes, an alias's
    /// definition, or a function's type
    pub(crate) fn declared(&self, decl: DeclId, style: Style) -> String {
        let db = Database::fork(&self.db);
        let declaration = db.declaration(decl);
        let names: Vec<String> = declaration
            .binders
            .iter()
            .map(|binder| match binder.origin {
                BinderOrigin::Implicit if db.is_input_channel(binder.name) => "in".to_owned(),
                BinderOrigin::Implicit => "out".to_owned(),
                _ => db.symbol(binder.name).to_owned(),
            })
            .collect();
        let render = |ty| db.render_in(ty, &names, &self.labels, style);
        let mut out = String::new();
        let body = match db.ty(declaration.ty) {
            // An alias without binders may be of a quantified type
            Type::Quantified { binders, body } if !declaration.binders.is_empty() => {
                let slots: Vec<_> = binders
                    .iter()
                    .zip(declaration.binders.iter())
                    .zip(&names)
                    .map(|((binder, source), name)| {
                        let lifted = match source.origin {
                            BinderOrigin::Lifted => "^",
                            BinderOrigin::Written | BinderOrigin::Implicit => "",
                        };
                        let variance = match binder.variance {
                            Variance::Covariant => " +",
                            Variance::Contravariant => " -",
                            Variance::Invariant => "",
                        };
                        let mut slot = format!("{lifted}{name}{variance}");
                        if let Some(bound) = binder.bound {
                            let _ = write!(slot, " @ {}", render(bound));
                        }
                        if let Some(default) = binder.default {
                            let _ = write!(slot, " = {}", render(default));
                        }
                        slot
                    })
                    .collect();
                let _ = write!(out, "[{}] ", slots.join(", "));
                *body
            }
            _ => declaration.ty,
        };
        if declaration.source.kind.nominal() {
            out.push_str("nominal");
            let supertypes: Vec<_> = declaration
                .supertypes
                .iter()
                .map(|supertype| render(supertype.ty))
                .collect();
            if !supertypes.is_empty() {
                let _ = write!(out, " <: {}", supertypes.join(", "));
            }
        } else {
            out.push_str(&render(body));
        }
        out
    }
}

/// `rendered`, the rendering of `ty`, parenthesized unless an annotation can
/// write it bare
fn compact(db: &Shared, ty: TypeId, rendered: String) -> String {
    let compact = match db.ty(ty) {
        Type::Union(members) => members.len() < 2,
        Type::Function(_) | Type::Quantified { .. } | Type::Overloaded { .. } => false,
        _ => true,
    };
    if compact {
        rendered
    } else {
        format!("({rendered})")
    }
}

/// A check's names, with each declaration spelled as a site names it, or by its
/// qualified name where the site has none for it
struct Spelled<'a> {
    analysis: &'a Analysis,
    spell: &'a dyn Fn(Declaration<'_>) -> Option<String>,
}

impl Names for Spelled<'_> {
    fn declaration(&self, id: DeclId) -> Cow<'_, str> {
        self.spelled(id)
            .unwrap_or_else(|| self.analysis.types.labels.declaration(id))
    }

    fn collection(&self, id: DeclId) -> Option<Collection> {
        self.analysis.types.labels.collection(id)
    }

    fn spelled(&self, id: DeclId) -> Option<Cow<'_, str>> {
        let (module, name) = self.analysis.places.get(id.index())?.as_ref()?;
        let module = module.as_deref();
        (self.spell)(Declaration { module, name }).map(Cow::Owned)
    }

    fn builtin(&self, name: &'static str) -> Option<Cow<'_, str>> {
        let module = Some("std");
        (self.spell)(Declaration { module, name }).map(Cow::Owned)
    }
}

/// What a check concluded about the spans of its units checked from source.
///
/// It holds no reference to the units, so it may outlive them. Spans are relative
/// to their unit's source; a query is answered without it.
pub struct Analysis {
    types: Arc<Types>,
    /// Each unit's tree, by [`UnitId`], for a unit checked from source
    units: Box<[Option<Tree>]>,
    /// Where each declaration of `types` is, by its ID there, unless it's a
    /// signature's
    places: Box<[Option<Place>]>,
}

/// Where a declaration is: its module's name, absent for a script, and its name
/// in the unit
pub(crate) type Place = (Option<Box<str>>, Box<str>);

impl Analysis {
    pub(crate) fn new(
        types: Arc<Types>,
        units: Box<[Option<Tree>]>,
        places: Box<[Option<Place>]>,
    ) -> Self {
        Self {
            types,
            units,
            places,
        }
    }

    /// The innermost node of `unit` containing the character at `pos`, or `None`
    /// where there is none or `unit` wasn't checked from source.
    pub fn at(&self, unit: UnitId, pos: Pos) -> Option<Node<'_>> {
        self.find(unit, pos, |outer| outer.start <= pos && pos < outer.end)
    }

    /// The innermost node of `unit` containing all of `range`, or `None` where
    /// there is none or `unit` wasn't checked from source.
    pub fn enclosing(&self, unit: UnitId, range: Range<Pos>) -> Option<Node<'_>> {
        self.find(unit, range.start, |outer| {
            outer.start <= range.start && range.end <= outer.end
        })
    }

    /// The nodes of `unit` in source order, outer before inner. Empty where `unit`
    /// wasn't checked from source.
    pub fn nodes(&self, unit: UnitId) -> impl Iterator<Item = Node<'_>> {
        let tree = self.tree(unit);
        (0..tree.map_or(0, |tree| tree.nodes.len())).map(move |index| Node {
            analysis: self,
            tree: tree.expect("a unit with nodes has a tree"),
            index,
        })
    }

    fn tree(&self, unit: UnitId) -> Option<&Tree> {
        self.units.get(unit.index())?.as_ref()
    }

    /// The innermost node satisfying `contains` whose span starts at or before
    /// `start`
    fn find(
        &self,
        unit: UnitId,
        start: Pos,
        contains: impl Fn(&Range<Pos>) -> bool,
    ) -> Option<Node<'_>> {
        let tree = self.tree(unit)?;
        let index = tree.find(start, contains)?;
        Some(Node {
            analysis: self,
            tree,
            index,
        })
    }
}

/// A unit's nodes, sorted by start ascending and end descending
pub(crate) struct Tree {
    nodes: Box<[NodeData]>,
}

struct NodeData {
    span: Span,
    /// Where it starts and ends
    range: Range<Pos>,
    /// The innermost other node containing it
    parent: Option<usize>,
    /// Sorted by role
    entries: Box<[Entry]>,
}

/// One judgment at a node's span
pub(crate) struct Entry {
    pub(crate) role: Role,
    /// The variable's name, the member's, or the item's
    pub(crate) name: Option<Box<str>>,
    pub(crate) ty: TypeId,
    pub(crate) unassigned: bool,
    /// The class declaring the member a member use reached
    pub(crate) decl: Option<DeclId>,
    /// The overload a call chose
    pub(crate) overload: Option<u32>,
    /// The module an item is named through, and the item's name
    pub(crate) item: Option<Place>,
    /// The names of the binders of the group an annotation's type is
    /// interpreted in
    pub(crate) group: Option<Arc<[String]>>,
}

impl Tree {
    /// A unit's judgments, each variable named by its unit's source, and each
    /// member by `results`, the check's own database its facts are interned in,
    /// with what elaboration concluded about the unit
    pub(super) fn build(
        tables: &elab::Tables<'_>,
        results: &Database,
        unit: UnitId,
        flow: &flow::Results,
        cfg: &cfg::Ir,
        layer: &Arc<Shared>,
        elaborated: Vec<(Span, Entry)>,
    ) -> Self {
        let db = Database::fork(layer);
        let file = &tables
            .info(unit)
            .source
            .expect("a unit judged has source")
            .file;
        let judgments = flow
            .facts
            .iter()
            .map(|&((span, role), seen)| {
                let (mut decl, mut overload, mut item) = (None, None, None);
                let name = match seen.detail {
                    flow::Detail::Var(var) => match cfg.var(var).origin {
                        cfg::Origin::Source(_, name) => Some(Cow::Borrowed(db.symbol(name))),
                        cfg::Origin::Field(key) => Some(Cow::Borrowed(db.symbol(key.name))),
                        _ => None,
                    },
                    flow::Detail::Member(key) => {
                        if let &Type::Decl(class) = results.ty(seen.fact.ty) {
                            decl = Some(class);
                        }
                        let name = results.symbol(key.name);
                        Some(match key.special {
                            true => Cow::Owned(format!("({name})")),
                            false => Cow::Borrowed(name),
                        })
                    }
                    flow::Detail::Overload(index) => {
                        overload = Some(index);
                        None
                    }
                    flow::Detail::Item(module, name) => {
                        let name = results.symbol(name);
                        let module = tables.info(module).module.expect("only modules export");
                        item = Some((Some(Box::from(module)), Box::from(name)));
                        Some(Cow::Borrowed(name))
                    }
                    flow::Detail::None => None,
                };
                let entry = Entry {
                    role,
                    name: name.map(Box::from),
                    ty: seen.fact.ty,
                    unassigned: seen.fact.unassigned,
                    decl,
                    overload,
                    item,
                    group: None,
                };
                (span, entry)
            })
            .chain(elaborated)
            .map(|(span, entry)| (span, span.start()..file.end(span), entry))
            .collect();
        Self::new(judgments)
    }

    /// The tree of judgments at spans, each with where it starts and ends, which
    /// nest without crossing
    pub(crate) fn new(mut judgments: Vec<(Span, Range<Pos>, Entry)>) -> Self {
        judgments.sort_by_dyn(&mut |(_, a, a_entry), (_, b, b_entry)| {
            (a.start, Reverse(a.end), a_entry.role).cmp(&(b.start, Reverse(b.end), b_entry.role))
        });
        let mut nodes: Vec<NodeData> = Vec::new();
        // The nodes containing the last one, innermost last
        let mut open: Vec<usize> = Vec::new();
        let mut judgments = judgments.into_iter().peekable();
        while let Some((span, range, entry)) = judgments.next() {
            let entries: Vec<Entry> = iter::once(entry)
                .chain(iter::from_fn(|| {
                    judgments
                        .next_if(|(next, ..)| *next == span)
                        .map(|(.., entry)| entry)
                }))
                .collect();
            while let Some(&top) = open.last()
                && !contains(&nodes[top].range, &range)
            {
                debug_assert!(
                    nodes[top].range.end <= range.start,
                    "spans {:?} and {span:?} cross",
                    nodes[top].span
                );
                open.pop();
            }
            open.push(nodes.len());
            nodes.push(NodeData {
                span,
                range,
                parent: open.iter().rev().nth(1).copied(),
                entries: entries.into(),
            });
        }
        Self {
            nodes: nodes.into(),
        }
    }

    /// The innermost node satisfying `contains` whose span starts at or before
    /// `start`. A node starting at or before it that doesn't is a finished
    /// sibling, so only the last one's ancestors are candidates.
    fn find(&self, start: Pos, contains: impl Fn(&Range<Pos>) -> bool) -> Option<usize> {
        let last = self.nodes.partition_point(|node| node.range.start <= start);
        let mut index = last.checked_sub(1)?;
        loop {
            let node = &self.nodes[index];
            if contains(&node.range) {
                return Some(index);
            }
            index = node.parent?;
        }
    }
}

fn contains(outer: &Range<Pos>, inner: &Range<Pos>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// A node of an [`Analysis`]: what the checker concluded about one span
#[derive(Clone, Copy)]
pub struct Node<'a> {
    analysis: &'a Analysis,
    tree: &'a Tree,
    index: usize,
}

impl<'a> Node<'a> {
    fn data(self) -> &'a NodeData {
        &self.tree.nodes[self.index]
    }

    /// Its span in its unit's source
    pub fn span(self) -> Span {
        self.data().span
    }

    /// Where its span ends (exclusive)
    pub fn end(self) -> Pos {
        self.data().range.end
    }

    /// The innermost other node containing it
    pub fn parent(self) -> Option<Self> {
        let index = self.data().parent?;
        Some(Self { index, ..self })
    }

    /// It and the nodes containing it, innermost first
    pub fn ancestors(self) -> impl Iterator<Item = Self> {
        iter::successors(Some(self), |node| node.parent())
    }

    /// Its judgments, by role
    pub fn judgments(self) -> impl Iterator<Item = Judged<'a>> {
        let analysis = self.analysis;
        self.data()
            .entries
            .iter()
            .map(move |entry| Judged { analysis, entry })
    }
}

/// One judgment of a [`Node`]
#[derive(Clone, Copy)]
pub struct Judged<'a> {
    analysis: &'a Analysis,
    entry: &'a Entry,
}

impl<'a> Judged<'a> {
    pub fn role(self) -> Role {
        self.entry.role
    }

    /// The name of the variable it reads or binds, if the variable has one, of
    /// the member a member use reached, or of the binder a reference refers to
    pub fn name(self) -> Option<&'a str> {
        self.entry.name.as_deref()
    }

    /// The class declaring the member a member use reached, the item a path
    /// through a module named, as that module exports it, the declaration a
    /// reference refers to, or a declaration's own place. `None` for a `@def`
    /// signature's declaration.
    pub fn declaration(self) -> Option<Declaration<'a>> {
        let (module, name) = match self.entry.decl {
            Some(decl) => self.analysis.places.get(decl.index())?.as_ref()?,
            None => self.entry.item.as_ref()?,
        };
        let module = module.as_deref();
        Some(Declaration { module, name })
    }

    /// The index of the overload a call chose, among its function's `@def`
    /// signatures in source order. `None` for a call of a function's
    /// implementation, or of a function with one signature.
    pub fn overload(self) -> Option<u32> {
        self.entry.overload
    }

    /// Whether some path reaches it without assigning the variable
    pub fn unassigned(self) -> bool {
        self.entry.unassigned
    }

    /// Its type, as `style` shows it: a member use's is the class declaring the
    /// member, a call's the signature it reached, and a reference's what it
    /// refers to. A declaration's shows its binders, then a class's
    /// supertypes, an alias's definition or a function's type, as
    /// `[T +, U @ Bound] nominal <: Super[T]`. A read no path assigns sees no
    /// type.
    pub fn ty(self, style: Style) -> String {
        let types = &self.analysis.types;
        match (self.entry.role, self.entry.decl) {
            (Role::Declaration, Some(decl)) => types.declared(decl, style),
            _ => types.render(self.entry.ty, self.binders(), style),
        }
    }

    /// Its type as [`ty`](Self::ty) shows it, parenthesized where an
    /// annotation would need it to be, and with each declaration named as
    /// `spell` says source there names it, or by its qualified name where
    /// `spell` has none. A declaration's is just as `ty` shows it.
    pub fn annotation(
        self,
        style: Style,
        spell: &dyn Fn(Declaration<'_>) -> Option<String>,
    ) -> String {
        if self.entry.role == Role::Declaration {
            return self.ty(style);
        }
        let names = Spelled {
            analysis: self.analysis,
            spell,
        };
        let db = Database::fork(&self.analysis.types.db);
        let rendered = db.render_in(self.entry.ty, self.binders(), &names, style);
        compact(&self.analysis.types.db, self.entry.ty, rendered)
    }

    /// Its type as an annotation at its span would write it, parenthesized
    /// unless compact, if one can: with each declaration named as `spell` says
    /// source there names it, and a rigid by its binder's name. Where an erased
    /// argument varies, it's written as what bounds it there, `Value` or
    /// `Never`. `None` for a declaration, which has no annotation, and for a
    /// type with a part no annotation writes, such as an overloaded function, a
    /// class object, or a declaration `spell` doesn't name.
    pub fn written(self, spell: &dyn Fn(Declaration<'_>) -> Option<String>) -> Option<String> {
        if self.entry.role == Role::Declaration {
            return None;
        }
        let names = Spelled {
            analysis: self.analysis,
            spell,
        };
        let db = Database::fork(&self.analysis.types.db);
        let rendered = db.written(self.entry.ty, self.binders(), &names)?;
        Some(compact(&self.analysis.types.db, self.entry.ty, rendered))
    }

    fn binders(self) -> &'a [String] {
        self.entry.group.as_deref().unwrap_or_default()
    }

    /// Whether it saw no value at all, as a read no path assigns doesn't
    pub fn none(self) -> bool {
        self.entry.ty == self.analysis.types.db.bottom()
    }

    /// Whether its type says nothing of a value: `Value`, `Never`, the dynamic
    /// type, as an unannotated def parameter's is, or a function whose every
    /// part is one of them, as an unannotated `do` block's is
    pub fn vague(self) -> bool {
        fn vague(db: &Shared, id: TypeId) -> bool {
            let ty = db.ty(id);
            let mut parts = true;
            match ty {
                Type::Top | Type::Unknown(_) => true,
                Type::Function(_) | Type::Schema(_) => {
                    ty.visit_children(|part, _| parts &= vague(db, part));
                    parts
                }
                _ => id == db.bottom(),
            }
        }
        vague(&self.analysis.types.db, self.entry.ty)
    }

    /// Whether its type is a single literal, as `let x = 42` binds `42`
    pub fn literal(self) -> bool {
        matches!(
            self.analysis.types.db.ty(self.entry.ty),
            Type::Literal(_) | Type::Fresh(_)
        )
    }
}

/// A declaration, as a module's document index finds it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declaration<'a> {
    module: Option<&'a str>,
    name: &'a str,
}

impl<'a> Declaration<'a> {
    /// The name of the module that declares it. `None` for a script's own
    /// declaration: a script has no module name.
    pub fn module(self) -> Option<&'a str> {
        self.module
    }

    /// Its name in its module, qualified by the declarations it's nested in, or
    /// the name its module exports it by
    pub fn name(self) -> &'a str {
        self.name
    }
}

#[cfg(test)]
mod tests;
