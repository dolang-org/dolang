use std::{
    cell::{Cell, UnsafeCell},
    future::poll_fn,
    io::{self, IoSlice},
    mem::transmute,
    ops::Deref,
    pin::Pin,
    rc::Rc,
};

use async_zip::{
    Compression, StoredZipEntry, ZipEntryBuilder, ZipFile,
    base::{
        read::{WithEntry, ZipEntryReader, seek::ZipFileReader},
        write::{EntrySeekableWriter, ZipFileWriter},
    },
    error::ZipError,
};
use dolang::runtime::AllocExt;
use dolang::runtime::{
    Arg, Error, Instance, Object, Result, Slot, State, Strand, Sym, call,
    error::{ErrorKind, ResultExt},
    io::{ByteHandle, IoCaps, IoResultExt as _, ReadSeek, WriteSeek},
    method,
    object::{ArrayLike, Mut, Ref, TypeBuilder},
    strand::InterruptMask,
    unpack,
    value::{BinEmbryo, PinBin, PinStr, TypeObject, View},
    vm::Register,
    with_instance, with_interrupt_mask, with_slots,
};
use dolang_ext_shell::ErrorExt as _;
use futures_lite::io::{AsyncWriteExt as _, BufReader};
use tokio::io::{AsyncRead as _, ReadBuf};
use tokio_util::compat::FuturesAsyncReadCompatExt as _;

use crate::zip::global::Global;

type ZipSource = BufReader<Box<dyn ReadSeek>>;
type ZipReader = ZipFileReader<ZipSource>;
type ZipReadEntry = ZipEntryReader<'static, ZipSource, WithEntry<'static>>;
type ZipWriter = ZipFileWriter<Box<dyn WriteSeek>>;
type ZipWriteEntry = EntrySeekableWriter<'static, Box<dyn WriteSeek>>;

/// Archive result extension trait.
trait ZipResultExt<T> {
    /// Maps an I/O failure of the underlying handle with
    /// [`io::error`](dolang::runtime::io::error), and a malformed archive to a
    /// `DataError`.
    fn into_do_zip<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T>;
}

impl<T> ZipResultExt<T> for std::result::Result<T, ZipError> {
    fn into_do_zip<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T> {
        match self {
            Err(ZipError::UpstreamReadError(err)) => Err(err).into_do_io(strand),
            res => res.into_do_data(strand),
        }
    }
}

async fn read_into_embryo(
    reader: &mut (impl futures_lite::io::AsyncRead + Unpin),
    embryo: &mut BinEmbryo<'_>,
    limit: usize,
) -> io::Result<usize> {
    let mut reader = reader.compat();
    let spare = embryo.spare_capacity_mut();
    let len = limit.min(spare.len());
    let mut buf = ReadBuf::uninit(&mut spare[..len]);
    poll_fn(|cx| Pin::new(&mut reader).poll_read(cx, &mut buf)).await?;
    let read = buf.filled().len();
    unsafe { embryo.advance(read) };
    Ok(read)
}

enum ArchiveInner {
    Read(ZipReader),
    Write(ZipWriter),
}

enum FileInner {
    Read {
        entry: Box<ZipReadEntry>,
        validated: bool,
    },
    Write(Box<ZipWriteEntry>),
}

// Standard POSIX `S_IFMT` file-type bits, stored in the upper bits of a
// ZIP entry's Unix external file attribute alongside its permission bits.
const TYPE_MASK: u16 = 0o170000;
const FILE_TYPE: u16 = 0o100000;
const DIR_TYPE: u16 = 0o040000;
const SYMLINK_TYPE: u16 = 0o120000;
const FIFO_TYPE: u16 = 0o010000;
const CHAR_DEVICE_TYPE: u16 = 0o020000;
const BLOCK_DEVICE_TYPE: u16 = 0o060000;
const SOCKET_TYPE: u16 = 0o140000;

/// Symbols for classifying Unix mode bits into a file-type symbol, used by
/// `Entry`'s `type` getter. Matches the vocabulary `fs.Metadata.type` uses.
#[derive(Clone, Copy)]
struct TypeSyms<'v> {
    file: Sym<'v, 'v>,
    dir: Sym<'v, 'v>,
    symlink: Sym<'v, 'v>,
    fifo: Sym<'v, 'v>,
    char_device: Sym<'v, 'v>,
    block_device: Sym<'v, 'v>,
    socket: Sym<'v, 'v>,
    unknown: Sym<'v, 'v>,
}

fn register_type_syms<'v, 'a, T: Object<'v>>(builder: &mut TypeBuilder<'v, 'a, T>) -> TypeSyms<'v> {
    TypeSyms {
        file: builder.sym("FILE"),
        dir: builder.sym("DIR"),
        symlink: builder.sym("SYMLINK"),
        fifo: builder.sym("FIFO"),
        char_device: builder.sym("CHAR_DEVICE"),
        block_device: builder.sym("BLOCK_DEVICE"),
        socket: builder.sym("SOCKET"),
        unknown: builder.sym("UNKNOWN"),
    }
}

