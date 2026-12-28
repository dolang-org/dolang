//! A typelib's serialization form, and its conversion from a checked module and to
//! a shard and the facts that hold what it declares.
//!
//! Each declaration the module's interface keeps is written as the database holds
//! it, one record of each of its signatures, beside what elaboration keeps of it:
//! its name, kind and outer class, and for a function, where each signature writes
//! what diagnostics point at. Declarations are numbered in the order they are
//! written, which is the module's. Types are nodes of one table (see [`types`]).
//! Flags are packed into bytes. Spans are written apart from what holds them, as
//! one stream (see [`spans`]), each relative to the one before it.
//! Strings are numbered as the encoder first meets them, and each is written once.
//!
//! Decoding checks everything the database asserts of what is installed in it, so
//! that a typelib it can't hold is malformed.

use std::{borrow::Cow, convert::Infallible, mem};

use dolang_util::sort::SortDyn;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::{
    Declared, Library, LibraryDecl, MemberEntry, Record, Source, spans,
    types::{self, DeclRef, Form, Strings, Ty, WireBinder, WireBinding, WireDeclKind, decl_kind},
};
use crate::{
    RestKind,
    diag::{INVALID_SPAN, Span},
    typeck::{
        elab::{
            self, BinderRef, DeclNode, Facts, Header, KindOf, Located, LocatedBinder, LocatedParam,
            Nominations, Referent, Shard, SigHeader, Tables, Target, WrittenBinder, local,
            surface::{BinderKind, ModuleId, Name, ParamKind, StrId},
        },
        types::{
            BinderOrigin, Carried, Case, DeclId, DeclKind, Declaration, Heirs, Kind, Member,
            MemberKey, Rest, Scope, Supertype, UnitId,
        },
    },
};

/// A typelib's content, its strings either borrowed from the bytes it was read
/// from or owned by the encoder
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Content<S> {
    pub(super) module: u32,
    /// The module's path, which only locates its diagnostics
    pub(super) path: u32,
    pub(super) strings: Vec<S>,
    /// Every span the content holds, in the order [`visit_spans`] visits them, as
    /// [`spans`] writes them
    spans: Vec<u32>,
    /// The checker's types the declarations hold, each node after its children
    pub(super) types: Vec<Ty>,
    pub(super) decls: Vec<Decl>,
    /// What public decorated declarations settled to
    pub(super) settled: Vec<WireSettled>,
    pub(super) exports: Vec<Export>,
    /// Each exported variable, in the order of the spans of their names
    pub(super) values: Vec<Value>,
    /// The modules the module's declarations name: those it imports, then those
    /// only its types name
    pub(super) modules: Vec<Module>,
    /// The types `strand`'s nominated placeholders stand for in the check that
    /// wrote the typelib, each as its module and item, where the declarations can
    /// depend on them
    pub(super) nominations: Option<Nominations<u32>>,
}

/// A declaration, by what elaboration keeps of it and the database's record of
/// each of its signatures
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Decl {
    pub(super) name: u32,
    #[serde(skip, default = "invalid")]
    span: Span,
    /// Its kind, as elaboration holds it: a pipe placeholder is an opaque alias,
    /// which the database holds as a transparent one
    pub(super) kind: WireDeclKind,
    /// The class it is a method of
    pub(super) outer: Option<u32>,
    /// The signature its own ID holds, if it is its implementation
    pub(super) primary: Option<u32>,
    pub(super) sigs: Vec<WireRecord>,
    /// Where each signature of a function writes what diagnostics point at; empty
    /// for any other declaration
    pub(super) located: Vec<WireLocated>,
}

/// The database's record of a declaration signature
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireRecord {
    /// Where the signature is named
    #[serde(skip, default = "invalid")]
    span: Span,
    pub(super) kind: WireDeclKind,
    pub(super) result: Kind,
    pub(super) flags: u8,
    /// The other modules that may inherit from a class, unless all may
    pub(super) heirs: Vec<u32>,
    pub(super) ty: u32,
    pub(super) binders: Vec<(u32, BinderOrigin)>,
    pub(super) supertypes: Vec<(u32, bool)>,
    pub(super) members: Vec<WireMember>,
    pub(super) cases: Vec<WireCase>,
}

