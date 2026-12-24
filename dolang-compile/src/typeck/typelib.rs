//! Typelibs: a module's declarations as the checker holds them, without its source.
//!
//! A check that is asked to writes the typelib of each module it checks from
//! source, once its decorated declarations have settled. A typelib holds each
//! declaration the module's interface keeps in the form the checker's database
//! holds it, once elaborated: each signature's type, binders, supertypes, members
//! and cases, whose types are written node by node (see [`types`]). What a public
//! decorated declaration settled to is written the same way. A check that loads a
//! typelib installs its declarations in its own database as they are written, and
//! elaborates and checks none of them. What isn't the database's is written beside
//! it: each declaration's name and where it is declared; for each function
//! signature, how its parameters are passed and named and where its binders,
//! parameters and annotations are written, which diagnostics about overriding it
//! point at; the module's exports, exported variables and imports; and its name
//! and path, with spans written compactly (see [`spans`]) as the lines and columns a unit with source holds.
//!
//! A type names a declaration of another module by the module's name and the name
//! it exports the declaration by. A check resolves each such name, and one that no
//! longer resolves to what the type was written against reads as unknown and is
//! reported. Where the types can depend on the types `strand`'s pipe placeholders
//! stand for, the typelib records them too, and only a check that nominates the
//! same types loads it.
//!
//! The format is postcard, after a header naming the format and its version, of a
//! form of its own (see [`wire`]). Reading one checks that it is what the database
//! can install, so that a malformed typelib is reported, never a panic. Every ID is
//! local to the typelib, and all text is in its string table, each string once.

use std::{borrow::Cow, fmt, path::Path};

use bitvec::slice::BitSlice;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use super::{
    elab::{
        Decl, Export, Facts, Header, Module, Nominations, Shard, Tables, UnitInfo, Value,
        surface::{Name, StrId},
    },
    settings::Settings,
    types::{
        BinderOrigin, Database, DeclId, DeclKind, Heirs, Kind, Scope, Settled as Members, UnitId,
    },
};
use crate::diag::Span;

mod spans;
#[cfg(test)]
mod tests;
mod types;
mod wire;

pub(crate) use types::{Form, Resolve, Table, exported};

const MAGIC: [u8; 8] = *b"\xffdotypel";
/// The format's version, which changes with any change to the format. It isn't 0,
/// which the bytes after the magic of an older typelib would read as.
const VERSION: u16 = 29;

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct FileHeader {
    magic: [u8; 8],
    version: u16,
}

const HEADER: FileHeader = FileHeader {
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
    /// It decoded to something the database can't hold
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

/// What a typelib holds once read: a module's declarations and names, as a check
/// borrows them. Every ID is local to the typelib, numbered from 0, and nothing of
/// it changes once it is read, so any number of checks may borrow it. A check
/// numbers a typelib's declarations from a base of its own, and adds that base to
/// each ID as it reads one.
pub(crate) struct Library<'a> {
    module: StrId,
    path: StrId,
    /// The typelib's text, by [`StrId`]: each string once
    pub(crate) strings: Vec<Cow<'a, str>>,
    /// Its declarations, by local [`DeclId`]
    pub(crate) decls: Vec<LibraryDecl>,
    /// The modules its declarations name: those it imports, then those only its
    /// types name
    pub(crate) modules: Vec<Module>,
    /// Its exports, sorted by name
    pub(crate) exports: Vec<Export>,
    /// Where each exported variable is named, in order
    pub(crate) values: Vec<Span>,
    /// The types `strand`'s nominated placeholders stood for when the facts were
    /// concluded, if they depend on them
    pub(crate) nominations: Option<Nominations<StrId>>,
    /// What it records of elaboration's conclusions: its binders' kinds and
    /// variances, what its methods capture, its aliases' kinds, and how its
    /// declarations are lifted and grouped
    pub(crate) facts: Facts,
    /// What it declares, in the database's form
    pub(crate) declared: Declared,
}

/// A declaration of a [`Library`]
pub(crate) struct LibraryDecl {
    pub(crate) kind: DeclKind,
    pub(crate) name: Name,
    /// The class a method is declared in
    pub(crate) class: Option<DeclId>,
    pub(crate) header: Header,
}