impl<'v> TypeSyms<'v> {
    /// Classifies Unix mode bits (if present) into a file-type symbol.
    fn bits_to_sym(&self, mode: Option<u16>) -> Sym<'v, 'v> {
        match mode.map(|mode| mode & TYPE_MASK) {
            Some(SYMLINK_TYPE) => self.symlink,
            Some(FIFO_TYPE) => self.fifo,
            Some(CHAR_DEVICE_TYPE) => self.char_device,
            Some(BLOCK_DEVICE_TYPE) => self.block_device,
            Some(SOCKET_TYPE) => self.socket,
            Some(DIR_TYPE) => self.dir,
            Some(FILE_TYPE) | Some(0) | None => self.file,
            _ => self.unknown,
        }
    }
}

/// Parses the `mode:` parameter of `Archive.open`, `Archive.create_dir` and
/// `Archive.symlink`: Unix permission bits only (not file-type bits), or
/// `default` when omitted, as `tar` does.
fn parse_mode_bits<'v, 's>(
    strand: &mut Strand<'v, 's>,
    mode: Option<Slot<'v, '_>>,
    default: u16,
) -> Result<'v, 's, u16> {
    let Some(mode) = mode else {
        return Ok(default);
    };
    let bits = mode
        .to_i64(strand)
        .map_err(|_| Error::type_error(strand, "mode: expected non-negative Int"))?;
    u16::try_from(bits)
        .ok()
        .filter(|bits| *bits <= 0o7777)
        .ok_or_else(|| Error::value(strand, "mode: expected permission bits in range 0..=0o7777"))
}

/// Parses an entry's expected uncompressed size, which reserves the ZIP64 size
/// fields in the local file header when it crosses the legacy 4 GiB limit.
fn parse_size<'v, 's>(
    strand: &mut Strand<'v, 's>,
    size: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Option<u64>> {
    let Some(size) = size else {
        return Ok(None);
    };
    let size = size
        .to_i64(strand)
        .map_err(|_| Error::type_error(strand, "size: expected non-negative Int"))?;
    u64::try_from(size)
        .map(Some)
        .map_err(|_| Error::value(strand, "size: expected non-negative Int"))
}

/// Parses an entry's compression method, defaulting to `Deflate`.
fn parse_compression<'v, 's>(
    strand: &mut Strand<'v, 's>,
    compression: Option<Slot<'v, '_>>,
    stored: Sym<'v, 'v>,
    deflate: Sym<'v, 'v>,
    zstd: Sym<'v, 'v>,
) -> Result<'v, 's, Compression> {
    let Some(compression) = compression else {
        return Ok(Compression::Deflate);
    };
    match compression.as_sym(strand) {
        Some(sym) if sym == stored => Ok(Compression::Stored),
        Some(sym) if sym == deflate => Ok(Compression::Deflate),
        Some(sym) if sym == zstd => Ok(Compression::Zstd),
        _ => Err(Error::value(
            strand,
            "compression: expected :STORED:, :DEFLATE:, or :ZSTD:",
        )),
    }
}

/// Opens the entry at `index` for reading. Shared by `Archive::open` (after
/// resolving a name to an index via linear scan) and `Entry::open` (which
/// already knows its index).
async fn open_read_entry_by_index<'v, 's>(
    strand: &mut Strand<'v, 's>,
    archive: &mut ZipReader,
    index: usize,
) -> Result<'v, 's, FileInner> {
    let entry = archive.reader_with_entry(index).await.into_do_zip(strand)?;
    let entry = unsafe {
        // SAFETY: the entry borrows `archive`, which remains in the annex until
        // the entry is closed. The File object roots this Archive in slot 0.
        transmute::<ZipEntryReader<'_, ZipSource, WithEntry<'_>>, ZipReadEntry>(entry)
    };
    Ok(FileInner::Read {
        entry: Box::new(entry),
        validated: false,
    })
}

struct ArchiveCell {
    /// True while a child `File` holds a transmuted borrow into `inner`.
    file_open: Cell<bool>,
    /// The entry reader/writer in a child `File` may borrow this value.
    ///
    /// SAFETY: All `Archive` methods take `this.borrow_mut(strand)?`, which
    /// enforces exclusive access across `.await` points via the GC object's
    /// borrow guard, and refuse to proceed while `file_open` is `true`. `File`
    /// holds a clone of `Rc<ArchiveCell>` declared after its `FileInner` field,
    /// so `FileInner` is always dropped before `ArchiveInner` even if `Archive`
    /// is finalized first during a GC sweep.
    inner: UnsafeCell<Option<ArchiveInner>>,
}

impl ArchiveCell {
    fn new(inner: ArchiveInner) -> Self {
        Self {
            file_open: Cell::new(false),
            inner: UnsafeCell::new(Some(inner)),
        }
    }

    #[expect(clippy::mut_from_ref)]
    unsafe fn inner_mut(&self) -> &mut Option<ArchiveInner> {
        unsafe { &mut *self.inner.get() }
    }
}

struct ClearFileOpenOnDrop<'a>(&'a ArchiveCell);