/// Where a function signature writes what diagnostics point at, and how its
/// parameters are named: what a typelib keeps of its surface, beside its record
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireLocated {
    /// Each of its written binders', in order
    pub(super) binders: Vec<WireLocatedBinder>,
    pub(super) params: Vec<WireParam>,
    /// Its `<` and `>` implicit parameters' annotations and its return's, each
    /// invalid if not written
    #[serde(skip, default = "invalid")]
    input: Span,
    #[serde(skip, default = "invalid")]
    output: Span,
    #[serde(skip, default = "invalid")]
    ret: Span,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireLocatedBinder {
    #[serde(skip, default = "invalid")]
    name: Span,
    /// Invalid if it has no bound
    #[serde(skip, default = "invalid")]
    bound: Span,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireParam {
    pub(super) kind: WireParamKind,
    pub(super) name: Option<u32>,
    /// Where it is named, if it is
    #[serde(skip, default = "invalid")]
    name_span: Span,
    /// Invalid if it has no annotation
    #[serde(skip, default = "invalid")]
    annot: Span,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum WireParamKind {
    Pos,
    Key {
        key: u32,
        #[serde(skip, default = "invalid")]
        span: Span,
    },
    /// Passed by a constant key, which isn't kept
    ConstKey,
    Rest(Rest),
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct DeclFlags: u8 {
        const FINAL = 1 << 0;
        const MIXABLE = 1 << 1;
        const DECORATED = 1 << 2;
        const ABSTRACT = 1 << 3;
        const UNSEALED = 1 << 4;
        const EXHAUSTIVE = 1 << 5;
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct MemberFlags: u8 {
        const SPECIAL = 1 << 0;
        const PRIVATE = 1 << 1;
        const PUBLIC = 1 << 2;
        const CLASS = 1 << 3;
        const STATIC = 1 << 4;
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireMember {
    pub(super) name: u32,
    /// Whether it is special, private and public, and its scope
    pub(super) flags: u8,
    pub(super) body: WireMemberBody,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum WireMemberBody {
    Field(u32),
    Method(u32),
    Property {
        getter: Option<u32>,
        setter: Option<u32>,
    },
    Decorated(u32),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireCase {
    pub(super) body: u32,
    pub(super) result: u32,
    pub(super) discriminants: Vec<u32>,
}

/// What a public decorated declaration settled to
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireSettled {
    pub(super) decl: u32,
    pub(super) form: Form,
    pub(super) ty: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum WireTarget {
    Decl(u32),
    Value {
        #[serde(skip, default = "invalid")]
        span: Span,
    },
    Error,
    Import {
        module: u32,
        item: u32,
    },
    Module(u32),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Export {
    pub(super) name: u32,
    #[serde(skip, default = "invalid")]
    span: Span,
    pub(super) target: WireTarget,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Value {
    #[serde(skip, default = "invalid")]
    span: Span,
    pub(super) ty: Option<u32>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Module {
    pub(super) name: u32,
    #[serde(skip, default = "invalid")]
    span: Span,
}

fn rest_from_kind(kind: RestKind) -> Rest {
    match kind {
        RestKind::Mixed => Rest::All,
        RestKind::Pos => Rest::Positional,
        RestKind::Key => Rest::Keyed,
    }
}

fn rest_to_kind(rest: Rest) -> RestKind {
    match rest {
        Rest::All => RestKind::Mixed,
        Rest::Positional => RestKind::Pos,
        Rest::Keyed => RestKind::Key,
    }
}

fn invalid() -> Span {
    INVALID_SPAN
}

fn index(id: usize) -> u32 {
    u32::try_from(id).expect("a typelib's IDs fit in a u32")
}

/// Encode a module's typelib, or `None` if its declarations name what a typelib
/// can't
pub(super) fn encode(source: &Source<'_, '_>) -> Option<Content<String>> {
    let shard = source.tables.shard(source.unit);
    let (locals, written) = collect_locals(source.tables, source.unit, source.kept);
    let mut strings = Strings::default();
    let module = strings.text(
        shard
            .info
            .module
            .expect("only a module's typelib is written"),
    );
    let path = strings.text(&shard.info.path.to_string_lossy());
    let mut encode = types::Encode::new(source.db, source.names, &locals, &mut strings);

    let mut decls = Vec::with_capacity(written.len());
    for id in written {
        decls.push(encode_decl(source, &locals, &mut encode, id)?);
    }
    let settled = encode_settled(source, &locals, &mut encode);
    let values = encode_values(shard, source.tables, &mut encode);
    let exports = encode_exports(shard, source.tables, source.unit, &locals, &mut encode)?;

    let types = encode.finish();
    let modules = collect_modules(
        shard,
        source.tables,
        source.unit,
        module,
        &types,
        &mut strings,
    );
    let nominations = source.nominations.map(|nominations| {
        nominations.map(|nominee| nominee.map(|(m, i)| (strings.text(m), strings.text(i))))
    });
    let mut content = Content {
        module,
        path,
        strings: strings.finish(),
        spans: Vec::new(),
        types,
        decls,
        settled,
        exports,
        values,
        modules,
        nominations,
    };
    write_spans(&mut content);
    Some(content)
}

/// Collect the local declarations a typelib keeps, assigning each a dense index.
/// A quantified type's binders are in the type, so a quantifier is written only
/// as part of it.
fn collect_locals(
    tables: &Tables<'_>,
    unit: UnitId,
    kept: &bitvec::slice::BitSlice,
) -> (FxHashMap<DeclId, u32>, Vec<DeclId>) {
    let base = tables.base(unit).decls;
    let mut locals = FxHashMap::default();
    let mut written = Vec::new();
    for (offset, decl) in tables.shard(unit).decls.iter().enumerate() {
        if kept[offset] && !matches!(decl.kind, DeclKind::Quantifier | DeclKind::Closure) {
            let id = DeclId::from_index(base + offset);
            locals.insert(id, index(written.len()));
            written.push(id);
        }
    }
    (locals, written)
}

fn encode_decl(
    source: &Source<'_, '_>,
    locals: &FxHashMap<DeclId, u32>,
    encode: &mut types::Encode<'_>,
    id: DeclId,
) -> Option<Decl> {
    let decl = source.tables.decl(id);
    let name = decl.name.expect("a written declaration is named");
    let located = encode_located(source.tables, source.unit, decl, encode);
    let mut sigs = Vec::with_capacity(decl.sig_count());
    for sig in 0..decl.sig_count() {
        sigs.push(encode_record(source, locals, encode, id, sig)?);
    }
    Some(Decl {
        name: encode.text(source.tables.name(source.unit, name)),
        span: name.span,
        kind: decl_kind(decl.kind)?,
        outer: match decl.outer {
            Some((outer, _)) => Some(*locals.get(&outer)?),
            None => None,
        },
        primary: decl.primary_sig().map(index),
        sigs,
        located,
    })
}

fn encode_located(
    tables: &Tables<'_>,
    unit: UnitId,
    decl: &elab::Decl,
    encode: &mut types::Encode<'_>,
) -> Vec<WireLocated> {
    if !matches!(
        decl.surface(),
        Some(DeclNode::Defs(_) | DeclNode::Methods(_))
    ) {
        return Vec::new();
    }
    let span = |span: Option<Span>| span.unwrap_or(INVALID_SPAN);
    (decl.header.sigs.iter())
        .map(|sig| {
            let binders = (sig.located.binders.iter())
                .map(|binder| WireLocatedBinder {
                    name: binder.name,
                    bound: span(binder.bound),
                })
                .collect();
            let params = (sig.located.params.iter())
                .map(|param| WireParam {
                    kind: match &param.kind {
                        ParamKind::Pos => WireParamKind::Pos,
                        ParamKind::Key { key } => WireParamKind::Key {
                            key: encode.text(tables.name(unit, *key)),
                            span: key.span,
                        },
                        ParamKind::ConstKey { .. } => WireParamKind::ConstKey,
                        ParamKind::Rest { kind, .. } => WireParamKind::Rest(rest_from_kind(*kind)),
                    },
                    name: param.name.map(|name| encode.text(tables.name(unit, name))),
                    name_span: param.name.map_or(INVALID_SPAN, |name| name.span),
                    annot: span(param.annot),
                })
                .collect();
            WireLocated {
                binders,
                params,
                input: span(sig.located.input),
                output: span(sig.located.output),
                ret: span(sig.located.ret),
            }
        })
        .collect()
}

fn encode_record(
    source: &Source<'_, '_>,
    locals: &FxHashMap<DeclId, u32>,
    encode: &mut types::Encode<'_>,
    id: DeclId,
    sig: usize,
) -> Option<WireRecord> {
    let db = source.db;
    let declaration = db.declaration(source.tables.sig_decl((id, sig)).unwrap_or(id));
    let decl_source = &declaration.source;
    let mut flags = DeclFlags::empty();
    flags.set(DeclFlags::FINAL, decl_source.is_final);
    flags.set(DeclFlags::MIXABLE, decl_source.is_mixable);
    flags.set(DeclFlags::DECORATED, decl_source.decorated);
    flags.set(DeclFlags::ABSTRACT, decl_source.is_abstract);
    flags.set(DeclFlags::UNSEALED, decl_source.heirs == Heirs::All);
    flags.set(DeclFlags::EXHAUSTIVE, db.subclasses(id).is_some());
    let heirs = match &decl_source.heirs {
        Heirs::All => Vec::new(),
        Heirs::Modules(modules) => modules.iter().map(|module| encode.text(module)).collect(),
    };
    let binders = (declaration.binders.iter())
        .map(|binder| (encode.text(db.symbol(binder.name)), binder.origin))
        .collect();
    let supertypes = (declaration.supertypes.iter())
        .map(|supertype| Some((encode.ty(supertype.ty)?, supertype.runtime)))
        .collect::<Option<_>>()?;
    let members = encode_members(db, declaration, locals, encode)?;
    let cases = (declaration.cases.iter())
        .map(|case| {
            Some(WireCase {
                body: encode.ty(case.body)?,
                result: encode.ty(case.result)?,
                discriminants: (case.discriminants.iter())
                    .map(|&ty| encode.ty(ty))
                    .collect::<Option<_>>()?,
            })
        })
        .collect::<Option<_>>()?;
    Some(WireRecord {
        span: decl_source.span.span,
        kind: decl_kind(decl_source.kind)?,
        result: decl_source.result_kind,
        flags: flags.bits(),
        heirs,
        ty: encode.ty(declaration.ty)?,
        binders,
        supertypes,
        members,
        cases,
    })
}

/// Encode the class members an importer sees. A method is kept with its
/// declaration, which the interface keeps where an importer can name it, as a
/// special method.
fn encode_members(
    db: &crate::typeck::types::Database,
    declaration: &Declaration,
    locals: &FxHashMap<DeclId, u32>,
    encode: &mut types::Encode<'_>,
) -> Option<Vec<WireMember>> {
    let mut kept_members = Vec::new();
    for (key, member) in declaration.members.iter() {
        let kept = match member {
            Member::Field { public, .. } => *public && !key.private,
            _ => member.decls().all(|decl| locals.contains_key(&decl)),
        };
        if !kept {
            continue;
        }
        let mut flags = MemberFlags::empty();
        flags.set(MemberFlags::SPECIAL, key.special);
        flags.set(MemberFlags::PRIVATE, key.private);
        flags.set(MemberFlags::PUBLIC, member.public());
        match member.scope() {
            Scope::Instance => {}
            Scope::Class => flags.insert(MemberFlags::CLASS),
            Scope::Static => flags.insert(MemberFlags::STATIC),
        }
        let local = |decl: DeclId| locals[&decl];
        let body = match *member {
            Member::Field { ty, .. } => WireMemberBody::Field(encode.ty(ty)?),
            Member::Method { decl, .. } => WireMemberBody::Method(local(decl)),
            Member::Property { getter, setter, .. } => WireMemberBody::Property {
                getter: getter.map(local),
                setter: setter.map(local),
            },
            Member::Decorated { decl, .. } => WireMemberBody::Decorated(local(decl)),
        };
        kept_members.push(WireMember {
            name: encode.text(db.symbol(key.name)),
            flags: flags.bits(),
            body,
        });
    }
    Some(kept_members)
}

/// What a public decorated declaration settled to is written if a typelib can
/// write it, and is otherwise unknown
fn encode_settled(
    source: &Source<'_, '_>,
    locals: &FxHashMap<DeclId, u32>,
    encode: &mut types::Encode<'_>,
) -> Vec<WireSettled> {
    let mut settled_decls: Vec<_> = (source.public.iter())
        .filter_map(|decl| Some((*locals.get(decl)?, *decl)))
        .collect();
    settled_decls.sort_unstable_dyn();
    settled_decls
        .into_iter()
        .filter_map(|(local, decl)| {
            let (form, ty) = Form::of(*source.members.get(&decl)?);
            Some(WireSettled {
                decl: local,
                form,
                ty: encode.ty(ty)?,
            })
        })
        .collect()
}

/// An exported variable whose annotation a typelib can't write is unknown
fn encode_values(
    shard: &Shard<'_>,
    tables: &Tables<'_>,
    encode: &mut types::Encode<'_>,
) -> Vec<Value> {
    (shard.values.iter())
        .map(|value| Value {
            span: value.span,
            ty: (value.annot)
                .and_then(|site| tables.site(site).interned.get())
                .and_then(|ty| encode.ty(ty)),
        })
        .collect()
}

fn encode_exports(
    shard: &Shard<'_>,
    tables: &Tables<'_>,
    unit: UnitId,
    locals: &FxHashMap<DeclId, u32>,
    encode: &mut types::Encode<'_>,
) -> Option<Vec<Export>> {
    (shard.exports.iter())
        .map(|export| {
            let target = match export.target {
                Target::Local(Referent::Decl(decl)) => WireTarget::Decl(*locals.get(&decl)?),
                Target::Local(Referent::Value(value)) => WireTarget::Value { span: value.span },
                Target::Local(Referent::Error) => WireTarget::Error,
                Target::Local(Referent::Binder(_) | Referent::Module(_)) => return None,
                Target::Import { module, item } => WireTarget::Import {
                    module: index(module.index()),
                    item: encode.text(tables.str(unit, item)),
                },
                Target::Module(module) => WireTarget::Module(index(module.index())),
            };
            Some(Export {
                name: encode.text(tables.str(unit, export.name)),
                span: export.span,
                target,
            })
        })
        .collect()
}

/// Collect the modules imported by the unit, plus any module a type names
/// through specialization or a default even when not directly imported
fn collect_modules(
    shard: &Shard<'_>,
    tables: &Tables<'_>,
    unit: UnitId,
    module: u32,
    types: &[Ty],
    strings: &mut Strings,
) -> Vec<Module> {
    let mut modules: Vec<Module> = (shard.modules.iter())
        .map(|module| Module {
            name: strings.text(tables.str(unit, module.name)),
            span: module.span,
        })
        .collect();
    for ty in types {
        let mut named = |decl: &DeclRef| {
            if let DeclRef::Named(named) = decl
                && named.module != module
                && !modules.iter().any(|found| found.name == named.module)
            {
                modules.push(Module {
                    name: named.module,
                    span: INVALID_SPAN,
                });
            }
        };
        match ty {
            Ty::Decl(decl) | Ty::Meta(decl) | Ty::Impl(decl) => named(decl),
            Ty::Overloaded {
                function: Some(function),
                ..
            } => named(function),
            _ => {}
        }
    }
    modules
}

/// Write the spans `content` holds to its stream
pub(super) fn write_spans<S: AsRef<str>>(content: &mut Content<S>) {
    let mut writer = spans::Writer::default();
    visit_spans(content, |span, name| {
        writer.push(*span, name);
        Ok::<_, Infallible>(())
    })
    .unwrap_or_else(|never| match never {});
    content.spans = writer.finish();
}

/// Read the spans `content` holds from its stream, which is left empty
pub(super) fn read_spans<S: AsRef<str>>(content: &mut Content<S>) -> Result<(), &'static str> {
    let words = mem::take(&mut content.spans);
    let mut reader = spans::Reader::new(&words);
    visit_spans(content, |span, name| {
        *span = reader.next(name)?;
        Ok(())
    })?;
    reader.finish()
}

/// Visit every span `content` holds, with the text of the name each locates, if
/// it locates one: those of the declarations and their signatures, of the
/// exports and the values they refer to, of the exported variables, and of the
/// modules. Its order is the span stream's.
fn visit_spans<S: AsRef<str>, E>(
    content: &mut Content<S>,
    mut visit: impl FnMut(&mut Span, Option<&str>) -> Result<(), E>,
) -> Result<(), E> {
    let Content {
        strings,
        decls,
        exports,
        values,
        modules,
        ..
    } = content;
    let mut span = |span: &mut Span, text: Option<u32>| {
        let name = text.and_then(|text| strings.get(text as usize));
        visit(span, name.map(AsRef::as_ref))
    };
    for decl in decls {
        span(&mut decl.span, Some(decl.name))?;
        for record in &mut decl.sigs {
            span(&mut record.span, Some(decl.name))?;
        }
        for (sig, located) in decl.located.iter_mut().enumerate() {
            // The names of the signature's written binders
            let names: Vec<u32> = (decl.sigs.get(sig).iter())
                .flat_map(|record| &record.binders)
                .filter(|(_, origin)| *origin == BinderOrigin::Written)
                .map(|&(name, _)| name)
                .collect();
            for (slot, binder) in located.binders.iter_mut().enumerate() {
                span(&mut binder.name, names.get(slot).copied())?;
                span(&mut binder.bound, None)?;
            }
            for param in &mut located.params {
                if let WireParamKind::Key { key, span: at } = &mut param.kind {
                    span(at, Some(*key))?;
                }
                if let Some(name) = param.name {
                    span(&mut param.name_span, Some(name))?;
                }
                span(&mut param.annot, None)?;
            }
            for at in [&mut located.input, &mut located.output, &mut located.ret] {
                span(at, None)?;
            }
        }
    }
    for export in exports {
        span(&mut export.span, Some(export.name))?;
        if let WireTarget::Value { span: value } = &mut export.target {
            span(value, None)?;
        }
    }
    for value in values {
        span(&mut value.span, None)?;
    }
    for module in modules {
        span(&mut module.span, Some(module.name))?;
    }
    Ok(())
}

/// Shared immutable validation context used while decoding a typelib's sections
struct Decoder<'s, S> {
    strings: &'s [S],
    table: &'s types::Table,
    decls: &'s [Decl],
}

impl<S: AsRef<str>> Decoder<'_, S> {
    fn str_id(&self, id: u32) -> Result<StrId, &'static str> {
        if (id as usize) < self.strings.len() {
            Ok(StrId::from_index(id as usize))
        } else {
            Err("a string is out of range")
        }
    }

    fn str_text(&self, id: u32) -> Result<&str, &'static str> {
        self.strings
            .get(id as usize)
            .map(AsRef::as_ref)
            .ok_or("a string is out of range")
    }

    fn has_type(&self, node: u32) -> Result<(), &'static str> {
        if self.table.has(node) {
            Ok(())
        } else {
            Err("a type is out of range")
        }
    }

    fn closed(&self, node: u32, group: &[Kind]) -> Result<(), &'static str> {
        if self.table.closed_under(node, group) {
            Ok(())
        } else {
            Err("a type refers to a binder it isn't under")
        }
    }

    fn expect_type(
        &self,
        node: u32,
        kind: Kind,
        group: &[Kind],
        kind_err: &'static str,
    ) -> Result<(), &'static str> {
        self.has_type(node)?;
        if self.table.kind(node) != kind {
            return Err(kind_err);
        }
        self.closed(node, group)
    }

    fn group(&self, node: u32) -> Vec<Kind> {
        (self.table.binders(node).iter())
            .map(|binder| binder.kind)
            .collect()
    }
}

fn primary(decl: &Decl) -> Result<usize, &'static str> {
    match decl.primary {
        Some(primary) if primary as usize >= decl.sigs.len() => Err("a signature is out of range"),
        primary => Ok(primary.unwrap_or(0) as usize),
    }
}

/// Context for decoding a single signature record of a declaration
struct SigContext<'a> {
    id: DeclId,
    decl_index: usize,
    decl_kind: DeclKind,
    class: Option<u32>,
    lifted: &'a [Kind],
    sig: usize,
}

/// Decode content into what a typelib holds, checking that the database can hold
/// what it declares
pub(super) fn decode<'a, S>(mut content: Content<S>) -> Result<Library<'a>, &'static str>
where
    S: AsRef<str> + Into<Cow<'a, str>>,
{
    read_spans(&mut content)?;
    let Content {
        module,
        path,
        strings,
        spans: _,
        types,
        decls,
        settled,
        exports,
        values,
        modules,
        nominations,
    } = content;

    // What a type naming one of the typelib's own declarations names: its own ID's
    // record
    let locals = (decls.iter())
        .map(|decl| {
            let own = decl
                .sigs
                .get(primary(decl)?)
                .ok_or("a declaration has no signature")?;
            Ok((own.kind, own.result))
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    let table = types::Table::read(types, &strings, &locals)?;
    let decoder = Decoder {
        strings: &strings,
        table: &table,
        decls: &decls,
    };
    let (module, path) = (decoder.str_id(module)?, decoder.str_id(path)?);

    let mut facts = Facts::default();
    let mut shard_decls = Vec::with_capacity(decls.len());
    let mut records = Vec::with_capacity(decls.len());
    // The binder group of each declaration's own record
    let mut groups: Vec<Vec<Kind>> = Vec::with_capacity(decls.len());
    for (decl_index, decl) in decls.iter().enumerate() {
        let decoded = decode_decl(&decoder, decl_index, decl, &groups, &mut facts)?;
        shard_decls.push(decoded.decl);
        records.push(decoded.records);
        groups.push(decoded.group);
    }

    let settled = decode_settled(&decoder, settled, &records, &groups)?;
    let (shard_values, value_types) = decode_values(&decoder, values)?;
    let shard_modules = decode_modules(&decoder, &modules)?;
    let shard_exports = decode_exports(&decoder, exports, shard_modules.len())?;
    let nominations = decode_nominations(&decoder, nominations)?;

    let declared = Declared {
        table,
        decls: records,
        values: value_types,
        settled,
    };
    Ok(Library {
        module,
        path,
        strings: strings.into_iter().map(Into::into).collect(),
        decls: shard_decls,
        modules: shard_modules,
        exports: shard_exports,
        values: shard_values,
        nominations,
        facts,
        declared,
    })
}

struct DecodedDecl {
    decl: LibraryDecl,
    records: Box<[Record]>,
    group: Vec<Kind>,
}

struct DecodedBinders {
    binders: Box<[(StrId, BinderOrigin, bool)]>,
    written: Box<[WrittenBinder]>,
}

fn decode_decl<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    decl_index: usize,
    decl: &Decl,
    groups: &[Vec<Kind>],
    facts: &mut Facts,
) -> Result<DecodedDecl, &'static str> {
    let id = DeclId::from_index(decl_index);
    let kind = DeclKind::from(decl.kind);
    if decl.sigs.len() > 1 && kind != DeclKind::Function {
        return Err("a declaration that isn't a function has signatures");
    }
    // A method is of a class declared before it, at the top level
    let class = match decl.outer {
        None => None,
        Some(outer) => {
            let class = (decoder.decls.get(outer as usize))
                .filter(|_| (outer as usize) < decl_index)
                .ok_or("a declaration's class is out of range")?;
            if kind != DeclKind::Function
                || !matches!(class.kind, WireDeclKind::Class | WireDeclKind::Protocol)
                || class.outer.is_some()
            {
                return Err("a declaration is nested where it can't be");
            }
            Some(outer)
        }
    };
    // Only a function locates its signatures, all of them
    if !decl.located.is_empty()
        && (kind != DeclKind::Function || decl.located.len() != decl.sigs.len())
    {
        return Err("a declaration's signatures aren't located");
    }
    let lifted = class.map_or(&[][..], |class| &groups[class as usize]);
    let mut decl_records = Vec::with_capacity(decl.sigs.len());
    let mut sig_headers = Vec::with_capacity(decl.sigs.len());
    for (sig, record) in decl.sigs.iter().enumerate() {
        let ctx = SigContext {
            id,
            decl_index,
            decl_kind: kind,
            class,
            lifted,
            sig,
        };
        let (decoded, header) = decode_record(decoder, &ctx, record, decl.located.get(sig), facts)?;
        decl_records.push(decoded);
        sig_headers.push(header);
    }
    let own = &decl_records[primary(decl)?];
    if matches!(kind, DeclKind::Alias | DeclKind::OpaqueAlias) {
        facts.alias_kinds.insert(
            id,
            KindOf {
                kind: own.result,
                flexible: false,
            },
        );
    }
    let own_group = if own.binders.is_empty() {
        Vec::new()
    } else {
        decoder.group(own.ty)
    };
    let library_decl = LibraryDecl {
        kind,
        name: Name {
            span: decl.span,
            text: decoder.str_id(decl.name)?,
        },
        class: class.map(|class| DeclId::from_index(class as usize)),
        header: Header {
            sigs: sig_headers,
            primary: decl.primary.map(|primary| primary as usize),
        },
    };
    Ok(DecodedDecl {
        decl: library_decl,
        records: decl_records.into_boxed_slice(),
        group: own_group,
    })
}

fn decode_record<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    ctx: &SigContext<'_>,
    record: &WireRecord,
    located: Option<&WireLocated>,
    facts: &mut Facts,
) -> Result<(Record, SigHeader), &'static str> {
    let db_kind = DeclKind::from(record.kind);
    // A pipe placeholder, an opaque alias, stands for its nominee
    if db_kind != ctx.decl_kind
        && (ctx.decl_kind, db_kind) != (DeclKind::OpaqueAlias, DeclKind::Alias)
    {
        return Err("a signature is of another kind than its declaration");
    }
    let result = record.result;
    decoder.expect_type(
        record.ty,
        result,
        &[],
        "a declaration's type is of another kind",
    )?;
    let quantified = decoder.table.binders(record.ty);
    let DecodedBinders { binders, written } =
        decode_binders(decoder, ctx, db_kind, record, quantified, facts)?;
    let own_group = if record.binders.is_empty() {
        Vec::new()
    } else {
        decoder.group(record.ty)
    };
    let flags = DeclFlags::from_bits(record.flags).ok_or("a declaration has unknown flags")?;
    if !record.supertypes.is_empty() && !db_kind.nominal() {
        return Err("a declaration that isn't nominal has supertypes");
    }
    let supertypes = (record.supertypes.iter())
        .map(|&(ty, runtime)| {
            decoder.expect_type(ty, Kind::Type, &own_group, "a supertype isn't a type")?;
            Ok(Supertype { ty, runtime })
        })
        .collect::<Result<_, &'static str>>()?;
    let members = decode_members(
        decoder,
        ctx.decl_index,
        db_kind,
        &own_group,
        &record.members,
    )?;
    let cases = decode_cases(decoder, db_kind, result, &record.cases)?;
    let located = decode_located(decoder, located, written.len())?;
    let header = SigHeader {
        binders: written,
        located,
    };
    let decoded = Record {
        kind: db_kind,
        result,
        is_abstract: flags.contains(DeclFlags::ABSTRACT),
        is_exhaustive: flags.contains(DeclFlags::EXHAUSTIVE),
        is_final: flags.contains(DeclFlags::FINAL),
        is_mixable: flags.contains(DeclFlags::MIXABLE),
        heirs: match flags.contains(DeclFlags::UNSEALED) {
            true => Heirs::All,
            false => Heirs::Modules(
                (record.heirs.iter())
                    .map(|&module| decoder.str_text(module).map(Into::into))
                    .collect::<Result<_, &'static str>>()?,
            ),
        },
        decorated: flags.contains(DeclFlags::DECORATED),
        span: record.span,
        ty: record.ty,
        binders,
        supertypes,
        members,
        cases,
    };
    Ok((decoded, header))
}

