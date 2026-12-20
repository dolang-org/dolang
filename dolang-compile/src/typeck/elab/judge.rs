//! What elaboration concluded about source spans, for an analysis, and the
//! names the tables give declarations.

use std::{borrow::Cow, sync::Arc};

use dolang_util::sort::SortDyn;
use rustc_hash::FxHashMap;

use super::{Ambient, BinderRef, DeclNode, Designated, Referent, Tables, Written, sig};
use crate::{
    diag::Span,
    typeck::{
        analysis::Entry,
        flow::Role,
        r#type::{
            Collection, Copier, Database, DeclId, Intrinsic, Names, Style, Type, TypeId, UnitId,
        },
    },
};

impl Tables<'_> {
    /// The analysis's entries for `unit`'s references, written types and
    /// declarations, copied from `db` by `copier`. A reference to something other
    /// than a declaration or a binder has none.
    pub(crate) fn entries(
        &self,
        db: &Database,
        copier: &mut Copier<'_>,
        unit: UnitId,
    ) -> Vec<(Span, Entry)> {
        let entry = |role, ty| Entry {
            role,
            name: None,
            ty,
            unassigned: false,
            decl: None,
            overload: None,
            item: None,
            group: None,
        };
        let mut entries = Vec::new();
        let declare = |entries: &mut Vec<_>, copier: &mut Copier<'_>, span, id: DeclId| {
            let decl = Some(copier.declaration(id));
            let ty = copier.ty(db.declaration(id).ty);
            entries.push((
                span,
                Entry {
                    decl,
                    ..entry(Role::Declaration, ty)
                },
            ));
        };
        let shard = self.shard(unit);
        let mut sigs: Vec<_> = self.linked[unit.index()].sig_decls.iter().collect();
        sigs.sort_unstable_dyn();
        for (&(id, sig), &db_id) in sigs {
            let span = match self.decl(id).surface() {
                Some(DeclNode::Defs(defs)) => defs[sig].name.span,
                Some(DeclNode::Methods(methods)) => methods[sig].name.span,
                _ => continue,
            };
            declare(&mut entries, copier, span, db_id);
        }
        for id in self.unit_decl_ids(unit) {
            let decl = self.decl(id);
            if !matches!(
                decl.surface(),
                Some(DeclNode::Class(_) | DeclNode::Alias(_) | DeclNode::Family(_))
            ) {
                continue;
            }
            let span = decl.name_span().expect("a class or alias is named");
            declare(&mut entries, copier, span, id);
        }
        let mut groups: FxHashMap<(DeclId, usize), Arc<[String]>> = FxHashMap::default();
        for (_, site) in self.unit_sites(unit) {
            let ty = site.interned.get().expect("population interns each site");
            let group = site.group().map(|key| {
                let names = groups.entry(key).or_insert_with(|| {
                    self.group(key)
                        .expect("population groups each signature")
                        .iter()
                        .map(|binder| self.binder_name(binder))
                        .collect()
                });
                Arc::clone(names)
            });
            let ty = copier.ty(ty);
            entries.push((
                site.ty.span(),
                Entry {
                    group,
                    ..entry(Role::Annotation, ty)
                },
            ));
        }
        let file = &self
            .info(unit)
            .source
            .expect("a unit judged has source")
            .file;
        let mut refs: Vec<_> = shard.refs.iter().collect();
        refs.sort_unstable_by_key_dyn(&mut |&(head, _)| (head.start, head.end));
        for (_, &Written { link, name: at }) in refs {
            let at = file.locate(at);
            let (decl, name, ty) = match *self.linked(Some(link)).expect("a link refers") {
                Referent::Decl(id) => {
                    let ty = copier.ty(db.intern(Type::Decl(id)));
                    (Some(copier.declaration(id)), None, ty)
                }
                Referent::Binder(binder) => {
                    let name = self.binder_name(binder).into_boxed_str();
                    (None, Some(name), copier.ty(db.top()))
                }
                Referent::Module(_) | Referent::Value(_) | Referent::Error => continue,
            };
            entries.push((
                at,
                Entry {
                    decl,
                    name,
                    ..entry(Role::Reference, ty)
                },
            ));
        }
        entries
    }

    /// Where a declaration is: its unit's module name, absent for a script, and
    /// its name in the unit, qualified by the declarations it is nested in.
    /// `None` for a database declaration of a signature.
    pub(crate) fn place(&self, id: DeclId) -> Option<(Option<String>, String)> {
        let unit = self.try_decl(id)?.unit;
        let module = self.unit_name(unit);
        let mut name = self.qualified(id);
        if let Some(module) = module {
            name.drain(..=module.len());
        }
        Some((module.map(str::to_owned), name))
    }

    /// A declaration's name, qualified by its module, if it is in one, and the
    /// declarations it is nested in
    pub(crate) fn qualified(&self, id: DeclId) -> String {
        let decl = self.decl(id);
        let mut name = match decl.outer {
            Some((outer, _)) => self.qualified(outer) + ".",
            None => match self.unit_name(decl.unit) {
                Some(module) => format!("{module}."),
                None => String::new(),
            },
        };
        match decl.name {
            Some(spelled) => name.push_str(self.name(decl.unit, spelled)),
            None => name.push_str("<closure>"),
        }
        name
    }

    /// A database declaration's name: a declaration's qualified name, or for one
    /// of the declarations of a def's or method's signatures, its name and the
    /// signature's index
    fn declared(&self, id: DeclId) -> String {
        match self.sig_owner(id) {
            Some((decl, sig)) => format!("{}#{sig}", self.qualified(decl)),
            None => self.qualified(id),
        }
    }

    /// A module's name, absent for a script
    fn unit_name(&self, unit: UnitId) -> Option<&str> {
        self.info(unit).module
    }

    /// A closed type
    #[cfg_attr(
        not(any(test, feature = "debug")),
        expect(dead_code, reason = "used by tests and traces")
    )]
    pub(crate) fn render_type(&self, db: &Database, ty: TypeId) -> String {
        db.render(ty, self, Style::Full)
    }

    /// The name of a binder, or `in` or `out` for an implicit one. A site's group
    /// is its own unit's, so the binder's declaration has source.
    fn binder_name(&self, binder: BinderRef) -> String {
        let unit = self.decl(binder.decl).unit;
        match self.binders(binder.decl, binder.sig).get(binder.slot) {
            Some(written) => self.name(unit, written.name).to_owned(),
            None => match sig::channels(self, binder.decl, binder.sig)[0] {
                Ambient::Implicit(input) if input == binder => "in".to_owned(),
                _ => "out".to_owned(),
            },
        }
    }
}