impl Drop for ClearFileOpenOnDrop<'_> {
    fn drop(&mut self) {
        self.0.file_open.set(false);
    }
}

pub(crate) struct Archive {
    cell: Rc<ArchiveCell>,
}

pub(crate) struct ArchiveAnnex<'v> {
    global: State<'v, Global<'v>>,
    closed: Cell<bool>,
    /// A snapshot of the central directory, cloned out at open time.
    ///
    /// `None` for write-mode archives. This is deliberately independent of
    /// `inner`'s live `ZipReader`: an open `File`'s reader holds (through an
    /// unsafe transmute) what is really still a live `&mut` borrow of that
    /// `ZipReader`, so any other code path must never take even a shared
    /// reference into it while a `File` is open. Reading entry metadata
    /// through this clone instead avoids that aliasing hazard entirely,
    /// letting metadata getters on `Entry`/`Entries` work regardless of
    /// whether a `File` is currently open.
    entries: Option<ZipFile>,
}

impl<'v> ArchiveAnnex<'v> {
    fn new(inner: &ArchiveInner, global: State<'v, Global<'v>>) -> Self {
        let entries = match inner {
            ArchiveInner::Read(reader) => Some(reader.file().clone()),
            ArchiveInner::Write(_) => None,
        };
        Self {
            global,
            closed: Cell::new(false),
            entries,
        }
    }
}

impl Archive {
    fn new(inner: ArchiveInner) -> Self {
        Self {
            cell: Rc::new(ArchiveCell::new(inner)),
        }
    }
}

