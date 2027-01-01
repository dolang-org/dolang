use std::collections::HashMap;

use dolang::runtime::{
    AllocExt, Arg, Args, Instance, Object, Slot, State, Strand, Value, call,
    error::{Error, ErrorKind, Result},
    io::Write,
    object::{Mut, Ref, TypeBuilder, fmt},
    unpack,
    value::{Nil, TypeObject, fmt::Format},
    with_instance, with_slots,
};
use futures::io::AsyncWriteExt as _;

use crate::csv::{
    config::{ReadConfig, WriteConfig, parse_read_config, parse_write_config},
    engine::{
        AsyncRecordReader, DecodedRecord, RecordFormatter, RecordParser, take_read, take_write,
    },
    error::{DecodeKind, ErrorColumn, decode_error},
    global::Global,
    module::format_cell_value,
};

pub(crate) struct SchemaAnnex<'v> {
    pub(crate) global: State<'v, Global<'v>>,
    pub(crate) headers: Vec<String>,
    pub(crate) header_index: HashMap<String, usize>,
}

/// `csv.Schema`: pre-compiled column specification.
///
/// - Slot 0: `Array[Sym]` of field names (in column order).
/// - Slot 1: `Array[Value]` of `parse` callables (or `nil`).
/// - Slot 2: `Array[Value]` of `format` callables (or `nil`).
pub(crate) struct Schema;

/// `csv.SchemaReader`: streaming iterator yielding `Struct[...S]` records.
///
/// - Slot 0: parent `Schema`.
pub(crate) struct SchemaReader {
    inner: AsyncRecordReader,
    col_map: Vec<usize>,
    empty: bool,
}

pub(crate) struct SchemaReaderAnnex<'v> {
    pub(crate) global: State<'v, Global<'v>>,
}

/// `csv.SchemaWriter`: streaming sink writing `Index[S]` rows.
///
/// - Slot 0: parent `Schema`.
pub(crate) struct SchemaWriter {
    sink: Box<dyn Write>,
    formatter: RecordFormatter,
}

pub(crate) struct SchemaWriterAnnex<'v> {
    pub(crate) global: State<'v, Global<'v>>,
}

/// Native callable returned by `csv.nullable(parse)`.
///
/// - Slot 0: wrapped `parse` callable.
pub(crate) struct NullableFn;

fn resolve_header_map<'v, 's>(
    strand: &mut Strand<'v, 's>,
    annex: &SchemaAnnex<'v>,
    header_rec: &DecodedRecord,
) -> Result<'v, 's, Vec<usize>> {
    let mut col_map: Vec<Option<usize>> = vec![None; annex.headers.len()];
    for (csv_col, name) in header_rec.fields.iter().enumerate() {
        if let Some(&schema_idx) = annex.header_index.get(name) {
            if col_map[schema_idx].is_some() {
                return Err(decode_error(
                    strand,
                    DecodeKind::DuplicateHeader,
                    header_rec.line,
                    header_rec.record,
                    ErrorColumn::Name(name.clone()),
                    format!("duplicate CSV header: `{name}`"),
                ));
            }
            col_map[schema_idx] = Some(csv_col);
        }
    }
    let mut resolved = Vec::with_capacity(annex.headers.len());
    for (schema_idx, slot) in col_map.into_iter().enumerate() {
        match slot {
            Some(csv_col) => resolved.push(csv_col),
            None => {
                let name = &annex.headers[schema_idx];
                return Err(decode_error(
                    strand,
                    DecodeKind::MissingHeader,
                    header_rec.line,
                    header_rec.record,
                    ErrorColumn::Name(name.clone()),
                    format!("missing required CSV header: `{name}`"),
                ));
            }
        }
    }
    Ok(resolved)
}

