//! Elaboration of the checked units' declarations into the type database.
//!
//! Collection copies each unit's declaration surface out of its syntax tree (see
//! [`surface`]), and the passes after it read only that and the common tables. Only
//! lowering reads syntax trees again, for the bodies it lowers.

mod alias;
mod capture;
mod collect;
mod exhaustive;
mod families;
mod ids;
mod install;
mod interface;
mod judge;
mod kind;
mod overloads;
mod overrides;
mod populate;
pub(crate) mod quote;
pub(crate) mod sig;
mod specialize;
pub(crate) mod surface;
mod variance;
mod wellformed;

use crate::diag::INVALID_SPAN;
use std::{
    borrow::Cow,
    fmt::{self, Write},
    path::Path,
};

use bitvec::boxed::BitBox;
use rustc_hash::{FxHashMap, FxHashSet};

use super::report::{Annotation, Report};
use super::settings::Settings;
use super::solver::Unadmitted;
use super::r#type::{
    BoundRef, Database, DeclId, DeclKind, Function, Intrinsic, Kind, Rest, Scope, SettledMember,
    Type, TypeId, UnitId, UnitSpan, Variance,
};
use super::typelib;
use crate::{
    RestKind, Unit, ast,
    diag::{AnnotationKind, NoteKind, Severity, Span},
    source,
};
use surface::{
    Alias, Binder, BinderKind, Class, Closure, Def, Family, Interned, LinkId, Method, ModuleId,
    Name, ParamKind, Quantifier, Ref, Signature, SiteId, StrId, TypeExpr,
};

pub(crate) use super::report::{Diag, UnitDiag};
pub(crate) use alias::aliases;
pub(crate) use capture::captures;
pub(crate) use collect::{Export, Link, Module, Value, collect, find_export, link};
pub(crate) use exhaustive::exhaustive;
pub(crate) use families::families;
pub(crate) use install::install;
pub(crate) use judge::Scoped;
pub(crate) use kind::{Fill, kinds};
pub(crate) use overloads::overloads;
pub(crate) use overrides::overrides;
pub(crate) use populate::populate;
pub(crate) use sig::signatures;
pub(crate) use specialize::specialize;
pub(crate) use variance::variances;
pub(crate) use wellformed::{Unresolved, recursion, settled_members, wellformed};

/// The names of `strand`'s nominated placeholders: its pipes, sender first, then a
/// script's input and output
pub(crate) const PLACEHOLDERS: [&str; 4] = ["PipeSender", "PipeReceiver", "ScriptIn", "ScriptOut"];

/// What each of `strand`'s [`PLACEHOLDERS`] stands for, in their order, as its
/// module and item; `None` leaves a placeholder dynamic
pub(crate) type Nominations<T> = [Option<(T, T)>; 4];

/// What collection learns of the checked units, and what elaboration concludes
/// about their declarations.
///
/// Each unit has a [`Shard`] of its declarations and names, and the [`Facts`]
/// elaboration concludes about its declarations, which a typelib's unit borrows
/// from the typelib. A unit's declarations, sites and
/// links are each numbered in one contiguous range, so an ID's unit is found by a
/// binary search over the ranges' bases. Only what crosses units is global.
pub(crate) struct Tables<'u> {
    /// What each unit was linked into, by [`UnitId`]
    pub(crate) shards: Vec<Shard<'u>>,
    /// What elaboration concludes about each unit's declarations, by [`UnitId`]
    pub(crate) facts: Vec<UnitFacts<'u>>,
    /// What only linking can tell of each unit, by [`UnitId`]
    pub(crate) linked: Vec<Linked>,
    /// What each typelib's public decorated declarations settled to, which a check
    /// takes as given, once installed, by [`UnitId`]. Empty for a unit with
    /// source, whose own settle.
    pub(crate) given: Vec<Vec<(DeclId, SettledMember)>>,
    /// What tells the cases of each of a typelib's families apart, once installed,
    /// for once the database is sealed, by [`UnitId`]
    pub(crate) discriminants: Vec<Vec<(DeclId, Vec<Vec<TypeId>>)>>,
    /// The start of each unit's ranges, in the order the units were linked, which
    /// is the order of their IDs
    bases: Vec<Bases>,
    /// The start of each unit's ranges, indexed by [`UnitId`]
    unit_bases: Vec<Bases>,
    /// The declarations of `std` and `strand` the checker treats specially
    pub(crate) designated: FxHashMap<DeclId, Designated>,
    /// Reverse lookup of `designated`
    designated_decls: FxHashMap<Designated, DeclId>,
    /// What each of `strand`'s nominated placeholders nominates, by name, resolved
    /// where the placeholder is exported
    pub(crate) nominees: FxHashMap<&'static str, Referent>,
    /// The type each designated nominated placeholder stands for, or `None` for
    /// one with no nominee, or one that isn't checked or can't stand for it
    pub(crate) nominated: FxHashMap<DeclId, Option<DeclId>>,
}

/// What the checker knows of a unit's declarations and the names written in them.
///
/// Collection fills a shard from a unit's source, and a typelib lends one what it
/// holds that linking doesn't move. It is local until it is linked: its unit is unit 0, and its declarations, sites and
/// links are numbered from 0. Linking moves it to its unit and ranges, and tells
/// the rest of it in its [`Linked`].
#[derive(Clone)]
pub(crate) struct Shard<'u> {
    pub(crate) info: UnitInfo<'u>,
    /// The unit's text, by [`StrId`]: each string once. Most borrow the unit's
    /// source; a constant type's string is folded from it. A typelib's are its own.
    pub(crate) strings: Cow<'u, [Cow<'u, str>]>,
    /// The unit's declarations, from its base [`DeclId`]
    pub(crate) decls: Vec<Decl<'u>>,
    /// Every type expression written in a declaration or annotation of the unit,
    /// outermost only, from its base [`SiteId`]
    pub(crate) sites: Vec<Site>,
    /// What the unit's names refer to as far as the unit can tell, each once, from
    /// its base [`LinkId`]
    pub(crate) links: Vec<Link>,
    /// The link of each name a unit with source writes, by the span of its head.
    /// Only lowering and the analysis, which read syntax, look a name up.
    pub(crate) refs: FxHashMap<source::Span, Written>,
    /// The modules the unit imports, and the prelude modules it uses, by
    /// [`ModuleId`]
    pub(crate) modules: Cow<'u, [Module]>,
    /// The unit's exports, sorted by name. Empty for a unit that is not a module.
    pub(crate) exports: Vec<Export>,
    /// Each exported variable, in the order of the spans of their names
    pub(crate) values: Vec<Value>,
    /// The types `strand`'s nominated placeholders stood for when the facts a
    /// typelib records were concluded, if they depend on them. `None` for a unit
    /// with source.
    pub(crate) nominations: Option<Nominations<StrId>>,
}

impl Shard<'_> {
    /// An exported variable, by the span of its name
    pub(crate) fn value(&self, span: Span) -> Option<&Value> {
        self.values
            .binary_search_by_key(&span, |value| value.span)
            .ok()
            .map(|index| &self.values[index])
    }
}

/// What only linking can tell of a unit: what depends on the units it is checked
/// with, and where its ranges of IDs are.
#[derive(Default)]
pub(crate) struct Linked {
    /// What each of the unit's links refers to, from its base [`LinkId`]. Imports
    /// and renames are chased away; aliases are not, so `Pair[Int]` refers to the
    /// `Pair` alias.
    pub(crate) referents: Vec<Referent>,
    /// The unit providing each module of the unit's module table, by [`ModuleId`],
    /// or `None` for a module no unit provides
    pub(crate) providers: Vec<Option<UnitId>>,
    /// The database declaration of each def or method signature. A function's own
    /// ID holds its implementation, or its first signature when it has none.
    pub(crate) sig_decls: FxHashMap<(DeclId, usize), DeclId>,
    /// The signature each of the unit's other database declarations is of. They
    /// follow its declarations.
    pub(crate) sig_owners: Vec<(DeclId, usize)>,
    /// Whether a typelib of the unit keeps each of its declarations, by offset, for
    /// a unit with source whose interface names no private declaration
    pub(crate) kept: Option<BitBox>,
}

/// A unit's [`Facts`]: its own, which elaboration fills, or what its typelib
/// records, which is only read
pub(crate) enum UnitFacts<'u> {
    Own(Box<Facts>),
    /// A typelib's, whose IDs are local to it
    Lent(&'u typelib::Library<'u>),
}

/// Binders as a unit's facts hold them, read in the check's numbering: a
/// declaration's binder group, or the binders it is lifted over
#[derive(Clone, Copy)]
pub(crate) struct Group<'a> {
    binders: &'a [BinderRef],
    /// What a typelib's local declaration IDs are moved up by
    shift: usize,
}

impl<'a> Group<'a> {
    pub(crate) fn len(self) -> usize {
        self.binders.len()
    }

    pub(crate) fn is_empty(self) -> bool {
        self.binders.is_empty()
    }

