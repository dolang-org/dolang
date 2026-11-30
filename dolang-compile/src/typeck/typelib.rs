//! Typelibs: a module's declarations as the checker reads them, without its source.
//!
//! A check that is asked to writes the typelib of each module it checks from
//! source, once its decorated declarations have settled. A typelib holds the surface of a module's
//! shard, with the module's name and path, its spans written compactly (see
//! [`spans`]) as the lines and columns a unit with source holds. It is a
//! structural record of the module's interface: it keeps text that is part of the
//! interface, not how a reference is spelled, and spans that locate definitions and
//! imports, not those of written types. It is mostly what elaboration starts
//! from, so a check that loads one elaborates the module's declarations again, as
//! it would from source, but checks none of its bodies. What depends on what the
//! typelib leaves out is recorded instead, as facts the check takes as given: the
//! variance of each binder, which private members decide, and what each public
//! decorated declaration settled to, which its decorators decide. A check loading
//! the typelib evaluates none of them. Settled types are written as the checker
//! holds them (see [`types`]), each one a type expression could write (see
//! [`quote`](super::elab::quote)); a decorated declaration the typelib records
//! nothing of is unknown. Where those facts can depend on the types `strand`'s
//! pipe placeholders stand for, the typelib records them too, and only a check
//! that nominates the same types loads it. A settled type names only what its
//! module reaches through its imports, so it depends on them only where the
//! module imports `strand`, directly or not, as its other facts do.
//!
//! The format is postcard, after a header naming the format and its version, of a
//! form of its own (see [`wire`]) that is converted to and from the shard. Reading
//! one gives a shard and the facts it records, which are linked as any unit's are.
//! Every ID is local to the typelib. All text is in the string table, each string
//! once, and each distinct type expression node is in the type table once.

use std::fmt;

use bitvec::slice::BitSlice;
use dolang_util::sort::SortDyn;
use serde::{Deserialize, Serialize};

use super::{
    elab::{
        Bases, BinderRef, Decl, DeclNode, Facts, Nominations, Referent, Role, Shard, Target,
        surface::{
            Binder, Decorator, LinkId, Member, ModuleId, ParamKind, Ref, SiteId, StrId, TypeExpr,
            TypeParam,
        },
    },
    r#type::{DeclId, DeclKind, UnitId},
};

mod spans;
#[cfg(test)]
mod tests;
mod types;
mod wire;

pub(crate) use types::{Encode as EncodeTypes, Form, Settled, exported};

const MAGIC: [u8; 8] = *b"\xffdotypel";
/// The format's version, which changes with any change to the format. It isn't 0,
/// which the bytes after the magic of an older typelib would read as.
const VERSION: u16 = 22;

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct Header {
    magic: [u8; 8],
    version: u16,
}

const HEADER: Header = Header {
    magic: MAGIC,
    version: VERSION,
};

/// Why a typelib could not be read
#[derive(Debug)]
pub(crate) enum Invalid {
    /// It does not start with a typelib's header
    Header,
    /// It is of another version of the format
    Version(u16),
    /// It could not be decoded
    Decode(postcard::Error),
    /// It decoded to something no module's surface could be
    Malformed(&'static str),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Invalid::Header => "not a typelib".fmt(f),
            Invalid::Version(version) => write!(
                f,
                "typelib format {version} is not supported (expected {VERSION})"
            ),
            Invalid::Decode(error) => write!(f, "malformed typelib: {error}"),
            Invalid::Malformed(why) => write!(f, "malformed typelib: {why}"),
        }
    }
}

/// Write the typelib of what `kept` keeps of a module's shard, whose IDs start at
/// `base`, with the facts concluded about it, what its public decorated
/// declarations settled to, and the nominations they depend on, if any.
pub(crate) fn write(
    shard: &Shard<'_>,
    base: &Bases,
    kept: &BitSlice,
    facts: &Facts,
    settled: &Settled,
    nominations: Option<Nominations<&str>>,
) -> Vec<u8> {
    let (content, _) = wire::Encode::new(shard, base, kept, facts, settled, nominations).content();
    let out = postcard::to_stdvec(&HEADER).expect("a header serializes");
    postcard::to_extend(&content, out).expect("a surface serializes")
}