async fn decode_schema_record<'v, 's>(
    strand: &mut Strand<'v, 's>,
    schema: &Value<'v>,
    annex: &SchemaAnnex<'v>,
    col_map: &[usize],
    config: &ReadConfig,
    rec: &DecodedRecord,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    if !config.headers {
        let expected = annex.headers.len();
        if (!config.flexible && rec.fields.len() != expected)
            || (config.flexible && rec.fields.len() < expected)
        {
            return Err(decode_error(
                strand,
                DecodeKind::UnequalLengths,
                rec.line,
                rec.record,
                ErrorColumn::None,
                format!(
                    "CSV record {} (line {}) has {} field(s), expected {expected}",
                    rec.record,
                    rec.line,
                    rec.fields.len()
                ),
            ));
        }
    }

    with_slots!(strand, |mut keys_slot,
                         mut parsers_slot,
                         mut values,
                         mut parser,
                         mut raw_field,
                         mut parsed| {
        {
            let cast = annex
                .global
                .types
                .schema
                .cast(schema)
                .expect("schema slot holds Schema");
            with_instance!(strand, cast, |schema_inst| {
                let borrow = schema_inst.borrow(strand)?;
                strand.store(&mut keys_slot, Ref::slot::<0>(&borrow));
                strand.store(&mut parsers_slot, Ref::slot::<1>(&borrow));
            });
        }
        strand.new_array(&mut values);
        let parsers_arr = parsers_slot
            .as_array(strand.vm())
            .expect("parsers is an array");
        let values_arr = values.as_array(strand.vm()).expect("just created");

        for (schema_idx, &csv_col) in col_map.iter().enumerate() {
            let field_str = rec.fields.get(csv_col).map(String::as_str).unwrap_or("");
            parsers_arr.get(strand, schema_idx, &mut parser)?;
            if parser.is_nil() {
                values_arr.push(strand, field_str)?;
            } else {
                strand.store(&mut raw_field, field_str);
                match call!(strand, &parser, &raw_field, &mut parsed) {
                    Ok(()) => {
                        values_arr.push(strand, &parsed)?;
                    }
                    Err(e) if matches!(e.kind(), ErrorKind::Value | ErrorKind::Data) => {
                        let col = if config.headers {
                            ErrorColumn::Name(annex.headers[schema_idx].clone())
                        } else {
                            ErrorColumn::Index(csv_col)
                        };
                        let col_desc = &annex.headers[schema_idx];
                        let msg = format!(
                            "CSV record {} (line {}), column `{col_desc}`: {e}",
                            rec.record, rec.line
                        );
                        return Err(decode_error(
                            strand,
                            DecodeKind::Parse,
                            rec.line,
                            rec.record,
                            col,
                            msg,
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        strand.struct_from_columns(&keys_slot, &values, out)
    })
}

async fn extract_schema_row<'v, 's>(
    strand: &mut Strand<'v, 's>,
    schema: &Value<'v>,
    annex: &SchemaAnnex<'v>,
    row: &Value<'v>,
) -> Result<'v, 's, Vec<String>> {
    let count = annex.headers.len();
    let mut fields = Vec::with_capacity(count);

    with_slots!(strand, |mut keys_slot,
                         mut formatters_slot,
                         mut key,
                         mut val,
                         mut fmt_fn,
                         mut formatted| {
        {
            let cast = annex
                .global
                .types
                .schema
                .cast(schema)
                .expect("schema slot holds Schema");
            with_instance!(strand, cast, |schema_inst| {
                let borrow = schema_inst.borrow(strand)?;
                strand.store(&mut keys_slot, Ref::slot::<0>(&borrow));
                strand.store(&mut formatters_slot, Ref::slot::<2>(&borrow));
            });
        }
        let keys_arr = keys_slot.as_array(strand.vm()).expect("keys is an array");
        let fmt_arr = formatters_slot
            .as_array(strand.vm())
            .expect("formatters is an array");

        for i in 0..count {
            keys_arr.get(strand, i, &mut key)?;
            row.index(strand, &key, &mut val)?;
            fmt_arr.get(strand, i, &mut fmt_fn)?;
            if fmt_fn.is_nil() {
                fields.push(format_cell_value(strand, &val)?);
            } else {
                call!(strand, &fmt_fn, &val, &mut formatted)?;
                let Some(s) = formatted.as_str(strand.vm()) else {
                    return Err(Error::type_error(
                        strand,
                        "schema `format` function must return `Str`",
                    ));
                };
                let text = strand.access(|access| s.as_str(access).to_owned());
                fields.push(text);
            }
        }
        Ok(fields)
    })
}

/// Constructs a pre-compiled `csv.Schema` from keyword column specs.
pub(crate) fn build_schema<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    args: Args<'v, '_>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let mut headers = Vec::new();
    let mut header_index = HashMap::new();

    with_slots!(strand, |mut keys_arr,
                         mut parsers_arr,
                         mut formatters_arr,
                         mut k_slot,
                         mut v_slot| {
        strand.new_array(&mut keys_arr);
        strand.new_array(&mut parsers_arr);
        strand.new_array(&mut formatters_arr);

        let keys = keys_arr.as_array(strand.vm()).expect("just created");
        let parsers = parsers_arr.as_array(strand.vm()).expect("just created");
        let formatters = formatters_arr.as_array(strand.vm()).expect("just created");

        for (pos, arg) in args.enumerate() {
            let (col_sym, spec_val) = match arg {
                Arg::Pos(_) => return Err(Error::unexpected_positional(strand, pos)),
                Arg::Key(sym, val) => (sym, val),
            };
            let col_name = col_sym.as_str(strand.vm()).to_owned();
            let Some(dict) = spec_val.as_dict(strand.vm()) else {
                return Err(Error::type_error(
                    strand,
                    format!("column `{col_name}`: expected a `Dict`"),
                ));
            };

            let mut header_name: Option<String> = None;
            let mut has_parse = false;
            let mut has_format = false;
            let idx = headers.len();
            parsers.push(strand, Nil)?;
            formatters.push(strand, Nil)?;

            let mut pairs = dict.pairs();
            while pairs.next(strand, &mut k_slot, &mut v_slot)? {
                let Some(key_sym) = k_slot.as_sym(strand.vm()) else {
                    return Err(Error::value(
                        strand,
                        format!(
                            "column `{col_name}`: spec keys must be `parse`, `format`, or `header`"
                        ),
                    ));
                };
                if key_sym == global.syms.parse {
                    if has_parse {
                        return Err(Error::value(
                            strand,
                            format!("column `{col_name}`: duplicate `parse` key"),
                        ));
                    }
                    has_parse = true;
                    parsers.set(strand, idx, &v_slot)?;
                } else if key_sym == global.syms.format {
                    if has_format {
                        return Err(Error::value(
                            strand,
                            format!("column `{col_name}`: duplicate `format` key"),
                        ));
                    }
                    has_format = true;
                    formatters.set(strand, idx, &v_slot)?;
                } else if key_sym == global.syms.header {
                    if header_name.is_some() {
                        return Err(Error::value(
                            strand,
                            format!("column `{col_name}`: duplicate `header` key"),
                        ));
                    }
                    let Some(s) = v_slot.as_str(strand.vm()) else {
                        return Err(Error::type_error(
                            strand,
                            format!("column `{col_name}`: `header` must be `Str`"),
                        ));
                    };
                    header_name = Some(strand.access(|access| s.as_str(access).to_owned()));
                } else {
                    let unknown = key_sym.as_str(strand.vm()).to_owned();
                    return Err(Error::value(
                        strand,
                        format!(
                            "column `{col_name}`: unknown spec key `{unknown}` (expected `parse`, `format`, or `header`)"
                        ),
                    ));
                }
            }

            let header = header_name.unwrap_or(col_name);
            if header_index.contains_key(&header) {
                return Err(Error::value(
                    strand,
                    format!("duplicate schema header: `{header}`"),
                ));
            }
            header_index.insert(header.clone(), idx);
            headers.push(header);
            keys.push(strand, col_sym)?;
        }

        if headers.is_empty() {
            return Err(Error::value(
                strand,
                "schema must define at least one column",
            ));
        }

        global.types.schema.create_with_annex(
            strand,
            Schema,
            SchemaAnnex {
                global,
                headers,
                header_index,
            },
            &mut out,
        );
        let cast = global.types.schema.cast(&out).expect("just created");
        with_instance!(strand, cast, |inst| {
            let mut borrow = inst.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<0>(&mut borrow), &keys_arr);
            strand.store(Mut::slot_mut::<1>(&mut borrow), &parsers_arr);
            strand.store(Mut::slot_mut::<2>(&mut borrow), &formatters_arr);
        });
        Ok(())
    })
}

fn parse_schema_read_options<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    args: Args<'v, '_>,
    source_out: Slot<'v, '_>,
) -> Result<'v, 's, ReadConfig> {
    let syms = &global.syms;
    unpack!(
        strand,
        args =>
        source,
        ?(syms.dialect): dialect,
        ?(syms.delimiter): delimiter,
        ?(syms.quote): quote,
        ?(syms.escape): escape,
        ?(syms.comment): comment,
        ?(syms.headers): headers,
        ?(syms.flexible): flexible,
        ?(syms.trim): trim
    );
    let config = parse_read_config(
        strand, global, dialect, delimiter, quote, escape, comment, headers, flexible, trim, true,
    )?;
    strand.store(source_out, &source);
    Ok(config)
}

fn parse_schema_write_options<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    args: Args<'v, '_>,
    target_out: Slot<'v, '_>,
) -> Result<'v, 's, (WriteConfig, bool)> {
    let syms = &global.syms;
    unpack!(
        strand,
        args =>
        target,
        ?(syms.dialect): dialect,
        ?(syms.delimiter): delimiter,
        ?(syms.quote): quote,
        ?(syms.escape): escape,
        ?(syms.headers): headers,
        ?(syms.quote_style): quote_style,
        ?(syms.terminator): terminator
    );
    let config = parse_write_config(
        strand,
        global,
        dialect,
        delimiter,
        quote,
        escape,
        quote_style,
        terminator,
    )?;
    let write_headers = match headers {
        Some(v) => v
            .as_bool(strand)
            .ok_or_else(|| Error::type_error(strand, "headers: expected `Bool`"))?,
        None => true,
    };
    strand.store(target_out, &target);
    Ok((config, write_headers))
}

impl<'v> Object<'v> for Schema {
    const NAME: &'v str = "Schema";
    const MODULE: &'v str = "csv";
    const SLOTS: usize = 3;
    type Annex = SchemaAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("headers", |this, strand, mut out| {
                strand.new_array(&mut out);
                let arr = out.as_array(strand.vm()).expect("just created");
                for h in &this.annex().headers {
                    arr.push(strand, h.as_str())?;
                }
                Ok(())
            })
            .method("read", async move |this, strand, args, mut out| {
                let global = this.annex().global;
                let (read, config) = with_slots!(strand, |mut src| {
                    let config =
                        parse_schema_read_options(strand, &global, args, Slot::reborrow(&mut src))?;
                    let read = take_read(strand, &src)?;
                    (read, config)
                });
                let mut reader = AsyncRecordReader::new(read, config);
                let (col_map, empty) = if reader.config().headers {
                    match reader.next_record(strand, true).await? {
                        Some(hdr_rec) => {
                            (resolve_header_map(strand, &this.annex(), &hdr_rec)?, false)
                        }
                        None => (Vec::new(), true),
                    }
                } else {
                    ((0..this.annex().headers.len()).collect(), false)
                };
                global.types.schema_reader.create_with_annex(
                    strand,
                    SchemaReader {
                        inner: reader,
                        col_map,
                        empty,
                    },
                    SchemaReaderAnnex { global },
                    &mut out,
                );
                let cast = global.types.schema_reader.cast(&out).expect("just created");
                with_instance!(strand, cast, |inst| {
                    let mut borrow = inst.borrow_mut_unwrap();
                    strand.store(Mut::slot_mut::<0>(&mut borrow), this);
                });
                Ok(())
            })
            .method("write", async move |this, strand, args, mut out| {
                let global = this.annex().global;
                let (mut sink, config, write_headers) = with_slots!(strand, |mut dst| {
                    let (config, write_headers) = parse_schema_write_options(
                        strand,
                        &global,
                        args,
                        Slot::reborrow(&mut dst),
                    )?;
                    let sink = take_write(strand, &dst)?;
                    (sink, config, write_headers)
                });
                let mut formatter = RecordFormatter::new(&config);
                if write_headers {
                    formatter
                        .write_row(strand, &mut sink, &this.annex().headers)
                        .await?;
                }
                global.types.schema_writer.create_with_annex(
                    strand,
                    SchemaWriter { sink, formatter },
                    SchemaWriterAnnex { global },
                    &mut out,
                );
                let cast = global.types.schema_writer.cast(&out).expect("just created");
                with_instance!(strand, cast, |inst| {
                    let mut borrow = inst.borrow_mut_unwrap();
                    strand.store(Mut::slot_mut::<0>(&mut borrow), this);
                });
                Ok(())
            })
            .method("decode", async move |this, strand, args, mut out| {
                let global = this.annex().global;
                let (text, config) = with_slots!(strand, |mut src| {
                    let config =
                        parse_schema_read_options(strand, &global, args, Slot::reborrow(&mut src))?;
                    let text = src
                        .as_str(strand.vm())
                        .ok_or_else(|| Error::type_error(strand, "expected `Str`"))?
                        .pin();
                    (text, config)
                });
                let mut input = text.as_bytes();
                let mut parser = RecordParser::new(config);

                strand.new_array(&mut out);
                let rows_arr = out.as_array(strand.vm()).expect("just created");

                let col_map = if parser.config().headers {
                    match parser.next_from_slice(strand, &mut input, true)? {
                        Some(hdr_rec) => resolve_header_map(strand, &this.annex(), &hdr_rec)?,
                        None => return Ok(()),
                    }
                } else {
                    (0..this.annex().headers.len()).collect()
                };

                with_slots!(strand, |mut schema_slot, mut row_slot| {
                    strand.store(&mut schema_slot, this);
                    while let Some(rec) = parser.next_from_slice(strand, &mut input, false)? {
                        decode_schema_record(
                            strand,
                            &schema_slot,
                            &this.annex(),
                            &col_map,
                            parser.config(),
                            &rec,
                            Slot::reborrow(&mut row_slot),
                        )
                        .await?;
                        rows_arr.push(strand, &row_slot)?;
                    }
                    Ok(())
                })
            })
            .method("encode", async move |this, strand, args, out| {
                let global = this.annex().global;
                with_slots!(strand, |mut schema_slot,
                                     mut rows_slot,
                                     mut iter_slot,
                                     mut item_slot| {
                    let (config, write_headers) = parse_schema_write_options(
                        strand,
                        &global,
                        args,
                        Slot::reborrow(&mut rows_slot),
                    )?;
                    let mut formatter = RecordFormatter::new(&config);
                    let mut buf = Vec::new();
                    if write_headers {
                        formatter.format_row_into(&this.annex().headers, &mut buf);
                    }
                    strand.store(&mut schema_slot, this);
                    rows_slot.iter(strand, &mut iter_slot).await?;
                    while iter_slot.next(strand, &mut item_slot).await? {
                        let fields =
                            extract_schema_row(strand, &schema_slot, &this.annex(), &item_slot)
                                .await?;
                        formatter.format_row_into(&fields, &mut buf);
                    }
                    let text = String::from_utf8(buf).expect("CSV output is valid UTF-8");
                    strand.store(out, text.as_str());
                    Ok(())
                })
            })
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(
            strand,
            w,
            "<csv.Schema [{}]>",
            this.annex().headers.join(", ")
        )
    }
}

impl<'v> Object<'v> for SchemaReader {
    const NAME: &'v str = "SchemaReader";
    const MODULE: &'v str = "csv";
    const SLOTS: usize = 1;
    type Annex = SchemaReaderAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            .get("headers", |this, strand, mut out| {
                let global = this.annex().global;
                with_slots!(strand, |mut schema_slot| {
                    {
                        let borrow = this.borrow(strand)?;
                        strand.store(&mut schema_slot, Ref::slot::<0>(&borrow));
                    }
                    let cast = global
                        .types
                        .schema
                        .cast(&schema_slot)
                        .expect("slot 0 is Schema");
                    with_instance!(strand, cast, |schema_inst| {
                        strand.new_array(&mut out);
                        let arr = out.as_array(strand.vm()).expect("just created");
                        for h in &schema_inst.annex().headers {
                            arr.push(strand, h.as_str())?;
                        }
                    });
                    Ok(())
                })
            })
            .get("record", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, borrow.inner.record_count() as i64);
                Ok(())
            })
            .get("line", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, borrow.inner.line() as i64);
                Ok(())
            })
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let global = this.annex().global;
        let (rec, config, col_map) = {
            let mut borrow = this.borrow_mut(strand)?;
            if borrow.empty {
                return Ok(false);
            }
            let config = borrow.inner.config().clone();
            let col_map = borrow.col_map.clone();
            let rec = borrow.inner.next_record(strand, false).await?;
            (rec, config, col_map)
        };
        let Some(rec) = rec else {
            return Ok(false);
        };
        with_slots!(strand, |mut schema_slot| {
            {
                let borrow = this.borrow(strand)?;
                strand.store(&mut schema_slot, Ref::slot::<0>(&borrow));
            }
            let cast = global
                .types
                .schema
                .cast(&schema_slot)
                .expect("slot 0 is Schema");
            with_instance!(strand, cast, |schema_inst| {
                decode_schema_record(
                    strand,
                    &schema_slot,
                    &schema_inst.annex(),
                    &col_map,
                    &config,
                    &rec,
                    out,
                )
                .await?;
            });
            Ok(true)
        })
    }
}