    pub(crate) fn iter(self) -> GroupIter<'a> {
        GroupIter {
            binders: self.binders.iter(),
            shift: self.shift,
        }
    }

    pub(crate) fn to_vec(self) -> Vec<BinderRef> {
        self.iter().collect()
    }

    /// Where a binder is in the group
    pub(crate) fn position(self, binder: BinderRef) -> Option<usize> {
        self.iter().position(|other| other == binder)
    }
}

impl<'a> IntoIterator for Group<'a> {
    type Item = BinderRef;
    type IntoIter = GroupIter<'a>;

    fn into_iter(self) -> GroupIter<'a> {
        self.iter()
    }
}

/// The binders of a [`Group`], in order
#[derive(Clone)]
pub(crate) struct GroupIter<'a> {
    binders: std::slice::Iter<'a, BinderRef>,
    shift: usize,
}

impl Iterator for GroupIter<'_> {
    type Item = BinderRef;

    fn next(&mut self) -> Option<BinderRef> {
        self.binders.next().map(|binder| binder.raised(self.shift))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.binders.size_hint()
    }
}

impl ExactSizeIterator for GroupIter<'_> {}

/// What elaboration concludes about one unit's declarations. A typelib records
/// those of its declarations that another unit's may ask about.
#[derive(Clone, Default)]
pub(crate) struct Facts {
    /// The underlying head of each transparent alias
    pub(crate) aliases: FxHashMap<DeclId, Head>,
    /// The kind of each binder, including the implicit binders of omitted ambient
    /// channels
    pub(crate) binder_kinds: FxHashMap<BinderRef, KindOf>,
    /// The kind of each alias
    pub(crate) alias_kinds: FxHashMap<DeclId, KindOf>,
    /// The completed signature of each def or method, by declaration and signature
    pub(crate) sigs: FxHashMap<(DeclId, usize), Sig>,
    /// The type of each field, by its class and the span of its name
    pub(crate) fields: FxHashMap<(DeclId, Span), Slot>,
    /// The variance of each binder, including the implicit binders of omitted ambient
    /// channels
    pub(crate) variance: FxHashMap<BinderRef, Variance>,
    /// The variance of each binder of an enclosing declaration that a nested one uses.
    /// A binder it does not use is absent, and invariant if it is captured anyway.
    pub(crate) captured: FxHashMap<(DeclId, BinderRef), Variance>,
    /// The binders of enclosing declarations each declaration is lifted over, which
    /// lead its binder group, outermost first
    pub(crate) lifted: FxHashMap<DeclId, Vec<BinderRef>>,
    /// The binder group of each declaration signature: the binders it is lifted
    /// over, its written binders, then its implicit binders
    pub(crate) groups: FxHashMap<(DeclId, usize), Vec<BinderRef>>,
}

/// Where a unit's ranges of IDs start
#[derive(Clone, Copy)]
pub(crate) struct Bases {
    pub(crate) unit: UnitId,
    /// Its declarations, then the database declarations of its signatures
    pub(crate) decls: usize,
    pub(crate) sites: usize,
    pub(crate) links: usize,
}

impl Bases {
    /// The bases of a shard that is not yet linked
    pub(crate) fn local() -> Self {
        Self {
            unit: local(),
            decls: 0,
            sites: 0,
            links: 0,
        }
    }
}

impl<'u> Tables<'u> {
    /// The tables of linked shards and their facts, whose bases are in the order
    /// they were linked
    pub(crate) fn new(
        shards: Vec<Shard<'u>>,
        facts: Vec<UnitFacts<'u>>,
        linked: Vec<Linked>,
        bases: Vec<Bases>,
    ) -> Self {
        let count = shards.len();
        let mut unit_bases = vec![Bases::local(); count];
        for &b in &bases {
            unit_bases[b.unit.index()] = b;
        }
        Self {
            shards,
            facts,
            linked,
            given: vec![Vec::new(); count],
            discriminants: vec![Vec::new(); count],
            bases,
            unit_bases,
            designated: FxHashMap::default(),
            designated_decls: FxHashMap::default(),
            nominees: FxHashMap::default(),
            nominated: FxHashMap::default(),
        }
    }

    /// The bases of the unit whose range holds `index`, by `base`
    fn bases(&self, index: usize, base: impl Fn(&Bases) -> usize) -> &Bases {
        let at = self.bases.partition_point(|bases| base(bases) <= index);
        &self.bases[at.checked_sub(1).expect("every ID is in a unit's range")]
    }

    /// The unit a declaration, or a signature's database declaration, is of
    pub(crate) fn unit_of(&self, id: DeclId) -> UnitId {
        self.bases(id.index(), |bases| bases.decls).unit
    }

    /// The unit providing a module of a unit's module table, or `None` for a
    /// module no unit provides
    pub(crate) fn provider(&self, unit: UnitId, module: ModuleId) -> Option<UnitId> {
        self.linked[unit.index()].providers[module.index()]
    }

