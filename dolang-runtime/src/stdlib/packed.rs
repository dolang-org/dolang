//! The `packed` module: fixed binary layouts.
//!
//! [`Layout`] holds the compiled items of a `packed.layout` call in its annex: where each
//! named item sits in a record and how its bytes are read. Padding has no item of its own;
//! it only moves the offsets of the items after it, and encoding leaves it zero. The names
//! are symbols a script may have made at runtime, so an array in slot 0 keeps them alive,
//! in item order.
//!
//! A record is encoded whole into a scratch buffer before any of it is written, and a
//! stream is read for exactly one record, so a layout keeps no buffer of its own. A stream
//! is taken as `io.copy` takes its ends: a native handle, or a stream served through its
//! `Io` methods, which gets one `read` or `write` on the calling strand.

use futures::io::AsyncReadExt as _;

use super::io::{
    copy::{take, write_native},
    write_zero,
};
use crate::{
    arg::{Arg, Args},
    error::{Error, Result},
    gc::with_pin,
    io::{IoCaps, IoResultExt as _},
    method,
    object::{
        io::{read_bounded, written},
        native::{Instance, Mut, Object, Ref, Type, TypeBuilder},
        structure::Struct,
    },
    strand::Strand,
    sym::{self, Sym},
    unpack,
    value::{Slot, TypeObject, Value},
    vm::{AllocExt, Builder, StateTag},
    with_instance, with_slots,
};

/// How an item's bytes are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Bytes,
    Int { signed: bool },
    Float,
}

/// Why a value doesn't encode as an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// The value is of the wrong type; holds the type expected.
    Type(&'static str),
    /// The value doesn't fit; holds the condition.
    Range(&'static str),
}

/// A named item of a layout.
struct Field {
    name: sym::Tag,
    kind: Kind,
    offset: usize,
    width: usize,
    little: bool,
}

/// Writes `value` as an integer filling `dst`, or returns `false` if it doesn't fit.
fn put_int(dst: &mut [u8], value: i128, signed: bool, little: bool) -> bool {
    let bits = dst.len() * 8;
    let (min, max) = if signed {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    } else {
        (0, (1i128 << bits) - 1)
    };
    if !(min..=max).contains(&value) {
        return false;
    }
    dst.copy_from_slice(&value.to_le_bytes()[..dst.len()]);
    if !little {
        dst.reverse();
    }
    true
}

/// Reads the integer filling `src`.
fn get_int(src: &[u8], signed: bool, little: bool) -> i128 {
    let mut raw = [0; 8];
    raw[..src.len()].copy_from_slice(src);
    if !little {
        raw[..src.len()].reverse();
    }
    let raw = u64::from_le_bytes(raw);
    if signed {
        let shift = 64 - src.len() * 8;
        i128::from(((raw << shift) as i64) >> shift)
    } else {
        i128::from(raw)
    }
}

/// Writes `value` as a float filling `dst`, or returns `false` if it is finite but too
/// large for the width.
fn put_float(dst: &mut [u8], value: f64, little: bool) -> bool {
    if dst.len() == 4 {
        let narrow = value as f32;
        if value.is_finite() && !narrow.is_finite() {
            return false;
        }
        dst.copy_from_slice(&narrow.to_le_bytes());
    } else {
        dst.copy_from_slice(&value.to_le_bytes());
    }
    if !little {
        dst.reverse();
    }
    true
}

/// Reads the float filling `src`.
fn get_float(src: &[u8], little: bool) -> f64 {
    let mut raw = [0; 8];
    raw[..src.len()].copy_from_slice(src);
    if !little {
        raw[..src.len()].reverse();
    }
    if src.len() == 4 {
        f64::from(f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    } else {
        f64::from_le_bytes(raw)
    }
}

/// The compiled items of a layout.
pub(crate) struct LayoutAnnex {
    fields: Vec<Field>,
    /// Bytes in a record, padding included.
    size: usize,
}

/// `packed.Layout`. Slot 0 holds an array of the items' names.
pub(crate) struct Layout;

/// The iterator `Layout.records` returns. Slot 0 holds the layout and
/// slot 1 the stream.
pub(crate) struct Records;

pub(crate) struct Types<'v> {
    layout: Type<'v, Layout>,
    records: Type<'v, Records>,
}

/// Tags the lazy setup of the `packed` module.
struct PackedTag;

impl StateTag for PackedTag {
    type State<'v> = Types<'v>;
}

/// The error for a value that doesn't encode as the item at `index`, which names the item.
fn fault_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    names: &Value<'v>,
    index: usize,
    fault: Fault,
) -> Error<'v, 's> {
    let name = with_slots!(strand, |mut name| {
        let names = names.as_array(strand.vm()).expect("names are an array");
        // The array is never shared, so it is never borrowed mutably
        let _ = names.get(strand, index, &mut name);
        let vm = strand.vm();
        name.as_sym(vm)
            .map(|name| name.as_str(vm).to_owned())
            .unwrap_or_default()
    });
    match fault {
        Fault::Type(expected) => {
            Error::type_error(strand, format!("`{name}`: expected `{expected}`"))
        }
        Fault::Range(condition) => Error::value(strand, format!("`{name}`: {condition}")),
    }
}

