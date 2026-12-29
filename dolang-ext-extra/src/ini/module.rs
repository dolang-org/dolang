use std::{
    collections::{HashMap, HashSet},
    num::NonZero,
    result,
};

use dolang::runtime::{
    AllocExt, Error, Instance, Object, Result, Slot, State, Strand, Value,
    object::{Mut, Ref, TypeBuilder, fmt},
    unpack,
    value::{Input, TypeObject, View, fmt::Format},
    vm::Register,
    with_instance, with_slots,
};

use crate::ini::{
    comment::Comment,
    dialect::Dialect,
    document::{Document, PREAMBLE, SECTIONS, create_document},
    emit::{EmitErrorKind, EmitFault, emit_ini, write_entry, write_section_header},
    entry::Entry,
    global::{Global, parse_dialect, required_str},
    parse::{IniDoc, IniItem, IniSection, IniValue, ParseErrorKind, ParseFault, parse_ini},
    section::{ITEMS, create_section},
};

/// `ini.ParseError`: thrown when `parse` or `decode` encounters malformed INI.
pub(crate) struct ParseError;

pub(crate) struct ParseAnnex {
    message: String,
    kind: ParseErrorKind,
    line: usize,
    column: usize,
}

/// `ini.EmitError`: thrown when `emit` or `encode` cannot represent a value or document.
pub(crate) struct EmitError;

pub(crate) struct EmitAnnex {
    message: String,
    kind: EmitErrorKind,
}

enum EncodeFault<'v, 's> {
    Do(Error<'v, 's>),
    Emit(EmitFault),
}

impl<'v, 's> From<Error<'v, 's>> for EncodeFault<'v, 's> {
    fn from(err: Error<'v, 's>) -> Self {
        Self::Do(err)
    }
}

impl<'v, 's> From<EmitFault> for EncodeFault<'v, 's> {
    fn from(fault: EmitFault) -> Self {
        Self::Emit(fault)
    }
}

type EncodeResult<'v, 's, T> = result::Result<T, EncodeFault<'v, 's>>;

struct Encoder<'v, 'p> {
    dialect: Dialect,
    out: String,
    seen: HashSet<NonZero<usize>>,
    path: Slot<'v, 'p>,
}