impl<'v> Object<'v> for Archive {
    const NAME: &'v str = "Archive";
    const MODULE: &'v str = "zip";
    type Annex = ArchiveAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let close = builder.sym("close");
        let mode = builder.sym("mode");
        let size = builder.sym("size");
        let compression = builder.sym("compression");
        let stored = builder.sym("STORED");
        let deflate = builder.sym("DEFLATE");
        let zstd = builder.sym("ZSTD");
        builder
            .get("entries", |this, strand, out| {
                let annex = this.annex();
                if annex.entries.is_none() {
                    return Err(Error::state_error(
                        strand,
                        "cannot list entries in write mode",
                    ));
                }
                if annex.closed.get() {
                    return Err(Error::state_error(strand, "archive closed"));
                }

                strand.array_view(this, Entries, out);
                Ok(())
            })
            .method_with_slots(
                "open",
                async move |this, strand, args, out, [mut file, mut tmp]| {
                    let annex = this.annex();
                    let global = annex.global;
                    unpack!(strand, args => name, ?block, ?:mode, ?:size, ?:compression);
                    let name = name.to_string(strand)?;

                    let (inner, cell) = {
                        let archive_borrow = this.borrow_mut(strand)?;
                        if archive_borrow.cell.file_open.get() {
                            return Err(Error::conflict(strand));
                        }
                        // SAFETY: `archive_borrow` gives exclusive access to `Archive`
                        // across `.await` points, and `file_open` is `false`.
                        let inner = unsafe {
                            archive_borrow
                                .cell
                                .inner_mut()
                                .as_mut()
                                .ok_or_else(|| Error::state_error(strand, "archive closed"))?
                        };
                        let file_inner = match inner {
                            ArchiveInner::Read(archive) => {
                                for (option, given) in [
                                    ("mode", mode.is_some()),
                                    ("size", size.is_some()),
                                    ("compression", compression.is_some()),
                                ] {
                                    if given {
                                        return Err(Error::type_error(
                                            strand,
                                            format!(
                                                "{option} is only valid when creating entries in \
                                                 write mode"
                                            ),
                                        ));
                                    }
                                }
                                let mut index = None;
                                for (i, entry) in archive.file().entries().iter().enumerate() {
                                    if entry.filename().as_str().into_do_data(strand)? == name {
                                        index = Some(i);
                                        break;
                                    }
                                }
                                let index = index.ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::NotFound,
                                        format!("no entry named {name:?} in archive"),
                                    )
                                    .into_sys(strand)
                                })?;
                                open_read_entry_by_index(strand, archive, index).await?
                            }
                            ArchiveInner::Write(writer) => {
                                let mode_bits = parse_mode_bits(strand, mode, 0o644)?;
                                let size = parse_size(strand, size)?;
                                let compression =
                                    parse_compression(strand, compression, stored, deflate, zstd)?;
                                let mut entry = ZipEntryBuilder::new(name.into(), compression);
                                // Reserving the ZIP64 size fields up front is what
                                // makes an entry larger than 4 GiB writable at all:
                                // the seekable writer patches the header in place on
                                // close, so a slot that was not reserved cannot
                                // appear later.
                                if let Some(size) = size {
                                    entry = entry.size(size, size);
                                }
                                entry = entry.unix_permissions(FILE_TYPE | mode_bits);
                                let entry = writer
                                    .write_entry_seekable(entry)
                                    .await
                                    .into_do_zip(strand)?;
                                let entry = unsafe {
                                    // SAFETY: the entry borrows `writer`, which lives inside
                                    // `Rc<ArchiveCell>` and remains there until `File` drops it
                                    // and clears `file_open`.
                                    transmute::<
                                        EntrySeekableWriter<'_, Box<dyn WriteSeek>>,
                                        ZipWriteEntry,
                                    >(entry)
                                };
                                FileInner::Write(Box::new(entry))
                            }
                        };
                        archive_borrow.cell.file_open.set(true);
                        (file_inner, archive_borrow.cell.clone())
                    };

                    global.types.file.create_with_annex(
                        strand,
                        File::new(inner, cell),
                        global,
                        &mut file,
                    );

                    if let Some(block) = block {
                        let result = call!(strand, block, &file, out);
                        let close_result = with_interrupt_mask!(strand, InterruptMask::DO, {
                            method!(strand, &file, close, &mut tmp)
                        });
                        result.and(close_result)
                    } else {
                        strand.store(out, file);
                        Ok(())
                    }
                },
            )
            .method("create_dir", async move |this, strand, args, _out| {
                unpack!(strand, args => name, ?:mode);
                let mut name = name.to_string(strand)?;
                if !name.ends_with('/') {
                    name.push('/');
                }

                let mode_bits = parse_mode_bits(strand, mode, 0o755)?;
                let archive_borrow = this.borrow_mut(strand)?;
                if archive_borrow.cell.file_open.get() {
                    return Err(Error::conflict(strand));
                }

                // SAFETY: `archive_borrow` gives exclusive access to `Archive`
                // across `.await` points, and `file_open` is `false`.
                let inner = unsafe {
                    archive_borrow
                        .cell
                        .inner_mut()
                        .as_mut()
                        .ok_or_else(|| Error::state_error(strand, "archive closed"))?
                };
                let ArchiveInner::Write(writer) = inner else {
                    return Err(Error::state_error(
                        strand,
                        "cannot create directory entries in read mode",
                    ));
                };

                let mut entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
                entry = entry.unix_permissions(DIR_TYPE | mode_bits);
                let entry_writer = writer
                    .write_entry_seekable(entry)
                    .await
                    .into_do_zip(strand)?;
                EntrySeekableWriter::close(entry_writer)
                    .await
                    .into_do_zip(strand)
            })
            .method("symlink", async move |this, strand, args, _out| {
                unpack!(strand, args => target, name, ?:mode);
                let target = target.to_string(strand)?;
                let name = name.to_string(strand)?;

                let mode_bits = parse_mode_bits(strand, mode, 0o777)?;
                let archive_borrow = this.borrow_mut(strand)?;
                if archive_borrow.cell.file_open.get() {
                    return Err(Error::conflict(strand));
                }

                // SAFETY: `archive_borrow` gives exclusive access to `Archive`
                // across `.await` points, and `file_open` is `false`.
                let inner = unsafe {
                    archive_borrow
                        .cell
                        .inner_mut()
                        .as_mut()
                        .ok_or_else(|| Error::state_error(strand, "archive closed"))?
                };
                let ArchiveInner::Write(writer) = inner else {
                    return Err(Error::state_error(
                        strand,
                        "cannot create symlink entries in read mode",
                    ));
                };

                let mut entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
                entry = entry.unix_permissions(SYMLINK_TYPE | mode_bits);
                let mut entry_writer = writer
                    .write_entry_seekable(entry)
                    .await
                    .into_do_zip(strand)?;
                entry_writer
                    .write_all(target.as_bytes())
                    .await
                    .into_do_io(strand)?;
                EntrySeekableWriter::close(entry_writer)
                    .await
                    .into_do_zip(strand)
            })
            .method("close", async move |this, strand, args, _out| {
                let annex = this.annex();
                unpack!(strand, args =>);

                let archive_borrow = this.borrow_mut(strand)?;
                if archive_borrow.cell.file_open.get() {
                    return Err(Error::conflict(strand));
                }
                // SAFETY: `archive_borrow` gives exclusive access to `Archive`
                // across `.await` points, and `file_open` is `false`.
                let inner = unsafe { archive_borrow.cell.inner_mut().take() };
                annex.closed.set(true);
                match inner {
                    Some(ArchiveInner::Read(reader)) => drop(reader.into_inner()),
                    Some(ArchiveInner::Write(writer)) => {
                        let mut io = ZipFileWriter::close(writer).await.into_do_zip(strand)?;
                        io.close().await.into_do_io(strand)?;
                    }
                    None => {}
                }
                Ok(())
            })
    }
}

