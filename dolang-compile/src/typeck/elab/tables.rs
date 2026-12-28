//! Elaboration tables, declaration model, and facts split between
//! typelib-persisted and sourced-only entries.

use std::{borrow::Cow, path::Path};

use bitvec::boxed::BitBox;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    collect::{Export, Module, Value, find_export},
    link::Link,
    surface::{
        Alias, Binder, BinderKind, Class, Closure, Def, Family, Interned, LinkId, Method, ModuleId,
        Name, ParamKind, Quantifier, Ref, Signature, SiteId, StrId, TypeExpr, TypeParam,
    },
};
use crate::{
    RestKind, Unit, ast,
    diag::{INVALID_SPAN, Span},
    source,
    typeck::{
        settings::Settings,
        solver::{Gas, Solver},
        typelib,
        types::{
            BoundRef, Carried, Database, DeclId, DeclKind, Function, Intrinsic, Kind, Scope,
            SettledMember, Type, TypeId, UnitId, UnitSpan, Variance,
        },
    },
};

/// A method's implementation signature, or its first overload when it has none.
pub(crate) fn primary_method(methods: &[Method]) -> &Method {
    methods
        .iter()
        .find(|method| !method.overload)
        .unwrap_or(&methods[0])
}

/// Construct a post-seal solver, attaching debug names when enabled.
pub(super) fn solver<'d>(
    db: &'d Database,
    #[cfg_attr(not(feature = "debug"), allow(unused_variables))] tables: &'d Tables<'_>,
    gas: &'d Gas,
) -> Solver<'d> {
    #[cfg_attr(not(feature = "debug"), allow(unused_mut))]
    let mut solver = Solver::new(db, gas);
    #[cfg(feature = "debug")]
    {
        solver.named(tables, crate::typeck::types::Style::Full);
    }
    solver
}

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
    Own(Box<OwnFacts>),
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

