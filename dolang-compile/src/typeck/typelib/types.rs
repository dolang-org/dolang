//! The checker's types as a typelib writes them: those its declarations hold, and
//! what its public declarations' decorators settled to.
//!
//! A type is written node by node, as the database holds it. Nodes are in one
//! table, each distinct node once, after its children. A binder reference keeps
//! its depth and slot. A declaration of the typelib is named by its index among
//! the typelib's, and another by its module and the name the module exports it
//! by, never by an ID, so that it's found again in a check of other units; one
//! that doesn't resolve, resolves to a declaration of another kind, or is applied
//! to arguments it no longer takes, reads as unknown.
//!
//! A table holds its own strings, by its own IDs. Writing it into a typelib, and
//! reading it from one, renumbers them to and from the typelib's string table.

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::typeck::r#type::{
    Argument, Binder, Binding, BoundRef, Database, DeclId, DeclKind, Element, FieldAccess,
    Function, Kind, Literal, Mapping, Multiplicity, Rest, Restriction, SchemaItem, SettledMember,
    Type, TypeId, UnionMember, Variance,
};

/// A form of [`SettledMember`], without its type
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Form {
    Method,
    Value,
    Declared,
}

impl Form {
    pub(crate) fn of(member: SettledMember) -> (Self, TypeId) {
        match member {
            SettledMember::Method(ty) => (Self::Method, ty),
            SettledMember::Value(ty) => (Self::Value, ty),
            SettledMember::Declared(ty) => (Self::Declared, ty),
        }
    }

    pub(crate) fn member(self, ty: TypeId) -> SettledMember {
        match self {
            Self::Method => SettledMember::Method(ty),
            Self::Value => SettledMember::Value(ty),
            Self::Declared => SettledMember::Declared(ty),
        }
    }
}

/// Type nodes, each after its children, and the strings they name. A table read
/// from a typelib also holds what [`Table::read`] concluded of each node.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Table {
    pub(crate) types: Vec<Ty>,
    pub(crate) strings: Vec<Box<str>>,
    /// Each node's kind
    kinds: Vec<WireKind>,
    /// The binder references each node leaves free
    free: Vec<Box<[Free]>>,
}

/// A binder reference a node leaves free: its depth, counted from the node, its
/// slot, and its kind
type Free = (u16, u16, WireKind);

/// How [`Table::intern`] finds what the table names
pub(crate) trait Resolve {
    /// The typelib's own declaration at `index`
    fn local(&self, index: u32) -> DeclId;
    /// The declaration a module exports by the name `item`
    fn decl(&self, module: &str, item: &str) -> Option<DeclId>;
    /// A declaration's kind and result kind
    fn source(&self, decl: DeclId) -> (DeclKind, Kind);
    /// The kinds of a declaration's binders, which its applications fill in order,
    /// or `None` if it takes no arguments
    fn group(&self, decl: DeclId) -> Option<Box<[Kind]>>;
}

/// A name a typelib's type gives a declaration of another unit, which a check
/// doesn't resolve to what the type assumes, by its module and item
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Stale<'t> {
    pub(crate) module: &'t str,
    pub(crate) item: &'t str,
    /// Whether the module exports the item, though not as the type assumes
    pub(crate) exported: bool,
}

/// A type node, whose children are nodes before it, and whose strings are its
/// table's
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Ty {
    Top,
    Unknown(WireKind),
    Literal(Lit),
    Fresh(Lit),
    Decl(DeclRef),
    Meta(DeclRef),
    Bound {
        depth: u16,
        slot: u16,
        kind: WireKind,
    },
    Apply {
        base: u32,
        args: Vec<Arg>,
        kind: WireKind,
    },
    Union(Vec<Member>),
    Function {
        params: u32,
        result: u32,
        input: Option<u32>,
        output: Option<u32>,
    },
    Schema(Vec<Item>),
    Quantified {
        binders: Vec<WireBinder>,
        body: u32,
    },
    Restricted {
        schema: u32,
        /// The key of a `Deletable` restriction, else `Clearable`
        deletable: Option<u32>,
    },
    Fields {
        target: u32,
        write: bool,
    },
    Overloaded {
        overloads: Vec<u32>,
        function: Option<DeclRef>,
    },
    /// An erased argument, last so earlier nodes keep their tags
    Star(WireKind),
    Repeat {
        item: u32,
        count: u32,
    },
    Impl(DeclRef),
}

/// A declaration a type names: one the typelib declares, by its index among the
/// typelib's declarations, or another
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum DeclRef {
    Local(u32),
    Named(Named),
}