/// A single archive entry's metadata, and a handle to open it for reading.
///
/// Immutable once constructed: all state lives in `EntryAnnex`. Slot 0 roots
/// the owning `Archive`, both to keep it alive via GC and to reach
/// `ArchiveAnnex` for every metadata read/open call.
pub(crate) struct Entry;

pub(crate) struct EntryAnnex<'v> {
    global: State<'v, Global<'v>>,
    index: usize,
}

/// Runs `f` against the archive entry at `this`'s index, after re-validating
/// that the owning archive is still open. Never caches anything from a
/// previous call: entry metadata is re-read fresh every time, since this is
/// the only way to safely notice a concurrent `close()` on the archive.
///
/// Reads from `ArchiveAnnex::entries` (a clone of the central directory taken
/// at open time), NOT from the live `ZipReader` in `inner`. This is required
/// for soundness, not just ergonomics: while a `File` is open, its reader
/// holds (through an unsafe transmute) what is really still a live `&mut`
/// borrow of that `ZipReader`. Reading through `inner` here — even just
/// immutably — would alias that borrow, which is undefined behavior
/// regardless of whether it happens to work in practice. Going through the
/// independent clone sidesteps the hazard entirely, so entry metadata reads
/// are always safe, including reading metadata for the very entry a caller
/// is in the middle of reading via `entry.open do |file| ...`. Only opening
/// a *new* reader (`Entry::open`/`Archive::open`) touches `inner`, and those
/// still need the `file_open` guard.
fn with_entry<'v, 's, R>(
    this: Instance<'v, '_, Entry>,
    strand: &mut Strand<'v, 's>,
    f: impl FnOnce(&mut Strand<'v, 's>, &StoredZipEntry) -> Result<'v, 's, R>,
) -> Result<'v, 's, R> {
    let annex = this.annex();
    let borrow = this.borrow(strand)?;
    with_instance!(
        strand,
        annex
            .global
            .types
            .archive
            .cast(Ref::slot::<0>(&borrow))
            .expect("Entry always roots its Archive in slot 0"),
        |archive| {
            let archive_annex = archive.annex();
            if archive_annex.closed.get() {
                return Err(Error::state_error(strand, "archive closed"));
            }
            let entries = archive_annex
                .entries
                .as_ref()
                .expect("Entry can only exist for a read-mode archive");
            let entry = entries
                .entries()
                .get(annex.index)
                .expect("entry count is fixed for the archive's lifetime");
            f(strand, entry)
        }
    )
}

fn compression_sym<'v>(
    compression: Compression,
    stored: Sym<'v, 'v>,
    deflate: Sym<'v, 'v>,
    zstd: Sym<'v, 'v>,
    unknown: Sym<'v, 'v>,
) -> Sym<'v, 'v> {
    match compression {
        Compression::Stored => stored,
        Compression::Deflate => deflate,
        Compression::Zstd => zstd,
        _ => unknown,
    }
}