/// What elaboration concludes about one unit's declarations that a typelib also
/// records.
#[derive(Clone, Default)]
pub(crate) struct Facts {
    /// The kind of each binder, including the implicit binders of omitted ambient
    /// channels
    pub(crate) binder_kinds: FxHashMap<BinderRef, KindOf>,
    /// The kind of each alias
    pub(crate) alias_kinds: FxHashMap<DeclId, KindOf>,
    /// The variance of each binder, including the implicit binders of omitted ambient
    /// channels
    pub(crate) variance: FxHashMap<BinderRef, Variance>,
    /// Whether each class binder is carried by instances of its class
    pub(crate) carried: FxHashMap<BinderRef, Carried>,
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

/// What elaboration concludes about one unit with source's declarations that no
/// typelib records.
#[derive(Clone, Default)]
pub(crate) struct SourceFacts {
    /// The underlying head of each transparent alias
    pub(crate) aliases: FxHashMap<DeclId, Head>,
    /// The completed signature of each def or method, by declaration and signature
    pub(crate) sigs: FxHashMap<(DeclId, usize), Sig>,
    /// The type of each field, by its class and the span of its name
    pub(crate) fields: FxHashMap<(DeclId, Span), Slot>,
}

/// What elaboration concludes about one unit checked from source.
#[derive(Clone, Default)]
pub(crate) struct OwnFacts {
    pub(crate) shared: Facts,
    pub(crate) sourced: SourceFacts,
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
            UnitFacts::Own(facts) => (&facts.shared, 0),
            UnitFacts::Lent(library) => (&library.facts, bases.decls),
        }
    }

    /// What a unit with source's declarations are concluded to be, to add to.
    /// Nothing is concluded of a typelib's.
    pub(crate) fn facts_mut(&mut self, id: DeclId) -> &mut Facts {
        let unit = self.unit_of(id);
        match &mut self.facts[unit.index()] {
            UnitFacts::Own(facts) => &mut facts.shared,
            UnitFacts::Lent(_) => unreachable!("a typelib's facts are only read"),
        }
    }

    /// Sourced-only facts for a unit checked from source, or `None` for a typelib
    fn source_facts(&self, id: DeclId) -> Option<&SourceFacts> {
        let unit = self.unit_of(id);
        match &self.facts[unit.index()] {
            UnitFacts::Own(facts) => Some(&facts.sourced),
            UnitFacts::Lent(_) => None,
        }
    }

    /// Sourced-only facts for a unit checked from source, to add to
    pub(crate) fn source_facts_mut(&mut self, id: DeclId) -> &mut SourceFacts {
        let unit = self.unit_of(id);
        match &mut self.facts[unit.index()] {
            UnitFacts::Own(facts) => &mut facts.sourced,
            UnitFacts::Lent(_) => unreachable!("a typelib's facts are only read"),
        }
    }

    /// The sourced-only facts of each unit with source
    pub(crate) fn own_source_facts(&self) -> impl Iterator<Item = &SourceFacts> {
        self.facts.iter().filter_map(|facts| match facts {
            UnitFacts::Own(facts) => Some(&facts.sourced),
            UnitFacts::Lent(_) => None,
        })
    }

    /// The underlying head of a transparent alias with source. A typelib records
    /// none: its alias is only its database declaration.
    pub(crate) fn alias(&self, decl: DeclId) -> Option<&Head> {
        self.source_facts(decl)?.aliases.get(&decl)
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

    /// The kind a type declaration stands for, if it is a type declaration
    pub(crate) fn type_kind(&self, decl: DeclId) -> Option<KindOf> {
        match self.decl(decl).kind {
            DeclKind::Class | DeclKind::Protocol => Some(KindOf {
                kind: Kind::Type,
                flexible: false,
            }),
            DeclKind::Alias | DeclKind::OpaqueAlias => self.alias_kind(decl),
            DeclKind::Function | DeclKind::Closure | DeclKind::Quantifier => None,
        }
    }

    /// The completed signature `sig` of a def or method with source. A typelib's
    /// is only in its database declaration.
    pub(crate) fn sig(&self, decl: DeclId, sig: usize) -> Option<&Sig> {
        self.source_facts(decl)
            .expect("a typelib's declaration has no surface")
            .sigs
            .get(&(decl, sig))
    }

    /// The type of a field of a class with source, by the span of its name. A
    /// typelib's class's fields are only its database members.
    pub(crate) fn field(&self, class: DeclId, name: Span) -> Option<Slot> {
        self.source_facts(class)
            .expect("a typelib's declaration has no surface")
            .fields
            .get(&(class, name))
            .copied()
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

    /// Whether a binder is carried by instances of its class
    pub(crate) fn carried(&self, binder: BinderRef) -> Carried {
        let (facts, shift) = self.facts_of(binder.decl);
        facts
            .carried
            .get(&binder.lowered(shift))
            .copied()
            .unwrap_or(Carried::None)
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

    /// Whether a type is an application of a designated phantom marker alias
    /// (`std.Phantom`, `std.Carried`, or `std.MutCarried`), whose field holds no
    /// runtime value
    pub(crate) fn is_phantom(&self, ty: &TypeExpr) -> bool {
        let TypeExpr::App { base, .. } = ty.ungrouped() else {
            return false;
        };
        matches!(base.ungrouped(), TypeExpr::Name(head)
        if matches!(self.linked(head.link), Some(Referent::Decl(decl))
            if matches!(
                self.designated.get(decl),
                Some(Designated::Phantom | Designated::Carried | Designated::MutCarried)
            )))
    }

    /// Whether a type is an application of `std.Phantom`, which marks variance
    pub(crate) fn is_variance_phantom(&self, ty: &TypeExpr) -> bool {
        let TypeExpr::App { base, .. } = ty.ungrouped() else {
            return false;
        };
        matches!(base.ungrouped(), TypeExpr::Name(head)
            if matches!(self.linked(head.link), Some(Referent::Decl(decl))
                if self.designated.get(decl) == Some(&Designated::Phantom)))
    }

    /// If `ty` is an application of `std.Carried` or `std.MutCarried`, return its
    /// carriage kind and type arguments
    pub(crate) fn carried_phantom<'a>(
        &self,
        ty: &'a TypeExpr,
    ) -> Option<(Carried, &'a [TypeParam])> {
        let TypeExpr::App { base, args, .. } = ty.ungrouped() else {
            return None;
        };
        let TypeExpr::Name(head) = base.ungrouped() else {
            return None;
        };
        let Some(Referent::Decl(decl)) = self.linked(head.link) else {
            return None;
        };
        let carried = match self.designated.get(decl) {
            Some(Designated::Carried) => Carried::Immutable,
            Some(Designated::MutCarried) => Carried::Mutable,
            _ => return None,
        };
        Some((carried, args))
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

/// The declaration signature whose binder group a site with `role` and `owner`
/// is interpreted in.
pub(crate) fn site_group(role: Role, owner: Option<(DeclId, usize)>) -> Option<(DeclId, usize)> {
    match role {
        Role::Bound(binder) | Role::Default(binder) => Some((binder.decl, binder.sig)),
        Role::Alias(decl) | Role::CaseBody(decl) | Role::CaseResult(decl) => Some((decl, 0)),
        Role::Type | Role::Cast | Role::Rest | Role::Pattern => owner,
    }
}

impl Site {
    /// The declaration signature whose binder group the type is interpreted in
    pub(crate) fn group(&self) -> Option<(DeclId, usize)> {
        site_group(self.role, self.owner)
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
    /// `std.Carried`, which marks its arguments as carried immutably
    Carried,
    /// `std.MutCarried`, which marks its arguments as carried mutably
    MutCarried,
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
    pub(super) surface: Option<DeclNode>,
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