/// Encodes `value` as `field` into the record `record`.
fn put<'v>(
    strand: &mut Strand<'v, '_>,
    field: &Field,
    value: &Value<'v>,
    record: &mut [u8],
) -> std::result::Result<(), Fault> {
    let dst = &mut record[field.offset..field.offset + field.width];
    match field.kind {
        Kind::Int { signed } => {
            let value = value.as_int(strand).ok_or(Fault::Type("Int"))?;
            if !put_int(dst, value, signed, field.little) {
                return Err(Fault::Range("integer out of range"));
            }
        }
        Kind::Float => {
            let value = value.as_f64(strand).ok_or(Fault::Type("Float"))?;
            if !put_float(dst, value, field.little) {
                return Err(Fault::Range("float out of range"));
            }
        }
        Kind::Bytes => {
            let bytes = value.as_bin(strand.vm()).ok_or(Fault::Type("Bin"))?;
            if bytes.len() != dst.len() {
                return Err(Fault::Range("wrong number of bytes"));
            }
            strand.access(|access| dst.copy_from_slice(bytes.as_slice(access)));
        }
    }
    Ok(())
}

/// Encodes a record from `args`: a key argument for each item, or one positional source
/// that is indexed by each item's name.
fn encode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    layout: &LayoutAnnex,
    names: &Value<'v>,
    args: Args<'v, '_>,
) -> Result<'v, 's, Vec<u8>> {
    let mut record = vec![0; layout.size];
    let mut seen = vec![false; layout.fields.len()];
    with_slots!(strand, |mut source, mut name, mut value| {
        let mut sourced = false;
        let mut keyed = false;
        for (position, arg) in args.enumerate() {
            match arg {
                Arg::Pos(arg) => {
                    if sourced || keyed {
                        return Err(Error::unexpected_positional(strand, position));
                    }
                    strand.store(&mut source, &*arg);
                    sourced = true;
                }
                Arg::Key(key, arg) => {
                    let found = layout.fields.iter().position(|f| f.name == key.tag());
                    let Some(index) = found.filter(|_| !sourced) else {
                        return Err(Error::unexpected_key(strand, key));
                    };
                    put(strand, &layout.fields[index], &arg, &mut record)
                        .map_err(|fault| fault_error(strand, names, index, fault))?;
                    seen[index] = true;
                    keyed = true;
                }
            }
        }
        let array = names.as_array(strand.vm()).expect("names are an array");
        if sourced {
            for (index, field) in layout.fields.iter().enumerate() {
                array.get(strand, index, &mut name)?;
                source.index(strand, &name, &mut value)?;
                put(strand, field, &value, &mut record)
                    .map_err(|fault| fault_error(strand, names, index, fault))?;
            }
        } else if let Some(index) = seen.iter().position(|seen| !seen) {
            array.get(strand, index, &mut name)?;
            return Err(Error::missing_key(strand, &name));
        }
        Ok(record)
    })
}