impl<'v> Encoder<'v, '_> {
    fn within<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        fault: EncodeFault<'v, 's>,
        segment: impl Input<'v>,
    ) -> EncodeFault<'v, 's> {
        if let EncodeFault::Emit(_) = fault {
            if self.path.is_nil() {
                strand.new_array(&mut self.path);
            }
            let path = self.path.as_array(strand.vm()).expect("path is an Array");
            path.push(strand, segment).expect("path is not shared");
        }
        fault
    }

    fn enter<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        value: &Value<'v>,
    ) -> EncodeResult<'v, 's, NonZero<usize>> {
        let (id, kind) = match value.view(strand.vm()) {
            View::Dict(handle) => (handle.id().addr(), "dict"),
            View::Struct(handle) => (handle.id().addr(), "struct"),
            _ => unreachable!("not a mapping container"),
        };
        if self.seen.insert(id) {
            Ok(id)
        } else {
            Err(EncodeFault::Emit(EmitFault {
                kind: EmitErrorKind::Cycle,
                message: format!("cyclic reference to {kind}"),
            }))
        }
    }

    fn key_text<'s>(&self, strand: &mut Strand<'v, 's>, key: &Value<'v>) -> Result<'v, 's, String> {
        match key.view(strand.vm()) {
            View::Str(s) => Ok(s.pin().to_string()),
            View::Sym(sym) => Ok(sym.as_str(strand.vm()).to_owned()),
            _ => Err(Error::type_error(
                strand,
                "INI keys must be Str or Sym values",
            )),
        }
    }

    fn section_key<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        key: &Value<'v>,
    ) -> EncodeResult<'v, 's, (String, Option<String>)> {
        match key.view(strand.vm()) {
            View::Str(s) => Ok((s.pin().to_string(), None)),
            View::Sym(sym) => Ok((sym.as_str(strand.vm()).to_owned(), None)),
            View::Tuple(tuple) => {
                if !self.dialect.rules().subsections {
                    return Err(EncodeFault::Emit(EmitFault {
                        kind: EmitErrorKind::InvalidSection,
                        message: "this INI dialect does not support subsections".into(),
                    }));
                }
                if tuple.len() != 2 {
                    return Err(EncodeFault::Do(Error::type_error(
                        strand,
                        "INI subsection key tuple must have exactly 2 elements (section, subsection)",
                    )));
                }
                with_slots!(strand, |mut first, mut second| {
                    tuple.get(strand, 0, &mut first)?;
                    tuple.get(strand, 1, &mut second)?;
                    let sec = self.key_text(strand, &first)?;
                    let sub = required_str(strand, &second, "subsection name")?;
                    Ok((sec, Some(sub)))
                })
            }
            _ => Err(EncodeFault::Do(Error::type_error(
                strand,
                "INI section keys must be Str, Sym, or (Str | Sym, Str) tuple values",
            ))),
        }
    }

    fn each_pair<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        mapping: &Value<'v>,
        mut f: impl FnMut(
            &mut Self,
            &mut Strand<'v, 's>,
            &Value<'v>,
            &Value<'v>,
        ) -> EncodeResult<'v, 's, ()>,
    ) -> EncodeResult<'v, 's, ()> {
        with_slots!(strand, |mut key, mut val| {
            match mapping.view(strand.vm()) {
                View::Dict(handle) => {
                    let mut pairs = handle.pairs();
                    while pairs.next(strand, &mut key, &mut val)? {
                        f(self, strand, &key, &val)
                            .map_err(|fault| self.within(strand, fault, &*key))?;
                    }
                }
                View::Struct(handle) => {
                    let mut pairs = handle.pairs();
                    while pairs.next(strand, &mut key, &mut val)? {
                        f(self, strand, &key, &val)
                            .map_err(|fault| self.within(strand, fault, &*key))?;
                    }
                }
                _ => {
                    return Err(EncodeFault::Do(Error::type_error(
                        strand,
                        "expected Dict or Struct",
                    )));
                }
            }
            Ok(())
        })
    }

    fn encode_root<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        root: &Value<'v>,
    ) -> EncodeResult<'v, 's, ()> {
        if !matches!(root.view(strand.vm()), View::Dict(_) | View::Struct(_)) {
            return Err(EncodeFault::Do(Error::type_error(
                strand,
                "INI root value must be a Dict or Struct",
            )));
        }
        let root_id = self.enter(strand, root)?;
        let rules = self.dialect.rules();
        let mut wrote_anything = false;

        // Pass 1: emit root-level scalar entries (preamble).
        self.each_pair(strand, root, |this, strand, key, val| {
            match val.view(strand.vm()) {
                View::Str(s) => {
                    let key_str = this.key_text(strand, key)?;
                    if !rules.allow_root_keys {
                        return Err(EncodeFault::Emit(EmitFault {
                            kind: EmitErrorKind::InvalidKey,
                            message: "this INI dialect does not allow root-level keys".into(),
                        }));
                    }
                    let val_ir = IniValue::Str(s.pin().to_string());
                    write_entry(&mut this.out, &key_str, &val_ir, rules)?;
                    wrote_anything = true;
                    Ok(())
                }
                View::Bool(b) => {
                    let key_str = this.key_text(strand, key)?;
                    if !rules.allow_root_keys {
                        return Err(EncodeFault::Emit(EmitFault {
                            kind: EmitErrorKind::InvalidKey,
                            message: "this INI dialect does not allow root-level keys".into(),
                        }));
                    }
                    write_entry(&mut this.out, &key_str, &IniValue::Bool(b), rules)?;
                    wrote_anything = true;
                    Ok(())
                }
                View::Dict(_) | View::Struct(_) => Ok(()),
                _ => Err(EncodeFault::Emit(EmitFault {
                    kind: EmitErrorKind::InvalidValue,
                    message: "INI root entries must be Str values or section Dict/Struct mappings"
                        .into(),
                })),
            }
        })?;

        // Pass 2: emit sections.
        let mut seen_sections = HashSet::new();
        self.each_pair(strand, root, |this, strand, key, val| {
            if !matches!(val.view(strand.vm()), View::Dict(_) | View::Struct(_)) {
                return Ok(());
            }
            let (sec_name, subsection) = this.section_key(strand, key)?;
            if !rules.allow_duplicates {
                let folded = this.dialect.fold_section(&sec_name).into_owned();
                if !seen_sections.insert(folded) {
                    return Err(EncodeFault::Emit(EmitFault {
                        kind: EmitErrorKind::DuplicateSection,
                        message: format!("duplicate section {sec_name:?}"),
                    }));
                }
            }
            let sec_id = this.enter(strand, val)?;
            if wrote_anything {
                this.out.push('\n');
            }
            write_section_header(&mut this.out, &sec_name, subsection.as_deref(), rules)?;
            let mut seen_keys = HashSet::new();
            let res = this.each_pair(strand, val, |this, strand, k, v| {
                let k_str = this.key_text(strand, k)?;
                if !rules.allow_duplicates {
                    let folded = this.dialect.fold_key(&k_str).into_owned();
                    if !seen_keys.insert(folded) {
                        return Err(EncodeFault::Emit(EmitFault {
                            kind: EmitErrorKind::DuplicateKey,
                            message: format!("duplicate key {k_str:?} in section {sec_name:?}"),
                        }));
                    }
                }
                match v.view(strand.vm()) {
                    View::Str(s) => {
                        let val_ir = IniValue::Str(s.pin().to_string());
                        write_entry(&mut this.out, &k_str, &val_ir, rules)?;
                        Ok(())
                    }
                    View::Bool(b) => {
                        write_entry(&mut this.out, &k_str, &IniValue::Bool(b), rules)?;
                        Ok(())
                    }
                    View::Dict(_) | View::Struct(_) => {
                        // Still check cycle first so a self-referencing section reports :CYCLE:.
                        let _ = this.enter(strand, v)?;
                        Err(EncodeFault::Emit(EmitFault {
                            kind: EmitErrorKind::InvalidValue,
                            message: "nested mappings are not supported inside INI sections".into(),
                        }))
                    }
                    _ => Err(EncodeFault::Emit(EmitFault {
                        kind: EmitErrorKind::InvalidValue,
                        message: "INI entry values must be Str".into(),
                    })),
                }
            });
            this.seen.remove(&sec_id);
            res?;
            wrote_anything = true;
            Ok(())
        })?;

        self.seen.remove(&root_id);
        Ok(())
    }
}