    /// The shard of a unit
    pub(crate) fn shard(&self, unit: UnitId) -> &Shard<'u> {
        &self.shards[unit.index()]
    }

    /// What the checker knows of a unit
    pub(crate) fn info(&self, unit: UnitId) -> &UnitInfo<'u> {
        &self.shards[unit.index()].info
    }

    /// A declaration
    pub(crate) fn decl(&self, id: DeclId) -> &Decl<'u> {
        let bases = self.bases(id.index(), |bases| bases.decls);
        &self.shards[bases.unit.index()].decls[id.index() - bases.decls]
    }

    /// A declaration, or `None` for a signature's database declaration
    pub(crate) fn try_decl(&self, id: DeclId) -> Option<&Decl<'u>> {
        let bases = self.bases(id.index(), |bases| bases.decls);
        self.shards[bases.unit.index()]
            .decls
            .get(id.index() - bases.decls)
    }

    /// The def or method signature whose database declaration `id` is, unless it
    /// is a declaration's own
    pub(crate) fn sig_owner(&self, id: DeclId) -> Option<(DeclId, usize)> {
        let bases = self.bases(id.index(), |bases| bases.decls);
        let shard = &self.shards[bases.unit.index()];
        let offset = id.index() - bases.decls;
        offset
            .checked_sub(shard.decls.len())
            .map(|offset| self.linked[bases.unit.index()].sig_owners[offset])
    }

    /// Every declaration, in order
    pub(crate) fn decl_ids(&self) -> impl Iterator<Item = DeclId> + '_ {
        self.bases.iter().flat_map(|bases| {
            let count = self.shards[bases.unit.index()].decls.len();
            (bases.decls..bases.decls + count).map(DeclId::from_index)
        })
    }

    /// The number of declaration IDs, which number every unit's declarations and
    /// the database declarations of their signatures
    pub(crate) fn decl_id_count(&self) -> usize {
        self.bases.last().map_or(0, |bases| {
            let shard = &self.shards[bases.unit.index()];
            let linked = &self.linked[bases.unit.index()];
            bases.decls + shard.decls.len() + linked.sig_owners.len()
        })
    }

    /// The IDs of a unit's declarations, in order
    pub(crate) fn unit_decl_ids(&self, unit: UnitId) -> impl Iterator<Item = DeclId> + use<> {
        let base = self.base(unit).decls;
        (base..base + self.shards[unit.index()].decls.len()).map(DeclId::from_index)
    }

    /// A site
    pub(crate) fn site(&self, id: SiteId) -> &Site {
        let bases = self.bases(id.index(), |bases| bases.sites);
        &self.shards[bases.unit.index()].sites[id.index() - bases.sites]
    }

    /// Every site, in order
    pub(crate) fn sites(&self) -> impl Iterator<Item = (SiteId, &Site)> + '_ {
        self.bases.iter().flat_map(|bases| {
            let sites = &self.shards[bases.unit.index()].sites;
            sites
                .iter()
                .enumerate()
                .map(|(index, site)| (SiteId::from_index(bases.sites + index), site))
        })
    }

    /// A unit's sites, in order
    pub(crate) fn unit_sites(&self, unit: UnitId) -> impl Iterator<Item = (SiteId, &Site)> + '_ {
        let base = self.base(unit).sites;
        self.shards[unit.index()]
            .sites
            .iter()
            .enumerate()
            .map(move |(index, site)| (SiteId::from_index(base + index), site))
    }

    /// The bases of a unit
    pub(crate) fn base(&self, unit: UnitId) -> &Bases {
        &self.unit_bases[unit.index()]
    }

    /// What the unit of a declaration concludes of its declarations, and what its
    /// facts' declaration IDs are moved up by to be the check's: its base, for a
    /// typelib's, whose IDs are local to it
    fn facts_of(&self, id: DeclId) -> (&Facts, usize) {
        let bases = self.bases(id.index(), |bases| bases.decls);
        match &self.facts[bases.unit.index()] {
            UnitFacts::Own(facts) => (&**facts, 0),
            UnitFacts::Lent(library) => (&library.facts, bases.decls),
        }
    }

    /// What a unit with source's declarations are concluded to be, to add to.
    /// Nothing is concluded of a typelib's.
    pub(crate) fn facts_mut(&mut self, id: DeclId) -> &mut Facts {
        let unit = self.unit_of(id);
        match &mut self.facts[unit.index()] {
            UnitFacts::Own(facts) => facts,
            UnitFacts::Lent(_) => unreachable!("a typelib's facts are only read"),
        }
    }

    /// The facts of each unit with source
    pub(crate) fn own_facts(&self) -> impl Iterator<Item = &Facts> {
        self.facts.iter().filter_map(|facts| match facts {
            UnitFacts::Own(facts) => Some(&**facts),
            UnitFacts::Lent(_) => None,
        })
    }

    /// The underlying head of a transparent alias with source. A typelib records
    /// none: its alias is only its database declaration.
    pub(crate) fn alias(&self, decl: DeclId) -> Option<&Head> {
        let (facts, shift) = self.facts_of(decl);
        facts.aliases.get(&lowered(decl, shift))
    }

    /// The kind of a binder
    pub(crate) fn binder_kind(&self, binder: BinderRef) -> Option<KindOf> {
        let (facts, shift) = self.facts_of(binder.decl);
        facts.binder_kinds.get(&binder.lowered(shift)).copied()
    }

    /// The kind of an alias
    pub(crate) fn alias_kind(&self, decl: DeclId) -> Option<KindOf> {
        let (facts, shift) = self.facts_of(decl);
        facts.alias_kinds.get(&lowered(decl, shift)).copied()
    }

    /// The completed signature `sig` of a def or method with source. A typelib's
    /// is only in its database declaration.
    pub(crate) fn sig(&self, decl: DeclId, sig: usize) -> Option<&Sig> {
        self.surface(decl);
        self.facts_of(decl).0.sigs.get(&(decl, sig))
    }

    /// The type of a field of a class with source, by the span of its name. A
    /// typelib's class's fields are only its database members.
    pub(crate) fn field(&self, class: DeclId, name: Span) -> Option<Slot> {
        self.surface(class);
        self.facts_of(class).0.fields.get(&(class, name)).copied()
    }

    /// The surface of a declaration of the unit being elaborated.
    ///
    /// # Panics
    ///
    /// Panics for a typelib's declaration, which has none: what another unit may
    /// ask of a declaration is in its header and the database.
    pub(crate) fn surface(&self, decl: DeclId) -> &DeclNode {
        (self.decl(decl).surface()).expect("a typelib's declaration has no surface")
    }

    /// The variance of a binder
    pub(crate) fn variance(&self, binder: BinderRef) -> Option<Variance> {
        let (facts, shift) = self.facts_of(binder.decl);
        facts.variance.get(&binder.lowered(shift)).copied()
    }

    /// The variance of a binder of an enclosing declaration that `decl` uses, or
    /// `None` for one it doesn't use
    pub(crate) fn captured(&self, decl: DeclId, binder: BinderRef) -> Option<Variance> {
        let (facts, shift) = self.facts_of(decl);
        let key = (lowered(decl, shift), binder.lowered(shift));
        facts.captured.get(&key).copied()
    }

    /// The binders of enclosing declarations a declaration is lifted over
    pub(crate) fn lifted(&self, decl: DeclId) -> Option<Group<'_>> {
        let (facts, shift) = self.facts_of(decl);
        let binders = facts.lifted.get(&lowered(decl, shift))?;
        Some(Group { binders, shift })
    }

    /// The binder group of a declaration signature
    pub(crate) fn group(&self, key: (DeclId, usize)) -> Option<Group<'_>> {
        let (facts, shift) = self.facts_of(key.0);
        let binders = facts.groups.get(&(lowered(key.0, shift), key.1))?;
        Some(Group { binders, shift })
    }

    /// The database declaration of a def or method signature
    pub(crate) fn sig_decl(&self, key: (DeclId, usize)) -> Option<DeclId> {
        let linked = &self.linked[self.unit_of(key.0).index()];
        linked.sig_decls.get(&key).copied()
    }

    /// What a name refers to, given its link
    pub(crate) fn linked(&self, link: Option<LinkId>) -> Option<&Referent> {
        link.map(|link| {
            let bases = self.bases(link.index(), |bases| bases.links);
            &self.linked[bases.unit.index()].referents[link.index() - bases.links]
        })
    }

    /// What a name written in a unit with source refers to, by the span of its head
    pub(crate) fn written(&self, unit: UnitId, head: source::Span) -> Option<&Referent> {
        let written = self.shards[unit.index()].refs.get(&head);
        self.linked(written.map(|written| written.link))
    }

    /// The number of signatures of a declaration: its defs or methods, or 1
    pub(crate) fn sig_count(&self, decl: DeclId) -> usize {
        self.decl(decl).sig_count()
    }

    /// The binders written for signature `sig` of a declaration with source.
    ///
    /// A typelib's declaration has none: what another unit may ask of its
    /// binders is in [`written_binders`](Self::written_binders), its group, and
    /// its database declaration. Elaboration before population reads binders
    /// from here, since it computes what the database is filled with; it meets
    /// only declarations with source.
    pub(crate) fn binders(&self, decl: DeclId, sig: usize) -> &[Binder] {
        match self.surface(decl) {
            DeclNode::Class(class) => &class.binders,
            DeclNode::Alias(alias) => &alias.binders,
            DeclNode::Family(family) => &family.binders,
            DeclNode::Defs(defs) => &defs[sig].binders,
            DeclNode::Methods(methods) => &methods[sig].binders,
            DeclNode::Quantifier(quantifier) => &quantifier.binders,
            DeclNode::Closure(closure) => &closure.binders,
        }
    }

    /// The number of binders written for signature `sig` of a declaration
    pub(crate) fn binder_count(&self, decl: DeclId, sig: usize) -> usize {
        self.decl(decl).header.sigs[sig].binders.len()
    }

    /// What a declaration of any unit writes of a binder: what another unit's
    /// declarations may ask of it
    pub(crate) fn written_binder(&self, binder: BinderRef) -> WrittenBinder {
        self.decl(binder.decl).header.sigs[binder.sig].binders[binder.slot]
    }

    /// What a declaration of any unit writes of the binders of signature `sig`
    pub(crate) fn written_binders(
        &self,
        decl: DeclId,
        sig: usize,
    ) -> impl ExactSizeIterator<Item = WrittenBinder> + Clone + '_ {
        (0..self.binder_count(decl, sig))
            .map(move |slot| self.written_binder(BinderRef { decl, sig, slot }))
    }

    /// Record that `decl` is designated `role`
    pub(crate) fn designate(&mut self, decl: DeclId, role: Designated) {
        self.designated.insert(decl, role);
        self.designated_decls.insert(role, decl);
    }

    /// The declaration designated `role`, if it is checked
    pub(crate) fn designated_decl(&self, role: Designated) -> Option<DeclId> {
        self.designated_decls.get(&role).copied()
    }

    /// The first name written in a type that brings in the dynamic type: `std.Unknown`,
    /// or a transparent alias that writes it within its body
    pub(crate) fn written_unknown(&self, ty: &TypeExpr) -> Option<Span> {
        let mut found = None;
        ty.names(&mut |name| {
            if found.is_none() && self.names_unknown(name, &mut FxHashSet::default()) {
                found = Some(name.span);
            }
        });
        found
    }

    /// Whether a name brings in the dynamic type, looking through the aliases
    /// not in `seen`
    fn names_unknown(&self, name: &Ref, seen: &mut FxHashSet<DeclId>) -> bool {
        let Some(&Referent::Decl(decl)) = self.linked(name.link) else {
            return false;
        };
        if self.designated.get(&decl) == Some(&Designated::Unknown) {
            return true;
        }
        match self.decl(decl).surface() {
            Some(DeclNode::Alias(Alias {
                body: Some(body), ..
            })) if seen.insert(decl) => {
                let mut found = false;
                self.site(*body)
                    .ty
                    .names(&mut |name| found = found || self.names_unknown(name, seen));
                found
            }
            _ => false,
        }
    }

    /// Signature `sig` of a method declaration
    pub(crate) fn method(&self, decl: DeclId, sig: usize) -> &Method {
        match self.surface(decl) {
            DeclNode::Methods(methods) => &methods[sig],
            _ => unreachable!("only a method declaration has methods"),
        }
    }

    /// Each written type as interned, with the kinds of the binders of the group it
    /// is interpreted in. A type written in a case of a schema family is left out:
    /// its group is inside the family's, and the family's declaration holds it
    /// closed over both.
    pub(crate) fn site_kinds(&self) -> impl Iterator<Item = (TypeId, Vec<Kind>)> + '_ {
        let cased = |site: &Site| {
            site.group().is_some_and(|(decl, _)| {
                let outer = self.decl(decl).outer;
                self.decl(decl).kind == DeclKind::Quantifier
                    && outer.is_some_and(|(outer, _)| {
                        matches!(self.decl(outer).surface(), Some(DeclNode::Family(_)))
                    })
            })
        };
        self.sites()
            .filter(move |(_, site)| !cased(site))
            .map(|(_, site)| {
                let ty = site.interned.get().expect("population interns each site");
                let kinds = site.group().map_or_else(Vec::new, |key| {
                    self.group(key)
                        .expect("population groups each signature")
                        .iter()
                        .map(|binder| {
                            self.binder_kind(binder)
                                .expect("every binder has a kind")
                                .kind
                        })
                        .collect()
                });
                (ty, kinds)
            })
    }

    /// The rigids a declaration signature's body is checked under, one for each
    /// binder of its group. A binder lifted from an enclosing declaration is that
    /// declaration's rigid, so a closure's types agree with its enclosing def's.
    pub(crate) fn group_rigids(&self, db: &Database, key: (DeclId, usize)) -> Vec<TypeId> {
        let Some(group) = self.group(key) else {
            return Vec::new();
        };
        group
            .iter()
            .map(|binder| {
                let owner = (binder.decl, binder.sig);
                let slot = self
                    .group(owner)
                    .expect("a binder's declaration is grouped")
                    .position(binder)
                    .expect("a binder is in its own declaration's group");
                let rigids = db.rigids(self.sig_decl(owner).expect("every signature is declared"));
                // A group too large to populate left its declaration without binders
                rigids.get(slot).copied().unwrap_or_else(|| {
                    db.unknown_of(
                        self.binder_kind(binder)
                            .expect("every binder has a kind")
                            .kind,
                    )
                })
            })
            .collect()
    }

    /// A declaration's signature `sig`'s type under its rigids, if it's a function
    /// type.
    ///
    /// A `do` block's implicit binders stand for its omitted channels, which each
    /// use gives types rather than the block being generic over them, so they stay
    /// references to a group of their own.
    pub(crate) fn declared_signature(
        &self,
        db: &Database,
        decl: DeclId,
        sig: usize,
    ) -> Option<Function> {
        let id = self.sig_decl((decl, sig)).unwrap_or(decl);
        let mut ty = db.declaration(id).ty;
        if let Type::Quantified { body, .. } = db.ty(ty) {
            let mut rigids = self.group_rigids(db, (decl, sig));
            if db.declaration(id).source.kind == DeclKind::Closure {
                let group = self.group((decl, sig)).into_iter().flatten();
                let own = group.enumerate().filter(|(_, binder)| binder.decl == decl);
                // The binders it writes are rigid, as a def's are
                let implicit = own.skip(self.binder_count(decl, sig));
                for (slot, (index, _)) in implicit.enumerate() {
                    rigids[index] = db.intern(Type::Bound {
                        reference: BoundRef::new(0, slot),
                        kind: Kind::Type,
                    });
                }
            }
            ty = db.substitute(*body, &rigids);
        }
        match db.ty(ty) {
            Type::Function(function) => Some(function.clone()),
            _ => None,
        }
    }

    /// The signature whose database declaration a declaration's own ID holds: its
    /// implementation, or its first signature when it has none
    pub(crate) fn primary_sig(&self, decl: DeclId) -> usize {
        self.decl(decl).primary_sig().unwrap_or(0)
    }

    /// The export of `unit` named `name`
    pub(crate) fn export(&self, unit: UnitId, name: &str) -> Option<&Export> {
        let shard = &self.shards[unit.index()];
        find_export(&shard.exports, &shard.strings, name)
    }

    /// The source text of a span of a unit, for lowering and flow analysis, which
    /// read only units with source
    pub(crate) fn text(&self, unit: UnitId, span: source::Span) -> &'u str {
        self.shards[unit.index()]
            .info
            .source
            .expect("only a unit with source is read as text")
            .file
            .str(span)
    }
}