/// Decodes `record`, a whole record, into a struct in `out`.
fn decode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    layout: &LayoutAnnex,
    names: &Value<'v>,
    record: &[u8],
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    with_slots!(strand, |mut values| {
        strand.new_array(&mut values);
        let array = values.as_array(strand.vm()).expect("just created");
        for field in &layout.fields {
            let src = &record[field.offset..field.offset + field.width];
            match field.kind {
                Kind::Int { signed } => array.push(strand, get_int(src, signed, field.little))?,
                Kind::Float => array.push(strand, get_float(src, field.little))?,
                Kind::Bytes => array.push(strand, src)?,
            }
        }
        Struct::from_columns(strand, names, &values, out)
    })
}

/// Reads one record from `stream` and decodes it into `out`. Returns `false`, storing
/// nothing, if the stream is at its end.
async fn read<'v, 's>(
    strand: &mut Strand<'v, 's>,
    layout: &LayoutAnnex,
    names: &Value<'v>,
    stream: &Value<'v>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, bool> {
    let size = layout.size;
    let got = match take(strand, stream, "stream", IoCaps::READ)? {
        Some(mut reader) => {
            let mut record = vec![0; size];
            let mut got = 0;
            while got < size {
                let read = reader.read(&mut record[got..]).await.into_do_io(strand)?;
                if read == 0 {
                    break;
                }
                got += read;
            }
            if got == size {
                decode(strand, layout, names, &record, Slot::reborrow(&mut out))?;
            }
            got
        }
        None => {
            with_slots!(strand, |mut chunk| {
                let method = Sym::well_known(sym::READ);
                read_bounded(strand, stream, method, size, Slot::reborrow(&mut chunk)).await?;
                let record = chunk
                    .as_bin(strand.vm())
                    .expect("read_bounded checks for `Bin`")
                    .pin();
                if record.len() == size {
                    decode(strand, layout, names, &record, Slot::reborrow(&mut out))?;
                }
                record.len()
            })
        }
    };
    if got == size {
        Ok(true)
    } else if got == 0 {
        Ok(false)
    } else {
        Err(Error::data(strand, "stream ended inside a record"))
    }
}

/// Writes `record` to `stream` and returns the count written, which is short only at the
/// end of a bounded output.
async fn write<'v, 's>(
    strand: &mut Strand<'v, 's>,
    stream: &Value<'v>,
    record: &[u8],
) -> Result<'v, 's, usize> {
    let binbuf = strand.builtin_types().binbuf;
    if let Some(buf) = stream.downcast_native(strand, binbuf) {
        return with_pin!(strand, buf, |buf| {
            let mut buf = buf.borrow_mut().ok_or_else(|| Error::conflict(strand))?;
            buf.spare(strand, record.len()).extend(strand, record);
            Ok(record.len())
        });
    }
    match take(strand, stream, "stream", IoCaps::WRITE)? {
        Some(mut writer) => {
            let wrote = write_native(&mut writer, record).await;
            let wrote = wrote.into_do_io(strand)?;
            if wrote == 0 && !record.is_empty() {
                return Err(write_zero(strand));
            }
            Ok(wrote)
        }
        None => {
            with_slots!(strand, |mut piece, mut count| {
                let method = Sym::well_known(sym::WRITE);
                strand.store(&mut piece, record);
                method!(strand, stream, method, &piece, &mut count)?;
                written(strand, method, &count, record.len())
            })
        }
    }
}

/// Stores the array of `layout`'s item names into `names`.
fn load_names<'v, 's>(
    strand: &mut Strand<'v, 's>,
    layout: &Instance<'v, '_, Layout>,
    names: &mut Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let borrow = layout.borrow(strand)?;
    strand.store(names, Ref::slot::<0>(&borrow));
    Ok(())
}

