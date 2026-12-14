//! Variance: which way each binder may vary while its declaration remains a subtype,
//! from how the declaration uses it.
//!
//! A def or method uses its parameters, rest parameters and ambient channels
//! contravariantly and its return type covariantly; an instance method's receiver
//! does not count. A class or protocol uses its supertypes covariantly, its public
//! fields invariantly since they are mutable, and each binder as its public and
//! special methods use it. Private members are reached only through `self`, so
//! whatever they store or return passes through a method that counts, and `(init)`
//! runs only on an object being constructed; neither counts. A field of type
//! `Phantom[...]` always counts, whatever its visibility, since it only marks its
//! arguments as used, covariantly. That privacy and `(init)` hold is elab's to
//! enforce.
//!
//! A transparent alias uses its body covariantly, and so does a pipe placeholder
//! the nominee it stands for. A bound of a binder's own group is a covariant
//! position for it: widening the binder widens the bound, which the other binders'
//! arguments then still meet. An outer binder used in the bound of a nested group
//! is used contravariantly there. Defaults, bodies and closures do not count.
//!
//! A type argument is used as the binder it fills varies, and a type declared
//! within a generic declaration takes the binders it is lifted over as implicit
//! arguments. Those equations are solved for their least solution, which does not
//! depend on the order of declarations or units. A binder with no use, including
//! one used only through itself, is invariant, and so is a use through it.
//!
//! A declaration loaded from a typelib takes the variances it records, which the
//! private members it leaves out may decide. They are the least solution's, so
//! only the declarations checked from source are solved for.

use std::hash::Hash;

use rustc_hash::FxHashMap;

use super::{
    Ambient, BinderRef, DeclNode, Designated, Head, ParamTy, Referent, RestSlot, Slot, Tables,
    UnitFacts, sig,
    surface::{Member, Ref, SiteId, TypeExpr, TypeKey, TypeParam},
};
use crate::{
    ast::SpecialMethod,
    typeck::{
        elab::Fill,
        r#type::{DeclId, DeclKind, Intrinsic, Scope, UnitId, Variance},
    },
};

/// Infer the variance of every binder, and of every outer binder a nested declaration
/// uses.
pub(crate) fn variances(tables: &mut Tables<'_>) {
    let mut collect = Collect {
        tables: &*tables,
        unit: UnitId::from_index(0),
        decl: DeclId::from_index(0),
        bound: None,
        ambient: None,
        path: Vec::new(),
        expanding: Vec::new(),
        saturated: false,
        quantifiers: Vec::new(),
        constraints: Vec::new(),
    };
    let mut own = Vec::new();
    let mut fixed = FxHashMap::default();
    for decl in tables.decl_ids() {
        if tables.info(tables.unit_of(decl)).source.is_none() {
            continue;
        }
        collect.decl(decl);
        for sig in 0..tables.sig_count(decl) {
            for slot in 0..tables.binder_count(decl, sig) {
                own.push((decl, BinderRef { decl, sig, slot }));
            }
            let channels = sig::own_channels(tables, decl, sig);
            for ambient in channels.into_iter().flatten() {
                if let Ambient::Implicit(binder) = ambient {
                    own.push((decl, binder));
                }
            }
        }
    }
    let constraints = collect.constraints;
    for (index, facts) in tables.facts.iter().enumerate() {
        let UnitFacts::Lent(library) = facts else {
            continue;
        };
        // A typelib's IDs are local to it
        let shift = tables.base(UnitId::from_index(index)).decls;
        let recorded = (library.facts.variance.iter()).map(|(&binder, &v)| (binder, binder, v));
        let captured = (library.facts.captured.iter()).map(|(&(decl, binder), &v)| {
            let by = BinderRef {
                decl,
                sig: 0,
                slot: 0,
            };
            (by, binder, v)
        });
        for (by, binder, variance) in recorded.chain(captured) {
            let key = (by.raised(shift).decl, binder.raised(shift));
            fixed.insert(key, Use::of(variance));
        }
    }

    let uses = solve(&constraints, &own, fixed);
    for &(decl, binder) in &own {
        let variance = uses
            .get(&(decl, binder))
            .map_or(Variance::Invariant, |u| u.variance());
        tables
            .facts_mut(binder.decl)
            .variance
            .insert(binder, variance);
    }
    for (&(decl, binder), u) in &uses {
        let local = tables.info(tables.unit_of(decl)).source.is_some();
        if local && decl != binder.decl && *u != Use::NONE {
            tables
                .facts_mut(decl)
                .captured
                .insert((decl, binder), u.variance());
        }
    }
}