impl Library<'_> {
    /// The module's name
    pub(crate) fn module(&self) -> &str {
        &self.strings[self.module.index()]
    }

    /// The path of the module's source when the typelib was written
    pub(crate) fn path(&self) -> &Path {
        Path::new(&*self.strings[self.path.index()])
    }

    /// A shard for a check to link, which borrows what the typelib holds that
    /// linking doesn't move
    pub(crate) fn shard(&self) -> Shard<'_> {
        let decls = (self.decls.iter())
            .map(|decl| Decl::lent(decl.kind, decl.name, &decl.header, decl.class))
            .collect();
        let values = (self.values.iter())
            .map(|&span| Value {
                span,
                annot: None,
                ty: Default::default(),
            })
            .collect();
        Shard {
            info: UnitInfo {
                module: Some(self.module()),
                path: self.path(),
                source: None,
                // Nothing of a typelib is elaborated or checked
                settings: Settings::gradual(),
            },
            strings: Cow::Borrowed(&self.strings),
            decls,
            sites: Vec::new(),
            links: Vec::new(),
            refs: FxHashMap::default(),
            modules: Cow::Borrowed(&self.modules),
            exports: self.exports.clone(),
            values,
            nominations: self.nominations,
        }
    }
}

/// What a typelib declares, in the database's form, which
/// [`install`](super::elab::install) interns
#[derive(Debug)]
pub(crate) struct Declared {
    /// The types the declarations hold, each checked to be one the database can
    /// intern
    pub(crate) table: Table,
    /// Each declaration's records, one of each of its signatures, by its index
    /// among the typelib's declarations
    pub(crate) decls: Vec<Box<[Record]>>,
    /// The type of each exported variable, in the shard's order, if annotated
    pub(crate) values: Vec<Option<u32>>,
    /// What each public decorated declaration settled to: its index, its form, and
    /// the node of its type
    pub(crate) settled: Vec<(u32, Form, u32)>,
}

/// A declaration signature as the database holds it, its types nodes of the
/// typelib's table and its declarations indices among the typelib's
#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) kind: DeclKind,
    pub(crate) result: Kind,
    pub(crate) is_abstract: bool,
    pub(crate) is_exhaustive: bool,
    pub(crate) is_final: bool,
    pub(crate) is_mixable: bool,
    pub(crate) heirs: Heirs,
    pub(crate) decorated: bool,
    /// Where the signature is named
    pub(crate) span: Span,
    pub(crate) ty: u32,
    /// Each binder of its group: its name, where it comes from, and whether it
    /// has a default
    pub(crate) binders: Box<[(StrId, BinderOrigin, bool)]>,
    /// Each supertype, and whether the runtime inherits from it
    pub(crate) supertypes: Box<[(u32, bool)]>,
    /// Each member, by its name, whether it is special, and whether it is private
    pub(crate) members: Box<[(StrId, bool, bool, MemberRecord)]>,
    pub(crate) cases: Box<[CaseRecord]>,
}

/// A case of a family [`Record`]
#[derive(Debug)]
pub(crate) struct CaseRecord {
    pub(crate) body: u32,
    pub(crate) result: u32,
    /// What tells the case from the family's others
    pub(crate) discriminants: Box<[u32]>,
}

/// A member of a class [`Record`]
#[derive(Clone, Copy, Debug)]
pub(crate) enum MemberRecord {
    Field {
        ty: u32,
        scope: Scope,
        public: bool,
    },
    Method {
        decl: u32,
        scope: Scope,
        public: bool,
    },
    Property {
        getter: Option<u32>,
        setter: Option<u32>,
        scope: Scope,
        public: bool,
    },
    Decorated {
        decl: u32,
        scope: Scope,
        public: bool,
    },
}

/// What a module's typelib is written from: its unit of a check, the database
/// that check elaborated and settled in, and what it settled
pub(crate) struct Source<'a, 'u> {
    pub(crate) tables: &'a Tables<'u>,
    pub(crate) db: &'a Database,
    pub(crate) unit: UnitId,
    /// Whether the typelib keeps each of the unit's declarations, by offset
    pub(crate) kept: &'a BitSlice,
    /// What every module exports, by declaration (see [`exported`])
    pub(crate) names: &'a FxHashMap<DeclId, (&'a str, &'a str)>,
    /// What every decorated declaration settled to
    pub(crate) members: &'a Members,
    /// The public declarations among them
    pub(crate) public: &'a FxHashSet<DeclId>,
    /// The types `strand`'s placeholders stand for, if the module's declarations
    /// can depend on them
    pub(crate) nominations: Option<Nominations<&'a str>>,
}

/// A module's typelib as a check wrote it, which is bytes or read back only when
/// asked for
pub(crate) struct Written(wire::Content<String>);

impl Written {
    /// The typelib's bytes
    pub(crate) fn bytes(&self) -> Vec<u8> {
        let out = postcard::to_stdvec(&HEADER).expect("a header serializes");
        postcard::to_extend(&self.0, out).expect("a typelib serializes")
    }