fn decode_binders<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    ctx: &SigContext<'_>,
    db_kind: DeclKind,
    record: &WireRecord,
    quantified: &[WireBinder],
    facts: &mut Facts,
) -> Result<DecodedBinders, &'static str> {
    // An alias without binders may be of a quantified type
    if record.binders.len() != quantified.len()
        && !(record.binders.is_empty() && db_kind == DeclKind::Alias)
    {
        return Err("a declaration's binders aren't its type's");
    }
    // Its group is the binders it's lifted over, its written binders, then
    // its implicit binders
    let count = |origins: &mut std::iter::Peekable<_>, of| {
        let mut count = 0;
        while origins.next_if(|&origin| origin == of).is_some() {
            count += 1;
        }
        count
    };
    let mut origins = record.binders.iter().map(|&(_, origin)| origin).peekable();
    let lifts = count(&mut origins, BinderOrigin::Lifted);
    let writes = count(&mut origins, BinderOrigin::Written);
    let implicit = count(&mut origins, BinderOrigin::Implicit);
    if origins.next().is_some() {
        return Err("a declaration's binders are out of order");
    }
    if !record.binders.is_empty() {
        // A method is lifted over all of its class's binders, of their kinds
        let lifted_kinds = (quantified[..lifts].iter()).map(|binder| binder.kind);
        if lifts != ctx.lifted.len() || !lifted_kinds.eq(ctx.lifted.iter().copied()) {
            return Err("a method isn't lifted over its class's binders");
        }
        let implicit_binding =
            |binder: &WireBinder| matches!(binder.binding, WireBinding::Implicit);
        if quantified[lifts..lifts + writes]
            .iter()
            .any(implicit_binding)
            || !quantified[lifts + writes..].iter().all(implicit_binding)
        {
            return Err("a declaration's implicit binders aren't");
        }
    } else if !ctx.lifted.is_empty() {
        return Err("a method isn't lifted over its class's binders");
    }

    // What other units' declarations see of the signature's binders
    let mut written = Vec::with_capacity(writes);
    let mut binders = Vec::with_capacity(record.binders.len());
    for (slot, (&(name, origin), binder)) in record.binders.iter().zip(quantified).enumerate() {
        let name = decoder.str_id(name)?;
        let binder_kind = match binder.binding {
            WireBinding::Pos | WireBinding::Implicit => BinderKind::Pos,
            WireBinding::Key(_) => BinderKind::Key,
            WireBinding::Rest(rest) => BinderKind::Rest(rest_to_kind(rest)),
        };
        let origin = match origin {
            BinderOrigin::Lifted => {
                // What a method captures of its class's binder
                if ctx.sig == 0
                    && let Some(class) = ctx.class
                {
                    let captured = BinderRef {
                        decl: DeclId::from_index(class as usize),
                        sig: 0,
                        slot,
                    };
                    facts.captured.insert((ctx.id, captured), binder.variance);
                }
                BinderOrigin::Lifted
            }
            BinderOrigin::Written | BinderOrigin::Implicit => {
                // Written binders, then implicit ones, by slot after those lifted
                let binder_ref = BinderRef {
                    decl: ctx.id,
                    sig: ctx.sig,
                    slot: slot - lifts,
                };
                facts.binder_kinds.insert(
                    binder_ref,
                    KindOf {
                        kind: binder.kind,
                        flexible: false,
                    },
                );
                facts.variance.insert(binder_ref, binder.variance);
                if binder.carried != Carried::None {
                    facts.carried.insert(binder_ref, binder.carried);
                }
                if origin == BinderOrigin::Written {
                    written.push(WrittenBinder {
                        kind: binder_kind,
                        name,
                        bound: binder.bound.is_some(),
                        default: binder.default.is_some(),
                    });
                }
                origin
            }
        };
        binders.push((name, origin, binder.default.is_some()));
    }
    let lifted_refs: Vec<_> = (0..lifts)
        .map(|slot| BinderRef {
            decl: DeclId::from_index(ctx.class.map_or(0, |class| class as usize)),
            sig: 0,
            slot,
        })
        .collect();
    let own_refs = (0..writes + implicit).map(|slot| BinderRef {
        decl: ctx.id,
        sig: ctx.sig,
        slot,
    });
    facts.groups.insert(
        (ctx.id, ctx.sig),
        lifted_refs.iter().copied().chain(own_refs).collect(),
    );
    if ctx.sig == 0 {
        facts.lifted.insert(ctx.id, lifted_refs);
    }
    Ok(DecodedBinders {
        binders: binders.into(),
        written: written.into_boxed_slice(),
    })
}