impl<'v> Object<'v> for Layout {
    const NAME: &'v str = "Layout";
    const MODULE: &'v str = "packed";
    const SLOTS: usize = 1;
    type Annex = LayoutAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("size", |this, strand, out| {
                strand.store(out, this.annex().size);
                Ok(())
            })
            .method_with_slots("decode", async |this, strand, args, out, [mut names]| {
                unpack!(strand, args => data);
                load_names(strand, &this, &mut names)?;
                let layout = this.annex();
                let Some(record) = data.as_bin(strand.vm()) else {
                    return Err(Error::type_error(strand, "expected `Bin`"));
                };
                let record = record.pin();
                if record.len() != layout.size {
                    let message = format!("expected {} bytes, found {}", layout.size, record.len());
                    return Err(Error::data(strand, message));
                }
                decode(strand, &layout, &names, &record, out)
            })
            .method_with_slots("encode", async |this, strand, args, out, [mut names]| {
                load_names(strand, &this, &mut names)?;
                let record = encode(strand, &this.annex(), &names, args)?;
                strand.store(out, &record[..]);
                Ok(())
            })
            .method_with_slots("read", async |this, strand, args, out, [mut names]| {
                unpack!(strand, args => stream);
                load_names(strand, &this, &mut names)?;
                let layout = this.annex();
                // A record of no bytes is read without asking the stream for any
                if layout.size == 0 {
                    return decode(strand, &layout, &names, &[], out);
                }
                if !read(strand, &layout, &names, &stream, out).await? {
                    return Err(Error::data(strand, "stream ended before a record"));
                }
                Ok(())
            })
            .method_with_slots("write", async |this, strand, args, out, [mut names]| {
                unpack!(strand, args => stream, ...rest);
                load_names(strand, &this, &mut names)?;
                let record = encode(strand, &this.annex(), &names, rest)?;
                let wrote = write(strand, &stream, &record).await?;
                strand.store(out, wrote);
                Ok(())
            })
            .method("records", async |this, strand, args, mut out| {
                unpack!(strand, args => stream);
                if this.annex().size == 0 {
                    return Err(Error::value(strand, "layout has no bytes"));
                }
                take(strand, &stream, "stream", IoCaps::READ)?;
                let records = strand.vm().state::<PackedTag>().records;
                records.create(strand, Records, &mut out);
                with_instance!(strand, records.cast(&out).unwrap(), |records| {
                    let mut borrow = records.borrow_mut_unwrap();
                    strand.store(Mut::slot_mut::<0>(&mut borrow), this);
                    strand.store(Mut::slot_mut::<1>(&mut borrow), &stream);
                });
                Ok(())
            })
    }
}

impl<'v> Object<'v> for Records {
    const NAME: &'v str = "Records";
    const MODULE: &'v str = "packed";
    const SLOTS: usize = 2;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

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
        with_slots!(strand, |mut layout, mut stream, mut names| {
            {
                let borrow = this.borrow(strand)?;
                strand.store(&mut layout, Ref::slot::<0>(&borrow));
                strand.store(&mut stream, Ref::slot::<1>(&borrow));
            }
            let ty = strand.vm().state::<PackedTag>().layout;
            with_instance!(strand, ty.cast(&layout).unwrap(), |layout| {
                load_names(strand, &layout, &mut names)?;
                read(strand, &layout.annex(), &names, &stream, out).await
            })
        })
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iter)
    }
}

/// The symbols of `packed.layout`'s items.
struct Syms<'v> {
    name: Sym<'v, 'v>,
    ty: Sym<'v, 'v>,
    len: Sym<'v, 'v>,
    order: Sym<'v, 'v>,
    pad: Sym<'v, 'v>,
    big: Sym<'v, 'v>,
    little: Sym<'v, 'v>,
    bytes: Sym<'v, 'v>,
    /// The types of fixed width, with their widths.
    scalars: Vec<(Sym<'v, 'v>, Kind, usize)>,
}

/// The byte order `value` names: whether it is little-endian.
fn order_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    syms: &Syms<'v>,
    value: &Value<'v>,
) -> Result<'v, 's, bool> {
    match value.as_sym(strand.vm()) {
        Some(order) if order == syms.big => Ok(false),
        Some(order) if order == syms.little => Ok(true),
        Some(_) => Err(Error::value(
            strand,
            "`order` must be `:BIG:` or `:LITTLE:`",
        )),
        None => Err(Error::type_error(strand, "expected `Sym` for `order`")),
    }
}

