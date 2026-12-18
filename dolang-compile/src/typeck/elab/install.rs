//! Installing what typelibs declare: each record a typelib holds is interned and
//! populated into the database as it was written, with what its public decorated
//! declarations settled to and what tells its families' cases apart kept for later
//! passes.
//!
//! A type names a declaration of another module by name. One that no longer
//! resolves to what the typelib was written against reads as unknown, and is
//! reported once for each name, where the typelib imports its module.

use std::fmt;

use rustc_hash::FxHashSet;

use super::{
    Ambient, BinderRef, Diag, MissingExport, Referent, Tables, Target, UnitDiag, UnitFacts, sig,
};
use crate::{
    diag::{INVALID_SPAN, Severity, Span},
    typeck::{
        report::Report,
        r#type::{
            BinderSource, Case, Database, DeclId, DeclKind, DeclSource, Declaration, Kind, Member,
            MemberKey, Supertype, TypeId, UnitId, UnitSpan,
        },
        typelib::{MemberRecord, Resolve},
    },
};

/// Install every typelib's declarations into `db`, before population of the
/// declarations of units with source
pub(crate) fn install(db: &mut Database, tables: &mut Tables<'_>, diags: &mut Vec<UnitDiag>) {
    for index in 0..tables.shards.len() {
        let unit = UnitId::from_index(index);
        let UnitFacts::Lent(library) = tables.facts[index] else {
            continue;
        };
        let declared = &library.declared;
        let base = tables.base(unit).decls;
        let (ids, stale) = declared.table.intern(db, &Resolver { tables, base });
        let ty = |node: u32| ids[node as usize];
        let symbol = |db: &Database, name| db.intern_symbol(tables.str(unit, name));

        for (offset, records) in declared.decls.iter().enumerate() {
            let id = DeclId::from_index(base + offset);
            let name = tables.decl(id).name.map(|name| symbol(db, name.text));
            for (sig, record) in records.iter().enumerate() {
                let target = tables.sig_decl((id, sig)).unwrap_or(id);
                let span = UnitSpan {
                    unit,
                    span: record.span,
                };
                let binders = (record.binders.iter())
                    .map(|&(name, origin, default)| BinderSource {
                        name: symbol(db, name),
                        span,
                        bound: None,
                        default: default.then_some(span),
                        origin,
                    })
                    .collect();
                let supertypes = (record.supertypes.iter())
                    .map(|&(node, runtime)| Supertype {
                        ty: ty(node),
                        runtime,
                    })
                    .collect();
                let local = |decl: u32| DeclId::from_index(base + decl as usize);
                let members = (record.members.iter())
                    .map(|&(name, special, private, member)| {
                        let key = MemberKey {
                            name: symbol(db, name),
                            special,
                            private,
                        };
                        let member = match member {
                            MemberRecord::Field {
                                ty: node,
                                scope,
                                public,
                            } => Member::Field {
                                ty: ty(node),
                                scope,
                                public,
                            },
                            MemberRecord::Method {
                                decl,
                                scope,
                                public,
                            } => Member::Method {
                                decl: local(decl),
                                scope,
                                public,
                            },
                            MemberRecord::Property {
                                getter,
                                setter,
                                scope,
                                public,
                            } => Member::Property {
                                getter: getter.map(local),
                                setter: setter.map(local),
                                scope,
                                public,
                            },
                            MemberRecord::Decorated {
                                decl,
                                scope,
                                public,
                            } => Member::Decorated {
                                decl: local(decl),
                                scope,
                                public,
                            },
                        };
                        (key, member)
                    })
                    .collect();
                let cases = (record.cases.iter())
                    .map(|case| Case {
                        body: ty(case.body),
                        result: ty(case.result),
                        discriminants: Default::default(),
                    })
                    .collect();
                let declaration = Declaration {
                    source: DeclSource {
                        kind: record.kind,
                        result_kind: record.result,
                        name,
                        span,
                        is_abstract: record.is_abstract,
                        is_exhaustive: record.is_exhaustive,
                        is_final: record.is_final,
                        is_mixable: record.is_mixable,
                        heirs: record.heirs.clone(),
                        decorated: record.decorated,
                    },
                    ty: ty(record.ty),
                    binders,
                    supertypes,
                    members,
                    cases,
                };
                db.populate(target, declaration);
            }
        }

        let shard = tables.shard(unit);
        for (value, node) in shard.values.iter().zip(&declared.values) {
            value.ty.set(node.map_or_else(|| db.unknown(), ty));
        }
        let given: Vec<_> = (declared.settled.iter())
            .map(|&(decl, form, node)| {
                (
                    DeclId::from_index(base + decl as usize),
                    form.member(ty(node)),
                )
            })
            .collect();
        // A family's discriminants are recorded once the database is sealed
        let discriminants: Vec<_> = (declared.decls.iter().enumerate())
            .filter_map(|(offset, records)| {
                let cases = &records.first()?.cases;
                let found: Vec<Vec<TypeId>> = (cases.iter())
                    .map(|case| case.discriminants.iter().map(|&node| ty(node)).collect())
                    .collect();
                let any = found.iter().any(|found| !found.is_empty());
                any.then(|| (DeclId::from_index(base + offset), found))
            })
            .collect();

        // Each name is reported once, where the typelib imports its module
        let mut reported = FxHashSet::default();
        for stale in stale {
            // A module the check doesn't have is reported as missing, if imported
            let checked =
                (tables.shards.iter()).any(|shard| shard.info.module == Some(stale.module));
            if !checked || !reported.insert((stale.module, stale.item)) {
                continue;
            }
            let span = (shard.modules.iter())
                .find(|module| tables.str(unit, module.name) == stale.module)
                .map(|module| module.span)
                .filter(|&span| span != INVALID_SPAN)
                .unwrap_or(Span::new(0, 0, 0));
            let diag = match stale.exported {
                false => Diag::new(MissingExport {
                    span,
                    module: stale.module.into(),
                    item: stale.item.into(),
                }),
                true => Diag::new(StaleTypelib {
                    span,
                    module: stale.module.into(),
                    item: stale.item.into(),
                }),
            };
            diags.push((unit, diag));
        }

        tables.given[index] = given;
        tables.discriminants[index] = discriminants;
    }
}