fn decode_members<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    class_index: usize,
    db_kind: DeclKind,
    own_group: &[Kind],
    raw_members: &[WireMember],
) -> Result<Box<[MemberEntry]>, &'static str> {
    if !raw_members.is_empty() && !matches!(db_kind, DeclKind::Class | DeclKind::Protocol) {
        return Err("a declaration that isn't a class has members");
    }
    let method = |member: u32| {
        let found = decoder.decls.get(member as usize);
        if found.is_some_and(|found| {
            found.kind == WireDeclKind::Function && found.outer == Some(index(class_index))
        }) {
            Ok(member)
        } else {
            Err("a member isn't a method of its class")
        }
    };
    let mut members = Vec::with_capacity(raw_members.len());
    for member in raw_members {
        let flags = MemberFlags::from_bits(member.flags).ok_or("a member has unknown flags")?;
        let scope = match (
            flags.contains(MemberFlags::CLASS),
            flags.contains(MemberFlags::STATIC),
        ) {
            (false, false) => Scope::Instance,
            (true, false) => Scope::Class,
            (false, true) => Scope::Static,
            (true, true) => return Err("a member has unknown flags"),
        };
        let public = flags.contains(MemberFlags::PUBLIC);
        let body = match member.body {
            WireMemberBody::Field(ty) => {
                decoder.expect_type(ty, Kind::Type, own_group, "a field isn't of a type")?;
                Member::Field { ty, scope, public }
            }
            WireMemberBody::Method(decl) => Member::Method {
                decl: method(decl)?,
                scope,
                public,
            },
            WireMemberBody::Property { getter, setter } => Member::Property {
                getter: getter.map(method).transpose()?,
                setter: setter.map(method).transpose()?,
                scope,
                public,
            },
            WireMemberBody::Decorated(decl) => Member::Decorated {
                decl: method(decl)?,
                scope,
                public,
            },
        };
        let key = MemberKey {
            name: decoder.str_id(member.name)?,
            special: flags.contains(MemberFlags::SPECIAL),
            private: flags.contains(MemberFlags::PRIVATE),
        };
        members.push((key, body));
    }
    Ok(members.into())
}