/// Read a typelib, checking that it is a module's surface: its shard, not yet
/// linked, and the facts it records.
pub(crate) fn read(bytes: &[u8]) -> Result<(Shard<'_>, Facts), Invalid> {
    let (header, rest): (Header, _) =
        postcard::take_from_bytes(bytes).map_err(|_| Invalid::Header)?;
    if header.magic != MAGIC {
        return Err(Invalid::Header);
    }
    if header.version != VERSION {
        return Err(Invalid::Version(header.version));
    }
    let (content, rest): (wire::Content<&str>, _) =
        postcard::take_from_bytes(rest).map_err(Invalid::Decode)?;
    if !rest.is_empty() {
        return Err(Invalid::Malformed("trailing bytes"));
    }
    let (mut shard, facts) = wire::decode(content).map_err(Invalid::Malformed)?;
    validate(&mut shard).map_err(Invalid::Malformed)?;
    // By name, to be found by name
    let strings = &shard.strings;
    shard
        .exports
        .sort_by_dyn(&mut |a, b| strings[a.name.index()].cmp(&strings[b.name.index()]));
    Ok((shard, facts))
}

/// Check what elaboration assumes of a shard that collection guarantees.
fn validate(shard: &mut Shard<'_>) -> Result<(), &'static str> {
    let mut ids = InRange {
        decls: shard.decls.len(),
        sites: shard.sites.len(),
        strs: shard.strings.len(),
        links: shard.links.len(),
        modules: shard.modules.len(),
        ok: true,
    };
    shard.visit_ids(&mut ids);
    if !ids.ok {
        return Err("an ID is out of range");
    }
    let strings = &shard.strings;
    let mut names: Vec<&str> = shard
        .exports
        .iter()
        .map(|export| &*strings[export.name.index()])
        .collect();
    names.sort_unstable_dyn();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("an export is repeated");
    }
    if !(shard.values.windows(2)).all(|pair| pair[0].span < pair[1].span) {
        return Err("the exported variables are out of order");
    }

    let decls = &shard.decls;
    for (index, decl) in decls.iter().enumerate() {
        let shaped = match (decl.kind, &decl.node) {
            (DeclKind::Class | DeclKind::Protocol, DeclNode::Class(_)) => true,
            (DeclKind::Alias, DeclNode::Alias(alias)) => alias.body.is_some(),
            (DeclKind::OpaqueAlias, DeclNode::Alias(alias)) => alias.body.is_none(),
            (DeclKind::OpaqueAlias, DeclNode::Family(family)) => family.cases.iter().all(|case| {
                // A case's binders are declared for it alone, inside its family
                decls
                    .get(case.quantifier.index())
                    .is_some_and(|quantifier| {
                        quantifier.kind == DeclKind::Quantifier
                            && quantifier.outer == Some((DeclId::from_index(index), 0))
                    })
            }),
            (DeclKind::Function, DeclNode::Defs(defs)) => !defs.is_empty(),
            (DeclKind::Function, DeclNode::Methods(methods)) => !methods.is_empty(),
            // Only a case of a family may introduce no binders
            (DeclKind::Quantifier, DeclNode::Quantifier(quantifier)) => {
                !quantifier.binders.is_empty()
                    || decl.outer.is_some_and(|(outer, _)| {
                        matches!(
                            decls.get(outer.index()).map(|outer| &outer.node),
                            Some(DeclNode::Family(_))
                        )
                    })
            }
            // A closure is never on a module's surface
            _ => false,
        };
        let named = decl.kind != DeclKind::Quantifier;
        if !shaped || decl.name.is_some() != named {
            return Err("a declaration is malformed");
        }
        match decl.outer {
            // An outer declaration is allocated first
            Some((outer, sig)) if outer.index() >= index || !sig_ok(decls, outer, sig) => {
                return Err("a declaration is nested in one that cannot enclose it");
            }
            _ => {}
        }
        // A method is declared in the class that lists it
        if matches!(decl.node, DeclNode::Methods(_))
            && !decl.outer.is_some_and(|(class, sig)| {
                sig == 0 && matches!(decls[class.index()].node, DeclNode::Class(_))
            })
        {
            return Err("a method is not declared in a class");
        }
        if let DeclNode::Class(class) = &decl.node {
            for member in &class.members {
                if let &Member::Method { decl: method, sig } = member
                    && !(matches!(decls[method.index()].node, DeclNode::Methods(_))
                        && decls[method.index()].outer == Some((DeclId::from_index(index), 0))
                        && sig_ok(decls, method, sig))
                {
                    return Err("a class lists a method it does not declare");
                }
            }
        }
    }

    // Each site is written in one place on the surface, in the role that place gives it
    let sites = &shard.sites;
    let mut placed = vec![false; sites.len()];
    let mut place = |site: Option<SiteId>, role: Role| match site {
        Some(site) if placed[site.index()] || sites[site.index()].role != role => {
            Err("a site is misplaced")
        }
        Some(site) => {
            placed[site.index()] = true;
            Ok(())
        }
        None => Ok(()),
    };
    for (index, decl) in decls.iter().enumerate() {
        let id = DeclId::from_index(index);
        for sig in 0..sig_count(decl) {
            for (slot, binder) in binders(decl, sig).iter().enumerate() {
                let binder_ref = BinderRef {
                    decl: id,
                    sig,
                    slot,
                };
                place(binder.bound, Role::Bound(binder_ref))?;
                place(binder.default, Role::Default(binder_ref))?;
            }
        }
        match &decl.node {
            DeclNode::Class(class) => {
                for member in &class.members {
                    if let Member::Field(field) = member {
                        place(field.annot, Role::Type)?;
                    }
                }
            }
            DeclNode::Alias(alias) => place(alias.body, Role::Alias(id))?,
            DeclNode::Family(family) => {
                for case in &family.cases {
                    place(Some(case.body), Role::CaseBody(case.quantifier))?;
                    place(case.result, Role::CaseResult(case.quantifier))?;
                }
            }
            DeclNode::Quantifier(_) => {}
            DeclNode::Defs(_) | DeclNode::Methods(_) | DeclNode::Closure(_) => {
                for sig in 0..sig_count(decl) {
                    let signature = decl.node.signature(sig);
                    for param in &signature.params {
                        let role = match param.kind {
                            ParamKind::Rest { pattern: true, .. } => Role::Pattern,
                            ParamKind::Rest { pattern: false, .. } => Role::Rest,
                            ParamKind::Pos | ParamKind::Key { .. } | ParamKind::ConstKey { .. } => {
                                Role::Type
                            }
                        };
                        place(param.annot, role)?;
                    }
                    for site in [signature.input, signature.output, signature.ret] {
                        place(site, Role::Type)?;
                    }
                }
            }
        }
    }
    // Each exported variable is listed with its annotation, a type written at the
    // top level
    let mut listed = 0;
    for export in &shard.exports {
        if let Target::Local(Referent::Value(value)) = export.target {
            let values = &shard.values;
            let Ok(index) = values.binary_search_by_key(&value.span, |value| value.span) else {
                return Err("an exported variable is not listed");
            };
            let annot = values[index].annot;
            if annot.is_some_and(|site| sites[site.index()].owner.is_some()) {
                return Err("a site is misplaced");
            }
            place(annot, Role::Type)?;
            listed += 1;
        }
    }
    if listed != shard.values.len() {
        return Err("a listed variable is not exported");
    }
    if placed.contains(&false) {
        return Err("a site is not on the surface");
    }
    for site in sites {
        // A function type takes its omitted ambient channels from a def, method or
        // quantified type
        let ambient_ok = site.ambient.is_none_or(|(decl, sig)| {
            matches!(
                decls[decl.index()].node,
                DeclNode::Defs(_) | DeclNode::Methods(_) | DeclNode::Quantifier(_)
            ) && sig_ok(decls, decl, sig)
        });
        if !ambient_ok
            || !site
                .owner
                .is_none_or(|(decl, sig)| sig_ok(decls, decl, sig))
        {
            return Err("a site refers to a signature that does not exist");
        }
    }

    // Each link is named on the surface, and a binder only within its declaration
    let mut heads: Vec<(&Ref, Option<(DeclId, usize)>)> = Vec::new();
    // A quantified type is written where its declaration is nested
    let mut quantified = Ok(());
    for site in sites {
        site.ty
            .each_node_in(site.group(), &mut |ty, group| match ty {
                TypeExpr::Name(head) => heads.push((head, group)),
                TypeExpr::Quantified { decl, .. } => {
                    let nested = decls.get(decl.index()).is_some_and(|found| {
                        found.kind == DeclKind::Quantifier && found.outer == group
                    });
                    if !nested {
                        quantified = Err("a quantified type is misplaced");
                    }
                }
                _ => {}
            });
    }
    quantified?;
    for (index, decl) in decls.iter().enumerate() {
        let group = Some((DeclId::from_index(index), 0));
        // A decorator is named where its declaration is declared
        let decorators: Vec<_> = match &decl.node {
            DeclNode::Class(class) => {
                for supertype in &class.supers {
                    heads.push((&supertype.head, group));
                    for arg in supertype.args.iter().flat_map(TypeParam::tys) {
                        arg.each_node_in(group, &mut |ty, group| {
                            if let TypeExpr::Name(head) = ty {
                                heads.push((head, group));
                            }
                        });
                    }
                }
                class.decorators.iter().collect()
            }
            DeclNode::Methods(methods) => methods
                .iter()
                .flat_map(|method| &method.decorators)
                .collect(),
            DeclNode::Alias(_)
            | DeclNode::Family(_)
            | DeclNode::Defs(_)
            | DeclNode::Closure(_)
            | DeclNode::Quantifier(_) => Vec::new(),
        };
        for decorator in decorators {
            if let Decorator::Ident(head) = decorator {
                heads.push((head, decl.outer));
            }
        }
    }
    let links = &shard.links;
    let mut named = vec![false; links.len()];
    for (head, group) in heads {
        let Some(link) = head.link else {
            continue;
        };
        named[link.index()] = true;
        if let Target::Local(Referent::Binder(binder)) = links[link.index()].base
            && !(binder_ok(decls, binder) && in_scope(decls, binder, group))
        {
            return Err("a name refers to a binder out of scope");
        }
    }
    if named.contains(&false) {
        return Err("a link is not on the surface");
    }
    for export in &shard.exports {
        if let Target::Local(Referent::Binder(_)) = export.target {
            return Err("a binder is exported");
        }
    }
    Ok(())
}

