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
    CaseRecord, Declared, Library, LibraryDecl, MemberRecord, Record, Source, spans,
    types::{
        self, DeclRef, Form, Ty, WireBinding, WireDeclKind, WireKind, WireRest, WireVariance,
        decl_kind, kind, undecl_kind, unkind,
    },
};
use crate::{
    RestKind,
    diag::{INVALID_SPAN, Span},
    typeck::{
        elab::{
            self, BinderRef, DeclNode, Facts, Header, KindOf, Located, LocatedBinder, LocatedParam,
            Nominations, Referent, SigHeader, Target, WrittenBinder, local,
            surface::{BinderKind, ModuleId, Name, ParamKind, StrId},
        },
        r#type::{BinderOrigin, DeclId, DeclKind, Heirs, Kind, Member, Scope, Variance},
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
    pub(super) result: WireKind,
    pub(super) flags: u8,
    /// The other modules that may inherit from a class, unless all may
    pub(super) heirs: Vec<u32>,
    pub(super) ty: u32,
    pub(super) binders: Vec<(u32, WireOrigin)>,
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
    Rest(WireRest),
}

const FINAL: u8 = 1;
const MIXABLE: u8 = 2;
const DECORATED: u8 = 4;
const ABSTRACT: u8 = 8;
const UNSEALED: u8 = 16;
const EXHAUSTIVE: u8 = 32;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WireOrigin {
    Lifted,
    Written,
    Implicit,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct WireMember {
    pub(super) name: u32,
    /// Whether it is special, private and public, and its scope
    pub(super) flags: u8,
    pub(super) body: WireMemberBody,
}

const SPECIAL: u8 = 1;
const PRIVATE: u8 = 2;
const PUBLIC: u8 = 4;
const CLASS: u8 = 8;
const STATIC: u8 = 16;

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

/// `flag` if `set`
fn flag(set: bool, flag: u8) -> u8 {
    if set { flag } else { 0 }
}

fn invalid() -> Span {
    INVALID_SPAN
}

fn index(id: usize) -> u32 {
    u32::try_from(id).expect("a typelib's IDs fit in a u32")
}

/// Strings, numbered as first met
#[derive(Default)]
struct Strings {
    ids: FxHashMap<String, u32>,
    strings: Vec<String>,
}

impl Strings {
    fn text(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.ids.get(text) {
            return id;
        }
        let id = index(self.strings.len());
        self.strings.push(text.to_owned());
        self.ids.insert(text.to_owned(), id);
        id
    }
}

/// Encode a module's typelib, or `None` if its declarations name what a typelib
/// can't
pub(super) fn encode(source: &Source<'_, '_>) -> Option<Content<String>> {
    let Source {
        tables,
        db,
        unit,
        kept,
        names,
        members,
        public,
        nominations,
    } = *source;
    let shard = tables.shard(unit);
    let base = tables.base(unit).decls;
    // A quantified type's binders are in the type, so a quantifier is written
    // only as part of it
    let mut locals = FxHashMap::default();
    let mut written = Vec::new();
    for (offset, decl) in shard.decls.iter().enumerate() {
        if kept[offset] && !matches!(decl.kind, DeclKind::Quantifier | DeclKind::Closure) {
            let id = DeclId::from_index(base + offset);
            locals.insert(id, index(written.len()));
            written.push(id);
        }
    }
    let mut strings = Strings::default();
    let module = strings.text(
        shard
            .info
            .module
            .expect("only a module's typelib is written"),
    );
    let path = strings.text(&shard.info.path.to_string_lossy());
    let mut encode = types::Encode::new(db, names, &locals);
    let symbol = |strings: &mut Strings, symbol| strings.text(db.symbol(symbol));

    let mut decls = Vec::with_capacity(written.len());
    for &id in &written {
        let decl = tables.decl(id);
        let name = decl.name.expect("a written declaration is named");
        let mut sigs = Vec::new();
        let mut located = Vec::new();
        if let Some(DeclNode::Defs(_) | DeclNode::Methods(_)) = decl.surface() {
            let span = |span: Option<Span>| span.unwrap_or(INVALID_SPAN);
            for sig in &decl.header.sigs {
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
                                key: strings.text(tables.name(unit, *key)),
                                span: key.span,
                            },
                            ParamKind::ConstKey { .. } => WireParamKind::ConstKey,
                            ParamKind::Rest { kind, .. } => WireParamKind::Rest(match kind {
                                RestKind::Mixed => WireRest::All,
                                RestKind::Pos => WireRest::Pos,
                                RestKind::Key => WireRest::Key,
                            }),
                        },
                        name: (param.name).map(|name| strings.text(tables.name(unit, name))),
                        name_span: param.name.map_or(INVALID_SPAN, |name| name.span),
                        annot: span(param.annot),
                    })
                    .collect();
                located.push(WireLocated {
                    binders,
                    params,
                    input: span(sig.located.input),
                    output: span(sig.located.output),
                    ret: span(sig.located.ret),
                });
            }
        }
        for sig in 0..decl.sig_count() {
            let declaration = db.declaration(tables.sig_decl((id, sig)).unwrap_or(id));
            let source = &declaration.source;
            let flags = flag(source.is_final, FINAL)
                | flag(source.is_mixable, MIXABLE)
                | flag(source.decorated, DECORATED)
                | flag(source.is_abstract, ABSTRACT)
                | flag(source.heirs == Heirs::All, UNSEALED)
                | flag(db.subclasses(id).is_some(), EXHAUSTIVE);
            let heirs = match &source.heirs {
                Heirs::All => Vec::new(),
                Heirs::Modules(modules) => {
                    modules.iter().map(|module| strings.text(module)).collect()
                }
            };
            let binders = (declaration.binders.iter())
                .map(|binder| {
                    let origin = match binder.origin {
                        BinderOrigin::Lifted => WireOrigin::Lifted,
                        BinderOrigin::Written => WireOrigin::Written,
                        BinderOrigin::Implicit => WireOrigin::Implicit,
                    };
                    (symbol(&mut strings, binder.name), origin)
                })
                .collect();
            let supertypes = (declaration.supertypes.iter())
                .map(|supertype| Some((encode.ty(supertype.ty)?, supertype.runtime)))
                .collect::<Option<_>>()?;
            // A typelib keeps a class's members as an importer sees them
            let mut kept_members = Vec::new();
            for (key, member) in declaration.members.iter() {
                // A method is kept with its declaration, which the interface keeps
                // where an importer can name it, as a special method
                let kept = match member {
                    Member::Field { public, .. } => *public && !key.private,
                    _ => member.decls().all(|decl| locals.contains_key(&decl)),
                };
                if !kept {
                    continue;
                }
                let scope = match member.scope() {
                    Scope::Instance => 0,
                    Scope::Class => CLASS,
                    Scope::Static => STATIC,
                };
                let flags = flag(key.special, SPECIAL)
                    | flag(key.private, PRIVATE)
                    | flag(member.public(), PUBLIC)
                    | scope;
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
                    name: symbol(&mut strings, key.name),
                    flags,
                    body,
                });
            }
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
            sigs.push(WireRecord {
                span: source.span.span,
                kind: decl_kind(source.kind)?,
                result: kind(source.result_kind),
                flags,
                heirs,
                ty: encode.ty(declaration.ty)?,
                binders,
                supertypes,
                members: kept_members,
                cases,
            });
        }
        decls.push(Decl {
            name: strings.text(tables.name(unit, name)),
            span: name.span,
            kind: decl_kind(decl.kind)?,
            outer: match decl.outer {
                Some((outer, _)) => Some(*locals.get(&outer)?),
                None => None,
            },
            primary: decl.primary_sig().map(index),
            sigs,
            located,
        });
    }

    // What a public decorated declaration settled to is written if a typelib can
    // write it, and is otherwise unknown
    let mut settled_decls: Vec<_> = (public.iter())
        .filter_map(|decl| Some((*locals.get(decl)?, *decl)))
        .collect();
    settled_decls.sort_unstable_dyn();
    let settled = settled_decls
        .into_iter()
        .filter_map(|(local, decl)| {
            let (form, ty) = Form::of(*members.get(&decl)?);
            Some(WireSettled {
                decl: local,
                form,
                ty: encode.ty(ty)?,
            })
        })
        .collect();

    // An exported variable whose annotation a typelib can't write is unknown
    let values = (shard.values.iter())
        .map(|value| Value {
            span: value.span,
            ty: (value.annot)
                .and_then(|site| tables.site(site).interned.get())
                .and_then(|ty| encode.ty(ty)),
        })
        .collect();
    let exports = (shard.exports.iter())
        .map(|export| {
            let target = match export.target {
                Target::Local(Referent::Decl(decl)) => WireTarget::Decl(*locals.get(&decl)?),
                Target::Local(Referent::Value(value)) => WireTarget::Value { span: value.span },
                Target::Local(Referent::Error) => WireTarget::Error,
                Target::Local(Referent::Binder(_) | Referent::Module(_)) => return None,
                Target::Import { module, item } => WireTarget::Import {
                    module: index(module.index()),
                    item: strings.text(tables.str(unit, item)),
                },
                Target::Module(module) => WireTarget::Module(index(module.index())),
            };
            Some(Export {
                name: strings.text(tables.str(unit, export.name)),
                span: export.span,
                target,
            })
        })
        .collect::<Option<_>>()?;

    let table = encode.finish();
    // The types' strings are the typelib's
    let types: Vec<Ty> = (table.types.iter())
        .map(|ty| {
            ty.map_strings(|id| Ok::<_, Infallible>(strings.text(&table.strings[id as usize])))
                .unwrap_or_else(|never| match never {})
        })
        .collect();
    let mut modules: Vec<Module> = (shard.modules.iter())
        .map(|module| Module {
            name: strings.text(tables.str(unit, module.name)),
            span: module.span,
        })
        .collect();
    // A module a type names, through specialization or a default, is one the
    // typelib depends on too, though its source doesn't import it
    for ty in &types {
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
    let nominations = nominations.map(|nominations| {
        nominations.map(|nominee| nominee.map(|(m, i)| (strings.text(m), strings.text(i))))
    });
    let mut content = Content {
        module,
        path,
        strings: mem::take(&mut strings.strings),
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
                .filter(|(_, origin)| *origin == WireOrigin::Written)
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
    let str_id = |id: u32| match (id as usize) < strings.len() {
        true => Ok(StrId::from_index(id as usize)),
        false => Err("a string is out of range"),
    };
    let (module, path) = (str_id(module)?, str_id(path)?);

    // What a type naming one of the typelib's own declarations names: its own ID's
    // record
    let primary = |decl: &Decl| match decl.primary {
        Some(primary) if primary as usize >= decl.sigs.len() => Err("a signature is out of range"),
        primary => Ok(primary.unwrap_or(0) as usize),
    };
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
    let group = |node: u32| -> Vec<Kind> {
        (table.binders(node).iter())
            .map(|binder| unkind(binder.kind))
            .collect()
    };
    let has = |node: u32| match table.has(node) {
        true => Ok(()),
        false => Err("a type is out of range"),
    };
    let closed = |node: u32, group: &[Kind]| match table.closed_under(node, group) {
        true => Ok(()),
        false => Err("a type refers to a binder it isn't under"),
    };

    let mut facts = Facts::default();
    let mut shard_decls = Vec::with_capacity(decls.len());
    let mut records = Vec::with_capacity(decls.len());
    // The binder group of each declaration's own record
    let mut groups: Vec<Vec<Kind>> = Vec::with_capacity(decls.len());
    for (index, decl) in decls.iter().enumerate() {
        let id = DeclId::from_index(index);
        let kind = undecl_kind(decl.kind);
        if decl.sigs.len() > 1 && kind != DeclKind::Function {
            return Err("a declaration that isn't a function has signatures");
        }
        // A method is of a class declared before it, at the top level
        let class = match decl.outer {
            None => None,
            Some(outer) => {
                let class = (decls.get(outer as usize))
                    .filter(|_| (outer as usize) < index)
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
        let mut foreign = Vec::with_capacity(decl.sigs.len());
        for (sig, record) in decl.sigs.iter().enumerate() {
            let db_kind = undecl_kind(record.kind);
            // A pipe placeholder, an opaque alias, stands for its nominee
            if db_kind != kind && (kind, db_kind) != (DeclKind::OpaqueAlias, DeclKind::Alias) {
                return Err("a signature is of another kind than its declaration");
            }
            let result = unkind(record.result);
            has(record.ty)?;
            if table.kind(record.ty) != result {
                return Err("a declaration's type is of another kind");
            }
            closed(record.ty, &[])?;
            let quantified = table.binders(record.ty);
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
            let lifts = count(&mut origins, WireOrigin::Lifted);
            let writes = count(&mut origins, WireOrigin::Written);
            let implicit = count(&mut origins, WireOrigin::Implicit);
            if origins.next().is_some() {
                return Err("a declaration's binders are out of order");
            }
            if !record.binders.is_empty() {
                // A method is lifted over all of its class's binders, of their kinds
                let lifted_kinds = (quantified[..lifts].iter()).map(|binder| unkind(binder.kind));
                if lifts != lifted.len() || !lifted_kinds.eq(lifted.iter().copied()) {
                    return Err("a method isn't lifted over its class's binders");
                }
                let implicit_binding =
                    |binder: &types::WireBinder| matches!(binder.binding, WireBinding::Implicit);
                if quantified[lifts..lifts + writes]
                    .iter()
                    .any(implicit_binding)
                    || !quantified[lifts + writes..].iter().all(implicit_binding)
                {
                    return Err("a declaration's implicit binders aren't");
                }
            } else if !lifted.is_empty() {
                return Err("a method isn't lifted over its class's binders");
            }
            let own_group = match record.binders.is_empty() {
                true => Vec::new(),
                false => group(record.ty),
            };
            if record.flags & !(FINAL | MIXABLE | DECORATED | ABSTRACT | UNSEALED | EXHAUSTIVE) != 0
            {
                return Err("a declaration has unknown flags");
            }
            if !record.supertypes.is_empty() && !db_kind.nominal() {
                return Err("a declaration that isn't nominal has supertypes");
            }
            for &(supertype, _) in &record.supertypes {
                has(supertype)?;
                if table.kind(supertype) != Kind::Type {
                    return Err("a supertype isn't a type");
                }
                closed(supertype, &own_group)?;
            }
            if !record.members.is_empty()
                && !matches!(db_kind, DeclKind::Class | DeclKind::Protocol)
            {
                return Err("a declaration that isn't a class has members");
            }
            let method = |member: u32| {
                let found = decls.get(member as usize);
                match found.is_some_and(|found| {
                    found.kind == WireDeclKind::Function && found.outer == Some(self::index(index))
                }) {
                    true => Ok(member),
                    false => Err("a member isn't a method of its class"),
                }
            };
            let mut members = Vec::with_capacity(record.members.len());
            for member in &record.members {
                let flags = member.flags;
                if flags & !(SPECIAL | PRIVATE | PUBLIC | CLASS | STATIC) != 0
                    || flags & (CLASS | STATIC) == CLASS | STATIC
                {
                    return Err("a member has unknown flags");
                }
                let scope = match flags & (CLASS | STATIC) {
                    CLASS => Scope::Class,
                    STATIC => Scope::Static,
                    _ => Scope::Instance,
                };
                let public = flags & PUBLIC != 0;
                let body = match member.body {
                    WireMemberBody::Field(ty) => {
                        has(ty)?;
                        if table.kind(ty) != Kind::Type {
                            return Err("a field isn't of a type");
                        }
                        closed(ty, &own_group)?;
                        MemberRecord::Field { ty, scope, public }
                    }
                    WireMemberBody::Method(decl) => MemberRecord::Method {
                        decl: method(decl)?,
                        scope,
                        public,
                    },
                    WireMemberBody::Property { getter, setter } => MemberRecord::Property {
                        getter: getter.map(method).transpose()?,
                        setter: setter.map(method).transpose()?,
                        scope,
                        public,
                    },
                    WireMemberBody::Decorated(decl) => MemberRecord::Decorated {
                        decl: method(decl)?,
                        scope,
                        public,
                    },
                };
                members.push((
                    str_id(member.name)?,
                    flags & SPECIAL != 0,
                    flags & PRIVATE != 0,
                    body,
                ));
            }
            if !record.cases.is_empty()
                && (db_kind != DeclKind::OpaqueAlias || result != Kind::Schema)
            {
                return Err("a declaration that isn't a family has cases");
            }
            let mut cases = Vec::with_capacity(record.cases.len());
            for case in &record.cases {
                has(case.body)?;
                has(case.result)?;
                if table.kind(case.body) != Kind::Schema || table.kind(case.result) != result {
                    return Err("a case is of another kind");
                }
                closed(case.body, &[])?;
                closed(case.result, &[])?;
                // A case's discriminants are under its binders, as its body's items
                let case_group = group(case.body);
                for &discriminant in &case.discriminants {
                    has(discriminant)?;
                    if table.kind(discriminant) != Kind::Type {
                        return Err("a discriminant isn't a type");
                    }
                    closed(discriminant, &case_group)?;
                }
                cases.push(CaseRecord {
                    body: case.body,
                    result: case.result,
                    discriminants: case.discriminants.clone().into(),
                });
            }

            // What other units' declarations see of the signature's binders
            let mut written = Vec::with_capacity(writes);
            let mut binders = Vec::with_capacity(record.binders.len());
            for (slot, (&(name, origin), binder)) in
                record.binders.iter().zip(quantified).enumerate()
            {
                let name = str_id(name)?;
                let binder_kind = match binder.binding {
                    WireBinding::Pos | WireBinding::Implicit => BinderKind::Pos,
                    WireBinding::Key(_) => BinderKind::Key,
                    WireBinding::Rest(WireRest::All) => BinderKind::Rest(RestKind::Mixed),
                    WireBinding::Rest(WireRest::Pos) => BinderKind::Rest(RestKind::Pos),
                    WireBinding::Rest(WireRest::Key) => BinderKind::Rest(RestKind::Key),
                };
                let variance = match binder.variance {
                    WireVariance::Invariant => Variance::Invariant,
                    WireVariance::Covariant => Variance::Covariant,
                    WireVariance::Contravariant => Variance::Contravariant,
                };
                let origin = match origin {
                    WireOrigin::Lifted => {
                        // What a method captures of its class's binder
                        if sig == 0
                            && let Some(class) = class
                        {
                            let captured = BinderRef {
                                decl: DeclId::from_index(class as usize),
                                sig: 0,
                                slot,
                            };
                            facts.captured.insert((id, captured), variance);
                        }
                        BinderOrigin::Lifted
                    }
                    WireOrigin::Written | WireOrigin::Implicit => {
                        // Written binders, then implicit ones, by slot after those
                        // lifted
                        let binder_ref = BinderRef {
                            decl: id,
                            sig,
                            slot: slot - lifts,
                        };
                        let of = KindOf {
                            kind: unkind(binder.kind),
                            flexible: false,
                        };
                        facts.binder_kinds.insert(binder_ref, of);
                        facts.variance.insert(binder_ref, variance);
                        match origin {
                            WireOrigin::Written => {
                                written.push(WrittenBinder {
                                    kind: binder_kind,
                                    name,
                                    bound: binder.bound.is_some(),
                                    default: binder.default.is_some(),
                                });
                                BinderOrigin::Written
                            }
                            _ => BinderOrigin::Implicit,
                        }
                    }
                };
                binders.push((name, origin, binder.default.is_some()));
            }
            let lifted_refs: Vec<_> = (0..lifts)
                .map(|slot| BinderRef {
                    decl: DeclId::from_index(class.map_or(0, |class| class as usize)),
                    sig: 0,
                    slot,
                })
                .collect();
            let own_refs = (0..writes + implicit).map(|slot| BinderRef {
                decl: id,
                sig,
                slot,
            });
            facts.groups.insert(
                (id, sig),
                lifted_refs.iter().copied().chain(own_refs).collect(),
            );
            if sig == 0 {
                facts.lifted.insert(id, lifted_refs);
            }
            let located = match decl.located.get(sig) {
                None => Located::default(),
                Some(located) => {
                    if located.binders.len() != written.len() {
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
                                        text: str_id(key)?,
                                    },
                                },
                                WireParamKind::ConstKey => ParamKind::ConstKey { key: None },
                                WireParamKind::Rest(rest) => ParamKind::Rest {
                                    kind: match rest {
                                        WireRest::All => RestKind::Mixed,
                                        WireRest::Pos => RestKind::Pos,
                                        WireRest::Key => RestKind::Key,
                                    },
                                    pattern: false,
                                },
                            };
                            let name = match param.name {
                                Some(name) => Some(Name {
                                    span: param.name_span,
                                    text: str_id(name)?,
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
                    Located {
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
                    }
                }
            };
            foreign.push(SigHeader {
                binders: written.into_boxed_slice(),
                located,
            });
            decl_records.push(Record {
                kind: db_kind,
                result,
                is_abstract: record.flags & ABSTRACT != 0,
                is_exhaustive: record.flags & EXHAUSTIVE != 0,
                is_final: record.flags & FINAL != 0,
                is_mixable: record.flags & MIXABLE != 0,
                heirs: match record.flags & UNSEALED != 0 {
                    true => Heirs::All,
                    false => Heirs::Modules(
                        (record.heirs.iter())
                            .map(|&module| {
                                let module = strings.get(module as usize);
                                let module = module.ok_or("a string is out of range")?;
                                Ok(module.as_ref().into())
                            })
                            .collect::<Result<_, &'static str>>()?,
                    ),
                },
                decorated: record.flags & DECORATED != 0,
                span: record.span,
                ty: record.ty,
                binders: binders.into(),
                supertypes: record.supertypes.clone().into(),
                members: members.into(),
                cases: cases.into(),
            });
        }
        let own = &decl_records[primary(decl)?];
        if matches!(kind, DeclKind::Alias | DeclKind::OpaqueAlias) {
            let of = KindOf {
                kind: own.result,
                flexible: false,
            };
            facts.alias_kinds.insert(id, of);
        }
        groups.push(match own.binders.is_empty() {
            true => Vec::new(),
            false => group(own.ty),
        });
        shard_decls.push(LibraryDecl {
            kind,
            name: Name {
                span: decl.span,
                text: str_id(decl.name)?,
            },
            class: class.map(|class| DeclId::from_index(class as usize)),
            header: Header {
                sigs: foreign,
                primary: decl.primary.map(|primary| primary as usize),
            },
        });
        records.push(decl_records.into_boxed_slice());
    }

    let settled = (settled.into_iter())
        .map(|entry| {
            let decl =
                (decls.get(entry.decl as usize)).ok_or("a settled declaration is out of range")?;
            let own = &records[entry.decl as usize][primary(decl)?];
            let kind = undecl_kind(decl.kind);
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
            has(entry.ty)?;
            if table.kind(entry.ty) != Kind::Type {
                return Err("a settled type is not a type");
            }
            // A method's settled type is interpreted where its class's binders are
            let class = decl.outer.filter(|_| entry.form != Form::Declared);
            closed(
                entry.ty,
                class.map_or(&[][..], |class| &groups[class as usize]),
            )?;
            Ok((entry.decl, entry.form, entry.ty))
        })
        .collect::<Result<_, &'static str>>()?;

    let mut shard_values: Vec<Span> = Vec::with_capacity(values.len());
    let mut value_types = Vec::with_capacity(values.len());
    for value in values {
        if shard_values.last().is_some_and(|&last| last >= value.span) {
            return Err("the exported variables are out of order");
        }
        if let Some(ty) = value.ty {
            has(ty)?;
            if table.kind(ty) != Kind::Type {
                return Err("a variable's type is not a type");
            }
            closed(ty, &[])?;
        }
        shard_values.push(value.span);
        value_types.push(value.ty);
    }
    let shard_modules = (modules.iter())
        .map(|module| {
            Ok(elab::Module {
                name: str_id(module.name)?,
                span: module.span,
            })
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    let module_id = |module: u32| match (module as usize) < shard_modules.len() {
        true => Ok(ModuleId::from_index(module as usize)),
        false => Err("a module is out of range"),
    };
    let mut shard_exports = (exports.into_iter())
        .map(|export| {
            let target = match export.target {
                // Only what a module declares at its top level is exported
                WireTarget::Decl(decl) => match decls.get(decl as usize) {
                    Some(found) if found.outer.is_none() => {
                        Target::Local(Referent::Decl(DeclId::from_index(decl as usize)))
                    }
                    _ => return Err("an export is out of range"),
                },
                WireTarget::Value { span } => {
                    Target::Local(Referent::Value(crate::typeck::r#type::UnitSpan {
                        unit: local(),
                        span,
                    }))
                }
                WireTarget::Error => Target::Local(Referent::Error),
                WireTarget::Import { module, item } => Target::Import {
                    module: module_id(module)?,
                    item: str_id(item)?,
                },
                WireTarget::Module(module) => Target::Module(module_id(module)?),
            };
            Ok(elab::Export {
                name: str_id(export.name)?,
                span: export.span,
                target,
            })
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    // By name, to be found by name
    let name = |export: &elab::Export| strings[export.name.index()].as_ref();
    shard_exports.sort_by_dyn(&mut |a, b| name(a).cmp(name(b)));
    let repeated = (shard_exports.windows(2)).any(|pair| name(&pair[0]) == name(&pair[1]));
    if repeated {
        return Err("an export is repeated");
    }
    let nominations = match nominations {
        Some(nominations) => {
            let mut found = [None; 4];
            for (slot, nominee) in found.iter_mut().zip(nominations) {
                *slot = match nominee {
                    Some((module, item)) => Some((str_id(module)?, str_id(item)?)),
                    None => None,
                };
            }
            Some(found)
        }
        None => None,
    };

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