fn decode_cases<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    db_kind: DeclKind,
    result: Kind,
    raw_cases: &[WireCase],
) -> Result<Box<[Case<u32>]>, &'static str> {
    if !raw_cases.is_empty() && (db_kind != DeclKind::OpaqueAlias || result != Kind::Schema) {
        return Err("a declaration that isn't a family has cases");
    }
    let mut cases = Vec::with_capacity(raw_cases.len());
    for case in raw_cases {
        decoder.expect_type(case.body, Kind::Schema, &[], "a case is of another kind")?;
        decoder.expect_type(case.result, result, &[], "a case is of another kind")?;
        // A case's discriminants are under its binders, as its body's items
        let case_group = decoder.group(case.body);
        for &discriminant in &case.discriminants {
            decoder.expect_type(
                discriminant,
                Kind::Type,
                &case_group,
                "a discriminant isn't a type",
            )?;
        }
        cases.push(Case {
            body: case.body,
            result: case.result,
            discriminants: case.discriminants.clone().into(),
        });
    }
    Ok(cases.into())
}

fn decode_located<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    located: Option<&WireLocated>,
    written_count: usize,
) -> Result<Located, &'static str> {
    let Some(located) = located else {
        return Ok(Located::default());
    };
    if located.binders.len() != written_count {
        return Err("a signature's binders aren't located");
    }
    let some = |span: Span| (span != INVALID_SPAN).then_some(span);
    let params = (located.params.iter())
        .map(|param| {
            let kind = match param.kind {
                WireParamKind::Pos => ParamKind::Pos,
                WireParamKind::Key { key, span } => ParamKind::Key {
                    key: Name {
                        span,
                        text: decoder.str_id(key)?,
                    },
                },
                WireParamKind::ConstKey => ParamKind::ConstKey { key: None },
                WireParamKind::Rest(rest) => ParamKind::Rest {
                    kind: rest_to_kind(rest),
                    pattern: false,
                },
            };
            let name = match param.name {
                Some(name) => Some(Name {
                    span: param.name_span,
                    text: decoder.str_id(name)?,
                }),
                None => None,
            };
            Ok(LocatedParam {
                kind,
                name,
                annot: some(param.annot),
            })
        })
        .collect::<Result<_, &'static str>>()?;
    Ok(Located {
        binders: (located.binders.iter())
            .map(|binder| LocatedBinder {
                name: binder.name,
                bound: some(binder.bound),
            })
            .collect(),
        params,
        input: some(located.input),
        output: some(located.output),
        ret: some(located.ret),
    })
}