/// A declaration of another unit, by its module and the name the module exports it
/// by, with what it was, which what it resolves to must still be
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Named {
    pub(crate) module: u32,
    pub(crate) item: u32,
    pub(crate) kind: WireDeclKind,
    pub(crate) result: WireKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum WireKind {
    Type,
    Schema,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum WireDeclKind {
    Class,
    Protocol,
    OpaqueAlias,
    Alias,
    Function,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Lit {
    Nil,
    Bool(bool),
    Int(i128),
    Str(u32),
    Sym(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Arg {
    Pos(u32),
    Key(u32, u32),
    Expand(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Member {
    Type(u32),
    Expand(u32),
    Keys(u32),
    IndexKeys(u32),
    Values(u32),
    Entries(u32),
    IndexItem(u32, u32),
    AssignItem(u32, u32),
    InsertItem(u32, u32),
    PushItem(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Item {
    multiplicity: WireMultiplicity,
    element: Elem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum WireMultiplicity {
    Required,
    Optional,
    Repeated,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Elem {
    Pos(u32),
    Keyed {
        key: u32,
        value: u32,
    },
    Include(u32),
    Map {
        packs: Vec<u32>,
        key: Option<u32>,
        value: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct WireBinder {
    pub(crate) kind: WireKind,
    pub(crate) binding: WireBinding,
    pub(crate) bound: Option<u32>,
    pub(crate) default: Option<u32>,
    pub(crate) variance: WireVariance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum WireBinding {
    Pos,
    Key(u32),
    Rest(WireRest),
    Implicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum WireRest {
    All,
    Pos,
    Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum WireVariance {
    Invariant,
    Covariant,
    Contravariant,
}

impl Ty {
    /// The same node, each string mapped by `f`
    pub(crate) fn map_strings<E>(
        &self,
        mut f: impl FnMut(u32) -> Result<u32, E>,
    ) -> Result<Self, E> {
        let mut node = self.clone();
        let named = |decl: &mut DeclRef, f: &mut dyn FnMut(u32) -> Result<u32, E>| {
            if let DeclRef::Named(named) = decl {
                named.module = f(named.module)?;
                named.item = f(named.item)?;
            }
            Ok(())
        };
        match &mut node {
            Ty::Literal(Lit::Str(text) | Lit::Sym(text))
            | Ty::Fresh(Lit::Str(text) | Lit::Sym(text)) => *text = f(*text)?,
            Ty::Decl(decl) | Ty::Meta(decl) | Ty::Impl(decl) => named(decl, &mut f)?,
            Ty::Overloaded {
                function: Some(function),
                ..
            } => named(function, &mut f)?,
            Ty::Apply { args, .. } => {
                for arg in args {
                    if let Arg::Key(name, _) = arg {
                        *name = f(*name)?;
                    }
                }
            }
            Ty::Quantified { binders, .. } => {
                for binder in binders {
                    if let WireBinding::Key(name) = &mut binder.binding {
                        *name = f(*name)?;
                    }
                }
            }
            _ => {}
        }
        Ok(node)
    }

    /// Visit each child node
    fn children(&self, mut visit: impl FnMut(u32)) {
        match self {
            Ty::Top
            | Ty::Unknown(_)
            | Ty::Literal(_)
            | Ty::Fresh(_)
            | Ty::Decl(_)
            | Ty::Meta(_)
            | Ty::Impl(_)
            | Ty::Star(_)
            | Ty::Bound { .. } => {}
            Ty::Apply { base, args, .. } => {
                visit(*base);
                for arg in args {
                    let (Arg::Pos(ty) | Arg::Key(_, ty) | Arg::Expand(ty)) = *arg;
                    visit(ty);
                }
            }
            Ty::Union(members) => {
                for member in members {
                    match *member {
                        Member::Type(ty)
                        | Member::Expand(ty)
                        | Member::Keys(ty)
                        | Member::IndexKeys(ty)
                        | Member::Values(ty)
                        | Member::Entries(ty)
                        | Member::PushItem(ty) => visit(ty),
                        Member::IndexItem(ty, key)
                        | Member::AssignItem(ty, key)
                        | Member::InsertItem(ty, key) => {
                            visit(ty);
                            visit(key);
                        }
                    }
                }
            }
            Ty::Function {
                params,
                result,
                input,
                output,
            } => {
                visit(*params);
                visit(*result);
                input.iter().chain(output).copied().for_each(visit);
            }
            Ty::Schema(items) => {
                for item in items {
                    match &item.element {
                        Elem::Pos(ty) | Elem::Include(ty) => visit(*ty),
                        Elem::Keyed { key, value } => {
                            visit(*key);
                            visit(*value);
                        }
                        Elem::Map { packs, key, value } => {
                            packs.iter().chain(key).copied().for_each(&mut visit);
                            visit(*value);
                        }
                    }
                }
            }
            Ty::Quantified { binders, body } => {
                for binder in binders {
                    binder
                        .bound
                        .iter()
                        .chain(&binder.default)
                        .copied()
                        .for_each(&mut visit);
                }
                visit(*body);
            }
            Ty::Restricted { schema, deletable } => {
                visit(*schema);
                deletable.iter().copied().for_each(visit);
            }
            Ty::Fields { target, .. } => visit(*target),
            Ty::Repeat { item, count } => {
                visit(*item);
                visit(*count);
            }
            Ty::Overloaded { overloads, .. } => {
                overloads.iter().copied().for_each(visit);
            }
        }
    }
}

impl Table {
    /// A table of `types` read from a typelib, whose strings are `strings`, checked
    /// to be one: each child before its parent, each string in range, and each node
    /// what the database can intern and instantiate, by [`Table::check`]. It keeps
    /// only the strings it names, numbered as it first names them.
    ///
    /// `locals` is the kind and result kind of each of the typelib's own
    /// declarations, by index.
    pub(crate) fn read<S: AsRef<str>>(
        types: Vec<Ty>,
        strings: &[S],
        locals: &[(WireDeclKind, WireKind)],
    ) -> Result<Self, &'static str> {
        let mut table = Table::default();
        let mut ids: FxHashMap<u32, u32> = FxHashMap::default();
        for (index, ty) in types.iter().enumerate() {
            let mut ordered = true;
            ty.children(|child| ordered &= (child as usize) < index);
            if !ordered {
                return Err("a type node is before its children");
            }
            let (kind, free) = table.check(ty, locals)?;
            table.kinds.push(kind);
            table.free.push(free);
            let node = ty.map_strings(|id| {
                let text = strings
                    .get(id as usize)
                    .ok_or("a string ID is out of range")?;
                let next = table.strings.len() as u32;
                let local = *ids.entry(id).or_insert(next);
                if local == next {
                    table.strings.push(text.as_ref().into());
                }
                Ok(local)
            })?;
            table.types.push(node);
        }
        Ok(table)
    }

    /// Whether `node` is a node of the table
    pub(crate) fn has(&self, node: u32) -> bool {
        (node as usize) < self.types.len()
    }

    /// The kind of a node of a table read from a typelib
    pub(crate) fn kind(&self, node: u32) -> Kind {
        unkind(self.kinds[node as usize])
    }

    /// The binders of a node, if it is a quantified type: the group its body is
    /// under
    pub(crate) fn binders(&self, node: u32) -> &[WireBinder] {
        match &self.types[node as usize] {
            Ty::Quantified { binders, .. } => binders,
            _ => &[],
        }
    }

    /// Whether a node of a table read from a typelib refers to no binder but those
    /// of `group`, the group it is interpreted in, each of its kind
    pub(crate) fn closed_under(&self, node: u32, group: &[Kind]) -> bool {
        self.free[node as usize].iter().all(|&(depth, slot, of)| {
            depth == 0 && group.get(usize::from(slot)) == Some(&unkind(of))
        })
    }

    /// A node's kind and the binder references it leaves free, given its
    /// children's: what the database asserts of a type as it interns it, and of a
    /// binder reference as it substitutes for it
    fn check(
        &self,
        ty: &Ty,
        locals: &[(WireDeclKind, WireKind)],
    ) -> Result<(WireKind, Box<[Free]>), &'static str> {
        let of = |decl: &DeclRef| match *decl {
            DeclRef::Local(index) => locals
                .get(index as usize)
                .copied()
                .ok_or("a declaration is out of range"),
            DeclRef::Named(named) => Ok((named.kind, named.result)),
        };
        let mut free: Vec<Free> = Vec::new();
        let take = |free: &mut Vec<Free>, child: u32| {
            free.extend_from_slice(&self.free[child as usize]);
        };
        let expect = |child: u32, kind: WireKind| match self.kinds[child as usize] == kind {
            true => Ok(()),
            false => Err("a type node is of the wrong kind"),
        };
        // Discharge the references to the innermost group of `inner` against its
        // binders' kinds, and count the rest from outside it
        let bind = |free: &mut Vec<Free>, inner: Vec<Free>, group: &[WireKind]| {
            for (depth, slot, kind) in inner {
                match depth.checked_sub(1) {
                    Some(depth) => free.push((depth, slot, kind)),
                    None if group.get(usize::from(slot)) == Some(&kind) => {}
                    None => return Err("a binder reference is out of its group"),
                }
            }
            Ok(())
        };
        let kind = match ty {
            Ty::Top | Ty::Literal(_) | Ty::Fresh(_) => WireKind::Type,
            &Ty::Unknown(kind) | &Ty::Star(kind) => kind,
            Ty::Decl(decl) => of(decl)?.1,
            Ty::Meta(decl) | Ty::Impl(decl) => match of(decl)?.0 {
                WireDeclKind::Class | WireDeclKind::Protocol => WireKind::Type,
                _ => return Err("a class object is of what is not a class"),
            },
            &Ty::Bound { depth, slot, kind } => {
                free.push((depth, slot, kind));
                kind
            }
            Ty::Apply { base, args, kind } => {
                // Only a declaration takes arguments
                if !matches!(
                    self.types[*base as usize],
                    Ty::Decl(_) | Ty::Meta(_) | Ty::Impl(_)
                ) {
                    return Err("an application is of what isn't a declaration");
                }
                take(&mut free, *base);
                for arg in args {
                    let (Arg::Pos(ty) | Arg::Key(_, ty) | Arg::Expand(ty)) = *arg;
                    if let Arg::Expand(_) = arg {
                        expect(ty, WireKind::Schema)?;
                    }
                    take(&mut free, ty);
                }
                *kind
            }
            Ty::Union(members) => {
                for member in members {
                    match *member {
                        Member::Type(ty) => expect(ty, WireKind::Type)?,
                        Member::Expand(ty)
                        | Member::Keys(ty)
                        | Member::IndexKeys(ty)
                        | Member::Values(ty)
                        | Member::Entries(ty)
                        | Member::PushItem(ty) => expect(ty, WireKind::Schema)?,
                        Member::IndexItem(ty, key)
                        | Member::AssignItem(ty, key)
                        | Member::InsertItem(ty, key) => {
                            expect(ty, WireKind::Schema)?;
                            expect(key, WireKind::Type)?;
                        }
                    }
                }
                ty.children(|child| take(&mut free, child));
                WireKind::Type
            }
            Ty::Function {
                params,
                result,
                input,
                output,
            } => {
                expect(*params, WireKind::Schema)?;
                for ty in [Some(*result), *input, *output].into_iter().flatten() {
                    expect(ty, WireKind::Type)?;
                }
                ty.children(|child| take(&mut free, child));
                WireKind::Type
            }
            Ty::Schema(items) => {
                for item in items {
                    match &item.element {
                        &Elem::Pos(ty) => {
                            expect(ty, WireKind::Type)?;
                            take(&mut free, ty);
                        }
                        &Elem::Include(ty) => {
                            expect(ty, WireKind::Schema)?;
                            take(&mut free, ty);
                        }
                        &Elem::Keyed { key, value } => {
                            expect(key, WireKind::Type)?;
                            expect(value, WireKind::Type)?;
                            take(&mut free, key);
                            take(&mut free, value);
                        }
                        Elem::Map { packs, key, value } => {
                            if packs.is_empty() {
                                return Err("a mapping is over no packs");
                            }
                            if packs.len() > usize::from(u16::MAX) + 1 {
                                return Err("a mapping is over too many packs");
                            }
                            if item.multiplicity != WireMultiplicity::Required {
                                return Err("a mapping is not required");
                            }
                            for &pack in packs {
                                expect(pack, WireKind::Schema)?;
                                take(&mut free, pack);
                            }
                            // The key and value are under a group of the packs' items
                            let mut inner = Vec::new();
                            for &ty in key.iter().chain([value]) {
                                expect(ty, WireKind::Type)?;
                                take(&mut inner, ty);
                            }
                            bind(&mut free, inner, &vec![WireKind::Type; packs.len()])?;
                        }
                    }
                }
                WireKind::Schema
            }
            Ty::Quantified { binders, body } => {
                if binders.len() > usize::from(u16::MAX) + 1 {
                    return Err("a type has too many binders");
                }
                let mut inner = Vec::new();
                for binder in binders {
                    if let WireBinding::Rest(_) = binder.binding
                        && binder.kind != WireKind::Schema
                    {
                        return Err("a rest binder is not a schema");
                    }
                    for &ty in binder.bound.iter().chain(&binder.default) {
                        expect(ty, binder.kind)?;
                        take(&mut inner, ty);
                    }
                }
                take(&mut inner, *body);
                // A type without binders is under no group of its own
                match binders.is_empty() {
                    true => free.extend(inner),
                    false => {
                        let group: Vec<_> = binders.iter().map(|binder| binder.kind).collect();
                        bind(&mut free, inner, &group)?;
                    }
                }
                self.kinds[*body as usize]
            }
            Ty::Restricted { schema, deletable } => {
                expect(*schema, WireKind::Schema)?;
                if let Some(key) = deletable {
                    expect(*key, WireKind::Type)?;
                }
                ty.children(|child| take(&mut free, child));
                WireKind::Schema
            }
            Ty::Fields { target, .. } => {
                expect(*target, WireKind::Type)?;
                take(&mut free, *target);
                WireKind::Schema
            }
            Ty::Repeat { item, count } => {
                expect(*item, WireKind::Type)?;
                expect(*count, WireKind::Type)?;
                ty.children(|child| take(&mut free, child));
                WireKind::Schema
            }
            Ty::Overloaded {
                overloads,
                function,
            } => {
                if overloads.is_empty() {
                    return Err("an overload set has no overloads");
                }
                if let Some(function) = function
                    && of(function)?.0 != WireDeclKind::Function
                {
                    return Err("an overload set is of what is not a function");
                }
                for &ty in overloads {
                    expect(ty, WireKind::Type)?;
                }
                ty.children(|child| take(&mut free, child));
                WireKind::Type
            }
        };
        free.sort_unstable();
        free.dedup();
        Ok((kind, free.into()))
    }

    /// Intern every node of a table read from a typelib in `db`, giving each one's
    /// type by its index, and each name that is stale. A name is resolved by
    /// `resolve`, and reads as unknown unless it resolves to a declaration of the
    /// kind it was written as. So does an application whose positional arguments
    /// don't fit its declaration's binders, which the solver assumes they do.
    pub(crate) fn intern<'a>(
        &'a self,
        db: &Database,
        resolve: &impl Resolve,
    ) -> (Vec<TypeId>, Vec<Stale<'a>>) {
        let mut ids: Vec<TypeId> = Vec::with_capacity(self.types.len());
        let mut resolved: Vec<Option<DeclId>> = Vec::with_capacity(self.types.len());
        let mut stale = Vec::new();
        let text = |id: u32| &*self.strings[id as usize];
        let found = |decl: &DeclRef, stale: &mut Vec<Stale<'a>>| match *decl {
            DeclRef::Local(index) => Some(resolve.local(index)),
            DeclRef::Named(named) => {
                let (module, item) = (text(named.module), text(named.item));
                let decl = resolve.decl(module, item);
                let fits = decl.filter(|&decl| {
                    let (decl_of, result) = resolve.source(decl);
                    decl_kind(decl_of) == Some(named.kind) && kind(result) == named.result
                });
                if fits.is_none() {
                    stale.push(Stale {
                        module,
                        item,
                        exported: decl.is_some(),
                    });
                }
                fits
            }
        };
        let fits =
            |base: u32, args: &[Arg], resolved: &[Option<DeclId>], stale: &mut Vec<Stale<'a>>| {
                let (Ty::Decl(base_ref) | Ty::Meta(base_ref) | Ty::Impl(base_ref)) =
                    &self.types[base as usize]
                else {
                    return true;
                };
                let Some(decl) = resolved[base as usize] else {
                    // An unresolved base reads as unknown, and so does its application,
                    // as the solver applies only a declaration; its `Stale` entry was
                    // already recorded when interning the base node
                    return false;
                };
                // Only a declaration with binders is applied, and positional arguments
                // fill them in order
                let positional = args.iter().all(|arg| matches!(arg, Arg::Pos(_)));
                let fits = resolve.group(decl).is_some_and(|group| {
                    !positional
                        || group.len() == args.len()
                            && (args.iter().zip(&group)).all(|(arg, &of)| {
                                let (Arg::Pos(ty) | Arg::Key(_, ty) | Arg::Expand(ty)) = *arg;
                                self.kind(ty) == of
                            })
                });
                if !fits && let DeclRef::Named(named) = base_ref {
                    stale.push(Stale {
                        module: text(named.module),
                        item: text(named.item),
                        exported: true,
                    });
                }
                fits
            };
        for (index, node) in (0..).zip(&self.types) {
            let at = |id: u32| ids[id as usize];
            let mut decl_id = None;
            let ty = match node {
                Ty::Top => Type::Top,
                Ty::Unknown(of) => Type::Unknown(unkind(*of)),
                Ty::Star(of) => Type::Star(unkind(*of)),
                Ty::Literal(lit) => Type::Literal(unliteral(db, lit, text)),
                Ty::Fresh(lit) => Type::Fresh(unliteral(db, lit, text)),
                Ty::Decl(decl) => {
                    decl_id = found(decl, &mut stale);
                    match decl_id {
                        Some(decl) => Type::Decl(decl),
                        None => Type::Unknown(self.kind(index)),
                    }
                }
                Ty::Meta(decl) => {
                    decl_id = found(decl, &mut stale);
                    match decl_id {
                        Some(decl) => Type::Meta(decl),
                        None => Type::Unknown(Kind::Type),
                    }
                }
                Ty::Impl(decl) => {
                    decl_id = found(decl, &mut stale);
                    match decl_id {
                        Some(decl) => Type::Impl(decl),
                        None => Type::Unknown(Kind::Type),
                    }
                }
                &Ty::Bound { depth, slot, kind } => Type::Bound {
                    reference: BoundRef { depth, slot },
                    kind: unkind(kind),
                },
                Ty::Apply { base, args, kind } if !fits(*base, args, &resolved, &mut stale) => {
                    Type::Unknown(unkind(*kind))
                }
                Ty::Apply { base, args, kind } => Type::Apply {
                    base: at(*base),
                    args: (args.iter())
                        .map(|arg| match *arg {
                            Arg::Pos(ty) => Argument::Positional(at(ty)),
                            Arg::Key(name, ty) => {
                                Argument::Keyword(db.intern_symbol(text(name)), at(ty))
                            }
                            Arg::Expand(ty) => Argument::Expand(at(ty)),
                        })
                        .collect(),
                    kind: unkind(*kind),
                },
                Ty::Union(members) => Type::Union(
                    (members.iter())
                        .map(|member| match *member {
                            Member::Type(ty) => UnionMember::Type(at(ty)),
                            Member::Expand(ty) => UnionMember::Expand(at(ty)),
                            Member::Keys(ty) => UnionMember::Keys(at(ty)),
                            Member::IndexKeys(ty) => UnionMember::IndexKeys(at(ty)),
                            Member::Values(ty) => UnionMember::Values(at(ty)),
                            Member::Entries(ty) => UnionMember::Entries(at(ty)),
                            Member::PushItem(ty) => UnionMember::PushItem(at(ty)),
                            Member::IndexItem(ty, key) => UnionMember::IndexItem(at(ty), at(key)),
                            Member::AssignItem(ty, key) => UnionMember::AssignItem(at(ty), at(key)),
                            Member::InsertItem(ty, key) => UnionMember::InsertItem(at(ty), at(key)),
                        })
                        .collect(),
                ),
                Ty::Function {
                    params,
                    result,
                    input,
                    output,
                } => Type::Function(Function {
                    params: at(*params),
                    result: at(*result),
                    input: input.map(at),
                    output: output.map(at),
                }),
                Ty::Schema(items) => Type::Schema(
                    (items.iter())
                        .map(|item| SchemaItem {
                            multiplicity: unmultiplicity(item.multiplicity),
                            element: match item.element {
                                Elem::Pos(ty) => Element::Positional(at(ty)),
                                Elem::Keyed { key, value } => Element::Keyed {
                                    key: at(key),
                                    value: at(value),
                                },
                                Elem::Include(ty) => Element::Include(at(ty)),
                                Elem::Map {
                                    ref packs,
                                    key,
                                    value,
                                } => Element::Map(Mapping {
                                    packs: packs.iter().copied().map(at).collect(),
                                    key: key.map(at),
                                    value: at(value),
                                }),
                            },
                        })
                        .collect(),
                ),
                Ty::Quantified { binders, body } => Type::Quantified {
                    binders: (binders.iter())
                        .map(|binder| Binder {
                            kind: unkind(binder.kind),
                            binding: match binder.binding {
                                WireBinding::Pos => Binding::Positional,
                                WireBinding::Key(name) => {
                                    Binding::Keyword(db.intern_symbol(text(name)))
                                }
                                WireBinding::Rest(rest) => Binding::Rest(match rest {
                                    WireRest::All => Rest::All,
                                    WireRest::Pos => Rest::Positional,
                                    WireRest::Key => Rest::Keyed,
                                }),
                                WireBinding::Implicit => Binding::Implicit,
                            },
                            bound: binder.bound.map(at),
                            default: binder.default.map(at),
                            variance: match binder.variance {
                                WireVariance::Invariant => Variance::Invariant,
                                WireVariance::Covariant => Variance::Covariant,
                                WireVariance::Contravariant => Variance::Contravariant,
                            },
                        })
                        .collect(),
                    body: at(*body),
                },
                Ty::Restricted { schema, deletable } => Type::Restricted {
                    schema: at(*schema),
                    restriction: match deletable {
                        Some(key) => Restriction::Deletable(at(*key)),
                        None => Restriction::Clearable,
                    },
                },
                Ty::Fields { target, write } => Type::Fields {
                    target: at(*target),
                    access: match write {
                        true => FieldAccess::Write,
                        false => FieldAccess::Read,
                    },
                },
                Ty::Repeat { item, count } => Type::Repeat {
                    item: at(*item),
                    count: at(*count),
                },
                Ty::Overloaded {
                    overloads,
                    function,
                } => Type::Overloaded {
                    overloads: overloads.iter().copied().map(at).collect(),
                    function: (function.as_ref())
                        .filter(|function| match function {
                            DeclRef::Local(_) => true,
                            DeclRef::Named(named) => named.kind == WireDeclKind::Function,
                        })
                        .and_then(|decl| found(decl, &mut stale)),
                },
            };
            resolved.push(decl_id);
            ids.push(db.intern(ty));
        }
        (ids, stale)
    }
}

/// Writes types of a database into a table. A declaration is named by its index if
/// `locals` gives it one, as one of the typelib's own, and otherwise as `names`
/// gives it, by its module and the name the module exports it by.
pub(crate) struct Encode<'a> {
    db: &'a Database,
    names: &'a FxHashMap<DeclId, (&'a str, &'a str)>,
    locals: &'a FxHashMap<DeclId, u32>,
    table: Table,
    memo: FxHashMap<TypeId, u32>,
    nodes: FxHashMap<Ty, u32>,
    texts: FxHashMap<Box<str>, u32>,
}

impl<'a> Encode<'a> {
    pub(crate) fn new(
        db: &'a Database,
        names: &'a FxHashMap<DeclId, (&'a str, &'a str)>,
        locals: &'a FxHashMap<DeclId, u32>,
    ) -> Self {
        Self {
            db,
            names,
            locals,
            table: Table::default(),
            memo: FxHashMap::default(),
            nodes: FxHashMap::default(),
            texts: FxHashMap::default(),
        }
    }

    pub(crate) fn finish(self) -> Table {
        self.table
    }

    /// The node of a type, if it is one a typelib can write: it has no rigid or
    /// stand-in, and it names only declarations it can name, but for an overloaded
    /// function's, which is written as its signatures instead
    pub(crate) fn ty(&mut self, ty: TypeId) -> Option<u32> {
        if let Some(&node) = self.memo.get(&ty) {
            return Some(node);
        }
        let db = self.db;
        let node = match db.ty(ty) {
            Type::Top => Ty::Top,
            Type::Unknown(of) => Ty::Unknown(kind(*of)),
            Type::Star(of) => Ty::Star(kind(*of)),
            Type::Unsupported { .. } | Type::Rigid { .. } => return None,
            Type::Literal(lit) => Ty::Literal(self.literal(lit)),
            Type::Fresh(lit) => Ty::Fresh(self.literal(lit)),
            &Type::Decl(decl) => match self.decl(decl) {
                Some(decl) => Ty::Decl(decl),
                // A function that isn't exported is its type: its signature, or
                // its overloads
                None if db.declaration(decl).source.kind == DeclKind::Function => {
                    if db.overloads(decl).is_empty() {
                        return self.ty(db.declaration(decl).ty);
                    }
                    let overloads = (db.overloads(decl).iter())
                        .map(|&signature| self.ty(db.declaration(signature).ty))
                        .collect::<Option<_>>()?;
                    Ty::Overloaded {
                        overloads,
                        function: None,
                    }
                }
                None => return None,
            },
            &Type::Meta(decl) => Ty::Meta(self.decl(decl)?),
            &Type::Impl(decl) => Ty::Impl(self.decl(decl)?),
            &Type::Bound {
                reference,
                kind: of,
            } => Ty::Bound {
                depth: reference.depth,
                slot: reference.slot,
                kind: kind(of),
            },
            Type::Apply {
                base,
                args,
                kind: of,
            } => Ty::Apply {
                base: self.ty(*base)?,
                args: (args.iter())
                    .map(|arg| {
                        Some(match *arg {
                            Argument::Positional(ty) => Arg::Pos(self.ty(ty)?),
                            Argument::Keyword(name, ty) => {
                                Arg::Key(self.text(db.symbol(name)), self.ty(ty)?)
                            }
                            Argument::Expand(ty) => Arg::Expand(self.ty(ty)?),
                        })
                    })
                    .collect::<Option<_>>()?,
                kind: kind(*of),
            },
            Type::Union(members) => Ty::Union(
                (members.iter())
                    .map(|member| {
                        Some(match *member {
                            UnionMember::Type(ty) => Member::Type(self.ty(ty)?),
                            UnionMember::Expand(ty) => Member::Expand(self.ty(ty)?),
                            UnionMember::Keys(ty) => Member::Keys(self.ty(ty)?),
                            UnionMember::IndexKeys(ty) => Member::IndexKeys(self.ty(ty)?),
                            UnionMember::Values(ty) => Member::Values(self.ty(ty)?),
                            UnionMember::Entries(ty) => Member::Entries(self.ty(ty)?),
                            UnionMember::PushItem(ty) => Member::PushItem(self.ty(ty)?),
                            UnionMember::IndexItem(ty, key) => {
                                Member::IndexItem(self.ty(ty)?, self.ty(key)?)
                            }
                            UnionMember::AssignItem(ty, key) => {
                                Member::AssignItem(self.ty(ty)?, self.ty(key)?)
                            }
                            UnionMember::InsertItem(ty, key) => {
                                Member::InsertItem(self.ty(ty)?, self.ty(key)?)
                            }
                        })
                    })
                    .collect::<Option<_>>()?,
            ),
            Type::Function(func) => Ty::Function {
                params: self.ty(func.params)?,
                result: self.ty(func.result)?,
                input: func
                    .input
                    .map(|ty| self.ty(ty).ok_or(()))
                    .transpose()
                    .ok()?,
                output: func
                    .output
                    .map(|ty| self.ty(ty).ok_or(()))
                    .transpose()
                    .ok()?,
            },
            Type::Schema(items) => Ty::Schema(
                (items.iter())
                    .map(|item| {
                        Some(Item {
                            multiplicity: multiplicity(item.multiplicity),
                            element: match item.element {
                                Element::Positional(ty) => Elem::Pos(self.ty(ty)?),
                                Element::Keyed { key, value } => Elem::Keyed {
                                    key: self.ty(key)?,
                                    value: self.ty(value)?,
                                },
                                Element::Include(ty) => Elem::Include(self.ty(ty)?),
                                Element::Map(ref mapping) => Elem::Map {
                                    packs: (mapping.packs.iter())
                                        .map(|&ty| self.ty(ty))
                                        .collect::<Option<_>>()?,
                                    key: mapping
                                        .key
                                        .map(|ty| self.ty(ty).ok_or(()))
                                        .transpose()
                                        .ok()?,
                                    value: self.ty(mapping.value)?,
                                },
                            },
                        })
                    })
                    .collect::<Option<_>>()?,
            ),
            Type::Quantified { binders, body } => Ty::Quantified {
                binders: (binders.iter())
                    .map(|binder| {
                        Some(WireBinder {
                            kind: kind(binder.kind),
                            binding: match binder.binding {
                                Binding::Positional => WireBinding::Pos,
                                Binding::Keyword(name) => {
                                    WireBinding::Key(self.text(db.symbol(name)))
                                }
                                Binding::Rest(rest) => WireBinding::Rest(match rest {
                                    Rest::All => WireRest::All,
                                    Rest::Positional => WireRest::Pos,
                                    Rest::Keyed => WireRest::Key,
                                }),
                                Binding::Implicit => WireBinding::Implicit,
                            },
                            bound: binder
                                .bound
                                .map(|ty| self.ty(ty).ok_or(()))
                                .transpose()
                                .ok()?,
                            default: binder
                                .default
                                .map(|ty| self.ty(ty).ok_or(()))
                                .transpose()
                                .ok()?,
                            variance: match binder.variance {
                                Variance::Invariant => WireVariance::Invariant,
                                Variance::Covariant => WireVariance::Covariant,
                                Variance::Contravariant => WireVariance::Contravariant,
                            },
                        })
                    })
                    .collect::<Option<_>>()?,
                body: self.ty(*body)?,
            },
            Type::Restricted {
                schema,
                restriction,
            } => Ty::Restricted {
                schema: self.ty(*schema)?,
                deletable: restriction
                    .key()
                    .map(|key| self.ty(key).ok_or(()))
                    .transpose()
                    .ok()?,
            },
            Type::Fields { target, access } => Ty::Fields {
                target: self.ty(*target)?,
                write: *access == FieldAccess::Write,
            },
            Type::Repeat { item, count } => Ty::Repeat {
                item: self.ty(*item)?,
                count: self.ty(*count)?,
            },
            Type::Overloaded {
                overloads,
                function,
            } => Ty::Overloaded {
                overloads: (overloads.iter())
                    .map(|&ty| self.ty(ty))
                    .collect::<Option<_>>()?,
                function: function.and_then(|function| self.decl(function)),
            },
        };
        let next = self.table.types.len() as u32;
        let id = *self.nodes.entry(node.clone()).or_insert(next);
        if id == next {
            self.table.types.push(node);
        }
        self.memo.insert(ty, id);
        Some(id)
    }

    /// How the table names a declaration, if it can
    pub(crate) fn decl(&mut self, decl: DeclId) -> Option<DeclRef> {
        if let Some(&index) = self.locals.get(&decl) {
            return Some(DeclRef::Local(index));
        }
        let &(module, item) = self.names.get(&decl)?;
        let source = &self.db.declaration(decl).source;
        Some(DeclRef::Named(Named {
            module: self.text(module),
            item: self.text(item),
            kind: decl_kind(source.kind)?,
            result: kind(source.result_kind),
        }))
    }

    fn literal(&mut self, lit: &Literal) -> Lit {
        match lit {
            Literal::Nil => Lit::Nil,
            Literal::Bool(value) => Lit::Bool(*value),
            Literal::Int(value) => Lit::Int(*value),
            Literal::Str(text) => Lit::Str(self.text(text)),
            Literal::Sym(name) => Lit::Sym(self.text(self.db.symbol(*name))),
        }
    }

    fn text(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.texts.get(text) {
            return id;
        }
        let id = self.table.strings.len() as u32;
        self.table.strings.push(text.into());
        self.texts.insert(text.into(), id);
        id
    }
}

pub(super) fn kind(kind: Kind) -> WireKind {
    match kind {
        Kind::Type => WireKind::Type,
        Kind::Schema => WireKind::Schema,
    }
}

pub(super) fn unkind(kind: WireKind) -> Kind {
    match kind {
        WireKind::Type => Kind::Type,
        WireKind::Schema => Kind::Schema,
    }
}

/// A declaration's kind, if it's one a type can name from another unit
pub(super) fn decl_kind(kind: DeclKind) -> Option<WireDeclKind> {
    Some(match kind {
        DeclKind::Class => WireDeclKind::Class,
        DeclKind::Protocol => WireDeclKind::Protocol,
        DeclKind::OpaqueAlias => WireDeclKind::OpaqueAlias,
        DeclKind::Alias => WireDeclKind::Alias,
        DeclKind::Function => WireDeclKind::Function,
        DeclKind::Closure | DeclKind::Quantifier | DeclKind::Annotation => return None,
    })
}

/// The declaration kind a written one is
pub(super) fn undecl_kind(kind: WireDeclKind) -> DeclKind {
    match kind {
        WireDeclKind::Class => DeclKind::Class,
        WireDeclKind::Protocol => DeclKind::Protocol,
        WireDeclKind::OpaqueAlias => DeclKind::OpaqueAlias,
        WireDeclKind::Alias => DeclKind::Alias,
        WireDeclKind::Function => DeclKind::Function,
    }
}

fn multiplicity(multiplicity: Multiplicity) -> WireMultiplicity {
    match multiplicity {
        Multiplicity::Required => WireMultiplicity::Required,
        Multiplicity::Optional => WireMultiplicity::Optional,
        Multiplicity::Repeated => WireMultiplicity::Repeated,
    }
}

fn unmultiplicity(multiplicity: WireMultiplicity) -> Multiplicity {
    match multiplicity {
        WireMultiplicity::Required => Multiplicity::Required,
        WireMultiplicity::Optional => Multiplicity::Optional,
        WireMultiplicity::Repeated => Multiplicity::Repeated,
    }
}

fn unliteral<'t>(db: &Database, lit: &Lit, text: impl Fn(u32) -> &'t str) -> Literal {
    match *lit {
        Lit::Nil => Literal::Nil,
        Lit::Bool(value) => Literal::Bool(value),
        Lit::Int(value) => Literal::Int(value),
        Lit::Str(id) => Literal::Str(text(id).into()),
        Lit::Sym(id) => Literal::Sym(db.intern_symbol(text(id))),
    }
}

/// What every name in a set of units' exports names, by declaration: its unit's
/// module and the name, for what each module exports of its own
pub(crate) fn exported<'t>(
    tables: &'t crate::typeck::elab::Tables<'_>,
) -> FxHashMap<DeclId, (&'t str, &'t str)> {
    use crate::typeck::elab::{Referent, Target};
    let mut names = FxHashMap::default();
    for shard in &tables.shards {
        let Some(module) = shard.info.module else {
            continue;
        };
        for export in &shard.exports {
            if let Target::Local(Referent::Decl(decl)) = export.target {
                names
                    .entry(decl)
                    .or_insert((module, &*shard.strings[export.name.index()]));
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(types: Vec<Ty>) -> Result<Table, &'static str> {
        Table::read::<&str>(types, &[], &[])
    }

    fn binder(kind: WireKind, binding: WireBinding) -> WireBinder {
        WireBinder {
            kind,
            binding,
            bound: None,
            default: None,
            variance: WireVariance::Invariant,
        }
    }

    fn bound(depth: u16, slot: u16, kind: WireKind) -> Ty {
        Ty::Bound { depth, slot, kind }
    }

    fn item(multiplicity: WireMultiplicity, element: Elem) -> Item {
        Item {
            multiplicity,
            element,
        }
    }

    const T: WireKind = WireKind::Type;
    const S: WireKind = WireKind::Schema;

    #[test]
    fn kinds_are_checked() {
        let wrong = Err("a type node is of the wrong kind");
        // A function's parameters are a schema
        let function = Ty::Function {
            params: 0,
            result: 0,
            input: None,
            output: None,
        };
        assert_eq!(read(vec![Ty::Top, function]).map(drop), wrong);
        // A union's type member is a type
        let union = Ty::Union(vec![Member::Type(0)]);
        assert_eq!(read(vec![Ty::Schema(Vec::new()), union]).map(drop), wrong);
        // A positional item is a type, and an inclusion a schema
        let pos = Ty::Schema(vec![item(WireMultiplicity::Required, Elem::Pos(0))]);
        assert_eq!(read(vec![Ty::Schema(Vec::new()), pos]).map(drop), wrong);
        let include = Ty::Schema(vec![item(WireMultiplicity::Required, Elem::Include(0))]);
        assert_eq!(read(vec![Ty::Top, include]).map(drop), wrong);
        // A binder's default is of its kind
        let mut default = binder(S, WireBinding::Pos);
        default.default = Some(0);
        let quantified = Ty::Quantified {
            binders: vec![default],
            body: 0,
        };
        assert_eq!(read(vec![Ty::Top, quantified]).map(drop), wrong);
        // An expanded argument is a schema
        let apply = Ty::Apply {
            base: 0,
            args: vec![Arg::Expand(1)],
            kind: T,
        };
        let class = [(WireDeclKind::Class, T)];
        let types = vec![Ty::Decl(DeclRef::Local(0)), Ty::Top, apply];
        assert_eq!(Table::read::<&str>(types, &[], &class).map(drop), wrong);
        // Only a declaration is applied
        let apply = Ty::Apply {
            base: 0,
            args: Vec::new(),
            kind: T,
        };
        assert_eq!(
            read(vec![Ty::Top, apply]).map(drop),
            Err("an application is of what isn't a declaration")
        );
        // A field list's target is a type
        let fields = Ty::Fields {
            target: 0,
            write: false,
        };
        assert_eq!(read(vec![Ty::Schema(Vec::new()), fields]).map(drop), wrong);
    }

    #[test]
    fn shapes_are_checked() {
        let overloaded = Ty::Overloaded {
            overloads: Vec::new(),
            function: None,
        };
        assert_eq!(
            read(vec![overloaded]).map(drop),
            Err("an overload set has no overloads")
        );
        let map = |packs: Vec<u32>, multiplicity| {
            Ty::Schema(vec![item(
                multiplicity,
                Elem::Map {
                    packs,
                    key: None,
                    value: 0,
                },
            )])
        };
        assert_eq!(
            read(vec![Ty::Top, map(Vec::new(), WireMultiplicity::Required)]).map(drop),
            Err("a mapping is over no packs")
        );
        let packs = vec![Ty::Top, Ty::Schema(Vec::new())];
        assert_eq!(
            read(
                [
                    packs.clone(),
                    vec![map(vec![1], WireMultiplicity::Optional)]
                ]
                .concat()
            )
            .map(drop),
            Err("a mapping is not required")
        );
        assert_eq!(
            read(
                [
                    packs,
                    vec![map(
                        vec![1; usize::from(u16::MAX) + 2],
                        WireMultiplicity::Required
                    )]
                ]
                .concat()
            )
            .map(drop),
            Err("a mapping is over too many packs")
        );
        let rest = Ty::Quantified {
            binders: vec![binder(T, WireBinding::Rest(WireRest::All))],
            body: 0,
        };
        assert_eq!(
            read(vec![Ty::Top, rest]).map(drop),
            Err("a rest binder is not a schema")
        );
        let many = Ty::Quantified {
            binders: vec![binder(T, WireBinding::Pos); usize::from(u16::MAX) + 2],
            body: 0,
        };
        assert_eq!(
            read(vec![Ty::Top, many]).map(drop),
            Err("a type has too many binders")
        );
    }

    #[test]
    fn binder_references_are_checked() {
        let out = Err("a binder reference is out of its group");
        let quantified = |body| Ty::Quantified {
            binders: vec![binder(T, WireBinding::Pos)],
            body,
        };
        // In range and of its binder's kind, the reference is bound
        let table = read(vec![bound(0, 0, T), quantified(0)]).unwrap();
        assert!(table.closed_under(1, &[]));
        assert!(!table.closed_under(0, &[]));
        assert!(table.closed_under(0, &[Kind::Type]));
        assert!(!table.closed_under(0, &[Kind::Schema]));
        // Beyond its group's binders, or of another kind, it is out of it
        assert_eq!(read(vec![bound(0, 1, T), quantified(0)]).map(drop), out);
        assert_eq!(read(vec![bound(0, 0, S), quantified(0)]).map(drop), out);
        // Beyond its groups, it is left free
        let table = read(vec![bound(1, 0, T), quantified(0)]).unwrap();
        assert!(!table.closed_under(1, &[]));
        assert!(table.closed_under(1, &[Kind::Type]));
        // A type without binders binds none
        let empty = Ty::Quantified {
            binders: Vec::new(),
            body: 0,
        };
        let table = read(vec![bound(0, 0, T), empty]).unwrap();
        assert!(!table.closed_under(1, &[]));
        // A mapping's key and value are under a group of its packs' items
        let map = |value| {
            Ty::Schema(vec![item(
                WireMultiplicity::Required,
                Elem::Map {
                    packs: vec![0],
                    key: None,
                    value,
                },
            )])
        };
        let table = read(vec![Ty::Schema(Vec::new()), bound(0, 0, T), map(1)]).unwrap();
        assert!(table.closed_under(2, &[]));
        assert_eq!(
            read(vec![Ty::Schema(Vec::new()), bound(0, 1, T), map(1)]).map(drop),
            out
        );
    }
}