/// A count of bytes given as the value of `key` in the item at `position`.
fn count_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    position: usize,
    key: &str,
) -> Result<'v, 's, usize> {
    let Some(count) = value.as_int(strand) else {
        let message = format!("item {position}: expected `Int` for `{key}`");
        return Err(Error::type_error(strand, message));
    };
    usize::try_from(count)
        .ok()
        .filter(|&count| count <= isize::MAX as usize)
        .ok_or_else(|| Error::value(strand, format!("item {position}: `{key}` out of range")))
}

/// `packed.layout`: compiles the items in `args` into a [`Layout`].
fn layout<'v, 's>(
    strand: &mut Strand<'v, 's>,
    syms: &Syms<'v>,
    args: Args<'v, '_>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let order = syms.order;
    unpack!(strand, args => :order, *items);
    let little = order_arg(strand, syms, &order)?;
    let mut fields: Vec<Field> = Vec::new();
    let mut size = 0usize;
    with_slots!(strand, |mut names,
                         mut key,
                         mut value,
                         mut name,
                         mut ty,
                         mut len,
                         mut own,
                         mut pad| {
        strand.new_array(&mut names);
        for (position, item) in items.enumerate() {
            let Some(dict) = item.as_dict(strand.vm()) else {
                let message = format!("item {position}: expected `Dict`");
                return Err(Error::type_error(strand, message));
            };
            let mut has = [false; 5];
            let mut pairs = dict.pairs();
            while pairs.next(strand, &mut key, &mut value)? {
                let known = [syms.name, syms.ty, syms.len, syms.order, syms.pad];
                let found = key
                    .as_sym(strand.vm())
                    .and_then(|key| known.iter().position(|known| *known == key));
                let Some(found) = found else {
                    let message = format!("item {position}: unexpected key");
                    return Err(Error::value(strand, message));
                };
                let slot = match found {
                    0 => &mut name,
                    1 => &mut ty,
                    2 => &mut len,
                    3 => &mut own,
                    _ => &mut pad,
                };
                strand.store(slot, &value);
                has[found] = true;
            }
            let [has_name, has_ty, has_len, has_own, has_pad] = has;
            let invalid = |strand: &mut Strand<'v, 's>, condition: &str| {
                Error::value(strand, format!("item {position}: {condition}"))
            };
            let width = if has_pad {
                if has_name || has_ty || has_len || has_own {
                    return Err(invalid(strand, "padding takes only `pad`"));
                }
                count_arg(strand, &pad, position, "pad")?
            } else {
                if !has_name || !has_ty {
                    return Err(invalid(strand, "expected `name` and `type`, or `pad`"));
                }
                let vm = strand.vm();
                let Some(name_sym) = name.as_sym(vm) else {
                    let message = format!("item {position}: expected `Sym` for `name`");
                    return Err(Error::type_error(strand, message));
                };
                let Some(ty_sym) = ty.as_sym(vm) else {
                    let message = format!("item {position}: expected `Sym` for `type`");
                    return Err(Error::type_error(strand, message));
                };
                let tag = name_sym.tag();
                if fields.iter().any(|field| field.name == tag) {
                    return Err(invalid(strand, "repeated name"));
                }
                let (kind, width) = if ty_sym == syms.bytes {
                    if !has_len || has_own {
                        return Err(invalid(strand, "`:BYTES:` takes `len` and no `order`"));
                    }
                    (Kind::Bytes, count_arg(strand, &len, position, "len")?)
                } else {
                    let scalar = syms.scalars.iter().find(|(sym, ..)| *sym == ty_sym);
                    let Some(&(_, kind, width)) = scalar else {
                        return Err(invalid(strand, "unknown type"));
                    };
                    if has_len {
                        return Err(invalid(strand, "only `:BYTES:` takes `len`"));
                    }
                    (kind, width)
                };
                let little = if has_own {
                    order_arg(strand, syms, &own)?
                } else {
                    little
                };
                fields.push(Field {
                    name: tag,
                    kind,
                    offset: size,
                    width,
                    little,
                });
                let array = names.as_array(strand.vm()).expect("just created");
                array.push(strand, &name)?;
                width
            };
            size = size
                .checked_add(width)
                .filter(|&size| size <= isize::MAX as usize)
                .ok_or_else(|| Error::value(strand, "layout too large"))?;
        }
        let ty = strand.vm().state::<PackedTag>().layout;
        ty.create_with_annex(strand, Layout, LayoutAnnex { fields, size }, &mut out);
        with_instance!(strand, ty.cast(&out).unwrap(), |layout| {
            let mut borrow = layout.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<0>(&mut borrow), &names);
        });
        Ok(())
    })
}