fn raise_parse_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    state: State<'v, Global<'v>>,
    fault: ParseFault,
) -> Error<'v, 's> {
    with_slots!(strand, |mut error| {
        state.parse_error_type.create_with_annex(
            strand,
            ParseError,
            ParseAnnex {
                message: fault.message,
                kind: fault.kind,
                line: fault.line,
                column: fault.col,
            },
            &mut error,
        );
        Error::from_value(strand, &error)
    })
}

fn raise_emit_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    state: State<'v, Global<'v>>,
    fault: EmitFault,
    path_slot: Option<&Slot<'v, '_>>,
) -> Error<'v, 's> {
    with_slots!(strand, |mut tuple, mut error| {
        if let Some(p) = path_slot
            && let Some(arr) = p.as_array(strand.vm())
        {
            arr.reverse(strand).expect("path is not shared");
            arr.to_tuple(strand, &mut tuple)
                .expect("path is not shared");
        } else {
            strand.tuple(std::iter::empty::<&str>(), &mut tuple);
        }
        state.emit_error_type.create_with_annex(
            strand,
            EmitError,
            EmitAnnex {
                message: fault.message,
                kind: fault.kind,
            },
            &mut error,
        );
        with_instance!(
            strand,
            state.emit_error_type.cast(&error).unwrap(),
            |inst| {
                strand.store(Mut::slot_mut::<0>(&mut inst.borrow_mut_unwrap()), &tuple);
            }
        );
        Error::from_value(strand, &error)
    })
}