impl<'v> Object<'v> for Entry {
    const NAME: &'v str = "Entry";
    const MODULE: &'v str = "zip";
    const SLOTS: usize = 1;
    type Annex = EntryAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let close = builder.sym("close");
        let stored = builder.sym("STORED");
        let deflate = builder.sym("DEFLATE");
        let zstd = builder.sym("ZSTD");
        let unknown = builder.sym("UNKNOWN");
        let type_syms = register_type_syms(&mut builder);
        builder
            .get("name", |this, strand, out| {
                let name = with_entry(this, strand, |strand, entry| {
                    entry
                        .filename()
                        .as_str()
                        .into_do_data(strand)
                        .map(|s| s.to_string())
                })?;
                dolang_ext_shell::unix_path(strand, name, out)
            })
            .get("size", |this, strand, out| {
                let size =
                    with_entry(this, strand, |_strand, entry| Ok(entry.uncompressed_size()))?;
                strand.store(out, size);
                Ok(())
            })
            .get("compressed_size", |this, strand, out| {
                let size = with_entry(this, strand, |_strand, entry| Ok(entry.compressed_size()))?;
                strand.store(out, size);
                Ok(())
            })
            .get("crc32", |this, strand, out| {
                let crc32 = with_entry(this, strand, |_strand, entry| Ok(entry.crc32()))?;
                strand.store(out, crc32);
                Ok(())
            })
            .get("compression", move |this, strand, out| {
                let sym = with_entry(this, strand, |_strand, entry| {
                    Ok(compression_sym(
                        entry.compression(),
                        stored,
                        deflate,
                        zstd,
                        unknown,
                    ))
                })?;
                strand.store(out, sym);
                Ok(())
            })
            .get("mode", |this, strand, out| {
                let mode = with_entry(this, strand, |_strand, entry| Ok(entry.unix_permissions()))?;
                if let Some(mode) = mode {
                    strand.store(out, mode);
                }
                Ok(())
            })
            .get("type", move |this, strand, out| {
                let sym = with_entry(this, strand, |strand, entry| {
                    if entry.dir().into_do_data(strand)? {
                        return Ok(type_syms.dir);
                    }
                    Ok(type_syms.bits_to_sym(entry.unix_permissions()))
                })?;
                strand.store(out, sym);
                Ok(())
            })
            .get("comment", |this, strand, out| {
                let comment = with_entry(this, strand, |strand, entry| {
                    entry
                        .comment()
                        .as_str()
                        .into_do_data(strand)
                        .map(|s| s.to_string())
                })?;
                strand.store(out, comment.as_str());
                Ok(())
            })
            .get("last_modified", |this, strand, out| {
                let civil = with_entry(this, strand, |_strand, entry| {
                    Ok(entry.last_modification_date().as_jiff().ok())
                })?;
                let Some(civil) = civil else {
                    return Ok(());
                };
                let Ok(zoned) = civil.to_zoned(jiff::tz::TimeZone::UTC) else {
                    return Ok(());
                };
                let timestamp = zoned.timestamp();
                let Ok(secs) = u64::try_from(timestamp.as_second()) else {
                    return Ok(());
                };
                let system_time = std::time::SystemTime::UNIX_EPOCH
                    + std::time::Duration::new(secs, timestamp.subsec_nanosecond() as u32);
                dolang_ext_core::time::datetime(strand, system_time, out).into_do_data(strand)
            })
            .method_with_slots(
                "open",
                async move |this, strand, args, out, [mut file, mut tmp]| {
                    unpack!(strand, args => ?block);
                    let annex = this.annex();
                    let global = annex.global;
                    let index = annex.index;

                    let (file_inner, cell) = {
                        let borrow = this.borrow(strand)?;
                        with_instance!(
                            strand,
                            global
                                .types
                                .archive
                                .cast(Ref::slot::<0>(&borrow))
                                .expect("Entry always roots its Archive in slot 0"),
                            |archive| {
                                let archive_borrow = archive.borrow_mut(strand)?;
                                if archive_borrow.cell.file_open.get() {
                                    return Err(Error::conflict(strand));
                                }
                                // SAFETY: `archive_borrow` gives exclusive access to
                                // `Archive` across `.await` points, and `file_open` is
                                // `false`.
                                let inner = unsafe {
                                    archive_borrow.cell.inner_mut().as_mut().ok_or_else(|| {
                                        Error::state_error(strand, "archive closed")
                                    })?
                                };
                                let ArchiveInner::Read(zip_archive) = inner else {
                                    unreachable!("Entry can only exist for a read-mode archive")
                                };
                                let file_inner =
                                    open_read_entry_by_index(strand, zip_archive, index).await?;
                                archive_borrow.cell.file_open.set(true);
                                Ok((file_inner, archive_borrow.cell.clone()))
                            }
                        )?
                    };

                    global.types.file.create_with_annex(
                        strand,
                        File::new(file_inner, cell),
                        global,
                        &mut file,
                    );

                    if let Some(block) = block {
                        let result = call!(strand, block, &file, out);
                        let close_result = with_interrupt_mask!(strand, InterruptMask::DO, {
                            method!(strand, &file, close, &mut tmp)
                        });
                        result.and(close_result)
                    } else {
                        strand.store(out, file);
                        Ok(())
                    }
                },
            )
    }
}

struct Entries;

impl<'v> ArrayLike<'v> for Entries {
    type Object = Archive;
    const MODULE: &'v str = "zip";
    const NAME: &'v str = "Entries";

    fn len(&self, this: Instance<'v, '_, Archive>, _strand: &mut Strand<'v, '_>) -> usize {
        let annex = this.annex();
        if annex.closed.get() {
            return 0;
        }
        annex
            .entries
            .as_ref()
            .map_or(0, |entries| entries.entries().len())
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Archive>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let global = annex.global;
        if annex.entries.is_none() {
            unreachable!("entries getter only valid in read mode")
        }
        if annex.closed.get() {
            return Err(Error::state_error(strand, "archive closed"));
        }

        global
            .types
            .entry
            .create_with_annex(strand, Entry, EntryAnnex { global, index }, &mut out);
        with_instance!(
            strand,
            global.types.entry.cast(&out).unwrap(),
            |entry_obj| {
                let mut entry_borrow = entry_obj.borrow_mut_unwrap();
                strand.store(Mut::slot_mut::<0>(&mut entry_borrow), this);
            }
        );
        Ok(())
    }
}