/// The directions a binder is used in so far
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Use(u8);

impl Use {
    const NONE: Use = Use(0);
    const CO: Use = Use(1);
    const CONTRA: Use = Use(2);
    const BOTH: Use = Use(3);

    fn join(self, other: Use) -> Use {
        Use(self.0 | other.0)
    }

    fn flip(self) -> Use {
        Use((self.0 & 1) << 1 | self.0 >> 1)
    }

    /// A use of `inner` in a position used as `self`
    fn then(self, inner: Use) -> Use {
        match (self, inner) {
            (Use::NONE, _) | (_, Use::NONE) => Use::NONE,
            (Use::CO, inner) => inner,
            (Use::CONTRA, inner) => inner.flip(),
            _ => Use::BOTH,
        }
    }

    /// The use a variance concludes
    fn of(variance: Variance) -> Use {
        match variance {
            Variance::Covariant => Use::CO,
            Variance::Contravariant => Use::CONTRA,
            Variance::Invariant => Use::BOTH,
        }
    }

    fn variance(self) -> Variance {
        match self {
            Use::CO => Variance::Covariant,
            Use::CONTRA => Variance::Contravariant,
            _ => Variance::Invariant,
        }
    }
}

/// A lower bound on the use of a key
#[derive(Clone, Debug)]
enum Source<K> {
    /// A use, as the variance of each key in turn composes it
    Path(Use, Vec<K>),
    /// Every use of another key
    Join(K),
}

/// Solve for the least use of each key, given the solved use of each key of
/// `fixed`, which no constraint targets. A key of `own` still unused is then
/// invariant, as is a path through any unused key, so every change in the second
/// round makes a key invariant and the solution is unique: a key fixed at its
/// solved use reads the same as one solved for.
fn solve<K: Copy + Eq + Hash>(
    constraints: &[(K, Source<K>)],
    own: &[K],
    fixed: FxHashMap<K, Use>,
) -> FxHashMap<K, Use> {
    let mut dependents: FxHashMap<K, Vec<usize>> = FxHashMap::default();
    for (index, (_, source)) in constraints.iter().enumerate() {
        match source {
            Source::Path(_, keys) => {
                for key in keys {
                    dependents.entry(*key).or_default().push(index);
                }
            }
            Source::Join(key) => dependents.entry(*key).or_default().push(index),
        }
    }

    let mut uses = fixed;
    let run = |uses: &mut FxHashMap<K, Use>, mut pending: Vec<usize>, unused_invariant: bool| {
        while let Some(index) = pending.pop() {
            let (target, source) = &constraints[index];
            let read = |key: &K| {
                let u = uses.get(key).copied().unwrap_or_default();
                match u {
                    Use::NONE if unused_invariant => Use::BOTH,
                    u => u,
                }
            };
            let value = match source {
                Source::Path(first, keys) => keys.iter().fold(*first, |u, key| u.then(read(key))),
                Source::Join(key) => uses.get(key).copied().unwrap_or_default(),
            };
            let entry = uses.entry(*target).or_default();
            let joined = entry.join(value);
            if joined != *entry {
                *entry = joined;
                if let Some(dependents) = dependents.get(target) {
                    pending.extend(dependents);
                }
            }
        }
    };
    run(&mut uses, (0..constraints.len()).rev().collect(), false);
    for key in own {
        uses.entry(*key).or_insert(Use::NONE);
        let u = uses.get_mut(key).expect("just inserted");
        if *u == Use::NONE {
            *u = Use::BOTH;
        }
    }
    run(&mut uses, (0..constraints.len()).rev().collect(), true);
    uses
}

/// A binder, as a declaration uses it
type Key = (DeclId, BinderRef);

