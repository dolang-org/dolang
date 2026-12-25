//! Cross-unit linking: rebasing collected shards into global ID ranges,
//! allocating database declarations, and resolving imports and nominations.

use std::fmt::{self, Write};

use dolang_util::sort::SortDyn;
use rustc_hash::FxHashMap;

use super::{
    Bases, Diag, Export, Linked, MissingExport, Nominations, PLACEHOLDERS, Referent, Shard, Tables,
    Target, UnitDiag, UnitFacts, ids::Rebase, interface::PrivateInInterface, surface::StrId,
};
use crate::{
    diag::{self, NoteKind, Severity, Span},
    typeck::{
        report::Report,
        types::{Database, DeclId, DeclKind, UnitId, UnitSpan},
    },
};

pub(crate) use super::collect::Link;
use super::collect::Module;

/// Link the units' shards and facts, by [`UnitId`], into the tables, allocating
/// every declaration in `db`, and resolve the type names that go through imports.
/// The units are linked in `order`, which fixes the order of declarations and
/// diagnostics. `nominations` nominates the types `strand`'s nominated placeholders
/// stand for.
pub(crate) fn link<'u>(
    db: &mut Database,
    units: Vec<(Shard<'u>, Option<&'u crate::typeck::typelib::Library<'u>>)>,
    order: &[UnitId],
    nominations: Nominations<&'u str>,
) -> (Tables<'u>, Vec<UnitDiag>) {
    let count = units.len();
    let mut units: Vec<_> = units.into_iter().map(Some).collect();
    let mut shards: Vec<Option<Shard<'u>>> = (0..count).map(|_| None).collect();
    let mut facts: Vec<UnitFacts<'u>> =
        (0..count).map(|_| UnitFacts::Own(Box::default())).collect();
    let mut linked: Vec<Linked> = (0..count).map(|_| Linked::default()).collect();
    let mut bases = Vec::with_capacity(count);
    let mut next = Bases::local();
    let mut leaks = Vec::new();
    for &id in order {
        let (mut shard, library) = units[id.index()].take().expect("each unit is linked once");
        // A typelib leaves out private declarations, so only a unit with source can
        // name one in its interface
        if shard.info.source.is_some() {
            let (kept, found) = shard.interface();
            leaks.extend(found.iter().map(|leak| {
                let report = PrivateInInterface::new(&shard, leak);
                (id, Diag::new(report))
            }));
            linked[id.index()].kept = found.is_empty().then_some(kept);
        }
        Rebase {
            unit: id,
            decls: next.decls,
            sites: next.sites,
            links: next.links,
        }
        .shard(&mut shard);
        bases.push(Bases { unit: id, ..next });
        for _ in 0..shard.decls.len() {
            db.allocate();
        }
        // The database declarations of a function's signatures other than the one
        // its own ID holds follow the unit's declarations
        let Linked {
            sig_decls,
            sig_owners,
            ..
        } = &mut linked[id.index()];
        for (index, decl) in shard.decls.iter().enumerate() {
            let decl_id = DeclId::from_index(next.decls + index);
            let primary = decl.primary_sig().unwrap_or(0);
            for sig in 0..decl.sig_count() {
                let declaration = if sig == primary {
                    decl_id
                } else {
                    sig_owners.push((decl_id, sig));
                    db.allocate()
                };
                sig_decls.insert((decl_id, sig), declaration);
            }
        }
        next.decls += shard.decls.len() + sig_owners.len();
        next.sites += shard.sites.len();
        next.links += shard.links.len();
        shards[id.index()] = Some(shard);
        if let Some(library) = library {
            facts[id.index()] = UnitFacts::Lent(library);
        }
    }
    let shards: Vec<Shard<'u>> = shards
        .into_iter()
        .map(|shard| shard.expect("every unit is linked"))
        .collect();

    let provided: FxHashMap<&str, UnitId> = shards
        .iter()
        .enumerate()
        .filter_map(|(index, shard)| Some((shard.info.module?, UnitId::from_index(index))))
        .collect();
    let mut diags = Vec::new();
    // A module a unit imports is reported at its import, whether or not anything
    // names it
    for (index, shard) in shards.iter().enumerate() {
        let unit = UnitId::from_index(index);
        let modules = &shard.modules;
        let mut order: Vec<_> = (0..modules.len()).collect();
        order.sort_by_key_dyn(&mut |&id| (modules[id].span, id));
        let mut providers = vec![None; modules.len()];
        for id in order {
            let Module { name, span } = modules[id];
            let name = &*shard.strings[name.index()];
            providers[id] = provided.get(name).copied();
            // A module only a typelib's types name, not imported, leaves them
            // unknown, which the check's missing modules list
            if providers[id].is_none() && span != diag::INVALID_SPAN {
                let module = name.into();
                diags.push((unit, Diag::new(MissingModule { span, module })));
            }
        }
        linked[index].providers = providers;
    }
    let mut tables = Tables::new(shards, facts, linked, bases);
    let mut fixup = Fixup {
        tables: &tables,
        memo: FxHashMap::default(),
        stack: Vec::new(),
        diags,
    };
    // Each unit's links are resolved in the order the units were linked
    let referents: Vec<Vec<Referent>> = {
        let mut referents = vec![Vec::new(); count];
        for &id in order {
            referents[id.index()] = (tables.shard(id).links.iter())
                .map(|link| fixup.link(link))
                .collect();
        }
        referents
    };
    let nominees = fixup.nominees(&provided, nominations);
    let mut diags = fixup.diags;
    diags.extend(leaks);
    tables.nominees = nominees;
    for (linked, referents) in tables.linked.iter_mut().zip(referents) {
        linked.referents = referents;
    }

    (tables, diags)
}