/// A declaration of a typelib whose declarations a check numbers from `shift`, as
/// the typelib numbers it
fn lowered(decl: DeclId, shift: usize) -> DeclId {
    DeclId::from_index(decl.index() - shift)
}

impl BinderRef {
    /// A typelib's binder, as a check that numbers its declarations from `shift`
    /// numbers it
    pub(crate) fn raised(self, shift: usize) -> Self {
        Self {
            decl: DeclId::from_index(self.decl.index() + shift),
            ..self
        }
    }

    /// The reverse of [`raised`](Self::raised)
    fn lowered(self, shift: usize) -> Self {
        Self {
            decl: lowered(self.decl, shift),
            ..self
        }
    }
}

/// The unit of a shard that is not yet linked
pub(crate) fn local() -> UnitId {
    UnitId::from_index(0)
}

/// What the checker knows of a unit, whether or not its source is at hand
#[derive(Clone)]
pub(crate) struct UnitInfo<'u> {
    /// The module's name; absent for a script
    pub(crate) module: Option<&'u str>,
    pub(crate) path: &'u Path,
    /// The unit, when it is checked from source
    pub(crate) source: Option<&'u Unit<'u>>,
    /// How the unit is checked
    pub(crate) settings: Settings,
}

impl UnitInfo<'_> {
    /// The span covering `a` and `b`, either of which may be [`INVALID_SPAN`].
    /// Joining spans on different lines needs the source, since how far apart
    /// they are depends on the lines between.
    pub(crate) fn join(&self, a: Span, b: Span) -> Span {
        if a == INVALID_SPAN {
            return b;
        }
        if b == INVALID_SPAN {
            return a;
        }
        let file = &self.source.expect("spans are joined only with source").file;
        let (a, b) = (file.byte_range(a), file.byte_range(b));
        let start = a.start.min(b.start);
        let end = a.end.max(b.end);
        file.locate(source::Span::from(
            start as source::Offset..end as source::Offset,
        ))
    }
}

/// A binder: slot `slot` of signature `sig` of a declaration. `sig` indexes the
/// declaration's defs or methods, and is 0 for any other declaration. The implicit
/// binders of a signature's omitted ambient channels follow its written binders.
/// Outer declarations are allocated first, so the order is outermost first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct BinderRef {
    pub(crate) decl: DeclId,
    pub(crate) sig: usize,
    pub(crate) slot: usize,
}

/// What a declaration writes of a binder, as another unit's declarations see it:
/// whether a typelib's declaration or one checked from source
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WrittenBinder {
    pub(crate) kind: BinderKind,
    /// The binder's name, in its declaration's unit
    pub(crate) name: StrId,
    pub(crate) bound: bool,
    pub(crate) default: bool,
}

/// A type expression written in source, and how it is used
#[derive(Clone)]
pub(crate) struct Site {
    /// The shard's own unit, which a typelib leaves implicit
    pub(crate) unit: UnitId,
    pub(crate) ty: TypeExpr,
    pub(crate) role: Role,
    /// The def or method signature whose ambient channels a function type written
    /// here takes when it omits its own
    pub(crate) ambient: Option<(DeclId, usize)>,
    /// The declaration signature whose body or signature the type is written in,
    /// absent at a unit's top level
    pub(crate) owner: Option<(DeclId, usize)>,
    /// The type as interned in its group
    pub(crate) interned: Interned,
}