fn decode_settled<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    settled: Vec<WireSettled>,
    records: &[Box<[Record]>],
    groups: &[Vec<Kind>],
) -> Result<Vec<(u32, Form, u32)>, &'static str> {
    settled
        .into_iter()
        .map(|entry| {
            let decl = (decoder.decls.get(entry.decl as usize))
                .ok_or("a settled declaration is out of range")?;
            let own = &records[entry.decl as usize][primary(decl)?];
            let kind = DeclKind::from(decl.kind);
            // A def settles to a method only if it is overloaded, as population
            // declares its overloads, so that they take what it settles to as their
            // implementation
            let fits = match (entry.form, decl.outer) {
                (Form::Declared, None) => matches!(kind, DeclKind::Function | DeclKind::Class),
                (Form::Value, _) => kind == DeclKind::Function,
                (Form::Method, Some(_)) => true,
                (Form::Method, None) => kind == DeclKind::Function && decl.sigs.len() > 1,
                (Form::Declared, Some(_)) => false,
            };
            if !fits || !own.decorated {
                return Err("a declaration settled to what it can't");
            }
            // A method's settled type is interpreted where its class's binders are
            let class = decl.outer.filter(|_| entry.form != Form::Declared);
            let group = class.map_or(&[][..], |class| &groups[class as usize]);
            decoder.expect_type(entry.ty, Kind::Type, group, "a settled type is not a type")?;
            Ok((entry.decl, entry.form, entry.ty))
        })
        .collect()
}