/// Resolution of names that go through an import, once every unit is collected
struct Fixup<'a, 'u> {
    /// The tables, whose links are not yet resolved
    tables: &'a Tables<'u>,
    memo: FxHashMap<(UnitId, &'a str), Referent>,
    /// The exports being resolved, outermost first
    stack: Vec<(UnitId, &'a str)>,
    diags: Vec<UnitDiag>,
}

impl<'a, 'u> Fixup<'a, 'u> {
    /// Resolve each nominee as if its placeholder imported it. A placeholder that
    /// isn't an opaque alias is diagnosed when designated, and one with no nominee
    /// stays dynamic.
    fn nominees(
        &mut self,
        provided: &FxHashMap<&str, UnitId>,
        nominations: Nominations<&'a str>,
    ) -> FxHashMap<&'static str, Referent> {
        let mut nominees = FxHashMap::default();
        let Some(&strand) = provided.get("strand") else {
            return nominees;
        };
        let recorded = (self.tables.shards.iter()).any(|shard| shard.nominations.is_some());
        let nominated = PLACEHOLDERS.into_iter().zip(nominations);
        for (placeholder, (module, item)) in
            nominated.filter_map(|(placeholder, nominee)| Some((placeholder, nominee?)))
        {
            if let Some(&Export {
                span,
                target: Target::Local(Referent::Decl(decl)),
                ..
            }) = self.tables.export(strand, placeholder)
                && self.tables.decl(decl).kind == DeclKind::OpaqueAlias
            {
                match provided.get(module) {
                    Some(&unit) => {
                        let site = UnitSpan { unit: strand, span };
                        let nominee = self.export(unit, item, site);
                        nominees.insert(placeholder, nominee);
                    }
                    // A nominee whose module isn't checked leaves its placeholder
                    // dynamic; no unit imports it. A typelib's facts assume it.
                    None if recorded => {
                        let module = module.into();
                        let missing = MissingModule { span, module };
                        self.diags.push((strand, Diag::new(missing)));
                    }
                    None => {}
                }
            }
        }
        nominees
    }

    fn diag(&mut self, unit: UnitId, info: impl Report + Send + 'static) {
        self.diags.push((unit, Diag::new(info)));
    }

    fn module_name(&self, unit: UnitId) -> &'u str {
        self.tables.info(unit).module.expect("only modules export")
    }

    fn str(&self, unit: UnitId, id: StrId) -> &'a str {
        self.tables.str(unit, id)
    }

    fn link(&mut self, link: &Link) -> Referent {
        let base = self.target(link.unit, link.base, link.span);
        let Some(item) = link.item else {
            return base;
        };
        match base {
            Referent::Module(unit) => {
                let site = self.site(link.unit, link.base, link.span);
                self.export(unit, self.str(link.unit, item), site)
            }
            // Only a module has items, which resolving the name has warned about,
            // and a missing module is reported with its unit's module table
            _ => Referent::Error,
        }
    }

    /// Where a target of `unit`, named at `span`, is reported as unresolved: at
    /// `span`, or in a unit without source, which keeps no reference's span, at the
    /// import of the module the target goes through.
    fn site(&self, unit: UnitId, target: Target, span: diag::Span) -> UnitSpan {
        let span = match target {
            Target::Import { module, .. } | Target::Module(module)
                if self.tables.info(unit).source.is_none() =>
            {
                self.tables.shard(unit).modules[module.index()].span
            }
            _ => span,
        };
        UnitSpan { unit, span }
    }

    /// Resolve a target of `unit`, named at `span`. A module no unit provides is
    /// reported with the unit's module table.
    fn target(&mut self, unit: UnitId, target: Target, span: diag::Span) -> Referent {
        match target {
            Target::Local(referent) => referent,
            Target::Module(module) => match self.tables.provider(unit, module) {
                Some(found) => Referent::Module(found),
                None => Referent::Error,
            },
            Target::Import { module, item } => match self.tables.provider(unit, module) {
                Some(found) => {
                    let site = self.site(unit, target, span);
                    self.export(found, self.str(unit, item), site)
                }
                None => Referent::Error,
            },
        }
    }

    /// Resolve the export `item` of `unit`, imported at `site`.
    fn export(&mut self, unit: UnitId, item: &'a str, site: UnitSpan) -> Referent {
        if let Some(&referent) = self.memo.get(&(unit, item)) {
            return referent;
        }
        if let Some(start) = self.stack.iter().position(|&key| key == (unit, item)) {
            let chain = self.stack[start..]
                .iter()
                .map(|&(unit, item)| format!("`{}.{item}`", self.module_name(unit)))
                .collect::<Vec<_>>()
                .join(", ");
            self.diag(
                site.unit,
                ImportCycle {
                    span: site.span,
                    chain,
                },
            );
            return Referent::Error;
        }
        let Some(&Export { span, target, .. }) = self.tables.export(unit, item) else {
            let module = self.module_name(unit).into();
            self.diag(
                site.unit,
                MissingExport {
                    span: site.span,
                    module,
                    item: item.into(),
                },
            );
            return Referent::Error;
        };
        self.stack.push((unit, item));
        let referent = self.target(unit, target, span);
        self.stack.pop();
        self.memo.insert((unit, item), referent);
        referent
    }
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
