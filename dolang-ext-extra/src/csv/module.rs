use std::collections::HashMap;

use dolang::runtime::{
    AllocExt, Args, Instance, Object, Slot, State, Strand, Value,
    error::{Error, Result},
    io::{IoResultExt as _, Write},
    object::{Mut, TypeBuilder},
    unpack,
    value::{Nil, TypeObject, View},
    vm::Register,
    with_instance, with_slots,
};
use futures::io::AsyncWriteExt as _;

use crate::csv::{
    config::{ReadConfig, WriteConfig, parse_read_config, parse_write_config},
    engine::{
        AsyncRecordReader, DecodedRecord, RecordFormatter, RecordParser, take_read, take_write,
    },
    global::Global,
    schema::build_schema,
};

/// Formats a Do scalar value as a CSV field string.
pub(crate) fn format_cell_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, String> {
    match value.view(strand.vm()) {
        View::Nil => Ok(String::new()),
        View::Str(s) => Ok(strand.access(|access| s.as_str(access).to_owned())),
        View::Sym(sym) => Ok(sym.as_str(strand.vm()).to_owned()),
        View::Int(i) => Ok(i.to_string()),
        View::Float(f) => Ok(f.to_string()),
        View::Bool(b) => Ok(if b { "true" } else { "false" }.to_owned()),
        _ => Err(Error::type_error(
            strand,
            "CSV field must be `Str`, `Sym`, `Int`, `Float`, `Bool`, or `nil`",
        )),
    }
}

fn format_key_str<'v, 's>(strand: &mut Strand<'v, 's>, key: &Value<'v>) -> Result<'v, 's, String> {
    match key.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|access| s.as_str(access).to_owned())),
        View::Sym(sym) => Ok(sym.as_str(strand.vm()).to_owned()),
        _ => Err(Error::type_error(
            strand,
            "CSV row key must be `Str` or `Sym`",
        )),
    }
}

fn store_decoded_row<'v, 's>(
    strand: &mut Strand<'v, 's>,
    headers: Option<&[String]>,
    rec: &DecodedRecord,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    match headers {
        None => {
            strand.new_array(&mut out);
            let arr = out.as_array(strand.vm()).expect("just created");
            for field in &rec.fields {
                arr.push(strand, field.as_str())?;
            }
            Ok(())
        }
        Some(hdrs) => {
            strand.new_dict(&mut out);
            let dict = out.as_dict(strand.vm()).expect("just created");
            with_slots!(strand, |mut k, mut v| {
                for (i, hdr) in hdrs.iter().enumerate() {
                    let field = rec.fields.get(i).map(String::as_str).unwrap_or("");
                    strand.store(&mut k, hdr.as_str());
                    strand.store(&mut v, field);
                    dict.insert(strand, &k, &v, false)?;
                }
                Ok(())
            })
        }
    }
}

fn parse_headers_list<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Option<Vec<String>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_nil() {
        return Ok(None);
    }
    let mut out = Vec::new();
    match value.view(strand.vm()) {
        View::Array(arr) => {
            let len = arr.len(strand)?;
            with_slots!(strand, |mut elem| {
                for i in 0..len {
                    arr.get(strand, i, &mut elem)?;
                    out.push(format_key_str(strand, &elem)?);
                }
            });
            Ok(Some(out))
        }
        View::Tuple(tup) => {
            let len = tup.len();
            with_slots!(strand, |mut elem| {
                for i in 0..len {
                    tup.get(strand, i, &mut elem)?;
                    out.push(format_key_str(strand, &elem)?);
                }
            });
            Ok(Some(out))
        }
        _ => Err(Error::type_error(
            strand,
            "headers: expected an array or tuple of `Str` or `Sym`",
        )),
    }
}

/// Extracts fields from a row (`Array`, `Tuple`, `Dict`, or `Struct`).
///
/// When `headers` is `None` and the row is a `Dict` or `Struct`, infers headers
/// from the row's keys, stores them in `*headers`, and returns `true` to indicate
/// that a header row should be emitted before the data row.
fn extract_row<'v, 's>(
    strand: &mut Strand<'v, 's>,
    row: &Value<'v>,
    headers: &mut Option<Vec<String>>,
) -> Result<'v, 's, (bool, Vec<String>)> {
    match row.view(strand.vm()) {
        View::Array(arr) => {
            let len = arr.len(strand)?;
            let mut fields = Vec::with_capacity(len);
            with_slots!(strand, |mut elem| {
                for i in 0..len {
                    arr.get(strand, i, &mut elem)?;
                    fields.push(format_cell_value(strand, &elem)?);
                }
            });
            Ok((false, fields))
        }
        View::Tuple(tup) => {
            let len = tup.len();
            let mut fields = Vec::with_capacity(len);
            with_slots!(strand, |mut elem| {
                for i in 0..len {
                    tup.get(strand, i, &mut elem)?;
                    fields.push(format_cell_value(strand, &elem)?);
                }
            });
            Ok((false, fields))
        }
        View::Dict(dict) => {
            let mut pairs_vec = Vec::new();
            let mut pairs = dict.pairs();
            with_slots!(strand, |mut k, mut v| {
                while pairs.next(strand, &mut k, &mut v)? {
                    let key = format_key_str(strand, &k)?;
                    let val = format_cell_value(strand, &v)?;
                    pairs_vec.push((key, val));
                }
            });
            Ok(map_pairs_to_row(headers, pairs_vec))
        }
        View::Struct(st) => {
            let mut pairs_vec = Vec::new();
            let mut pairs = st.pairs();
            with_slots!(strand, |mut k, mut v| {
                while pairs.next(strand, &mut k, &mut v)? {
                    let key = format_key_str(strand, &k)?;
                    let val = format_cell_value(strand, &v)?;
                    pairs_vec.push((key, val));
                }
            });
            Ok(map_pairs_to_row(headers, pairs_vec))
        }
        _ => Err(Error::type_error(
            strand,
            "expected an `Array`, `Tuple`, `Dict`, or `Struct` row",
        )),
    }
}