impl Names for Tables<'_> {
    fn declaration(&self, id: DeclId) -> Cow<'_, str> {
        Cow::Owned(self.declared(id))
    }

    fn collection(&self, id: DeclId) -> Option<Collection> {
        match self.designated.get(&id)? {
            Designated::Intrinsic(Intrinsic::Tuple) => Some(Collection::Tuple),
            Designated::Pack => Some(Collection::Pack),
            _ => None,
        }
    }
}

/// The tables' names as a diagnostic in `unit` shows them: the unit's own
/// top-level declarations and its prelude items bare, as the unit writes them,
/// and the binders of the declarations in `scope` bare, as a diagnostic within
/// them sees them. A name that would read as something else stays qualified.
pub(crate) struct Scoped<'a, 'u> {
    pub(crate) db: &'a Database,
    pub(crate) tables: &'a Tables<'u>,
    pub(crate) unit: UnitId,
    pub(crate) scope: Vec<DeclId>,
}

impl Scoped<'_, '_> {
    fn bare(&self, id: DeclId) -> Option<&str> {
        let (db, tables) = (self.db, self.tables);
        let decl = tables.try_decl(id).filter(|decl| decl.outer.is_none())?;
        let name = db.symbol(db.declaration(id).source.name?);
        let source = tables.info(self.unit).source;
        if decl.unit == self.unit {
            // A binder in scope takes the name
            let binder = (self.scope.iter())
                .flat_map(|&owner| db.declaration(owner).binders.iter())
                .any(|binder| db.symbol(binder.name) == name);
            return (!binder).then_some(name);
        }
        let module = tables.info(decl.unit).module?;
        let source = source?;
        let bound = source.prelude_name(module, name)?;
        (!source.binds(bound)).then_some(bound)
    }
}

impl Names for Scoped<'_, '_> {
    fn declaration(&self, id: DeclId) -> Cow<'_, str> {
        match self.bare(id) {
            Some(name) => Cow::Borrowed(name),
            None => self.tables.declaration(id),
        }
    }

    fn collection(&self, id: DeclId) -> Option<Collection> {
        self.tables.collection(id)
    }

    fn in_scope(&self, decl: DeclId) -> bool {
        self.scope.contains(&decl)
    }
}