impl Site {
    /// The declaration signature whose binder group the type is interpreted in
    pub(crate) fn group(&self) -> Option<(DeclId, usize)> {
        match self.role {
            Role::Bound(binder) | Role::Default(binder) => Some((binder.decl, binder.sig)),
            Role::Alias(decl) | Role::CaseBody(decl) | Role::CaseResult(decl) => Some((decl, 0)),
            Role::Type | Role::Cast | Role::Rest | Role::Pattern => self.owner,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// The annotation of a binding, or a return type or ambient channel: a type
    Type,
    /// The type of a checked cast
    Cast,
    /// The annotation of a rest binding: a type for each item, or a schema for the
    /// whole pack
    Rest,
    /// A pattern a rest binding's `@...` expands over the packs it names
    Pattern,
    /// A binder's bound
    Bound(BinderRef),
    /// A binder's default
    Default(BinderRef),
    /// The body of a transparent alias
    Alias(DeclId),
    /// The schema a case of a schema family matches, by the declaration of the case's
    /// binders
    CaseBody(DeclId),
    /// The application of its family a case builds, by the declaration of the case's
    /// binders
    CaseResult(DeclId),
}

/// A kind, and whether nothing determined it but a name with no known kind
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KindOf {
    pub(crate) kind: Kind,
    /// No declaration determined the kind, and an external or erroneous name might
    /// have, so a mismatch is not reported
    pub(crate) flexible: bool,
}

/// A type in a completed signature, before it is interned
#[derive(Clone, Copy)]
pub(crate) enum Slot {
    Annot(SiteId),
    /// Omitted, so dynamic
    Unknown,
    /// An omitted receiver annotation: the class applied to its own binders
    SelfType,
    /// An omitted class method receiver annotation: `Type` of the class applied to
    /// its own binders
    ObjectType,
    /// A strict unit's omitted return type
    Nil,
}

/// The type of a rest parameter, before it is interned
#[derive(Clone, Copy)]
pub(crate) enum RestSlot {
    /// A type for each item: `{*T}`, `{**T}` or `{*T, **T}` by the rest's kind
    Items(RestKind, Slot),
    /// A schema for the whole pack
    Pack(SiteId),
    /// A type pattern expanded over the packs it names
    Pattern(SiteId),
}

#[derive(Clone, Copy)]
pub(crate) enum ParamTy {
    Single(Slot),
    Rest(RestSlot),
}

/// An ambient channel of a signature or function type
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ambient {
    /// Written where it is used
    Written,
    /// An implicit binder of a signature that omits the channel
    Implicit(BinderRef),
    /// The channel written on the def or method signature `(decl, sig)`
    Of(DeclId, usize),
    /// `Value`, outside a def's signature
    Value,
}

/// A def or method signature, completed with the defaults for what it omits
#[derive(Clone)]
pub(crate) struct Sig {
    /// Each parameter's type, by its index in the signature's parameters
    pub(crate) params: Vec<ParamTy>,
    /// The scope of the method whose receiver the first parameter is, if any:
    /// an instance or class method's
    pub(crate) receiver: Option<Scope>,
    pub(crate) input: Ambient,
    pub(crate) output: Ambient,
    pub(crate) ret: Slot,
}

/// A declaration of `std` or `strand` the checker treats specially
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Designated {
    /// `std.Never`, which is bottom
    Never,
    /// `std.Unknown`, the dynamic type
    Unknown,
    /// `std.Phantom`, which marks its arguments as used covariantly
    Phantom,
    /// `std.getter`, which makes a method a computed field's getter
    Getter,
    /// `std.setter`, which makes a method a computed field's setter
    Setter,
    /// `std.abstract`, which forbids instantiating a class
    Abstract,
    /// `std.exhaustive`, which makes a class's direct subclasses its cases
    Exhaustive,
    /// `std.final`, which forbids subclassing a class
    Final,
    /// `std.mixable`, which lets a class be combined with unrelated classes
    Mixable,
    /// `std.unsealed`, which lets other modules inherit from a class
    Unsealed,
    /// `std.Fmt`, the value of a `t"..."` sequence
    Fmt,
    /// `std.FmtValue`, an interpolation binding a value to a specification
    FmtValue,
    /// `std.FmtParam`, an unbound `${#...}` interpolation
    FmtParam,
    /// `std.Float`, the class of a float literal
    Float,
    /// `std.Bin`, the class of a binary string
    Bin,
    /// `std.Array`, the class of an array literal
    Array,
    /// `std.Dict`, the class of a dict literal
    Dict,
    /// `std.Pack`, the class of a pack literal
    Pack,
    /// `std.Record`, the class of a data literal with positional items
    Record,
    /// `std.Range`, the class of a range
    Range,
    /// `std.Spread`, which a spread item spreads
    Spread,
    /// `std.Unpack`, which a pattern unpacks
    Unpack,
    /// `strand.PipeSender`, which stands for the embedding's pipe sender
    PipeSender,
    /// `strand.PipeReceiver`, which stands for the embedding's pipe receiver
    PipeReceiver,
    /// `strand.ScriptIn`, which stands for the embedding's script input
    ScriptIn,
    /// `strand.ScriptOut`, which stands for the embedding's script output
    ScriptOut,
    Intrinsic(Intrinsic),
}

/// A declaration, of a unit with source or of a typelib
#[derive(Clone)]
pub(crate) struct Decl<'u> {
    /// The shard's own unit, which a typelib leaves implicit
    pub(crate) unit: UnitId,
    pub(crate) kind: DeclKind,
    /// The declared name; absent for a closure
    pub(crate) name: Option<Name>,
    /// What the declaration writes that the database doesn't hold and another
    /// unit's declarations may ask about
    pub(crate) header: Cow<'u, Header>,
    /// The declaration's surface, which only its own unit's elaboration reads;
    /// absent for a typelib's declaration, which is held in the database's form
    surface: Option<DeclNode>,
    /// The declaration this one is nested in, and which of its signatures, whose
    /// binders it may capture
    pub(crate) outer: Option<(DeclId, usize)>,
    /// The syntax the declaration was collected from, for lowering; absent for a
    /// unit checked without its source
    pub(crate) ast: Option<DeclAst<'u>>,
}

/// A declaration's surface
#[derive(Clone)]
pub(crate) enum DeclNode {
    /// A class or protocol
    Class(Class),
    /// A transparent or opaque alias
    Alias(Alias),
    /// A schema family, which is an opaque alias
    Family(Family),
    /// A function's implementation and its `@def` overloads, in source order. The
    /// implementation is absent when only overloads were written.
    Defs(Vec<Def>),
    /// The methods of one name in a class body, in source order
    Methods(Vec<Method>),
    /// A lambda or field initializer
    Closure(Closure),
    /// The binders of a quantified function type
    Quantifier(Quantifier),
}

/// What a declaration writes of its signatures that the database doesn't hold, as
/// other units' declarations see them. A unit with source derives it from the
/// declaration's surface, and a typelib records it. It holds no ID but those of
/// its unit's strings, so it is the same in every check.
#[derive(Clone, Debug, Default)]
pub(crate) struct Header {
    /// Each signature, in order: a function's defs or methods, or the one
    /// signature of any other declaration
    pub(crate) sigs: Vec<SigHeader>,
    /// The signature whose database declaration the declaration's own ID holds: a
    /// def's or method's implementation, if it has one
    pub(crate) primary: Option<usize>,
}

impl Header {
    /// The header of a declaration with source, whose surface writes its types at
    /// `sites`, which are its unit's and not yet linked
    pub(crate) fn of(node: &DeclNode, sites: &[Site]) -> Self {
        let site = |site: SiteId| sites[site.index()].ty.span();
        let written = |binders: &[Binder]| -> Box<[WrittenBinder]> {
            (binders.iter())
                .map(|binder| WrittenBinder {
                    kind: binder.kind,
                    name: binder.name.text,
                    bound: binder.bound.is_some(),
                    default: binder.default.is_some(),
                })
                .collect()
        };
        let plain = |binders: &[Binder]| SigHeader {
            binders: written(binders),
            located: Located::default(),
        };
        // Only a def or method is located, as a typelib locates them
        let function = |binders: &[Binder], signature: &Signature| SigHeader {
            binders: written(binders),
            located: Located {
                binders: (binders.iter())
                    .map(|binder| LocatedBinder {
                        name: binder.name.span,
                        bound: binder.bound.map(site),
                    })
                    .collect(),
                params: (signature.params.iter())
                    .map(|param| LocatedParam {
                        kind: match param.kind {
                            ParamKind::Pos => ParamKind::Pos,
                            ParamKind::Key { key } => ParamKind::Key { key },
                            ParamKind::ConstKey { .. } => ParamKind::ConstKey { key: None },
                            ParamKind::Rest { kind, .. } => ParamKind::Rest {
                                kind,
                                pattern: false,
                            },
                        },
                        name: param.name,
                        annot: param.annot.map(site),
                    })
                    .collect(),
                input: signature.input.map(site),
                output: signature.output.map(site),
                ret: signature.ret.map(site),
            },
        };
        let sigs = match node {
            DeclNode::Class(class) => vec![plain(&class.binders)],
            DeclNode::Alias(alias) => vec![plain(&alias.binders)],
            DeclNode::Family(family) => vec![plain(&family.binders)],
            DeclNode::Quantifier(quantifier) => vec![plain(&quantifier.binders)],
            DeclNode::Closure(closure) => vec![plain(&closure.binders)],
            DeclNode::Defs(defs) => (defs.iter())
                .map(|def| function(&def.binders, &def.sig))
                .collect(),
            DeclNode::Methods(methods) => (methods.iter())
                .map(|method| function(&method.binders, &method.sig))
                .collect(),
        };
        Self {
            sigs,
            primary: node.primary(),
        }
    }
}

/// A signature of a declaration, as its [`Header`] holds it
#[derive(Clone, Debug)]
pub(crate) struct SigHeader {
    /// The binders it writes, in order
    pub(crate) binders: Box<[WrittenBinder]>,
    /// Where it writes what diagnostics point at
    pub(crate) located: Located,
}

/// Where a def's or method's signature writes what diagnostics about another
/// unit's declarations point at, and how its parameters are named: what a typelib
/// keeps of its surface beside the database's record
#[derive(Clone, Debug, Default)]
pub(crate) struct Located {
    /// Each written binder's, in order
    pub(crate) binders: Box<[LocatedBinder]>,
    pub(crate) params: Box<[LocatedParam]>,
    /// The annotations of its `<` and `>` implicit parameters and of its return
    pub(crate) input: Option<Span>,
    pub(crate) output: Option<Span>,
    pub(crate) ret: Option<Span>,
}

/// Where a binder is named and bounded
#[derive(Clone, Copy, Debug)]
pub(crate) struct LocatedBinder {
    pub(crate) name: Span,
    pub(crate) bound: Option<Span>,
}

/// A parameter: how it is passed and named, and where it is annotated. One passed
/// by a constant key keeps no key.
#[derive(Clone, Debug)]
pub(crate) struct LocatedParam {
    pub(crate) kind: ParamKind,
    pub(crate) name: Option<Name>,
    pub(crate) annot: Option<Span>,
}

/// The syntax a declaration was collected from
#[derive(Clone)]
pub(crate) enum DeclAst<'u> {
    Class(&'u ast::Class),
    Alias(#[expect(dead_code, reason = "an alias has no body to lower")] &'u ast::TypeAlias),
    Family(#[expect(dead_code, reason = "a family has no body to lower")] &'u ast::TypeFamily),
    Defs(Vec<&'u ast::Def>),
    Methods(Vec<&'u ast::Method>),
    Closure(&'u ast::Function),
}

impl Decl<'_> {
    /// The span of the declared name; a declaration that is a type is named
    pub(crate) fn name_span(&self) -> Option<Span> {
        self.name.map(|name| name.span)
    }
}

impl<'u> Decl<'u> {
    /// A declaration of a unit with source, not yet linked
    pub(crate) fn sourced(
        kind: DeclKind,
        name: Option<Name>,
        surface: DeclNode,
        outer: Option<(DeclId, usize)>,
        ast: Option<DeclAst<'u>>,
    ) -> Self {
        Self {
            unit: local(),
            kind,
            name,
            // Filled once the surface is whole
            header: Cow::Owned(Header::default()),
            surface: Some(surface),
            outer,
            ast,
        }
    }

    /// A typelib's declaration, not yet linked, whose header the typelib lends
    pub(crate) fn lent(
        kind: DeclKind,
        name: Name,
        header: &'u Header,
        class: Option<DeclId>,
    ) -> Self {
        Self {
            unit: local(),
            kind,
            name: Some(name),
            header: Cow::Borrowed(header),
            surface: None,
            outer: class.map(|class| (class, 0)),
            ast: None,
        }
    }

    /// The declaration's surface, or `None` for a typelib's. Only the
    /// elaboration of the declaration's own unit reads it: what another unit's
    /// declarations ask is in its header and the database.
    pub(crate) fn surface(&self) -> Option<&DeclNode> {
        self.surface.as_ref()
    }

    /// The surface collection is filling
    pub(crate) fn surface_mut(&mut self) -> &mut DeclNode {
        (self.surface.as_mut()).expect("only a declaration with source is collected")
    }

    /// Whether the declaration is of a unit with source
    pub(crate) fn is_sourced(&self) -> bool {
        self.surface.is_some()
    }

    /// The number of signatures: its defs or methods, or 1
    pub(crate) fn sig_count(&self) -> usize {
        self.header.sigs.len()
    }

    /// The signature whose database declaration the declaration's own ID holds: a
    /// def's or method's implementation, if it has one
    pub(crate) fn primary_sig(&self) -> Option<usize> {
        self.header.primary
    }
}

impl DeclNode {
    /// A def's or method's implementation, if it has one, which its header
    /// records as its primary signature
    fn primary(&self) -> Option<usize> {
        match self {
            DeclNode::Defs(defs) => defs.iter().position(|def| !def.type_only),
            // A protocol member is type-only, but not an overload signature
            DeclNode::Methods(methods) => methods.iter().position(|method| !method.overload),
            DeclNode::Class(_)
            | DeclNode::Alias(_)
            | DeclNode::Family(_)
            | DeclNode::Closure(_)
            | DeclNode::Quantifier(_) => None,
        }
    }

    /// A def's or method's implementation, if it has one and `@def` overloads,
    /// which are then its type rather than the implementation's signature
    pub(crate) fn overloaded_impl(&self) -> Option<usize> {
        let primary = self.primary()?;
        let overloaded = match self {
            DeclNode::Defs(defs) => defs.iter().any(|def| def.type_only),
            DeclNode::Methods(methods) => methods.iter().any(|method| method.overload),
            _ => false,
        };
        overloaded.then_some(primary)
    }

    /// The signature of a def, method or closure
    pub(crate) fn signature(&self, sig: usize) -> &Signature {
        match self {
            DeclNode::Defs(defs) => &defs[sig].sig,
            DeclNode::Methods(methods) => &methods[sig].sig,
            DeclNode::Closure(closure) => &closure.sig,
            DeclNode::Class(_)
            | DeclNode::Alias(_)
            | DeclNode::Family(_)
            | DeclNode::Quantifier(_) => {
                unreachable!("only a def, method or closure has a signature")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Referent {
    Decl(DeclId),
    Binder(BinderRef),
    /// A binding that exists only at runtime, such as a `let` or a parameter
    Value(UnitSpan),
    /// Nothing, for a reason already diagnosed
    Error,
    /// A checked module, reached by a name that is not dotted, which a shard
    /// names only once linked
    Module(UnitId),
}

/// A name a unit with source writes: its link, and where the name ends, which
/// for a path is its last field
#[derive(Clone, Copy, Debug)]
pub(crate) struct Written {
    pub(crate) link: LinkId,
    pub(crate) name: source::Span,
}

/// What an unresolved name or export refers to. A module is one of its unit's
/// module table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Local(Referent),
    /// An item of a module, by name
    Import {
        module: ModuleId,
        item: StrId,
    },
    Module(ModuleId),
}

/// The head of a transparent alias's underlying type
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Head {
    /// A class, protocol or opaque alias, or a declaration that is not a type
    Decl(DeclId),
    Binder(BinderRef),
    /// A union, function type, schema or constant
    Structural,
    /// Nothing, for a reason already diagnosed
    Error,
}

struct ImportCycle {
    span: Span,
    chain: String,
}

impl Report for ImportCycle {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "import cycle")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        vec![(
            NoteKind::Info,
            format!("{} re-export each other", self.chain),
        )]
    }
}

/// A case's result that doesn't apply the case's own family
struct CaseResult {
    span: Span,
    family: String,
}

impl Report for CaseResult {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a case's result must apply its family, `{}`",
            self.family
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// Two cases of a family that a schema may both fit
struct OverlappingCases {
    span: Span,
    family: String,
    /// The earlier case, by its number from 1, and where it's written
    first: (usize, Span),
    second: usize,
    /// A key that one case requires and the other may lack, with their numbers
    hint: Option<(String, usize, usize)>,
    /// Whether a case includes the family, whose cases then have no keys
    inductive: bool,
}

impl Report for OverlappingCases {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "cases {} and {} of `{}` overlap",
            self.first.0, self.second, self.family
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        vec![Annotation {
            kind: AnnotationKind::Context,
            unit: None,
            span: self.first.1,
            message: format!("case {}", self.first.0),
        }]
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let mut notes = Vec::new();
        if let Some((key, requires, allows)) = &self.hint {
            notes.push((
                NoteKind::Info,
                format!(
                    "case {requires} requires `{key}`, which case {allows} may have, so a \
                     schema with it can fit both"
                ),
            ));
        }
        let help = match self.inductive {
            true => {
                "cases differ by a count of positional items, or an item whose types share no \
                 value"
            }
            false => {
                "cases differ by a key one requires and the other can't have, a count of \
                 positional items, or an item whose types share no value"
            }
        };
        notes.push((NoteKind::Help, help.to_owned()));
        notes
    }
}

/// Two overloads of a function that a call may both fit
struct OverlappingOverloads {
    /// The later overload's name
    span: Span,
    name: String,
    /// The earlier overload's name
    first: Span,
    /// A key that one overload requires and the other may lack, and whether the
    /// earlier is the one that requires it
    hint: Option<(String, bool)>,
}

impl Report for OverlappingOverloads {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "this overload of `{}` accepts calls an earlier overload accepts",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        vec![Annotation {
            kind: AnnotationKind::Context,
            unit: None,
            span: self.first,
            message: "the earlier overload".to_owned(),
        }]
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let mut notes = Vec::new();
        if let Some((key, earlier)) = &self.hint {
            let (requires, allows) = match earlier {
                true => ("the earlier overload", "this one"),
                false => ("this overload", "the earlier one"),
            };
            notes.push((
                NoteKind::Info,
                format!(
                    "{requires} requires `{key}`, which {allows} may take, so a call that \
                     passes it can fit both"
                ),
            ));
        }
        let help = "overloads differ by a key one requires and the other can't take, a count of \
                    positional arguments, or a parameter whose types share no value";
        notes.push((NoteKind::Help, help.to_owned()));
        notes
    }
}

/// An annotation of an overloaded function's implementation, which its overloads
/// make inert
struct InertAnnotation {
    span: Span,
}

impl Report for InertAnnotation {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "an overloaded function's implementation ignores this annotation"
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        vec![(
            NoteKind::Help,
            "its overloads are its type, and its body is checked under each of them; remove the \
             annotation"
                .to_owned(),
        )]
    }
}

/// A case of a family that no schema fits
struct EmptyCase {
    span: Span,
    family: String,
    /// The case's number, from 1
    case: usize,
    /// The key of a required item of it that has no value
    key: Option<String>,
    /// Whether it instead includes its family, no case of which a schema fits
    /// is without it
    endless: bool,
}

impl Report for EmptyCase {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "no schema fits case {} of `{}`", self.case, self.family)
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = match &self.key {
            _ if self.endless => format!(
                "it includes `{0}`, and each case of `{0}` a schema could fit does too",
                self.family
            ),
            Some(key) => format!("nothing is a value of its required item `{key}`"),
            None => "nothing is a value of one of its required items".to_owned(),
        };
        vec![(NoteKind::Info, note)]
    }
}

/// A case of a family that includes itself, of a form such a family's cases
/// may not have
struct UnadmittedCase {
    span: Span,
    family: String,
    /// The case's number, from 1
    case: usize,
    restriction: Unadmitted,
}

impl Report for UnadmittedCase {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let Self { case, family, .. } = self;
        match self.restriction {
            Unadmitted::Keyed => write!(w, "case {case} of `{family}` may have a keyed item"),
            Unadmitted::NotLast => write!(
                w,
                "case {case} of `{family}` includes `{family}` before its last item"
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = match self.restriction {
            Unadmitted::Keyed => {
                "the cases of a family that includes itself have only \
                                   positional items"
            }
            Unadmitted::NotLast => "a case includes its family only as its last item",
        };
        vec![(NoteKind::Info, note.to_owned())]
    }
}

/// A binder of a family that a case's schema names and its result doesn't, so
/// that nothing relates it to the family's argument
struct CaseBinder {
    span: Span,
    binder: String,
}

impl Report for CaseBinder {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "the case uses `{}`, which its result doesn't pass on",
            self.binder
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

struct AliasCycle(Span);

impl Report for AliasCycle {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "alias refers to itself")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct MissingModule {
    span: Span,
    module: String,
}

impl Report for MissingModule {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "module `{}` not found", self.module)
    }

    fn span(&self) -> Span {
        self.span
    }
}

struct MissingExport {
    span: Span,
    module: String,
    item: String,
}

impl Report for MissingExport {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "module `{}` has no export `{}`", self.module, self.item)
    }