fn map_pairs_to_row(
    headers: &mut Option<Vec<String>>,
    pairs: Vec<(String, String)>,
) -> (bool, Vec<String>) {
    if let Some(hdrs) = headers.as_ref() {
        let mut by_key: HashMap<String, String> = HashMap::with_capacity(pairs.len());
        for (k, v) in pairs {
            by_key.insert(k, v);
        }
        let fields = hdrs
            .iter()
            .map(|h| by_key.get(h).cloned().unwrap_or_default())
            .collect();
        (false, fields)
    } else {
        let mut hdrs = Vec::with_capacity(pairs.len());
        let mut fields = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            hdrs.push(k);
            fields.push(v);
        }
        *headers = Some(hdrs);
        (true, fields)
    }
}

/// `csv.Reader`: streaming CSV/TSV iterator yielding `Array[Str]` or `Dict[Str, Str]`.
pub(crate) struct Reader {
    inner: AsyncRecordReader,
    headers: Option<Vec<String>>,
    empty: bool,
}

impl<'v> Object<'v> for Reader {
    const NAME: &'v str = "Reader";
    const MODULE: &'v str = "csv";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            .get("headers", |this, strand, mut out| {
                let borrow = this.borrow(strand)?;
                match &borrow.headers {
                    None => strand.store(out, Nil),
                    Some(hdrs) => {
                        strand.new_array(&mut out);
                        let arr = out.as_array(strand.vm()).expect("just created");
                        for h in hdrs {
                            arr.push(strand, h.as_str())?;
                        }
                    }
                }
                Ok(())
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
        let (rec, headers) = {
            let mut borrow = this.borrow_mut(strand)?;
            if borrow.empty {
                return Ok(false);
            }
            let rec = borrow.inner.next_record(strand, false).await?;
            let headers = borrow.headers.clone();
            (rec, headers)
        };
        let Some(rec) = rec else {
            return Ok(false);
        };
        store_decoded_row(strand, headers.as_deref(), &rec, out)?;
        Ok(true)
    }
}

/// `csv.Writer`: streaming CSV/TSV sink writing rows to an `Io`.
pub(crate) struct Writer {
    sink: Box<dyn Write>,
    formatter: RecordFormatter,
    headers: Option<Vec<String>>,
}

impl<'v> Object<'v> for Writer {
    const NAME: &'v str = "Writer";
    const MODULE: &'v str = "csv";
    type Annex = ();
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
        let mut borrow = this.borrow_mut(strand)?;
        let Writer {
            sink,
            formatter,
            headers,
        } = &mut *borrow;
        let (emit_headers, fields) = extract_row(strand, &value, headers)?;
        if emit_headers && let Some(hdrs) = headers.as_deref() {
            formatter.write_row(strand, sink, hdrs).await?;
        }
        formatter.write_row(strand, sink, &fields).await
    }
}

fn parse_top_read_args<'v, 's>(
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
        strand, global, dialect, delimiter, quote, escape, comment, headers, flexible, trim, false,
    )?;
    strand.store(source_out, &source);
    Ok(config)
}

fn parse_top_write_args<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    args: Args<'v, '_>,
    target_out: Slot<'v, '_>,
) -> Result<'v, 's, (WriteConfig, Option<Vec<String>>)> {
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
    let headers = parse_headers_list(strand, headers)?;
    strand.store(target_out, &target);
    Ok((config, headers))
}