impl<'v> Object<'v> for SchemaWriter {
    const NAME: &'v str = "SchemaWriter";
    const MODULE: &'v str = "csv";
    const SLOTS: usize = 1;
    type Annex = SchemaWriterAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Sink)
            .method("write_row", async move |this, strand, args, _out| {
                unpack!(strand, args => row);
                Self::put(this, strand, row).await
            })
            .method("flush", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                let mut borrow = this.borrow_mut(strand)?;
                use dolang::runtime::io::IoResultExt as _;
                borrow.sink.flush().await.into_do_io(strand)
            })
    }

    async fn sink<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn put<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = this.annex().global;
        let fields = with_slots!(strand, |mut schema_slot| {
            {
                let borrow = this.borrow(strand)?;
                strand.store(&mut schema_slot, Ref::slot::<0>(&borrow));
            }
            let cast = global
                .types
                .schema
                .cast(&schema_slot)
                .expect("slot 0 is Schema");
            with_instance!(strand, cast, |schema_inst| {
                extract_schema_row(strand, &schema_slot, &schema_inst.annex(), &value).await?
            })
        });
        let mut borrow = this.borrow_mut(strand)?;
        let SchemaWriter { sink, formatter } = &mut *borrow;
        formatter.write_row(strand, sink, &fields).await
    }
}

impl<'v> Object<'v> for NullableFn {
    const NAME: &'v str = "Nullable";
    const MODULE: &'v str = "csv";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn call<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => input);
        let Some(s) = input.as_str(strand.vm()) else {
            return Err(Error::type_error(strand, "expected `Str`"));
        };
        let is_empty = strand.access(|access| s.as_str(access).is_empty());
        if is_empty {
            strand.store(out, Nil);
            return Ok(());
        }
        with_slots!(strand, |mut parse_fn| {
            {
                let borrow = this.borrow(strand)?;
                strand.store(&mut parse_fn, Ref::slot::<0>(&borrow));
            }
            call!(strand, &parse_fn, &input, out)
        })
    }
}