fn decode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    src: &str,
    dialect: Dialect,
    state: State<'v, Global<'v>>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let doc = parse_ini(src, dialect).map_err(|f| raise_parse_error(strand, state, f))?;
    strand.new_dict(&mut out);
    let root_dict = out.as_dict(strand).unwrap();

    for item in &doc.preamble {
        if let IniItem::Entry { key, value } = item {
            let folded = dialect.fold_key(key);
            match value {
                IniValue::Str(s) => {
                    root_dict.insert(strand, folded.as_ref(), s.as_str(), false)?;
                }
                IniValue::Bool(b) => {
                    root_dict.insert(strand, folded.as_ref(), *b, false)?;
                }
            }
        }
    }

    with_slots!(strand, |mut sec_dicts,
                         mut sec_dict_slot,
                         mut key_slot,
                         mut val_slot| {
        strand.new_array(&mut sec_dicts);
        let sec_dicts_arr = sec_dicts.as_array(strand).unwrap();
        let mut seen: HashMap<(String, Option<String>), usize> = HashMap::new();

        for section in &doc.sections {
            let folded_sec = dialect.fold_section(&section.name).into_owned();
            let header_key = (folded_sec, section.subsection.clone());
            let sec_dict = if let Some(&idx) = seen.get(&header_key) {
                sec_dicts_arr.get(strand, idx, &mut sec_dict_slot)?;
                sec_dict_slot.as_dict(strand).unwrap()
            } else {
                strand.new_dict(&mut sec_dict_slot);
                let idx = sec_dicts_arr.len(strand)?;
                sec_dicts_arr.push(strand, &sec_dict_slot)?;
                if let Some(ref sub) = header_key.1 {
                    strand.tuple([header_key.0.as_str(), sub.as_str()], &mut key_slot);
                    root_dict.insert(strand, &key_slot, &sec_dict_slot, false)?;
                } else {
                    root_dict.insert(strand, header_key.0.as_str(), &sec_dict_slot, false)?;
                }
                seen.insert(header_key, idx);
                sec_dict_slot.as_dict(strand).unwrap()
            };

            for item in &section.items {
                if let IniItem::Entry { key, value } = item {
                    let folded_key = dialect.fold_key(key);
                    match value {
                        IniValue::Str(s) => strand.store(&mut val_slot, s.as_str()),
                        IniValue::Bool(b) => strand.store(&mut val_slot, *b),
                    }
                    sec_dict.insert(strand, folded_key.as_ref(), &val_slot, false)?;
                }
            }
        }
        Ok(())
    })
}

fn push_parsed_item<'v, 's>(
    strand: &mut Strand<'v, 's>,
    arr: &dolang::runtime::value::Array<'v, '_>,
    item: IniItem,
    dialect: Dialect,
    state: State<'v, Global<'v>>,
    item_slot: &mut Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    match item {
        IniItem::Entry { key, value } => {
            state.entry_type.create(
                strand,
                Entry {
                    key,
                    value,
                    dialect,
                },
                Slot::reborrow(item_slot),
            );
        }
        IniItem::Comment(text) => {
            state
                .comment_type
                .create(strand, Comment { text }, Slot::reborrow(item_slot));
        }
    }
    arr.push(strand, &*item_slot)
}

fn parse_to_document<'v, 's>(
    strand: &mut Strand<'v, 's>,
    src: &str,
    dialect: Dialect,
    state: State<'v, Global<'v>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let doc = parse_ini(src, dialect).map_err(|f| raise_parse_error(strand, state, f))?;

    with_slots!(strand, |mut preamble,
                         mut sections,
                         mut item_slot,
                         mut sec_items,
                         mut sec_slot| {
        strand.new_array(&mut preamble);
        let preamble_arr = preamble.as_array(strand).unwrap();
        for item in doc.preamble {
            push_parsed_item(strand, &preamble_arr, item, dialect, state, &mut item_slot)?;
        }

        strand.new_array(&mut sections);
        let sections_arr = sections.as_array(strand).unwrap();
        for section in doc.sections {
            strand.new_array(&mut sec_items);
            let sec_items_arr = sec_items.as_array(strand).unwrap();
            for item in section.items {
                push_parsed_item(strand, &sec_items_arr, item, dialect, state, &mut item_slot)?;
            }
            create_section(
                strand,
                state.section_type,
                section.name,
                section.subsection,
                dialect,
                &sec_items,
                Slot::reborrow(&mut sec_slot),
            )?;
            sections_arr.push(strand, &sec_slot)?;
        }

        create_document(
            strand,
            state.document_type,
            dialect,
            &preamble,
            &sections,
            out,
        )
    })
}