/// Whether `binder` is in scope in the binder group of a declaration signature
fn in_scope(decls: &[Decl<'_>], binder: BinderRef, group: Option<(DeclId, usize)>) -> bool {
    let mut at = group;
    while let Some((decl, sig)) = at {
        if (decl, sig) == (binder.decl, binder.sig) {
            return true;
        }
        at = decls[decl.index()].outer;
    }
    false
}

fn sig_count(decl: &Decl<'_>) -> usize {
    match &decl.node {
        DeclNode::Defs(defs) => defs.len(),
        DeclNode::Methods(methods) => methods.len(),
        DeclNode::Class(_)
        | DeclNode::Alias(_)
        | DeclNode::Family(_)
        | DeclNode::Closure(_)
        | DeclNode::Quantifier(_) => 1,
    }
}

/// The written binders of signature `sig` of a declaration
fn binders<'d>(decl: &'d Decl<'_>, sig: usize) -> &'d [Binder] {
    match &decl.node {
        DeclNode::Class(class) => &class.binders,
        DeclNode::Alias(alias) => &alias.binders,
        DeclNode::Family(family) => &family.binders,
        DeclNode::Defs(defs) => &defs[sig].binders,
        DeclNode::Methods(methods) => &methods[sig].binders,
        DeclNode::Quantifier(quantifier) => &quantifier.binders,
        DeclNode::Closure(_) => &[],
    }
}

/// Whether signature `sig` of `decl` exists
fn sig_ok(decls: &[Decl<'_>], decl: DeclId, sig: usize) -> bool {
    sig < sig_count(&decls[decl.index()])
}

/// Whether a written binder exists
fn binder_ok(decls: &[Decl<'_>], binder: BinderRef) -> bool {
    sig_ok(decls, binder.decl, binder.sig)
        && binder.slot < binders(&decls[binder.decl.index()], binder.sig).len()
}

/// Checks that each ID is in range
struct InRange {
    decls: usize,
    sites: usize,
    strs: usize,
    links: usize,
    modules: usize,
    ok: bool,
}

impl super::elab::Ids for InRange {
    fn unit(&mut self, unit: &mut UnitId) {
        // A typelib has no syntax for any other unit
        self.ok &= *unit == super::elab::local();
    }

    fn decl(&mut self, decl: &mut DeclId) {
        self.ok &= decl.index() < self.decls;
    }

    fn site(&mut self, site: &mut SiteId) {
        self.ok &= site.index() < self.sites;
    }

    fn str(&mut self, id: &mut StrId) {
        self.ok &= id.index() < self.strs;
    }

    fn link(&mut self, link: &mut LinkId) {
        self.ok &= link.index() < self.links;
    }

    fn module(&mut self, module: &mut ModuleId) {
        self.ok &= module.index() < self.modules;
    }
}