/// Resolves the names a typelib's types give declarations against a check's
/// tables, before declarations with source are populated
struct Resolver<'a, 'u> {
    tables: &'a Tables<'u>,
    /// The ID of the typelib's first declaration
    base: usize,
}

impl Resolve for Resolver<'_, '_> {
    fn local(&self, index: u32) -> DeclId {
        DeclId::from_index(self.base + index as usize)
    }

    fn decl(&self, module: &str, item: &str) -> Option<DeclId> {
        let tables = self.tables;
        let unit = (tables.shards.iter()).position(|shard| shard.info.module == Some(module))?;
        match tables.export(UnitId::from_index(unit), item)?.target {
            Target::Local(Referent::Decl(decl)) if tables.decl(decl).outer.is_none() => Some(decl),
            _ => None,
        }
    }

    fn source(&self, decl: DeclId) -> (DeclKind, Kind) {
        let tables = self.tables;
        let found = tables.decl(decl);
        let alias = || tables.alias_kind(decl).map_or(Kind::Type, |of| of.kind);
        match found.kind {
            // A pipe placeholder stands for its nominee
            DeclKind::OpaqueAlias if tables.nominated.contains_key(&decl) => {
                (DeclKind::Alias, alias())
            }
            DeclKind::Alias | DeclKind::OpaqueAlias => (found.kind, alias()),
            kind => (kind, Kind::Type),
        }
    }

    fn group(&self, decl: DeclId) -> Option<Box<[Kind]>> {
        let tables = self.tables;
        let kind = |binder: BinderRef| tables.binder_kind(binder).map_or(Kind::Type, |of| of.kind);
        // A typelib's own declaration's group was recorded as it was read
        if let Some(group) = tables.group((decl, 0)) {
            return (!group.is_empty()).then(|| group.iter().map(kind).collect());
        }
        let written =
            (0..tables.binder_count(decl, 0)).map(|slot| BinderRef { decl, sig: 0, slot });
        let implicit =
            (sig::own_channels(tables, decl, 0).into_iter().flatten()).filter_map(|ambient| {
                match ambient {
                    Ambient::Implicit(binder) => Some(binder),
                    _ => None,
                }
            });
        let group: Box<[Kind]> = written.chain(implicit).map(kind).collect();
        (!group.is_empty()).then_some(group)
    }
}

/// A typelib's type naming what is no longer what the typelib was written against
struct StaleTypelib {
    span: Span,
    module: String,
    item: String,
}

impl Report for StaleTypelib {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn fmt::Write) -> fmt::Result {
        write!(
            w,
            "`{}.{}` is not what this typelib was written against",
            self.module, self.item
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}