pub(crate) fn configure<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("csv")
        .value("DecodeError", global.types.decode_error)
        .value("Reader", global.types.reader)
        .value("Writer", global.types.writer)
        .value("Schema", global.types.schema)
        .value("SchemaReader", global.types.schema_reader)
        .value("SchemaWriter", global.types.schema_writer)
        .function("read", async move |strand, args, out| {
            let (read, config) = with_slots!(strand, |mut src| {
                let config = parse_top_read_args(strand, &global, args, Slot::reborrow(&mut src))?;
                let read = take_read(strand, &src)?;
                (read, config)
            });
            let mut reader = AsyncRecordReader::new(read, config);
            let (headers, empty) = if reader.config().headers {
                match reader.next_record(strand, true).await? {
                    Some(hdr_rec) => (Some(hdr_rec.fields), false),
                    None => (None, true),
                }
            } else {
                (None, false)
            };
            global.types.reader.create(
                strand,
                Reader {
                    inner: reader,
                    headers,
                    empty,
                },
                out,
            );
            Ok(())
        })
        .function("write", async move |strand, args, out| {
            let (mut sink, config, headers) = with_slots!(strand, |mut dst| {
                let (config, headers) =
                    parse_top_write_args(strand, &global, args, Slot::reborrow(&mut dst))?;
                let sink = take_write(strand, &dst)?;
                (sink, config, headers)
            });
            let mut formatter = RecordFormatter::new(&config);
            if let Some(hdrs) = headers.as_deref() {
                formatter.write_row(strand, &mut sink, hdrs).await?;
            }
            global.types.writer.create(
                strand,
                Writer {
                    sink,
                    formatter,
                    headers,
                },
                out,
            );
            Ok(())
        })
        .function("decode", async move |strand, args, mut out| {
            let (text, config) = with_slots!(strand, |mut src| {
                let config = parse_top_read_args(strand, &global, args, Slot::reborrow(&mut src))?;
                let text = src
                    .as_str(strand.vm())
                    .ok_or_else(|| Error::type_error(strand, "expected `Str`"))?
                    .pin();
                (text, config)
            });
            let mut input = text.as_bytes();
            let use_headers = config.headers;
            let mut parser = RecordParser::new(config);

            strand.new_array(&mut out);
            let rows_arr = out.as_array(strand.vm()).expect("just created");

            let headers = if use_headers {
                match parser.next_from_slice(strand, &mut input, true)? {
                    Some(hdr_rec) => Some(hdr_rec.fields),
                    None => return Ok(()),
                }
            } else {
                None
            };

            with_slots!(strand, |mut row_slot| {
                while let Some(rec) = parser.next_from_slice(strand, &mut input, false)? {
                    store_decoded_row(
                        strand,
                        headers.as_deref(),
                        &rec,
                        Slot::reborrow(&mut row_slot),
                    )?;
                    rows_arr.push(strand, &row_slot)?;
                }
                Ok(())
            })
        })
        .function("encode", async move |strand, args, out| {
            with_slots!(strand, |mut rows_slot, mut iter_slot, mut item_slot| {
                let (config, mut headers) =
                    parse_top_write_args(strand, &global, args, Slot::reborrow(&mut rows_slot))?;
                let mut formatter = RecordFormatter::new(&config);
                let mut buf = Vec::new();
                if let Some(hdrs) = headers.as_deref() {
                    formatter.format_row_into(hdrs, &mut buf);
                }

                rows_slot.iter(strand, &mut iter_slot).await?;
                while iter_slot.next(strand, &mut item_slot).await? {
                    let (emit_headers, fields) = extract_row(strand, &item_slot, &mut headers)?;
                    if emit_headers && let Some(hdrs) = headers.as_deref() {
                        formatter.format_row_into(hdrs, &mut buf);
                    }
                    formatter.format_row_into(&fields, &mut buf);
                }
                let text = String::from_utf8(buf).expect("CSV output is valid UTF-8");
                strand.store(out, text.as_str());
                Ok(())
            })
        })
        .function("schema", async move |strand, args, out| {
            build_schema(strand, global, args, out)
        })
        .function("nullable", async move |strand, args, mut out| {
            unpack!(strand, args => parse_fn);
            global
                .types
                .nullable_fn
                .create(strand, crate::csv::schema::NullableFn, &mut out);
            let cast = global.types.nullable_fn.cast(&out).expect("just created");
            with_instance!(strand, cast, |inst| {
                let mut borrow = inst.borrow_mut_unwrap();
                strand.store(Mut::slot_mut::<0>(&mut borrow), &parse_fn);
            });
            Ok(())
        })
        .function("bool", async move |strand, args, out| {
            unpack!(strand, args => input);
            let Some(s) = input.as_str(strand.vm()) else {
                return Err(Error::type_error(strand, "expected `Str`"));
            };
            let text = strand.access(|access| s.as_str(access).to_owned());
            if text.eq_ignore_ascii_case("true") {
                strand.store(out, true);
                Ok(())
            } else if text.eq_ignore_ascii_case("false") {
                strand.store(out, false);
                Ok(())
            } else {
                Err(Error::value(
                    strand,
                    format!("invalid boolean: `{text}` (expected `true` or `false`)"),
                ))
            }
        })
        .commit();
}