    fn span(&self) -> Span {
        self.span
    }
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Type => "a type",
        Kind::Schema => "a schema",
    }
}

/// A type name that names something other than a type
struct NotAType {
    span: Span,
    name: String,
}

impl Report for NotAType {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` is not a type", self.name)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A type or schema where the other is expected
#[derive(Clone)]
struct KindMismatch {
    span: Span,
    expected: Kind,
    /// Where the kind was declared, when in the same unit
    declared: Option<Span>,
    /// What to write in place of the kind found
    schema: Option<SchemaUse>,
}

/// What a kind mismatch suggests for a schema written where a type is expected, or
/// a type where a schema is
#[derive(Clone)]
enum SchemaUse {
    /// A dict with the schema, as written or named
    Dict(String),
    /// A class applied to the vertical schema
    Vertical,
    /// The schema, as written or named, expanded into a class's items
    Expand(String),
    /// The type, as written, repeated rather than included
    Repeat(String),
}

impl Report for KindMismatch {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let found = match self.expected {
            Kind::Type => Kind::Schema,
            Kind::Schema => Kind::Type,
        };
        write!(
            w,
            "expected {}, found {}",
            kind_name(self.expected),
            kind_name(found)
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        declared_here(self.declared)
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let help = match &self.schema {
            Some(SchemaUse::Dict(schema)) => {
                format!("for a dict with this schema, write `Dict[{schema}]`")
            }
            Some(SchemaUse::Vertical) => {
                "apply a class to it, as in `Dict $` or `Tuple ...$`".to_owned()
            }
            Some(SchemaUse::Expand(schema)) => {
                format!("to give the schema's items, expand it: `...{schema}`")
            }
            Some(SchemaUse::Repeat(ty)) => {
                format!("for any number of the type, write `*{ty}`")
            }
            None => return Vec::new(),
        };
        vec![(NoteKind::Help, help)]
    }
}

/// A note of where something was declared, when in the same unit
fn declared_here(declared: Option<Span>) -> Vec<Annotation> {
    declared
        .map(|span| Annotation {
            kind: AnnotationKind::Context,
            unit: None,
            span,
            message: "declared here".to_owned(),
        })
        .into_iter()
        .collect()
}

/// Type arguments applied to what takes none
struct NotGeneric {
    span: Span,
    /// Whether the base is a schema rather than a non-generic type
    schema: bool,
}

impl Report for NotGeneric {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        if self.schema {
            write!(w, "a schema takes no type arguments")
        } else {
            write!(w, "type takes no type arguments")
        }
    }

    fn span(&self) -> Span {
        self.span
    }
}

struct TooManyTypeArgs(Span);

impl Report for TooManyTypeArgs {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "too many type arguments")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A schema item given as a type argument for a schema binder, which takes a schema
/// or its shorthand types
struct ShorthandItem {
    span: Span,
    /// The declaration applied
    name: String,
}

impl Report for ShorthandItem {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` takes a schema, a type, or a key and a value type",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An inclusion among the type arguments of a declaration with a required schema
/// binder, which an inclusion's items can't fill
struct UnfilledSchema {
    span: Span,
    /// The declaration applied
    name: String,
    /// The schema binder
    binder: String,
}

impl Report for UnfilledSchema {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "an inclusion's items can't fill `{}`'s schema binder `{}`",
            self.name, self.binder
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

struct UnknownTypeKeyword {
    span: Span,
    name: String,
}

impl Report for UnknownTypeKeyword {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "no binder takes the keyword type argument `{}`",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A receiver annotation that doesn't relate to its method's class as its
/// signature requires
struct BadReceiver {
    span: Span,
    class: String,
    bound: ReceiverBound,
    /// The relation could not be decided either way
    undecided: bool,
}

/// What a receiver annotation must be below or above
#[derive(Clone, Copy)]
enum ReceiverBound {
    /// An overload's is below the class
    Class,
    /// An overload's is below its implementation's annotated receiver
    Implementation,
    /// An implementation's is above the class
    Instances,
}

impl Report for BadReceiver {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let class = &self.class;
        match (self.bound, self.undecided) {
            (ReceiverBound::Implementation, false) => {
                write!(w, "`self` must be below the implementation's `self`")
            }
            (ReceiverBound::Implementation, true) => {
                write!(
                    w,
                    "cannot tell whether this is below the implementation's `self`"
                )
            }
            (bound, undecided) => {
                let relation = match bound {
                    ReceiverBound::Instances => "supertype",
                    _ => "subtype",
                };
                match undecided {
                    false => write!(w, "`self` must be a `{class}` or a {relation} of it"),
                    true => write!(
                        w,
                        "cannot tell whether this is a `{class}` or a {relation} of it"
                    ),
                }
            }
        }
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A method implementation's receiver annotation that narrows or specializes
/// its class, which only an overload may do
struct SpecializedReceiver {
    span: Span,
    class: String,
}

impl Report for SpecializedReceiver {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "only an `@def` overload may narrow `self` below a `{}`",
            self.class
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A type argument, or a binder's default, that doesn't satisfy its binder's bound
struct BoundViolation {
    span: Span,
    /// The binder with its bound, as written: `T @ Num`
    binder: String,
    default: bool,
}

impl Report for BoundViolation {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.default {
            false => write!(w, "this does not satisfy `{}`", self.binder),
            true => write!(w, "the default does not satisfy `{}`", self.binder),
        }
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A rest binder's bound that may have items its sigil doesn't take
struct BoundLanes(Span, Rest);

impl Report for BoundLanes {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let (sigil, items) = match self.1 {
            Rest::Positional => ("*", "positional items"),
            Rest::Keyed => ("**", "items keyed by symbols"),
            Rest::All => ("...", "positional items and items keyed by symbols"),
        };
        write!(w, "a `{sigil}` binder's bound must have only {items}")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// `Meta` or `Impl` written of what isn't a class
struct NotAClass {
    span: Span,
    /// `Meta` or `Impl`, as written
    former: &'static str,
}

impl Report for NotAClass {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` needs a class", self.former)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A channel written on a getter or setter that doesn't admit `Value`
struct AccessorChannel {
    span: Span,
    setter: bool,
    input: bool,
}

impl Report for AccessorChannel {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let accessor = if self.setter { "setter" } else { "getter" };
        let channel = if self.input { "input" } else { "output" };
        write!(
            w,
            "a {accessor}'s {channel} must be `Value`: a {accessor} runs without its caller's channels"
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A decorated method whose decorators give something other than a function,
/// which the class can't install, or an overloaded def whose implementation's
/// do, which its overloads can't describe
struct SettledValue {
    span: Span,
    /// What's decorated: a method, getter, setter or overloaded def
    what: &'static str,
}

impl Report for SettledValue {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a {}'s decorators must give a function", self.what)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A decorated method or export whose decorators reach its own declaration,
/// through those of others or not, so they can't settle
struct SettledCycle {
    span: Span,
    /// What's decorated: a method, getter, setter, def or class
    what: &'static str,
}

impl Report for SettledCycle {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a {}'s decorators depend on what they give", self.what)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A public decorated declaration whose decorators settled to what no typelib
/// can write, so that its importers read it as unknown
struct UnquotableResult {
    span: Span,
    /// What's decorated: a method, getter, setter, def or class
    what: &'static str,
    /// Why it can't be written: a private declaration's kind and name, or the part
    /// that no type expression writes
    why: Result<&'static str, (&'static str, String)>,
}

impl Report for UnquotableResult {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match &self.why {
            Ok(form) => write!(
                w,
                "a {}'s decorators give a type no typelib can write: {form}",
                self.what
            ),
            Err((kind, name)) => write!(
                w,
                "a {}'s decorators give a type naming private {kind} `{name}`",
                self.what
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let mut notes = vec![(
            NoteKind::Info,
            "an importer sees it as `Unknown`".to_owned(),
        )];
        if let Err((_, name)) = &self.why {
            notes.push((NoteKind::Help, format!("declare `{name}` with `pub`")));
        }
        notes
    }
}

/// A function type whose parameters admit keys that aren't symbols
struct ParameterKeys(Span);

impl Report for ParameterKeys {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "function parameters must have symbol keys")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A rest whose schema, or a pack its pattern maps over, may have items outside
/// its lanes
struct RestLanes {
    span: Span,
    kind: RestKind,
    pattern: bool,
}

impl Report for RestLanes {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let (sigil, items) = match self.kind {
            RestKind::Pos => ("*", "positional items"),
            RestKind::Key => ("**", "items keyed by symbols"),
            RestKind::Mixed => ("...", "positional items and items keyed by symbols"),
        };
        match self.pattern {
            true => write!(
                w,
                "a `{sigil}` rest's pattern must map over packs of only {items}"
            ),
            false => write!(w, "a `{sigil}` rest's schema must have only {items}"),
        }
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A keyed `...` pattern over a pack that may have keyed items, whose keys its
/// own key would replace
struct KeyedPatternPacks(Span);

impl Report for KeyedPatternPacks {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "a keyed `...` pattern must map over packs of only positional items"
        )
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A quantified function type written as a type argument, which instantiating a
/// binder with would be impredicative
struct QuantifiedArgument(Span);

impl Report for QuantifiedArgument {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a generic function type can't be a type argument")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A checked cast whose type brings in the dynamic type, which any value fits, so
/// only an unchecked cast can assert it
struct DynamicCast(Span);

impl Report for DynamicCast {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a checked cast can't bring in `Unknown`; use `!@`")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A `Repeat` written with a negative count
struct NegativeCount(Span);

impl Report for NegativeCount {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a repeated schema can't have a negative count")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A recursive alias reference that isn't guarded, or doesn't pass its binders
/// unchanged
struct BadRecursion {
    span: Span,
    alias: String,
    /// It is guarded, but not regular
    irregular: bool,
}

impl Report for BadRecursion {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.irregular {
            false => write!(
                w,
                "recursive reference to `{}` must be inside a class's arguments, a function type or a schema",
                self.alias
            ),
            true => write!(
                w,
                "recursive reference to `{}` must pass its binders unchanged",
                self.alias
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A member that doesn't conform to a supertype's, or a class a supertype names
/// that isn't inherited
struct Nonconforming {
    span: Span,
    message: String,
    /// What of the member fails to match, each at the part of a signature it
    /// concerns
    labels: Vec<(UnitSpan, String)>,
    /// What of the member fails to match where no part of a signature in the
    /// unit is at fault
    notes: Vec<String>,
}

impl Report for Nonconforming {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        w.write_str(&self.message)
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        self.labels
            .iter()
            .map(|(span, message)| Annotation {
                kind: AnnotationKind::Context,
                unit: Some(span.unit),
                span: span.span,
                message: message.clone(),
            })
            .collect()
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        self.notes
            .iter()
            .map(|note| (NoteKind::Info, note.clone()))
            .collect()
    }
}

/// A class inheriting from two disjoint classes neither of which reaches the
/// other
struct IncoherentClasses {
    span: Span,
    class: String,
    first: String,
    second: String,
}

impl Report for IncoherentClasses {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` inherits from unrelated disjoint classes `{}` and `{}`",
            self.class, self.first, self.second
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A class inheriting from one that its module may not inherit from
struct RefusedInheritance {
    span: Span,
    class: String,
    supertype: String,
    /// The modules that may inherit from a sealed class; absent for a final one
    heirs: Option<Vec<String>>,
}

impl Report for RefusedInheritance {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let refusal = match self.heirs {
            Some(_) => "sealed",
            None => "final",
        };
        write!(
            w,
            "`{}` inherits from {refusal} class `{}`",
            self.class, self.supertype
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let Some((last, rest)) = self.heirs.as_deref().and_then(<[_]>::split_last) else {
            return Vec::new();
        };
        let mut note = "only ".to_owned();
        for (index, module) in rest.iter().enumerate() {
            let separator = if index == 0 { "" } else { ", " };
            note.push_str(&format!("{separator}`{module}`"));
        }
        if !rest.is_empty() {
            note.push_str(" and ");
        }
        note.push_str(&format!("`{last}` may inherit from it"));
        vec![(NoteKind::Info, note)]
    }
}

/// An abstract method in a class that isn't abstract, which could have instances
/// whose method raises
struct AbstractInConcrete {
    span: Span,
}

impl Report for AbstractInConcrete {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "abstract method in a class that isn't abstract")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A static method marked `#[abstract]`, which no subclass inherits to override
struct AbstractStatic {
    span: Span,
}

impl Report for AbstractStatic {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a static method can't be abstract")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An abstract method with a body, which never runs
struct AbstractBody {
    span: Span,
}

impl Report for AbstractBody {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "an abstract method's body must be `...`")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A class that isn't abstract inheriting an abstract method it doesn't override
struct AbstractInherited {
    span: Span,
    /// The method, qualified by the class declaring it
    method: String,
}

impl Report for AbstractInherited {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "abstract method `{}` isn't overridden", self.method)
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = "override it, or mark the class `#[abstract]`".to_owned();
        vec![(NoteKind::Help, note)]
    }
}

/// A class marked both `#[final]` and `#[unsealed]`
struct FinalUnsealed {
    span: Span,
    class: String,
}

impl Report for FinalUnsealed {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` is both final and unsealed", self.class)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A class marked both `#[exhaustive]` and `#[unsealed]`
struct ExhaustiveUnsealed {
    span: Span,
    class: String,
}

impl Report for ExhaustiveUnsealed {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` is both exhaustive and unsealed", self.class)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A subclass of a public exhaustive class that other modules can't name
struct PrivateCase {
    span: Span,
    class: String,
    case: String,
}

impl Report for PrivateCase {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` inherits from public exhaustive class `{}` but isn't public",
            self.case, self.class
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An argument of `#[unsealed]` the checker can't read a module name from
struct UnreadableHeir {
    span: Span,
}

impl Report for UnreadableHeir {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`unsealed` takes module names as string literals")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An instance `(call)` of a class that doesn't reach `Func`, so its instances
/// aren't passed as functions
struct Uncallable {
    span: Span,
    class: String,
}

impl Report for Uncallable {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` has a `(call)` but not `Func` as a supertype, so it isn't passed as a function",
            self.class
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A protocol declaring public members, all of which every value has, so that
/// it constrains nothing and is nominal
struct TrivialProtocol {
    span: Span,
    protocol: String,
}

impl Report for TrivialProtocol {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` asks only for members every value has",
            self.protocol
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        vec![
            (
                NoteKind::Info,
                "a class conforms to it only by naming it".to_owned(),
            ),
            (
                NoteKind::Help,
                "remove its public members to make it a marker, or add a member `Value` lacks"
                    .to_owned(),
            ),
        ]
    }
}

/// A rest binding's `@...` pattern that names no pack
struct PatternWithoutPack(Span);

impl Report for PatternWithoutPack {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`...` pattern names no pack to expand over")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A `...` pattern mapped inside another, which isn't supported
struct NestedPattern(Span);

impl Report for NestedPattern {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a `...` pattern can't be mapped inside another")
    }