pub(crate) struct File {
    inner: Option<FileInner>,
    // Declared after `inner` so `FileInner` is always dropped before
    // `ArchiveInner` even if `Archive` is finalized first in the same GC sweep.
    archive: Rc<ArchiveCell>,
}

/// A pinned piece of a write.
enum Piece<'v> {
    Str(PinStr<'v>),
    Bin(PinBin<'v>),
}

impl Deref for Piece<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Str(s) => s.as_bytes(),
            Self::Bin(b) => b,
        }
    }
}

impl File {
    fn new(inner: FileInner, archive: Rc<ArchiveCell>) -> Self {
        Self {
            inner: Some(inner),
            archive,
        }
    }
}

impl<'v> Object<'v> for File {
    const NAME: &'v str = "File";
    const MODULE: &'v str = "zip";
    type Annex = State<'v, Global<'v>>;
    type Type = ();
    type TypeAnnex = ();

    fn finalize<'a>(this: Instance<'v, 'a, Self>) {
        let mut borrow = this.borrow_mut_unwrap();
        // Drop the entry borrow before allowing another file to borrow the archive.
        let inner = borrow.inner.take();
        if inner.is_some() {
            drop(inner);
            borrow.archive.file_open.set(false);
        }
    }

    // Native consumers are served through `read` and `write` by `Io`'s bridge,
    // whose strands root this file, and so the archive its entry borrows.
    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let mut builder = builder
            .supertype(TypeObject::Io)
            .get("readable", |this, strand, out| {
                let readable = matches!(this.borrow(strand)?.inner, Some(FileInner::Read { .. }));
                strand.store(out, readable);
                Ok(())
            })
            .get("writable", |this, strand, out| {
                let writable = matches!(this.borrow(strand)?.inner, Some(FileInner::Write(_)));
                strand.store(out, writable);
                Ok(())
            });
        // A read stops short only at the end, so `read_some` is `read`.
        for name in ["read", "read_some"] {
            builder = builder.method(name, async move |this, strand, args, out| {
                unpack!(strand, args => ?size);
                let size: Option<usize> = size
                    .map(|size| {
                        size.to_i64(strand)
                            .map_err(|_| Error::type_error(strand, "expected integer"))?
                            .try_into()
                            .map_err(|_| Error::overflow(strand))
                    })
                    .transpose()?;

                const CHUNK_SIZE: usize = 8192;
                let mut data = BinEmbryo::new_with_capacity(
                    strand,
                    size.map_or(CHUNK_SIZE, |size| size.min(CHUNK_SIZE)),
                );
                let mut borrow = this.borrow_mut(strand)?;
                let inner = borrow
                    .inner
                    .as_mut()
                    .ok_or_else(|| Error::state_error(strand, "file closed"))?;
                let FileInner::Read { entry, validated } = inner else {
                    return Err(Error::state_error(strand, "cannot read in write mode"));
                };

                loop {
                    let remaining = match size {
                        Some(size) if data.len() >= size => break,
                        Some(size) => (size - data.len()).min(CHUNK_SIZE),
                        None => CHUNK_SIZE,
                    };
                    data.reserve(strand, remaining);
                    let n = read_into_embryo(entry, &mut data, remaining)
                        .await
                        .into_do_io(strand)?;
                    if n == 0 {
                        if !*validated {
                            if entry.compute_hash() != entry.entry().crc32() {
                                return Err(Error::data(strand, "CRC32 checksum mismatch"));
                            }
                            *validated = true;
                        }
                        break;
                    }
                }

                drop(borrow);
                data.finish(strand, out);
                Ok(())
            });
        }
        let mut builder = builder;
        // A write takes all of it, so `write_some` is `write`.
        for name in ["write", "write_some"] {
            builder = builder.method(name, async move |this, strand, args, out| {
                let mut pieces = Vec::with_capacity(args.len());
                for arg in args {
                    let piece = match arg {
                        Arg::Pos(piece) => piece.into_ref(),
                        Arg::Key(key, _) => return Err(Error::unexpected_key(strand, key)),
                    };
                    pieces.push(match piece.view(strand) {
                        View::Str(s) => Piece::Str(s.pin()),
                        View::Bin(b) => Piece::Bin(b.pin()),
                        _ => return Err(Error::type_error(strand, "expected bytes")),
                    });
                }
                let mut slices = pieces
                    .iter()
                    .map(|piece| IoSlice::new(piece))
                    .collect::<Vec<_>>();
                let written = slices.iter().map(|slice| slice.len()).sum::<usize>();

                let mut borrow = this.borrow_mut(strand)?;
                let inner = borrow
                    .inner
                    .as_mut()
                    .ok_or_else(|| Error::state_error(strand, "file closed"))?;
                let FileInner::Write(entry) = inner else {
                    return Err(Error::state_error(strand, "cannot write in read mode"));
                };
                let mut slices = &mut slices[..];
                IoSlice::advance_slices(&mut slices, 0);
                while !slices.is_empty() {
                    let n = entry.write_vectored(slices).await.into_do_io(strand)?;
                    if n == 0 {
                        return Err(io::Error::from(io::ErrorKind::WriteZero)).into_do_io(strand);
                    }
                    IoSlice::advance_slices(&mut slices, n);
                }
                drop(borrow);
                strand.store(out, written);
                Ok(())
            });
        }
        builder.method("close", async move |this, strand, args, _out| {
            unpack!(strand, args =>);
            let (inner, cell) = {
                let mut borrow = this.borrow_mut(strand)?;
                let Some(inner) = borrow.inner.take() else {
                    return Ok(());
                };
                (inner, borrow.archive.clone())
            };

            let _clear = ClearFileOpenOnDrop(&cell);
            let inner = inner;
            match inner {
                FileInner::Write(entry) => {
                    EntrySeekableWriter::close(*entry).await.into_do_zip(strand)
                }
                FileInner::Read { .. } => Ok(()),
            }
        })
    }
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    let close = builder.sym("close");
    builder
        .module("zip")
        .value("Archive", global.types.archive)
        .value("Entry", global.types.entry)
        .value("File", global.types.file)
        .function("open", async move |strand, args, out| {
            unpack!(strand, args => source, ?opt1, ?opt2);

            let (mode, block) = match (&opt1, &opt2) {
                (None, None) => (None, None),
                (Some(first), None) if first.as_str(strand).is_some() => (opt1, None),
                (Some(_), None) => (None, opt1),
                (Some(_), Some(_)) => (opt1, opt2),
                (None, Some(_)) => unreachable!(),
            };
            let mode = mode
                .as_ref()
                .map(|mode| {
                    mode.as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "expected `Str` for `mode`"))
                        .map(|mode| mode.to_string())
                })
                .transpose()?
                .unwrap_or_else(|| "r".to_owned());

            let (need, access) = match mode.as_str() {
                "r" => (IoCaps::READ | IoCaps::SEEK, "readable"),
                "w" => (IoCaps::WRITE | IoCaps::SEEK, "writable"),
                _ => {
                    return Err(Error::value(
                        strand,
                        format!("invalid mode '{mode}': expected 'r' or 'w'"),
                    ));
                }
            };

            // A path is opened here and then handled like any other source.
            let handle = if let Some(path) = dolang_ext_shell::as_path(strand, &source) {
                let file = dolang_ext_shell::open(strand, path.as_ref(), &mode)
                    .await
                    .into_do_io(strand)?;
                if mode == "r" {
                    ByteHandle::read_seek(file)
                } else {
                    ByteHandle::write_seek(file)
                }
            } else {
                dolang::runtime::io::get(strand, &source, |strand, caps| {
                    if !caps.contains(need) {
                        return Err(Error::value(
                            strand,
                            format!("archive source must be {access} and seekable"),
                        ));
                    }
                    Ok(())
                })
                .map_err(|err| {
                    if err.kind() == ErrorKind::Unsupported {
                        Error::type_error(
                            strand,
                            "expected `Str`, `Path`, or a byte I/O provider for `source`",
                        )
                    } else {
                        err
                    }
                })?
            };

            let inner = if mode == "r" {
                let io = handle
                    .into_read_seek()
                    .expect("source is readable and seekable");
                let reader = ZipReader::new(BufReader::new(io))
                    .await
                    .into_do_zip(strand)?;
                ArchiveInner::Read(reader)
            } else {
                let io = handle
                    .into_write_seek()
                    .expect("source is writable and seekable");
                ArchiveInner::Write(ZipWriter::new(io))
            };

            if let Some(block) = block {
                with_slots!(strand, |mut wrapper, mut tmp| {
                    let annex = ArchiveAnnex::new(&inner, global);
                    global.types.archive.create_with_annex(
                        strand,
                        Archive::new(inner),
                        annex,
                        &mut wrapper,
                    );
                    let result = call!(strand, block, &wrapper, out);
                    let close_result = with_interrupt_mask!(strand, InterruptMask::DO, {
                        method!(strand, &wrapper, close, &mut tmp)
                    });
                    result.and(close_result)
                })
            } else {
                let annex = ArchiveAnnex::new(&inner, global);
                global
                    .types
                    .archive
                    .create_with_annex(strand, Archive::new(inner), annex, out);
                Ok(())
            }
        })
        .commit();
}