fn extract_document<'v, 's>(
    strand: &mut Strand<'v, 's>,
    doc: Instance<'v, '_, Document>,
    state: State<'v, Global<'v>>,
) -> Result<'v, 's, (Dialect, IniDoc)> {
    let borrow = doc.borrow(strand)?;
    let dialect = borrow.dialect;
    let preamble_arr = Ref::slot::<PREAMBLE>(&borrow).as_array(strand).unwrap();
    let sections_arr = Ref::slot::<SECTIONS>(&borrow).as_array(strand).unwrap();

    let mut ir = IniDoc {
        preamble: Vec::new(),
        sections: Vec::new(),
    };

    with_slots!(strand, |mut item_slot, mut sec_slot| {
        for i in 0..preamble_arr.len(strand)? {
            preamble_arr.get(strand, i, &mut item_slot)?;
            ir.preamble.push(extract_item(strand, &item_slot, state)?);
        }

        for i in 0..sections_arr.len(strand)? {
            sections_arr.get(strand, i, &mut sec_slot)?;
            let sec = state.section_type.cast(&sec_slot).unwrap();
            let ini_sec = with_instance!(strand, sec, |s| {
                let sb = s.borrow(strand)?;
                let sec_items_arr = Ref::slot::<ITEMS>(&sb).as_array(strand).unwrap();
                let mut items = Vec::with_capacity(sec_items_arr.len(strand)?);
                for j in 0..sec_items_arr.len(strand)? {
                    sec_items_arr.get(strand, j, &mut item_slot)?;
                    items.push(extract_item(strand, &item_slot, state)?);
                }
                Ok::<IniSection, Error<'v, 's>>(IniSection {
                    name: sb.name.clone(),
                    subsection: sb.subsection.clone(),
                    items,
                })
            })?;
            ir.sections.push(ini_sec);
        }
        Ok((dialect, ir))
    })
}

fn extract_item<'v, 's>(
    strand: &mut Strand<'v, 's>,
    slot: &Value<'v>,
    state: State<'v, Global<'v>>,
) -> Result<'v, 's, IniItem> {
    if let Some(entry) = state.entry_type.cast(slot) {
        with_instance!(strand, entry, |e| {
            let eb = e.borrow(strand)?;
            Ok(IniItem::Entry {
                key: eb.key.clone(),
                value: eb.value.clone(),
            })
        })
    } else if let Some(comment) = state.comment_type.cast(slot) {
        with_instance!(strand, comment, |c| {
            Ok(IniItem::Comment(c.borrow(strand)?.text.clone()))
        })
    } else {
        unreachable!("document/section item invariant")
    }
}