    fn span(&self) -> Span {
        self.0
    }
}

/// A declaration of `std` with a designated name but the wrong kind of declaration
struct MisdeclaredIntrinsic {
    span: Span,
    expected: &'static str,
}

impl Report for MisdeclaredIntrinsic {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "the checker requires this to be {}", self.expected)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A designated declaration the checker requires that `std` doesn't declare. Each
/// check that needs it is left undecided, without its own report.
struct MissingIntrinsic {
    span: Span,
    name: &'static str,
}

impl Report for MissingIntrinsic {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`std` doesn't declare `{}`, which the checker requires",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An annotation a strict unit omits
#[derive(Clone)]
struct MissingAnnotation {
    span: Span,
    what: &'static str,
}

impl Report for MissingAnnotation {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a strict unit must annotate this {}", self.what)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A pipe placeholder's nominee that can't stand for it
#[derive(Clone)]
struct BadNominee {
    span: Span,
    /// The nominee, qualified by its module
    nominee: String,
    placeholder: &'static str,
    /// Where the nominee was declared, when in the same unit
    declared: Option<Span>,
    /// The nominee is not a class or protocol, rather than a class that can't take
    /// the placeholder's type arguments
    not_class: bool,
}

impl Report for BadNominee {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.not_class {
            true => write!(
                w,
                "`{}` must be a class to stand for `{}`",
                self.nominee, self.placeholder
            ),
            false => write!(
                w,
                "`{}` can't take the type arguments of `{}`",
                self.nominee, self.placeholder
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        declared_here(self.declared)
    }
}

/// Mark the reports made since `mark` as made under the alternative whose binders
/// `quantifier` declares, if other alternatives share its result.
pub(crate) fn under_alternative(
    tables: &Tables<'_>,
    quantifier: DeclId,
    diags: &mut [UnitDiag],
    mark: usize,
) {
    let Some(DeclNode::Quantifier(Quantifier {
        shared: Some((bar, count)),
        ..
    })) = tables.decl(quantifier).surface()
    else {
        return;
    };
    for (_, diag) in &mut diags[mark..] {
        diag.under_alternative(*bar, *count);
    }
}