    /// What the typelib holds, as reading its bytes gives it, owning its strings
    pub(crate) fn library(&self) -> Result<Library<'static>, Invalid> {
        wire::decode(self.0.clone()).map_err(Invalid::Malformed)
    }
}

/// Write a module's typelib, or `None` if its declarations name what a typelib
/// can't
pub(crate) fn write(source: &Source<'_, '_>) -> Option<Written> {
    wire::encode(source).map(Written)
}

/// Read a typelib, checking that it holds what the database can. Its strings
/// borrow `bytes`.
pub(crate) fn read(bytes: &[u8]) -> Result<Library<'_>, Invalid> {
    wire::decode(content::<&str>(bytes)?).map_err(Invalid::Malformed)
}

/// Read a typelib as [`read`] does, into one that owns its strings.
pub(crate) fn read_owned(bytes: &[u8]) -> Result<Library<'static>, Invalid> {
    wire::decode(content::<String>(bytes)?).map_err(Invalid::Malformed)
}

/// The content of a typelib's bytes, after its header
fn content<'de, S: Deserialize<'de>>(bytes: &'de [u8]) -> Result<wire::Content<S>, Invalid> {
    let (header, rest): (FileHeader, _) =
        postcard::take_from_bytes(bytes).map_err(|_| Invalid::Header)?;
    if header.magic != MAGIC {
        return Err(Invalid::Header);
    }
    if header.version != VERSION {
        return Err(Invalid::Version(header.version));
    }
    let (content, rest): (wire::Content<S>, _) =
        postcard::take_from_bytes(rest).map_err(Invalid::Decode)?;
    if !rest.is_empty() {
        return Err(Invalid::Malformed("trailing bytes"));
    }
    Ok(content)
}

/// Why a unit's typelib can't be written
pub(super) enum Unwritten {
    /// The unit was checked from its typelib
    NoSource,
    NotModule,
    /// The module imports this module, which wasn't checked with it
    MissingImport(String),
    /// The module's facts depend on the pipes, and this module of a nominated
    /// pipe type wasn't checked with it
    MissingNominee(String),
    /// The module's interface names a private declaration
    NotExportable,
}

/// Each unit's typelib, or why it has none: the declarations of each module
/// checked from source, all of whose imports are checked with it, as settled
pub(super) fn typelibs(
    tables: &Tables<'_>,
    settled: &super::settle::Settled,
    nominations: Nominations<&str>,
) -> Vec<Result<Written, Unwritten>> {
    let db = Database::fork(&settled.layer);
    let names = exported(tables);
    // The units whose facts can depend on the nominations: the one declaring the
    // placeholders, and those importing it, directly or not
    let mut depends = vec![false; tables.shards.len()];
    if let Some(&placeholder) = tables.nominated.keys().next() {
        depends[tables.unit_of(placeholder).index()] = true;
        let mut changed = true;
        while changed {
            changed = false;
            for index in 0..tables.shards.len() {
                let providers = &tables.linked[index].providers;
                if !depends[index] && providers.iter().flatten().any(|p| depends[p.index()]) {
                    depends[index] = true;
                    changed = true;
                }
            }
        }
    }
    // A nominee's module that isn't checked leaves its placeholder dynamic, which
    // the facts would assume as a missing import's interface would be assumed
    let unchecked = nominations.into_iter().flatten().find(|&(module, _)| {
        !(tables.shards.iter()).any(|shard| shard.info.module == Some(module))
    });
    (tables.shards.iter().enumerate())
        .map(|(index, shard)| {
            if shard.info.source.is_none() {
                return Err(Unwritten::NoSource);
            }
            if shard.info.module.is_none() {
                return Err(Unwritten::NotModule);
            }
            let missing = (shard.modules.iter())
                .zip(&tables.linked[index].providers)
                .find(|(_, provider)| provider.is_none());
            if let Some((module, _)) = missing {
                return Err(Unwritten::MissingImport(
                    shard.strings[module.name.index()].to_string(),
                ));
            }
            if let (true, Some((module, _))) = (depends[index], unchecked) {
                return Err(Unwritten::MissingNominee(module.to_owned()));
            }
            let Some(kept) = &tables.linked[index].kept else {
                return Err(Unwritten::NotExportable);
            };
            let source = Source {
                tables,
                db: &db,
                unit: UnitId::from_index(index),
                kept,
                names: &names,
                members: &settled.members,
                public: &settled.public,
                nominations: depends[index].then_some(nominations),
            };
            write(&source).ok_or(Unwritten::NotExportable)
        })
        .collect()
}
