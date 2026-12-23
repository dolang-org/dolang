//! `io.copy`, which moves bytes from one stream to another.
//!
//! Each end is taken as `io.Window` takes its target: a native handle, or a stream served
//! through its `Io` methods, which is called on the calling strand so that its exceptions
//! propagate unchanged. A `BinBuf` destination is appended to directly.
//!
//! Every pairing moves a chunk with one copy of its bytes. Between two handles the chunk
//! passes through one scratch buffer. A handle's chunk bound for a stream's `write_some` is
//! read into the `Bin` the method takes, and a chunk from a stream's `read_some` is written
//! from the `Bin` it returned. A handle's chunk bound for a `BinBuf` is read into the
//! buffer's own storage, which stays mutably borrowed while the read is suspended.

use std::io;

use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{read_spare, write_zero};
use crate::{
    error::{Error, ErrorKind, Result},
    gc::with_pin,
    io::{IoCaps, IoResultExt as _, Prefixed, Target},
    object::io::{CHUNK, read_bounded, write_piece},
    strand::Strand,
    sym::{self, Sym},
    value::{BinEmbryo, Slot, Value},
    with_slots,
};

/// Where `io.copy` writes.
enum Dst {
    Native(Prefixed),
    Methods,
    BinBuf,
}

/// Takes the stream `value`, the argument `name`, which must have `need`: its handle, or
/// `None` for a stream served through its methods.
pub(in crate::stdlib) fn take<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    name: &str,
    need: IoCaps,
) -> Result<'v, 's, Option<Prefixed>> {
    let taken = crate::io::target(strand, value, |strand, caps| {
        if caps.contains(need) {
            return Ok(());
        }
        let ability = if need == IoCaps::READ {
            "readable"
        } else {
            "writable"
        };
        Err(Error::value(strand, format!("{name} must be {ability}")))
    })
    .map_err(|err| {
        if err.kind() == ErrorKind::Unsupported {
            Error::type_error(strand, format!("expected `io.Io` for `{name}`"))
        } else {
            err
        }
    })?;
    Ok(match taken {
        Target::Handle(handle) => Some(handle.into_prefixed().0),
        Target::Methods(_) => None,
    })
}

/// Writes `bytes` to `writer` and returns the count, which is short only if a write took
/// nothing: a bounded output is full.
pub(in crate::stdlib) async fn write_native(
    writer: &mut Prefixed,
    bytes: &[u8],
) -> io::Result<usize> {
    let mut done = 0;
    while done < bytes.len() {
        let n = writer.write(&bytes[done..]).await?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

/// Copies from `src` to `dst` until `src` ends or `size` bytes are copied, and returns the
/// count.
///
/// A short read is not an end: only an empty one is. A full bounded `dst` ends the copy
/// with the count so far, and raises as a write that took nothing does if that is zero.
pub(super) async fn copy<'v, 's>(
    strand: &mut Strand<'v, 's>,
    src: &Value<'v>,
    dst: &Value<'v>,
    size: Option<usize>,
) -> Result<'v, 's, usize> {
    let mut reader = take(strand, src, "src", IoCaps::READ)?;
    let binbuf = strand.builtin_types().binbuf;
    let mut dst_io = if dst.downcast_native(strand, binbuf).is_some() {
        Dst::BinBuf
    } else {
        match take(strand, dst, "dst", IoCaps::WRITE)? {
            Some(writer) => Dst::Native(writer),
            None => Dst::Methods,
        }
    };
    let read_some = Sym::well_known(sym::READ_SOME);
    let mut scratch = Vec::new();
    let mut left = size;
    let mut total = 0;
    with_slots!(strand, |mut chunk| {
        loop {
            let want = left.map_or(CHUNK, |left| left.min(CHUNK));
            if want == 0 {
                break;
            }
            // A handle's chunk for a `BinBuf` is appended as it is read.
            if let (Some(reader), Dst::BinBuf) = (&mut reader, &dst_io) {
                let buf = dst
                    .downcast_native(strand, binbuf)
                    .expect("`dst` is a `BinBuf`");
                let read = with_pin!(strand, buf, |buf| {
                    let mut buf = buf.borrow_mut().ok_or_else(|| Error::conflict(strand))?;
                    let spare = buf.spare(strand, want);
                    read_spare(reader, strand, spare, want).await
                });
                let read = read.into_do_io(strand)?;
                if read == 0 {
                    break;
                }
                total += read;
                left = left.map(|left| left - read);
                continue;
            }
            // Read a chunk: into `scratch` between two handles, or else as a `Bin`.
            let read = match (&mut reader, &dst_io) {
                (Some(reader), Dst::Native(_)) => {
                    scratch.resize(want.max(scratch.len()), 0);
                    let read = reader.read(&mut scratch[..want]).await;
                    read.into_do_io(strand)?
                }
                (Some(reader), _) => {
                    let mut bytes = BinEmbryo::new();
                    let read = read_spare(reader, strand, &mut bytes, want).await;
                    let read = read.into_do_io(strand)?;
                    bytes.finish(strand, &mut chunk);
                    read
                }
                (None, _) => {
                    read_bounded(strand, src, read_some, want, Slot::reborrow(&mut chunk)).await?;
                    let bytes = chunk
                        .as_bin(strand.vm())
                        .expect("read_bounded checks for `Bin`");
                    bytes.len()
                }
            };
            if read == 0 {
                break;
            }
            let wrote = match &mut dst_io {
                Dst::Native(writer) if reader.is_some() => {
                    let wrote = write_native(writer, &scratch[..read]).await;
                    wrote.into_do_io(strand)?
                }
                Dst::Native(writer) => {
                    let bytes = chunk
                        .as_bin(strand.vm())
                        .expect("read_bounded checks for `Bin`")
                        .pin();
                    let wrote = write_native(writer, &bytes).await;
                    wrote.into_do_io(strand)?
                }
                Dst::Methods => write_piece(strand, dst, &chunk, read).await?,
                Dst::BinBuf => {
                    let buf = dst
                        .downcast_native(strand, binbuf)
                        .expect("`dst` is a `BinBuf`");
                    with_pin!(strand, buf, |buf| {
                        let mut buf = buf.borrow_mut().ok_or_else(|| Error::conflict(strand))?;
                        buf.copy_from_value(strand, &chunk);
                    });
                    read
                }
            };
            total += wrote;
            if wrote < read {
                if total == 0 {
                    return Err(write_zero(strand));
                }
                break;
            }
            left = left.map(|left| left - read);
        }
        Ok(total)
    })
}