fn decode_values<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    values: Vec<Value>,
) -> Result<(Vec<Span>, Vec<Option<u32>>), &'static str> {
    let mut shard_values: Vec<Span> = Vec::with_capacity(values.len());
    let mut value_types = Vec::with_capacity(values.len());
    for value in values {
        if shard_values.last().is_some_and(|&last| last >= value.span) {
            return Err("the exported variables are out of order");
        }
        if let Some(ty) = value.ty {
            decoder.expect_type(ty, Kind::Type, &[], "a variable's type is not a type")?;
        }
        shard_values.push(value.span);
        value_types.push(value.ty);
    }
    Ok((shard_values, value_types))
}

fn decode_modules<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    modules: &[Module],
) -> Result<Vec<elab::Module>, &'static str> {
    modules
        .iter()
        .map(|module| {
            Ok(elab::Module {
                name: decoder.str_id(module.name)?,
                span: module.span,
            })
        })
        .collect()
}

fn decode_exports<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    exports: Vec<Export>,
    module_count: usize,
) -> Result<Vec<elab::Export>, &'static str> {
    let module_id = |module: u32| {
        if (module as usize) < module_count {
            Ok(ModuleId::from_index(module as usize))
        } else {
            Err("a module is out of range")
        }
    };
    let mut shard_exports = exports
        .into_iter()
        .map(|export| {
            let target = match export.target {
                // Only what a module declares at its top level is exported
                WireTarget::Decl(decl) => match decoder.decls.get(decl as usize) {
                    Some(found) if found.outer.is_none() => {
                        Target::Local(Referent::Decl(DeclId::from_index(decl as usize)))
                    }
                    _ => return Err("an export is out of range"),
                },
                WireTarget::Value { span } => {
                    Target::Local(Referent::Value(crate::typeck::types::UnitSpan {
                        unit: local(),
                        span,
                    }))
                }
                WireTarget::Error => Target::Local(Referent::Error),
                WireTarget::Import { module, item } => Target::Import {
                    module: module_id(module)?,
                    item: decoder.str_id(item)?,
                },
                WireTarget::Module(module) => Target::Module(module_id(module)?),
            };
            Ok(elab::Export {
                name: decoder.str_id(export.name)?,
                span: export.span,
                target,
            })
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    // By name, to be found by name
    let name = |export: &elab::Export| decoder.strings[export.name.index()].as_ref();
    shard_exports.sort_by_dyn(&mut |a, b| name(a).cmp(name(b)));
    if (shard_exports.windows(2)).any(|pair| name(&pair[0]) == name(&pair[1])) {
        return Err("an export is repeated");
    }
    Ok(shard_exports)
}

fn decode_nominations<S: AsRef<str>>(
    decoder: &Decoder<'_, S>,
    nominations: Option<Nominations<u32>>,
) -> Result<Option<Nominations<StrId>>, &'static str> {
    let Some(nominations) = nominations else {
        return Ok(None);
    };
    let mut found = [None; 4];
    for (slot, nominee) in found.iter_mut().zip(nominations) {
        *slot = match nominee {
            Some((module, item)) => Some((decoder.str_id(module)?, decoder.str_id(item)?)),
            None => None,
        };
    }
    Ok(Some(found))
}