struct Collect<'t, 'u> {
    tables: &'t Tables<'u>,
    unit: UnitId,
    /// The declaration whose uses are collected
    decl: DeclId,
    /// Within a bound of the binders of a signature, which is a covariant position
    /// for them
    bound: Option<(DeclId, usize)>,
    /// The signature whose channels function types in the site being walked take
    /// when they omit their own
    ambient: Option<(DeclId, usize)>,
    /// The keys whose variance composes a use at the current position
    path: Vec<Key>,
    /// The written ambient channels being walked in place of a function type's own
    expanding: Vec<(DeclId, usize, usize)>,
    /// Within a channel reached from within itself, where every use is invariant
    saturated: bool,
    /// The quantified types being walked, outermost first: each one's
    /// declaration, the use of the position it is in, and the length of `path`
    /// there. Its binders' uses are relative to it.
    quantifiers: Vec<(DeclId, Use, usize)>,
    constraints: Vec<(Key, Source<Key>)>,
}

impl<'t> Collect<'t, '_> {
    fn decl(&mut self, id: DeclId) {
        let tables = self.tables;
        let decl = tables.decl(id);
        self.decl = id;
        self.unit = decl.unit;
        for sig in 0..tables.sig_count(id) {
            self.bound = Some((id, sig));
            for binder in tables.binders(id, sig) {
                if let Some(bound) = binder.bound {
                    self.site(bound, Use::CONTRA);
                }
            }
            self.bound = None;
        }
        let node = tables.surface(id);
        match node {
            DeclNode::Class(class) => {
                for super_ref in &class.supers {
                    match self.referent(&super_ref.head) {
                        Some(&Referent::Decl(super_decl)) if self.is_type(super_decl) => {
                            self.app(super_decl, &super_ref.args, Use::CO)
                        }
                        _ => self.items(&super_ref.args, Use::BOTH),
                    }
                }
                for member in &class.members {
                    if let Member::Field(field) = member
                        && let Some(annot) = field.annot
                    {
                        let u = match (self.phantom(tables.site_ty(annot)), field.public) {
                            (true, _) => Use::CO,
                            (false, true) => Use::BOTH,
                            // Only a method's parameters or results store into a
                            // private field, and they count
                            (false, false) => continue,
                        };
                        self.site(annot, u);
                    }
                }
            }
            DeclNode::Alias(alias) => {
                // An alias on a cycle has an erroneous head, already diagnosed
                if let Some(body) = alias.body
                    && tables.alias(id) != Some(&Head::Error)
                {
                    self.site(body, Use::CO);
                }
            }
            // A slot varies as the binders its result names are used in the case's
            // body, whatever their position in the result: a schema fits the family
            // only through a case, so any variance is sound, and this is the one that
            // follows the body. A case's uses are its own, of the family's binders too.
            DeclNode::Family(family) => {
                let slot = |slot| {
                    (
                        id,
                        BinderRef {
                            decl: id,
                            sig: 0,
                            slot,
                        },
                    )
                };
                for case in &family.cases {
                    self.decl = case.quantifier;
                    self.site(case.body, Use::CO);
                    let Some(result) = case.result else {
                        for index in 0..tables.binder_count(id, 0) {
                            let (_, binder) = slot(index);
                            self.constraints
                                .push((slot(index), Source::Join((case.quantifier, binder))));
                        }
                        continue;
                    };
                    let TypeExpr::App { base, args, .. } = tables.site_ty(result).ungrouped()
                    else {
                        continue;
                    };
                    if !matches!(base.ungrouped(), TypeExpr::Name(head)
                        if self.referent(head) == Some(&Referent::Decl(id)))
                    {
                        continue;
                    }
                    let fills = tables.fill(self.unit, id, args);
                    for (arg, fill) in args.iter().zip(fills) {
                        let (Fill::Binder(index) | Fill::Item(index) | Fill::Expand(Some(index))) =
                            fill
                        else {
                            continue;
                        };
                        // The binders the argument names are those it records uses of
                        let start = self.constraints.len();
                        self.items(std::slice::from_ref(arg), Use::CO);
                        let named: Vec<_> = self
                            .constraints
                            .drain(start..)
                            .map(|((_, binder), _)| binder)
                            .collect();
                        if named.is_empty() {
                            self.constraints
                                .push((slot(index), Source::Path(Use::CO, Vec::new())));
                        }
                        for binder in named {
                            self.constraints
                                .push((slot(index), Source::Join((case.quantifier, binder))));
                        }
                    }
                }
                self.decl = id;
            }
            DeclNode::Defs(_) | DeclNode::Methods(_) => {
                for sig in 0..tables.sig_count(id) {
                    self.sig(id, sig);
                }
            }
            // A quantified type's function is walked where it is written
            DeclNode::Closure(_) | DeclNode::Quantifier(_) => {}
        }

        // A method uses its class's binders, and those the class captures, for it.
        // A private method is called only on `self`, from methods that count, and
        // `(init)` only on an object being constructed.
        if let (DeclNode::Methods(methods), Some((class, _))) = (node, decl.outer)
            && methods.iter().any(|method| match method.special {
                Some(SpecialMethod::Init) => false,
                Some(_) => true,
                None => method.public,
            })
        {
            let written = (0..tables.binder_count(class, 0)).map(|slot| BinderRef {
                decl: class,
                sig: 0,
                slot,
            });
            for binder in tables
                .lifted(class)
                .expect("every declaration is lifted")
                .iter()
                .chain(written)
            {
                self.constraints
                    .push(((class, binder), Source::Join((id, binder))));
            }
        }

        // A pipe placeholder stands for its nominee applied to its binders in order,
        // so each varies as the binder it fills
        if let Some(&Some(nominee)) = tables.nominated.get(&id) {
            let given = tables.binder_count(id, 0);
            let key = |decl, slot| BinderRef { decl, sig: 0, slot };
            for (slot, filled) in sig::positional(tables, nominee)
                .into_iter()
                .enumerate()
                .take(given)
            {
                self.constraints.push((
                    (id, key(id, slot)),
                    Source::Path(Use::CO, vec![(nominee, key(nominee, filled))]),
                ));
            }
        }

        // Designated opaque aliases take their binders covariantly, but for
        // `AssignItem`, `InsertItem` and `PushItem`: a wider key selects more
        // items, whose meet is lower, and its schema is invariant, since wider
        // values raise the meet but more items lower it. `Deletable` and `Clearable` are their
        // schema where every item they remove admits zero, which neither a wider
        // nor a narrower schema keeps, and a wider key removes more items.
        // `MutFields` takes its target contravariantly: a subclass sets the same
        // members at the same types, and its own only optionally. `Repeat` is
        // invariant in its count, since one that isn't exact may stand for
        // several.
        if let Some(
            designated @ (Designated::Phantom
            | Designated::Intrinsic(
                Intrinsic::Union
                | Intrinsic::Keys
                | Intrinsic::IndexKeys
                | Intrinsic::Values
                | Intrinsic::Entries
                | Intrinsic::IndexItem
                | Intrinsic::AssignItem
                | Intrinsic::InsertItem
                | Intrinsic::PushItem
                | Intrinsic::Deletable
                | Intrinsic::Clearable
                | Intrinsic::Fields
                | Intrinsic::MutFields
                | Intrinsic::Repeat
                | Intrinsic::Meta,
            )),
        ) = tables.designated.get(&id)
        {
            let antitone = matches!(
                designated,
                Designated::Intrinsic(
                    Intrinsic::AssignItem
                        | Intrinsic::InsertItem
                        | Intrinsic::PushItem
                        | Intrinsic::Deletable
                        | Intrinsic::Clearable
                )
            );
            for slot in 0..tables.binder_count(id, 0) {
                let binder = BinderRef {
                    decl: id,
                    sig: 0,
                    slot,
                };
                let used = match slot {
                    // An exact class object is invariant: only its own class's
                    0 if antitone || *designated == Designated::Intrinsic(Intrinsic::Meta) => {
                        Use::BOTH
                    }
                    0 if *designated == Designated::Intrinsic(Intrinsic::MutFields) => Use::CONTRA,
                    1 if *designated == Designated::Intrinsic(Intrinsic::Repeat) => Use::BOTH,
                    1 if antitone => Use::CONTRA,
                    _ => Use::CO,
                };
                self.constraints
                    .push(((id, binder), Source::Path(used, Vec::new())));
            }
        }
    }

    fn sig(&mut self, decl: DeclId, sig: usize) {
        let tables = self.tables;
        let completed = tables
            .sig(decl, sig)
            .expect("every def and method has a signature");
        for (index, param) in completed.params.iter().enumerate() {
            // A receiver doesn't count, but a class method's annotated first
            // parameter does
            let receiver = matches!(
                (completed.receiver, param),
                (Some(Scope::Instance), _)
                    | (Some(Scope::Class), ParamTy::Single(Slot::ObjectType))
            );
            if index == 0 && receiver {
                continue;
            }
            match param {
                ParamTy::Single(slot) | ParamTy::Rest(RestSlot::Items(_, slot)) => {
                    self.slot(slot, Use::CONTRA);
                }
                ParamTy::Rest(RestSlot::Pack(ty) | RestSlot::Pattern(ty)) => {
                    self.site(*ty, Use::CONTRA);
                }
            }
        }
        let func = sig::function(tables, decl, sig);
        for (ambient, written) in [
            (completed.input, func.input),
            (completed.output, func.output),
        ] {
            match (ambient, written) {
                (Ambient::Written, Some(implicit)) => self.site(implicit, Use::CONTRA),
                (Ambient::Implicit(binder), _) => self.uses(binder, Use::CONTRA),
                _ => {}
            }
        }
        self.slot(&completed.ret, Use::CO);
    }

    fn slot(&mut self, slot: &Slot, u: Use) {
        if let Slot::Annot(ty) = *slot {
            self.site(ty, u);
        }
    }

    /// Walk a site, whose function types take its signature's channels.
    fn site(&mut self, site: SiteId, u: Use) {
        let tables = self.tables;
        let site = tables.site(site);
        let outer = std::mem::replace(&mut self.ambient, site.ambient);
        self.ty(&site.ty, u);
        self.ambient = outer;
    }

    fn referent(&self, head: &Ref) -> Option<&'t Referent> {
        self.tables.linked(head.link)
    }

    fn is_type(&self, decl: DeclId) -> bool {
        matches!(
            self.tables.decl(decl).kind,
            DeclKind::Class | DeclKind::Protocol | DeclKind::Alias | DeclKind::OpaqueAlias
        )
    }

    /// Whether a field's type is an application of `std.Phantom`
    fn phantom(&self, mut ty: &TypeExpr) -> bool {
        while let TypeExpr::Group { ty: inner, .. } = ty {
            ty = inner;
        }
        let TypeExpr::App { base, .. } = ty else {
            return false;
        };
        let mut base = &**base;
        while let TypeExpr::Group { ty: inner, .. } = base {
            base = inner;
        }
        matches!(base, TypeExpr::Name(head)
            if matches!(self.referent(head), Some(Referent::Decl(decl))
                if self.tables.designated.get(decl) == Some(&Designated::Phantom)))
    }

    /// Record a use of a binder at the current position.
    fn uses(&mut self, binder: BinderRef, u: Use) {
        // Bounds are walked as contravariant positions, which an outer binder's
        // uses are; a bound of the binder's own group is a covariant one
        let own = self.bound == Some((binder.decl, binder.sig));
        let u = match (own, self.saturated) {
            (_, true) => Use::BOTH,
            (true, false) => u.flip(),
            (false, false) => u,
        };
        // A quantified type's binder is used by it, as its function uses it
        if let Some(&(_, entry, depth)) = self
            .quantifiers
            .iter()
            .find(|(decl, ..)| *decl == binder.decl)
        {
            let u = match entry {
                Use::CO => u,
                Use::CONTRA => u.flip(),
                _ => Use::BOTH,
            };
            self.constraints.push((
                (binder.decl, binder),
                Source::Path(u, self.path[depth..].to_vec()),
            ));
            return;
        }
        self.constraints
            .push(((self.decl, binder), Source::Path(u, self.path.clone())));
    }

    /// Record the uses of the binders a type declaration captures, as its implicit
    /// arguments.
    fn captures(&mut self, decl: DeclId, u: Use) {
        let tables = self.tables;
        for binder in tables.lifted(decl).expect("every declaration is lifted") {
            self.path.push((decl, binder));
            self.uses(binder, u);
            self.path.pop();
        }
    }

    /// Walk type arguments applied to a type declaration.
    fn app(&mut self, decl: DeclId, args: &'t [TypeParam], u: Use) {
        self.captures(decl, u);
        let fills = self.tables.fill(self.unit, decl, args);
        for (arg, fill) in args.iter().zip(fills) {
            let arg = std::slice::from_ref(arg);
            match fill {
                Fill::Binder(slot) | Fill::Item(slot) | Fill::Expand(Some(slot)) => {
                    self.path.push((decl, BinderRef { decl, sig: 0, slot }));
                    self.items(arg, u);
                    self.path.pop();
                }
                Fill::Expand(None)
                | Fill::Unknown
                | Fill::Excess
                | Fill::UnknownKeyword
                | Fill::Unfit
                | Fill::Included(_) => {
                    self.items(arg, Use::BOTH);
                }
            }
        }
    }

    /// Walk, with `walk`, what a form standing for a designated class applies to its
    /// only binder. What a class that isn't checked takes is unknown.
    fn designated(&mut self, role: Designated, u: Use, walk: impl FnOnce(&mut Self, Use)) {
        let Some(decl) = self.tables.designated_decl(role) else {
            return walk(self, Use::BOTH);
        };
        self.captures(decl, u);
        self.path.push((
            decl,
            BinderRef {
                decl,
                sig: 0,
                slot: 0,
            },
        ));
        walk(self, u);
        self.path.pop();
    }

    fn ty(&mut self, ty: &'t TypeExpr, u: Use) {
        match ty {
            TypeExpr::Group { ty, .. } => self.ty(ty, u),
            TypeExpr::Name(head) => match self.referent(head) {
                Some(&Referent::Binder(binder)) => self.uses(binder, u),
                Some(&Referent::Decl(decl)) if self.is_type(decl) => self.captures(decl, u),
                _ => {}
            },
            TypeExpr::App { base, args, .. } => {
                let mut head = &**base;
                while let TypeExpr::Group { ty, .. } = head {
                    head = ty;
                }
                if let TypeExpr::Name(head) = head
                    && let Some(&Referent::Decl(decl)) = self.referent(head)
                    && self.is_type(decl)
                {
                    return self.app(decl, args, u);
                }
                // What a binder, an external or an erroneous name takes is unknown
                self.ty(base, Use::BOTH);
                self.items(args, Use::BOTH);
            }
            TypeExpr::Schema { params, .. } => self.items(params, u),
            TypeExpr::Tuple { params, .. } => {
                let role = Designated::Intrinsic(Intrinsic::Tuple);
                self.designated(role, u, |this, u| this.items(params, u));
            }
            TypeExpr::Pack { params, .. } => {
                self.designated(Designated::Pack, u, |this, u| this.items(params, u));
            }
            TypeExpr::Union { members, .. } => {
                for member in members {
                    self.ty(member, u);
                }
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                self.items(params, u.flip());
                for ty in [input, output].into_iter().flatten() {
                    self.ty(ty, u.flip());
                }
                self.ty(ret, u);
                let written = [input.is_some(), output.is_some()];
                let ambients = sig::func_channels(self.tables, self.ambient, written);
                for (index, ambient) in ambients.into_iter().enumerate() {
                    self.ambient(ambient, index, u.flip());
                }
            }
            TypeExpr::Quantified { decl, func, .. } => {
                self.quantifiers.push((*decl, u, self.path.len()));
                let outer = self.ambient.replace((*decl, 0));
                self.ty(func, u);
                self.ambient = outer;
                self.quantifiers.pop();
            }
            TypeExpr::Const { .. } | TypeExpr::Error { .. } => {}
        }
    }

    /// Walk the ambient channel a function type without its own takes.
    fn ambient(&mut self, ambient: Ambient, index: usize, u: Use) {
        match ambient {
            Ambient::Implicit(binder) => self.uses(binder, u),
            // A quantified type's written channel is walked where it is written
            Ambient::Of(decl, _) if self.tables.decl(decl).kind == DeclKind::Quantifier => {}
            Ambient::Of(decl, sig) => {
                let func = sig::function(self.tables, decl, sig);
                let Some(implicit) = [func.input, func.output][index] else {
                    return;
                };
                // A channel that contains a function type taking that channel is used
                // in every direction its nesting reaches
                if self.expanding.contains(&(decl, sig, index)) {
                    if !self.saturated {
                        self.saturated = true;
                        self.site(implicit, u);
                        self.saturated = false;
                    }
                    return;
                }
                self.expanding.push((decl, sig, index));
                self.site(implicit, u);
                self.expanding.pop();
            }
            Ambient::Written | Ambient::Value => {}
        }
    }

    /// Walk the items of a schema or parameter list.
    fn items(&mut self, params: &'t [TypeParam], u: Use) {
        for param in params {
            match param {
                TypeParam::Pos { ty, .. } | TypeParam::AnyKey(_, Some(ty)) => self.ty(ty, u),
                TypeParam::Key { key, ty, .. } => {
                    if let TypeKey::Type(key) = key {
                        self.ty(key, u);
                    }
                    self.ty(ty, u);
                }
                TypeParam::AnyPos(_) | TypeParam::AnyKey(_, None) | TypeParam::Open(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