pub(crate) fn configure<'v>(builder: &mut Builder<'v>) {
    builder.lazy::<PackedTag>(&["packed"], |reg| {
        let layout_type = reg.register_type::<Layout>();
        let records = reg.register_type::<Records>();
        reg.register_state::<PackedTag>(Types {
            layout: layout_type,
            records,
        });
        let int = |signed| Kind::Int { signed };
        let scalars = [
            ("U8", int(false), 1),
            ("U16", int(false), 2),
            ("U32", int(false), 4),
            ("U64", int(false), 8),
            ("I8", int(true), 1),
            ("I16", int(true), 2),
            ("I32", int(true), 4),
            ("I64", int(true), 8),
            ("F32", Kind::Float, 4),
            ("F64", Kind::Float, 8),
        ];
        let syms = Syms {
            name: reg.sym("name"),
            ty: reg.sym("type"),
            len: reg.sym("len"),
            order: reg.sym("order"),
            pad: reg.sym("pad"),
            big: reg.sym("BIG"),
            little: reg.sym("LITTLE"),
            bytes: reg.sym("BYTES"),
            scalars: scalars
                .into_iter()
                .map(|(name, kind, width)| (reg.sym(name), kind, width))
                .collect(),
        };
        reg.module("packed")
            .value("Layout", layout_type)
            .function("layout", async move |strand, args, out| {
                layout(strand, &syms, args, out)
            })
            .commit();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints_round_trip_at_their_limits() {
        for width in [1, 2, 4, 8] {
            let bits = width * 8;
            let cases = [
                (false, 0, (1i128 << bits) - 1),
                (true, -(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1),
            ];
            for (signed, min, max) in cases {
                for little in [false, true] {
                    let mut buf = vec![0; width];
                    for value in [min, max, 0, 1] {
                        assert!(put_int(&mut buf, value, signed, little));
                        assert_eq!(get_int(&buf, signed, little), value);
                    }
                    assert!(!put_int(&mut buf, min - 1, signed, little));
                    assert!(!put_int(&mut buf, max + 1, signed, little));
                }
            }
        }
    }

    #[test]
    fn byte_order() {
        let mut buf = [0; 4];
        assert!(put_int(&mut buf, 0x0102_0304, false, false));
        assert_eq!(buf, [1, 2, 3, 4]);
        assert!(put_int(&mut buf, 0x0102_0304, false, true));
        assert_eq!(buf, [4, 3, 2, 1]);
        assert!(put_int(&mut buf[..2], -2, true, false));
        assert_eq!(buf[..2], [0xff, 0xfe]);
    }

    #[test]
    fn floats() {
        let mut wide = [0; 8];
        assert!(put_float(&mut wide, 1.5, false));
        assert_eq!(wide, 1.5f64.to_be_bytes());
        assert_eq!(get_float(&wide, false), 1.5);
        let mut narrow = [0; 4];
        assert!(put_float(&mut narrow, -0.25, true));
        assert_eq!(narrow, (-0.25f32).to_le_bytes());
        assert_eq!(get_float(&narrow, true), -0.25);
        assert!(!put_float(&mut narrow, 1e300, true));
        assert!(put_float(&mut narrow, f64::INFINITY, true));
        assert!(put_float(&mut narrow, f64::NAN, true));
        assert!(get_float(&narrow, true).is_nan());
    }
}