pub(crate) fn configure<'v>(builder: &mut Register<'v>, state: State<'v, Global<'v>>) {
    builder
        .module("ini")
        .function("decode", async move |strand, args, out| {
            unpack!(strand, args => text, (state.syms.dialect): dialect);
            let dialect = parse_dialect(strand, &dialect)?;
            let src = text
                .as_str(strand.vm())
                .ok_or_else(|| Error::type_error(strand, "expected Str"))?
                .pin();
            decode(strand, &src, dialect, state, out)
        })
        .function("encode", async move |strand, args, out| {
            unpack!(strand, args => value, (state.syms.dialect): dialect);
            let dialect = parse_dialect(strand, &dialect)?;
            with_slots!(strand, |path| {
                let mut encoder = Encoder {
                    dialect,
                    out: String::new(),
                    seen: HashSet::new(),
                    path,
                };
                match encoder.encode_root(strand, &value) {
                    Ok(()) => {
                        strand.store(out, encoder.out.as_str());
                        Ok(())
                    }
                    Err(EncodeFault::Do(err)) => Err(err),
                    Err(EncodeFault::Emit(fault)) => {
                        Err(raise_emit_error(strand, state, fault, Some(&encoder.path)))
                    }
                }
            })
        })
        .function("parse", async move |strand, args, out| {
            unpack!(strand, args => text, (state.syms.dialect): dialect);
            let dialect = parse_dialect(strand, &dialect)?;
            let src = text
                .as_str(strand.vm())
                .ok_or_else(|| Error::type_error(strand, "expected Str"))?
                .pin();
            parse_to_document(strand, &src, dialect, state, out)
        })
        .function("emit", async move |strand, args, out| {
            unpack!(strand, args => doc, ?(state.syms.dialect): dialect);
            let override_dialect = match dialect {
                Some(d) if !d.is_nil() => Some(parse_dialect(strand, &d)?),
                _ => None,
            };
            let document = state
                .document_type
                .cast(&doc)
                .ok_or_else(|| Error::type_error(strand, "expected ini.Document"))?;
            let (doc_dialect, ir) =
                with_instance!(strand, document, |d| extract_document(strand, d, state))?;
            let target_dialect = override_dialect.unwrap_or(doc_dialect);
            match emit_ini(&ir, target_dialect) {
                Ok(text) => {
                    strand.store(out, text.as_str());
                    Ok(())
                }
                Err(fault) => Err(raise_emit_error(strand, state, fault, None)),
            }
        })
        .value("ParseError", state.parse_error_type)
        .value("EmitError", state.emit_error_type)
        .value("Comment", state.comment_type)
        .value("Entry", state.entry_type)
        .value("Section", state.section_type)
        .value("Document", state.document_type)
        .commit();
}

impl<'v> Object<'v> for ParseError {
    const NAME: &'v str = "ParseError";
    const MODULE: &'v str = "ini";
    type Annex = ParseAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let syntax = builder.sym("SYNTAX");
        let eof = builder.sym("EOF");
        let invalid_section = builder.sym("INVALID_SECTION");
        let invalid_key = builder.sym("INVALID_KEY");
        let duplicate_section = builder.sym("DUPLICATE_SECTION");
        let duplicate_key = builder.sym("DUPLICATE_KEY");
        builder
            .nominal_supertype(TypeObject::DataError)
            .get("kind", move |this, strand, out| {
                let kind = match this.annex().kind {
                    ParseErrorKind::Syntax => syntax,
                    ParseErrorKind::Eof => eof,
                    ParseErrorKind::InvalidSection => invalid_section,
                    ParseErrorKind::InvalidKey => invalid_key,
                    ParseErrorKind::DuplicateSection => duplicate_section,
                    ParseErrorKind::DuplicateKey => duplicate_key,
                };
                strand.store(out, kind);
                Ok(())
            })
            .get("line", |this, strand, out| {
                strand.store(out, this.annex().line);
                Ok(())
            })
            .get("column", |this, strand, out| {
                strand.store(out, this.annex().column);
                Ok(())
            })
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message)
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<ini.ParseError ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

impl<'v> Object<'v> for EmitError {
    const NAME: &'v str = "EmitError";
    const MODULE: &'v str = "ini";
    /// Slot 0 is the path tuple.
    const SLOTS: usize = 1;
    type Annex = EmitAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let cycle = builder.sym("CYCLE");
        let invalid_section = builder.sym("INVALID_SECTION");
        let invalid_key = builder.sym("INVALID_KEY");
        let invalid_value = builder.sym("INVALID_VALUE");
        let duplicate_section = builder.sym("DUPLICATE_SECTION");
        let duplicate_key = builder.sym("DUPLICATE_KEY");
        builder
            .nominal_supertype(TypeObject::ValueError)
            .get("kind", move |this, strand, out| {
                let kind = match this.annex().kind {
                    EmitErrorKind::Cycle => cycle,
                    EmitErrorKind::InvalidSection => invalid_section,
                    EmitErrorKind::InvalidKey => invalid_key,
                    EmitErrorKind::InvalidValue => invalid_value,
                    EmitErrorKind::DuplicateSection => duplicate_section,
                    EmitErrorKind::DuplicateKey => duplicate_key,
                };
                strand.store(out, kind);
                Ok(())
            })
            .get("path", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, Ref::slot::<0>(&borrow));
                Ok(())
            })
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message)
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<ini.EmitError ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}
