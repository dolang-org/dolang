use dolang::runtime::{
    AllocExt, Error, Output, Result, Slot, State, Strand, call,
    object::FlagsTypeExt,
    strand::InterruptMask,
    unpack,
    value::{BinEmbryo, View},
    vm::Register,
    with_instance, with_interrupt_mask, with_slots,
};
use dolang_vfs::file::File as VfsFile;
use dolang_vfs::path as vfs_path;
use dolang_vfs::{
    CopyOptions as VfsCopyOptions, MoveOptions as VfsMoveOptions,
    RemoveDirOptions as VfsRemoveDirOptions, RemoveOptions as VfsRemoveOptions,
    error::ErrorKind as VfsErrorKind,
    glob::{Patterns, WalkOptions},
    metadata::{AttrFlags, Mode as VfsMode, Resolve, Stop},
    path::WellKnownPath,
    security::{Acl as VfsAnyAcl, AclKind as VfsAclKind},
};
use dolang_winterop::security::{SecDesc, SecInfo};
use futures::io::{AsyncBufRead, AsyncWriteExt as _};
use std::{
    future::poll_fn,
    io::{self, ErrorKind},
    mem::MaybeUninit,
    pin::Pin,
    str,
    task::{Context, Poll, ready},
};
use tokio_util::compat::Compat;

pub(crate) const FS_BASE: u8 = 0;
pub(crate) const FS_UNIX: u8 = 1;
pub(crate) const FS_WINDOWS: u8 = 2;

pub(crate) mod access_mask;
pub(crate) mod attrs;
pub(crate) mod file;
pub(crate) mod file_buf;
pub(crate) mod file_lock;
pub(crate) mod fs_metadata;
pub(crate) mod glob;
pub(crate) mod metadata;
pub(crate) mod open_opts;
pub(crate) mod path;
pub(crate) mod readdir;
pub(crate) mod resolve;
pub(crate) mod stream;
pub(crate) mod temp;
pub(crate) mod xattr;

use crate::{
    error::{ErrorExt as _, ResultExt as _},
    fs::{
        fs_metadata::create_fs_metadata,
        glob::{GlobIter, GlobIterAnnex},
        metadata::create_metadata,
        open_opts::{CREATE_KEYS, OPEN_KEYS},
        path::{PathAnnex, convert_path_kind, create_path, create_path_annex, path_from_value},
        readdir::{DirEntryIter, DirEntryIterAnnex},
        resolve::{Resolution, resolve_path, resolve_relative},
    },
    global::{FsGlobal, WindowsSecurityTag},
    security, util,
};

fn sec_desc_mask<'v, 's>(
    strand: &mut Strand<'v, 's>,
    owner: Option<Slot<'v, '_>>,
    group: Option<Slot<'v, '_>>,
    dacl: Option<Slot<'v, '_>>,
    sacl: Option<Slot<'v, '_>>,
) -> Result<'v, 's, SecInfo> {
    fn selected<'v, 's>(
        strand: &mut Strand<'v, 's>,
        value: Option<Slot<'v, '_>>,
        default: bool,
    ) -> Result<'v, 's, bool> {
        value
            .map(|value| util::bool(strand, value, "security descriptor component"))
            .transpose()
            .map(|value| value.unwrap_or(default))
    }
    let mut mask = SecInfo::empty();
    if selected(strand, owner, true)? {
        mask |= SecInfo::OWNER;
    }
    if selected(strand, group, true)? {
        mask |= SecInfo::GROUP;
    }
    if selected(strand, dacl, true)? {
        mask |= SecInfo::DACL;
    }
    if selected(strand, sacl, false)? {
        mask |= SecInfo::SACL;
    }
    Ok(mask)
}

async fn sec_desc<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    mask: SecInfo,
    resolve: Resolve,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let descriptor = global
        .local
        .get(strand)
        .vfs()
        .sec_desc(path.to_path(), mask, resolve)
        .await
        .into_sys(strand)?;
    let windows = strand.force_state::<WindowsSecurityTag>();
    security::create_sec_desc(strand, windows, descriptor, &mut out);
    Ok(())
}

fn acl_default<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<&Value<'v>>,
) -> Result<'v, 's, bool> {
    value
        .map(|value| {
            value
                .as_bool(strand)
                .ok_or_else(|| Error::type_error(strand, "default: expected Bool"))
        })
        .transpose()
        .map(|value| value.unwrap_or(false))
}

fn check_acl_default<'v, 's>(
    strand: &mut Strand<'v, 's>,
    kind: VfsAclKind,
    default: bool,
) -> Result<'v, 's, ()> {
    if default && kind != VfsAclKind::Posix {
        return Err(Error::value(
            strand,
            "default: is only meaningful for kind: :POSIX:",
        ));
    }
    Ok(())
}

async fn acl<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    kind: VfsAclKind,
    default: bool,
    resolve: Resolve,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    check_acl_default(strand, kind, default)?;
    let path = absolute_path(strand, global, path)?;
    let acl = global
        .local
        .get(strand)
        .vfs()
        .acl(path.to_path(), kind, default, resolve)
        .await
        .into_sys(strand)?;
    security::create_any_acl(strand, acl, &mut out);
    Ok(())
}

async fn set_acl<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    kind: VfsAclKind,
    acl: Option<&VfsAnyAcl>,
    default: bool,
    resolve: Resolve,
) -> Result<'v, 's, ()> {
    check_acl_default(strand, kind, default)?;
    let path = absolute_path(strand, global, path)?;
    global
        .local
        .get(strand)
        .vfs()
        .set_acl(path.to_path(), kind, acl, default, resolve)
        .await
        .into_sys(strand)
}

async fn update_sec_desc<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    descriptor: &SecDesc,
    resolve: Resolve,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    global
        .local
        .get(strand)
        .vfs()
        .update_sec_desc(path.to_path(), descriptor, resolve)
        .await
        .into_sys(strand)
}

use dolang::runtime::Value;

/// A reader that fills uninitialized storage, so reads into fresh arena memory
/// need not zero it first.
pub(crate) trait ReadSpare {
    /// Reads into `spare`, returning how many bytes at its front were filled.
    fn poll_read_spare(
        &mut self,
        cx: &mut Context<'_>,
        spare: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>>;
}

impl ReadSpare for VfsFile {
    fn poll_read_spare(
        &mut self,
        cx: &mut Context<'_>,
        spare: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        self.poll_read_uninit(cx, spare)
    }
}

impl<T: tokio::io::AsyncBufRead + Unpin> ReadSpare for Compat<T> {
    fn poll_read_spare(
        &mut self,
        cx: &mut Context<'_>,
        spare: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        poll_read_buffered(Pin::new(self), cx, spare)
    }
}

impl<R: futures::io::AsyncRead + Unpin> ReadSpare for futures::io::BufReader<R> {
    fn poll_read_spare(
        &mut self,
        cx: &mut Context<'_>,
        spare: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        poll_read_buffered(Pin::new(self), cx, spare)
    }
}

/// Copies buffered bytes into `spare`, refilling the buffer first if it is
/// empty.
pub(crate) fn poll_read_buffered(
    mut reader: Pin<&mut impl AsyncBufRead>,
    cx: &mut Context<'_>,
    spare: &mut [MaybeUninit<u8>],
) -> Poll<io::Result<usize>> {
    if spare.is_empty() {
        return Poll::Ready(Ok(0));
    }
    let avail = ready!(reader.as_mut().poll_fill_buf(cx))?;
    let n = avail.len().min(spare.len());
    spare[..n].write_copy_of_slice(&avail[..n]);
    reader.consume(n);
    Poll::Ready(Ok(n))
}

pub(crate) async fn read_into_spare(
    reader: &mut impl ReadSpare,
    spare: &mut [MaybeUninit<u8>],
) -> io::Result<usize> {
    poll_fn(|cx| reader.poll_read_spare(cx, spare)).await
}

pub(crate) async fn read_all<'v, 's>(
    strand: &mut Strand<'v, 's>,
    reader: &mut impl ReadSpare,
    embryo: &mut BinEmbryo<'v>,
) -> Result<'v, 's, ()> {
    loop {
        if embryo.spare_capacity_mut().is_empty() {
            embryo.reserve(strand, 1);
        }
        let read = read_into_spare(reader, embryo.spare_capacity_mut())
            .await
            .into_sys(strand)?;
        if read == 0 {
            break;
        }
        unsafe { embryo.advance(read) };
    }
    Ok(())
}

/// Resolves `path` to an absolute path for the VFS, which knows nothing of the
/// strand's current directory or its per-drive directories.
pub(crate) fn absolute_path<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    resolve_path(strand, global.local, path, Resolution::Absolute)
}

/// Converts a junction target, or `nil` for none, to an absolute path. A
/// relative target is resolved against the current directory, since the VFS
/// can't know it.
pub(crate) fn junction_target<'v, 's>(
    strand: &mut Strand<'v, 's>,
    target: &Value<'v>,
) -> Result<'v, 's, Option<vfs_path::PathBuf>> {
    if target.is_nil() {
        return Ok(None);
    }
    let target = path_from_value(strand, target, Resolution::Absolute)?;
    Ok(Some(target))
}

pub(crate) async fn read_junction<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let target = local
        .vfs()
        .read_junction(path.to_path())
        .await
        .into_sys(strand)?;
    create_path(strand, global, target, out)
}

pub(crate) async fn set_junction<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    target: &Value<'v>,
) -> Result<'v, 's, ()> {
    let target = junction_target(strand, target)?;
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    local
        .vfs()
        .set_junction(
            path.to_path(),
            target.as_ref().map(|target| target.to_path()),
        )
        .await
        .into_sys(strand)
}

async fn metadata<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    resolve: Resolve,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let metadata = vfs
        .metadata_resolved(path.to_path(), resolve)
        .await
        .into_sys(strand)?;
    create_metadata(strand, global, metadata, out);
    Ok(())
}

async fn fs_metadata<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    resolve: Resolve,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let metadata = vfs
        .fs_metadata(path.to_path(), resolve)
        .await
        .into_sys(strand)?;
    create_fs_metadata(strand, global, metadata, out);
    Ok(())
}

fn parse_attr_bool<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Option<bool>> {
    value
        .map(|value| util::bool(strand, value, "attr"))
        .transpose()
}

fn attrs_patch<'v, 's, 'a>(
    strand: &mut Strand<'v, 's>,
    values: impl IntoIterator<Item = (AttrFlags, Option<Slot<'v, 'a>>)>,
) -> Result<'v, 's, Vec<(AttrFlags, Option<bool>)>>
where
    'v: 'a,
{
    let mut patch = Vec::new();
    for (flag, value) in values {
        patch.push((flag, parse_attr_bool(strand, value)?));
    }
    Ok(patch)
}

const RESOLVE_EXPECTED: &str = "resolve: expected :TARGET:, :LINK:, :MOUNT: or :CROSS:";
const STOP_EXPECTED: &str = "stop: expected :MOUNT: or :CROSS:";
const STOP_OR_FALSE_EXPECTED: &str = "stop: expected :MOUNT:, :CROSS: or false";

pub(crate) fn resolve_sym<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    slot: Option<Slot<'v, '_>>,
    default: Resolve,
) -> Result<'v, 's, Resolve> {
    match slot {
        Some(slot) => parse_resolve(strand, global, slot, RESOLVE_EXPECTED),
        None => Ok(default),
    }
}

/// Parses the `stop:` of `remove` or `move`, which defaults to `:CROSS:`.
fn stop_sym<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    slot: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Stop> {
    match slot {
        Some(slot) => parse_stop(strand, global, slot, STOP_EXPECTED),
        None => Ok(Stop::Cross),
    }
}

/// Parses the `stop:` of `glob` or `copy`, where `false`, the default, stops
/// at nothing.
fn stop_or_false<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    slot: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Option<Stop>> {
    match slot {
        None => Ok(None),
        Some(slot) => match slot.as_bool(strand) {
            Some(false) => Ok(None),
            Some(true) => Err(Error::value(strand, STOP_OR_FALSE_EXPECTED)),
            None => parse_stop(strand, global, slot, STOP_OR_FALSE_EXPECTED).map(Some),
        },
    }
}

fn parse_stop<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    slot: Slot<'v, '_>,
    expected: &'static str,
) -> Result<'v, 's, Stop> {
    let sym = slot
        .as_sym(strand)
        .ok_or_else(|| Error::type_error(strand, expected))?;
    let syms = &global.syms;
    if sym == syms.mount {
        Ok(Stop::Mount)
    } else if sym == syms.cross {
        Ok(Stop::Cross)
    } else {
        Err(Error::value(strand, expected))
    }
}

/// Parses an optional Bool option, which defaults to `false`.
fn flag<'v, 's>(
    strand: &mut Strand<'v, 's>,
    slot: Option<Slot<'v, '_>>,
    name: &'static str,
) -> Result<'v, 's, bool> {
    slot.map(|slot| crate::util::bool(strand, slot, name))
        .transpose()
        .map(|flag| flag.unwrap_or(false))
}

fn parse_resolve<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    slot: Slot<'v, '_>,
    expected: &'static str,
) -> Result<'v, 's, Resolve> {
    let sym = slot
        .as_sym(strand)
        .ok_or_else(|| Error::type_error(strand, expected))?;
    let syms = &global.syms;
    [
        (syms.target, Resolve::Target),
        (syms.link, Resolve::Link),
        (syms.mount, Resolve::Mount),
        (syms.cross, Resolve::Cross),
    ]
    .into_iter()
    .find_map(|(candidate, resolve)| (sym == candidate).then_some(resolve))
    .ok_or_else(|| Error::value(strand, expected))
}

pub(crate) fn parse_mode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    value: Slot<'v, '_>,
) -> Result<'v, 's, VfsMode> {
    if let Some(mode) = global.types.mode.cast_flags(&value) {
        Ok(mode.0)
    } else {
        Ok(VfsMode::from_bits_retain(value.to_u32(strand)?))
    }
}

fn metadata_patch<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    [mode, owner, group]: [Option<Slot<'v, '_>>; 3],
    [modified, accessed, created]: [Option<Slot<'v, '_>>; 3],
    resolve: Option<Slot<'v, '_>>,
    attrs: Vec<(AttrFlags, Option<bool>)>,
) -> Result<'v, 's, dolang_vfs::metadata::MetadataPatch> {
    let mode = mode
        .map(|mode| parse_mode(strand, global, mode))
        .transpose()?;
    let owner = owner
        .map(|owner| parse_ownership_identity(strand, &owner, "owner"))
        .transpose()?;
    let group = group
        .map(|group| parse_ownership_identity(strand, &group, "group"))
        .transpose()?;
    let modified = parse_timestamp_arg(strand, modified, "modified")?;
    let accessed = parse_timestamp_arg(strand, accessed, "accessed")?;
    let created = parse_timestamp_arg(strand, created, "created")?;
    let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
    let mut patch = dolang_vfs::metadata::MetadataPatch::new();
    if let Some(mode) = mode {
        patch.mode(mode);
    }
    if let Some(owner) = owner {
        patch.user(owner);
    }
    if let Some(group) = group {
        patch.group(group);
    }
    if let Some(accessed) = accessed {
        patch.accessed(accessed);
    }
    if let Some(modified) = modified {
        patch.modified(modified);
    }
    if let Some(created) = created {
        patch.created(created);
    }
    for (flag, value) in attrs {
        patch.attribute(flag, value);
    }
    patch.resolve(resolve);
    Ok(patch)
}

async fn update_metadata<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    paths: Vec<vfs_path::PathBuf>,
    patch: dolang_vfs::metadata::MetadataPatch,
) -> Result<'v, 's, ()> {
    let paths = paths
        .into_iter()
        .map(|path| absolute_path(strand, global, path.to_path()))
        .collect::<Result<'v, 's, Vec<_>>>()?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let paths: Vec<_> = paths.iter().map(vfs_path::PathBuf::to_path).collect();
    vfs.update_metadata(&paths, patch).await.into_sys(strand)?;
    Ok(())
}

async fn remove<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    all: bool,
    ignore: bool,
    stop: Stop,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.remove(
        path.to_path(),
        VfsRemoveOptions::new()
            .with_all(all)
            .with_ignore(ignore)
            .with_stop(stop),
    )
    .await
    .into_sys(strand)
}

async fn exists<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let res = vfs.metadata(path.to_path()).await.map(|_| ());
    strand.store(
        out,
        match res {
            Ok(()) => true,
            // A path through a file fails with `ENOTDIR`, or on Windows
            // either `ERROR_PATH_NOT_FOUND` or `ERROR_DIRECTORY`
            Err(e)
                if matches!(
                    e.kind(),
                    VfsErrorKind::NotFound | VfsErrorKind::NotADirectory
                ) =>
            {
                false
            }
            Err(e) => return Err(e.into_sys(strand)),
        },
    );
    Ok(())
}

/// Reads the directory at `path`. Without a block, stores a tuple of its
/// entries. With one, calls it with an iterator that reads the directory as it
/// advances and is closed when the block exits.
async fn entries<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::PathBuf,
    block: Option<&Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let full = absolute_path(strand, global, path.to_path())?;
    let local = global.local.get(strand);
    let mut read_dir = local
        .vfs()
        .read_dir(full.to_path())
        .await
        .into_sys(strand)?;

    let Some(block) = block else {
        let mut found = Vec::new();
        while let Some(entry) = read_dir.next_entry().await.into_sys(strand)? {
            found.push(entry);
        }
        drop(read_dir);
        return strand.tuple_with(
            found.len(),
            |strand, index, slot| readdir::create_dir_entry(strand, &found[index], global, slot),
            out,
        );
    };

    with_slots!(strand, |mut iter| {
        global.types.dir_entry_iter.create_with_annex(
            strand,
            DirEntryIter {
                read_dir: Some(read_dir),
            },
            DirEntryIterAnnex { global },
            &mut iter,
        );
        let result = call!(strand, block, &iter, out);
        // Closed however the block exits
        let cast = global.types.dir_entry_iter.cast(&iter).unwrap();
        let closed = with_instance!(strand, cast, |iter| {
            iter.borrow_mut(strand).map(|mut iter| iter.read_dir = None)
        });
        result.and(closed)
    })
}

/// Reads the whole file at `path`, as `Bin`, or as `Str` when `text`.
async fn read<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    text: bool,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let mut file = file::open(strand, global, path, "r").await?;
    let mut embryo = BinEmbryo::new_with_capacity(strand, 8192);
    let read_result = read_all(strand, &mut file, &mut embryo).await;
    let close_result = file.close().await;
    read_result?;
    close_result.into_sys(strand)?;
    if text {
        embryo
            .finish_str(strand, out)
            .map_err(|_| Error::data(strand, "invalid UTF-8 data"))?;
    } else {
        embryo.finish(strand, out);
    }
    Ok(())
}

async fn write<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    data: Slot<'v, '_>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    write_with_mode(strand, global, path, data, out, "w").await
}

async fn append<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    data: Slot<'v, '_>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    write_with_mode(strand, global, path, data, out, "a").await
}

async fn write_with_mode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    data: Slot<'v, '_>,
    out: impl Output<'v>,
    mode: &str,
) -> Result<'v, 's, ()> {
    let mut file = file::open(strand, global, path, mode).await?;
    let bytes_written = match data.view(strand) {
        View::Str(s) => {
            let s = s.pin();
            file.write_all(s.as_bytes()).await.map(|_| s.len())
        }
        View::Bin(b) => {
            let b = b.pin();
            file.write_all(&b).await.map(|_| b.len())
        }
        _ => {
            let _ = file.close().await;
            return Err(Error::type_error(strand, "expected `Str` or `Bin`"));
        }
    };

    let close_result = file.close().await;
    let bytes_written = bytes_written.into_sys(strand)?;
    close_result.into_sys(strand)?;
    strand.store(out, bytes_written);
    Ok(())
}

async fn set_size<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    size: u64,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let file = vfs
        .open_options()
        .read(true)
        .write(true)
        .create(true)
        .open(path.to_path())
        .await
        .into_sys(strand)?;
    let set_size_result = file.set_size(size).await;
    let close_result = file.close().await;
    set_size_result.into_sys(strand)?;
    close_result.into_sys(strand)?;
    Ok(())
}

/// Opens `path` only to flush it, which is what a path-level sync can do:
/// durability is a property of an open handle, so there is no syscall that
/// takes a path.
///
/// Opened for writing because that is what Windows requires —
/// `FlushFileBuffers` fails on a read-only handle — even though a read-only
/// descriptor is enough for `fsync` on Unix. Not `create`, unlike `set_size`:
/// syncing a file into existence would be a strange thing to have asked for.
async fn sync_file<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    data: bool,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let file = vfs
        .open_options()
        .write(true)
        .open(path.to_path())
        .await
        .into_sys(strand)?;
    let sync_result = if data {
        file.sync_data().await
    } else {
        file.sync_all().await
    };
    let close_result = file.close().await;
    sync_result.into_sys(strand)?;
    close_result.into_sys(strand)?;
    Ok(())
}

/// How [`copy`] copies, as [`Vfs::copy`](dolang_vfs::Vfs::copy) takes it.
struct CopyOptions {
    all: bool,
    stop: Option<Stop>,
    follow: bool,
    merge: bool,
}

async fn copy<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    from: vfs_path::Path<'_>,
    to: vfs_path::Path<'_>,
    options: CopyOptions,
) -> Result<'v, 's, ()> {
    let CopyOptions {
        all,
        stop,
        follow,
        merge,
    } = options;
    let from_path = absolute_path(strand, global, from)?;
    let to_path = absolute_path(strand, global, to)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.copy(
        from_path.to_path(),
        to_path.to_path(),
        VfsCopyOptions::new()
            .with_all(all)
            .with_stop(stop)
            .with_follow(follow)
            .with_merge(merge),
    )
    .await
    .into_sys(strand)?;
    Ok(())
}

async fn move_<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    from: vfs_path::Path<'_>,
    to: vfs_path::Path<'_>,
    all: bool,
    stop: Stop,
    merge: bool,
) -> Result<'v, 's, ()> {
    let from_path = absolute_path(strand, global, from)?;
    let to_path = absolute_path(strand, global, to)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.move_path(
        from_path.to_path(),
        to_path.to_path(),
        VfsMoveOptions::new()
            .with_all(all)
            .with_stop(stop)
            .with_merge(merge),
    )
    .await
    .into_sys(strand)?;
    Ok(())
}

async fn rename<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    from: vfs_path::Path<'_>,
    to: vfs_path::Path<'_>,
    replace: bool,
) -> Result<'v, 's, ()> {
    let from_path = absolute_path(strand, global, from)?;
    let to_path = absolute_path(strand, global, to)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.rename(from_path.to_path(), to_path.to_path(), replace)
        .await
        .into_sys(strand)?;
    Ok(())
}

async fn symlink<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    src: vfs_path::Path<'_>,
    dst: vfs_path::Path<'_>,
) -> Result<'v, 's, ()> {
    let cwd = global.local.get(strand).cwd().clone();
    let target = global.local.get(strand).target().os().path_kind();
    let src = convert_path_kind(strand, src.to_path_buf(), target)?;
    let dst = absolute_path(strand, global, dst)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.symlink(cwd.to_path(), src.to_path(), dst.to_path())
        .await
        .into_sys(strand)?;
    Ok(())
}

async fn hard_link<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    src: vfs_path::Path<'_>,
    dst: vfs_path::Path<'_>,
) -> Result<'v, 's, ()> {
    let src_path = absolute_path(strand, global, src)?;
    let dst_path = absolute_path(strand, global, dst)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.hard_link(src_path.to_path(), dst_path.to_path())
        .await
        .into_sys(strand)?;
    Ok(())
}

async fn symlink_dir<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    src: vfs_path::Path<'_>,
    dst: vfs_path::Path<'_>,
) -> Result<'v, 's, ()> {
    let target = global.local.get(strand).target().os().path_kind();
    let src = convert_path_kind(strand, src.to_path_buf(), target)?;
    let dst = absolute_path(strand, global, dst)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.symlink_dir(src.to_path(), dst.to_path())
        .await
        .into_sys(strand)?;
    Ok(())
}

async fn symlink_file<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    src: vfs_path::Path<'_>,
    dst: vfs_path::Path<'_>,
) -> Result<'v, 's, ()> {
    let target = global.local.get(strand).target().os().path_kind();
    let src = convert_path_kind(strand, src.to_path_buf(), target)?;
    let dst = absolute_path(strand, global, dst)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.symlink_file(src.to_path(), dst.to_path())
        .await
        .into_sys(strand)?;
    Ok(())
}

async fn create_dir<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    all: bool,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    vfs.create_dir(path.to_path(), all, None)
        .await
        .into_sys(strand)?;
    Ok(())
}

async fn remove_dir<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    all: bool,
    ignore: bool,
) -> Result<'v, 's, ()> {
    let path = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let result = vfs
        .remove_dir(
            path.to_path(),
            VfsRemoveDirOptions::new().with_all(all).with_ignore(ignore),
        )
        .await;
    match result {
        Ok(()) => Ok(()),
        Err(e) if ignore && e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into_sys(strand)),
    }
}

fn parse_timestamp_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
    name: &str,
) -> Result<'v, 's, Option<i128>> {
    let Some(value) = value else {
        return Ok(None);
    };
    dolang_ext_core::time::datetime_to_unix_nanos(strand, &value)
        .map(Some)
        .map_err(|_| Error::type_error(strand, format!("{name}: expected DateTime")))
}

fn parse_ownership_identity<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    field: &'static str,
) -> Result<'v, 's, dolang_vfs::security::OwnershipIdentity> {
    if let Some(value) = value.as_int(strand) {
        let value = u32::try_from(value)
            .map_err(|_| Error::type_error(strand, "expected non-negative Int or Str"))?;
        Ok(dolang_vfs::security::OwnershipIdentity::Id(value))
    } else if let Some(value) = value.as_str(strand) {
        Ok(dolang_vfs::security::OwnershipIdentity::Name(
            value.to_string(),
        ))
    } else if let Some(value) = strand
        .try_state::<WindowsSecurityTag>()
        .and_then(|windows| windows.types.sid.cast(value))
    {
        Ok(dolang_vfs::security::OwnershipIdentity::Sid(
            with_instance!(strand, value, |value| value.annex().clone()),
        ))
    } else {
        Err(Error::type_error(
            strand,
            match field {
                "owner" => "owner: expected Int, str, or security.Sid",
                "group" => "group: expected Int, str, or security.Sid",
                _ => "expected Int, str, or security.Sid",
            },
        ))
    }
}

/// Shared implementation for `fs.absolute` and `Path.absolute`.
pub(crate) fn path_absolute<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    base: Option<Slot<'v, '_>>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let absolute = match base {
        Some(base) => {
            let base = path_from_value(strand, &base, Resolution::Lexical)?;
            let base = resolve_relative(strand, global.local, base.to_path())?;
            resolve::resolve_against_base(strand, global.local, path, base.to_path())?
        }
        None => resolve_relative(strand, global.local, path)?,
    };
    create_path(strand, global, absolute, out)
}

/// Implementation of `fs.windows.Path.verbatim`.
///
/// A relative path is resolved against the strand's current directory first,
/// and a drive-relative one (`D:file`) against that drive's directory.
pub(crate) fn path_verbatim<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        if global.local.get(strand).cwd().kind() != vfs_path::Kind::Windows {
            return Err(Error::value(
                strand,
                "a relative path has no verbatim form when the current directory isn't a Windows path",
            ));
        }
        let joined = absolute_path(strand, global, path)?;
        // A verbatim directory passes through `to_verbatim` unchanged, so
        // resolve the relative part's `.` and `..` here.
        if joined
            .windows_prefix()
            .is_some_and(|prefix| prefix.is_verbatim())
        {
            joined.normalize()
        } else {
            joined
        }
    };
    absolute
        .to_verbatim()
        .map_err(|error| Error::value(strand, error.to_string()))
}

async fn well_known_path<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    key: WellKnownPath,
    app: Option<&str>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let env = local.env().flatten_delta();
    let path = vfs.well_known_path(key, app, &env).await.into_sys(strand)?;
    match path {
        Some(path) => create_path(strand, global, path, out)?,
        None => strand.store(out, dolang::runtime::value::Nil),
    }
    Ok(())
}

/// Computes the difference between normalized absolute paths without filesystem access.
fn relative_components(
    path: vfs_path::Path<'_>,
    base: vfs_path::Path<'_>,
) -> Option<vfs_path::PathBuf> {
    if path.kind() != base.kind()
        || !path.is_absolute()
        || !base.is_absolute()
        || path.windows_prefix() != base.windows_prefix()
    {
        return None;
    }
    let mut path_components = path.components().peekable();
    let mut base_components = base.components().peekable();
    while path_components.peek().is_some() && path_components.peek() == base_components.peek() {
        path_components.next();
        base_components.next();
    }
    let mut relative = vfs_path::PathBuf::empty(path.kind());
    let dotdot = vfs_path::Path::new("..", path.kind()).expect(".. is valid");
    for component in base_components {
        if !component.is_normal() {
            return None;
        }
        relative.push(dotdot).ok()?;
    }
    for component in path_components {
        if !component.is_normal() {
            return None;
        }
        relative
            .push(vfs_path::Path::new(component.as_str(), path.kind()).ok()?)
            .ok()?;
    }
    if relative.as_str().is_empty() {
        relative
            .push(vfs_path::Path::new(".", path.kind()).expect(". is valid"))
            .ok()?;
    }
    Some(relative)
}

fn relative_path<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    base: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Option<vfs_path::PathBuf>> {
    // Absolute paths of either kind are compared as they are.
    let base = match base {
        Some(base) => {
            let base = path_from_value(strand, &base, Resolution::Lexical)?;
            resolve_relative(strand, global.local, base.to_path())?
        }
        None => global.local.get(strand).cwd().clone(),
    };
    let path = resolve_relative(strand, global.local, path)?;
    let base = convert_path_kind(strand, base, path.kind())?;
    let path = path.normalize();
    let base = base.normalize();
    Ok(relative_components(path.to_path(), base.to_path()))
}

/// Shared implementation for `fs.relative` and `Path.relative`.
pub(crate) fn path_relative<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    base: Option<Slot<'v, '_>>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let relative = relative_path(strand, global, path, base)?.ok_or_else(|| {
        Error::value(
            strand,
            "paths cannot be made relative: incompatible or unresolved roots",
        )
    })?;
    create_path(strand, global, relative, out)?;
    Ok(())
}

/// Shared implementation for `fs.shorten` and `Path.shorten`.
pub(crate) fn path_shorten<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    base: Option<Slot<'v, '_>>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let shortened = relative_path(strand, global, path, base)?
        .filter(|relative| relative.as_str().len() < path.as_str().len())
        .unwrap_or_else(|| path.to_path_buf());
    create_path(strand, global, shortened, out)?;
    Ok(())
}

/// Shared implementation for `fs.canonical` and `Path.canonical`.
pub(crate) async fn path_canonical<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let absolute = absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let vfs = local.vfs();
    let canonical = vfs
        .canonicalize(absolute.to_path())
        .await
        .into_sys(strand)?;
    create_path(strand, global, canonical, out)?;
    Ok(())
}

/// The key arguments of `glob`.
pub(crate) struct GlobArgs<'v, 'a> {
    pub(crate) exclude: Option<Slot<'v, 'a>>,
    pub(crate) max_depth: Option<Slot<'v, 'a>>,
    pub(crate) stop: Option<Slot<'v, 'a>>,
    pub(crate) follow: Option<Slot<'v, 'a>>,
    pub(crate) ignore: Option<Slot<'v, 'a>>,
    pub(crate) hidden: Option<Slot<'v, 'a>>,
    pub(crate) limit: Option<Slot<'v, 'a>>,
    pub(crate) sorted: Option<Slot<'v, 'a>>,
}

/// The patterns `exclude:` gives: one as a `Str`, or an iterable of them.
async fn exclude_patterns<'v, 's>(
    strand: &mut Strand<'v, 's>,
    exclude: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Vec<String>> {
    let Some(exclude) = exclude else {
        return Ok(Vec::new());
    };
    if let Some(pattern) = exclude.as_str(strand) {
        return Ok(vec![pattern.to_string()]);
    }
    with_slots!(strand, |mut iter, mut item| {
        let mut patterns = Vec::new();
        exclude.iter(strand, &mut iter).await?;
        while iter.next(strand, &mut item).await? {
            let Some(pattern) = item.as_str(strand) else {
                return Err(Error::type_error(strand, "exclude: expected Str"));
            };
            patterns.push(pattern.to_string());
        }
        Ok(patterns)
    })
}

/// Expands `patterns` beneath `root`. A last positional that isn't a `Str`
/// is a block. Without one, stores a tuple of the matches. With one, calls
/// it with an iterator that walks as it advances and is closed when the
/// block exits.
async fn glob<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    root: Option<vfs_path::Path<'_>>,
    mut patterns: Vec<Slot<'v, '_>>,
    args: GlobArgs<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let block = match patterns.last() {
        Some(last) if last.as_str(strand).is_none() => patterns.pop(),
        _ => None,
    };
    let mut include = Vec::with_capacity(patterns.len());
    for pattern in &patterns {
        let Some(pattern) = pattern.as_str(strand) else {
            return Err(Error::type_error(strand, "pattern: expected Str"));
        };
        include.push(pattern.to_string());
    }
    let pattern = Patterns {
        include,
        exclude: exclude_patterns(strand, args.exclude).await?,
    };
    let options = WalkOptions::new()
        .with_max_depth(match args.max_depth {
            Some(v) => Some(v.to_usize(strand)?),
            None => None,
        })
        .with_stop(stop_or_false(strand, global, args.stop)?)
        .with_follow(flag(strand, args.follow, "follow")?)
        .with_ignore(flag(strand, args.ignore, "ignore")?)
        .with_hidden(flag(strand, args.hidden, "hidden")?)
        .with_limit(match args.limit {
            Some(v) => Some(v.to_usize(strand)?),
            None => None,
        })
        // Matches are sorted unless a block takes them as they are found
        .with_unordered(match args.sorted {
            Some(_) => !flag(strand, args.sorted, "sorted")?,
            None => block.is_some(),
        });

    let root = root.unwrap_or_else(|| {
        vfs_path::Path::empty(global.local.get(strand).target().os().path_kind())
    });
    let abs_root = absolute_path(strand, global, root)?;
    let vfs = global.local.get(strand).vfs();

    // Results are relative to `root`, which `Path.glob` passes as its receiver
    let Some(block) = block else {
        let paths = vfs
            .glob(pattern, abs_root.to_path(), options)
            .await
            .into_sys(strand)?;
        return strand.tuple_with(
            paths.len(),
            |strand, index, slot| {
                let resolved = root.resolve(paths[index].to_path()).into_sys(strand)?;
                let annex = PathAnnex::try_new(strand, resolved, global)?;
                create_path_annex(strand, annex, slot);
                Ok(())
            },
            out,
        );
    };

    let stream = vfs
        .glob_stream(pattern, abs_root.to_path(), options)
        .await
        .into_sys(strand)?;
    with_slots!(strand, |mut iter| {
        global.types.glob_iter.create_with_annex(
            strand,
            GlobIter {
                stream: Some(stream),
            },
            GlobIterAnnex {
                global,
                root: root.to_path_buf(),
            },
            &mut iter,
        );
        let result = call!(strand, &block, &iter, out);
        // Closed however the block exits
        let cast = global.types.glob_iter.cast(&iter).unwrap();
        let mut stream = with_instance!(strand, cast, |iter| {
            iter.borrow_mut(strand).map(|mut iter| iter.stream.take())
        });
        // A remote target is told now, not whenever the stream is dropped
        if let Ok(Some(stream)) = &mut stream {
            stream.close().await;
        }
        result.and(stream.map(drop))
    })
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, FsGlobal<'v>>) {
    let parent = builder.sym("parent");
    let prefix = builder.sym("prefix");
    let suffix = builder.sym("suffix");
    let all = builder.sym("all");
    let ignore = builder.sym("ignore");
    let stop = builder.sym("stop");
    let follow = builder.sym("follow");
    let merge = builder.sym("merge");
    let max_depth = builder.sym("max_depth");
    let exclude = builder.sym("exclude");
    let resolve = builder.sym("resolve");
    let mode = builder.sym("mode");
    let data_kw = builder.sym("data");
    let owner = builder.sym("owner");
    let group = builder.sym("group");
    let dacl = builder.sym("dacl");
    let sacl = builder.sym("sacl");
    let default_acl = builder.sym("default");
    let kind_acl = builder.sym("kind");
    let namespace = builder.sym("namespace");
    let modified = builder.sym("modified");
    let accessed = builder.sym("accessed");
    let created = builder.sym("created");
    let readonly = builder.sym("readonly");
    let hidden = builder.sym("hidden");
    let sorted = builder.sym("sorted");
    let limit = builder.sym("limit");
    let system = builder.sym("system");
    let archive = builder.sym("archive");
    let compressed = builder.sym("compressed");
    let sparse = builder.sym("sparse");
    let temporary = builder.sym("temporary");
    let offline = builder.sym("offline");
    let not_content_indexed = builder.sym("not_content_indexed");
    let immutable = builder.sym("immutable");
    let append_only = builder.sym("append_only");
    let no_dump = builder.sym("no_dump");
    let no_atime = builder.sym("no_atime");
    let no_copy_on_write = builder.sym("no_copy_on_write");
    let dir_sync = builder.sym("dir_sync");
    let casefold = builder.sym("casefold");
    let data_journaling = builder.sym("data_journaling");
    let no_compress = builder.sym("no_compress");
    let project_inherit = builder.sym("project_inherit");
    let secure_delete = builder.sym("secure_delete");
    let sync = builder.sym("sync");
    let no_tail_merge = builder.sym("no_tail_merge");
    let top_dir = builder.sym("top_dir");
    let undelete = builder.sym("undelete");
    let direct_access = builder.sym("direct_access");
    let extent_format = builder.sym("extent_format");
    let opaque = builder.sym("opaque");
    let app = builder.sym("app");
    let replace = builder.sym("replace");
    let range = builder.sym("range");
    let size_kw = builder.sym("size");
    let offset = builder.sym("offset");
    let clone = builder.sym("clone");
    let module = builder
        .module("fs")
        .function("open", async move |strand, args, out| {
            let syms = &global.syms.open;
            let mut keys = [syms.buffer; 1 + OPEN_KEYS];
            keys[1..].copy_from_slice(&syms.keys);
            let ([path], opts, _) = args
                .unpack::<1, 0, 2, { 1 + OPEN_KEYS }, 1, { 3 + OPEN_KEYS }, false, false>(
                    strand,
                    [],
                    keys,
                )?;
            let [opt1, opt2, buffer, keys @ ..] = opts;
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            file::open_file(
                strand,
                global,
                path.to_path(),
                opt1,
                opt2,
                buffer,
                keys,
                out,
            )
            .await
        })
        .function("remove", async move |strand, args, _out| {
            unpack!(strand, args => ?:all, ?:ignore, ?:stop, *paths);
            let stop = stop_sym(strand, global, stop)?;
            let all = match all {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            let ignore = match ignore {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            for path in paths {
                let path = path_from_value(strand, &path, Resolution::Lexical)?;
                remove(strand, global, path.to_path(), all, ignore, stop).await?;
            }
            Ok(())
        })
        .function("metadata", async move |strand, args, out| {
            unpack!(strand, args => path, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            metadata(strand, global, path.to_path(), resolve, out).await
        })
        .function("fs_metadata", async move |strand, args, out| {
            unpack!(strand, args => path, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            fs_metadata(strand, global, path.to_path(), resolve, out).await
        })
        .function("acl", async move |strand, args, out| {
            unpack!(strand, args => path, ?kind_acl: kind, ?default_acl: default, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let kind = security::acl_kind_sym(strand, kind)?;
            let default = acl_default(strand, default.as_deref())?;
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            acl(strand, global, path.to_path(), kind, default, resolve, out).await
        })
        .function("set_acl", async move |strand, args, _out| {
            unpack!(strand, args =>
                path,
                acl_value,
                ?kind_acl: kind,
                ?default_acl: default,
                ?:resolve
            );
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let (kind, acl) = security::resolve_acl_input(
                strand,
                &acl_value,
                kind,
                &security::SpecPath::root("set_acl.acl"),
            )
            .await?;
            let default = acl_default(strand, default.as_deref())?;
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            set_acl(
                strand,
                global,
                path.to_path(),
                kind,
                acl.as_ref(),
                default,
                resolve,
            )
            .await
        })
        .function("xattrs", async move |strand, args, out| {
            unpack!(strand, args => path, ?:namespace, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            xattr::path_list(strand, global, path.to_path(), namespace, resolve, out).await
        })
        .function("streams", async move |strand, args, out| {
            unpack!(strand, args => path, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            stream::path_list(strand, global, path.to_path(), resolve, out).await
        })
        .function("xattr", async move |strand, args, out| {
            unpack!(strand, args => path, name, ?:namespace, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            xattr::path_get(
                strand,
                global,
                path.to_path(),
                &name,
                namespace,
                resolve,
                out,
            )
            .await
        })
        .function("set_xattr", async move |strand, args, _out| {
            unpack!(strand, args => path, name, value, ?:namespace, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            xattr::path_set(
                strand,
                global,
                path.to_path(),
                &name,
                namespace,
                &value,
                resolve,
            )
            .await
        })
        .function("remove_xattr", async move |strand, args, _out| {
            unpack!(strand, args => path, name, ?:namespace, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            xattr::path_remove(strand, global, path.to_path(), &name, namespace, resolve).await
        })
        .function("exists", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            exists(strand, global, path.to_path(), out).await
        })
        .function("read", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            read(strand, global, path.to_path(), false, out).await
        })
        .function("read_str", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            read(strand, global, path.to_path(), true, out).await
        })
        .function("write", async move |strand, args, out| {
            unpack!(strand, args => path, data);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            write(strand, global, path.to_path(), data, out).await
        })
        .function("append", async move |strand, args, out| {
            unpack!(strand, args => path, data);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            append(strand, global, path.to_path(), data, out).await
        })
        .function("set_size", async move |strand, args, _out| {
            unpack!(strand, args => path, size);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let size = size
                .to_i64(strand)
                .map_err(|_| Error::type_error(strand, "size must be a non-negative integer"))?;
            let size = u64::try_from(size)
                .map_err(|_| Error::type_error(strand, "size must be a non-negative integer"))?;
            set_size(strand, global, path.to_path(), size).await
        })
        .function("sync", async move |strand, args, _out| {
            unpack!(strand, args => path, ?data_kw: data);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let data = data
                .map(|data| util::bool(strand, data, "data"))
                .transpose()?
                .unwrap_or(false);
            sync_file(strand, global, path.to_path(), data).await
        })
        .function("update_metadata", async move |strand, args, _out| {
            unpack!(strand, args =>
                ?:mode,
                ?:owner,
                ?:group,
                ?:modified,
                ?:accessed,
                ?:created,
                ?:resolve,
                ?:readonly,
                ?:hidden,
                ?:system,
                ?:archive,
                ?:compressed,
                ?:sparse,
                ?:temporary,
                ?:offline,
                ?:not_content_indexed,
                ?:immutable,
                ?:append_only,
                ?:no_dump,
                ?:no_atime,
                ?:no_copy_on_write,
                ?:dir_sync,
                ?:casefold,
                ?:data_journaling,
                ?:no_compress,
                ?:project_inherit,
                ?:secure_delete,
                ?:sync,
                ?:no_tail_merge,
                ?:top_dir,
                ?:undelete,
                ?:direct_access,
                ?:extent_format,
                ?:opaque,
                *paths
            );
            let attrs = attrs_patch(
                strand,
                [
                    (AttrFlags::READONLY, readonly),
                    (AttrFlags::HIDDEN, hidden),
                    (AttrFlags::SYSTEM, system),
                    (AttrFlags::ARCHIVE, archive),
                    (AttrFlags::COMPRESSED, compressed),
                    (AttrFlags::SPARSE, sparse),
                    (AttrFlags::TEMPORARY, temporary),
                    (AttrFlags::OFFLINE, offline),
                    (AttrFlags::NOT_CONTENT_INDEXED, not_content_indexed),
                    (AttrFlags::IMMUTABLE, immutable),
                    (AttrFlags::APPEND_ONLY, append_only),
                    (AttrFlags::NO_DUMP, no_dump),
                    (AttrFlags::NO_ATIME, no_atime),
                    (AttrFlags::NO_COPY_ON_WRITE, no_copy_on_write),
                    (AttrFlags::DIR_SYNC, dir_sync),
                    (AttrFlags::CASEFOLD, casefold),
                    (AttrFlags::DATA_JOURNALING, data_journaling),
                    (AttrFlags::NO_COMPRESS, no_compress),
                    (AttrFlags::PROJECT_INHERIT, project_inherit),
                    (AttrFlags::SECURE_DELETE, secure_delete),
                    (AttrFlags::SYNC, sync),
                    (AttrFlags::NO_TAIL_MERGE, no_tail_merge),
                    (AttrFlags::TOP_DIR, top_dir),
                    (AttrFlags::UNDELETE, undelete),
                    (AttrFlags::DIRECT_ACCESS, direct_access),
                    (AttrFlags::EXTENT_FORMAT, extent_format),
                    (AttrFlags::OPAQUE, opaque),
                ],
            )?;
            let patch = metadata_patch(
                strand,
                global,
                [mode, owner, group],
                [modified, accessed, created],
                resolve,
                attrs,
            )?;
            let mut requested_paths = Vec::new();
            for path in paths {
                requested_paths.push(path_from_value(strand, &path, Resolution::Lexical)?);
            }
            if requested_paths.is_empty() {
                return Err(Error::missing_positional(strand, 0));
            }
            update_metadata(strand, global, requested_paths, patch).await?;
            Ok(())
        })
        .function("is_absolute", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            strand.store(out, path.is_absolute());
            Ok(())
        })
        .function("home_dir", async move |strand, args, out| {
            unpack!(strand, args =>);
            well_known_path(strand, global, WellKnownPath::HomeDir, None, out).await
        })
        .function("cache_dir", async move |strand, args, out| {
            unpack!(strand, args => ?:app);
            let app = app.and_then(|s| s.as_str(strand).map(|s| s.to_string()));
            well_known_path(strand, global, WellKnownPath::CacheDir, app.as_deref(), out).await
        })
        .function("data_dir", async move |strand, args, out| {
            unpack!(strand, args => ?:app);
            let app = app.and_then(|s| s.as_str(strand).map(|s| s.to_string()));
            well_known_path(strand, global, WellKnownPath::DataDir, app.as_deref(), out).await
        })
        .function("data_local_dir", async move |strand, args, out| {
            unpack!(strand, args => ?:app);
            let app = app.and_then(|s| s.as_str(strand).map(|s| s.to_string()));
            well_known_path(
                strand,
                global,
                WellKnownPath::DataLocalDir,
                app.as_deref(),
                out,
            )
            .await
        })
        .function("state_dir", async move |strand, args, out| {
            unpack!(strand, args => ?:app);
            let app = app.and_then(|s| s.as_str(strand).map(|s| s.to_string()));
            well_known_path(strand, global, WellKnownPath::StateDir, app.as_deref(), out).await
        })
        .function("temp_dir", async move |strand, args, out| {
            unpack!(strand, args =>);
            well_known_path(strand, global, WellKnownPath::TempDir, None, out).await
        })
        .function("copy", async move |strand, args, out| {
            unpack!(strand, args => from, to, ?:all, ?:stop, ?:follow, ?:merge);
            let from = path_from_value(strand, &from, Resolution::Lexical)?;
            let to = path_from_value(strand, &to, Resolution::Lexical)?;
            let all = match all {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            let stop = stop_or_false(strand, global, stop)?;
            let follow = flag(strand, follow, "follow")?;
            let merge = flag(strand, merge, "merge")?;
            let _ = out;
            let options = CopyOptions {
                all,
                stop,
                follow,
                merge,
            };
            copy(strand, global, from.to_path(), to.to_path(), options).await
        })
        .function("copy_data", async move |strand, args, out| {
            unpack!(strand, args => src, dst, ?:range, ?size_kw: size, ?:offset, ?:clone);
            let src = file::cast_file(global, &src)
                .ok_or_else(|| Error::type_error(strand, "src must be an fs.BaseFile"))?;
            let dst = file::cast_file(global, &dst)
                .ok_or_else(|| Error::type_error(strand, "dst must be an fs.BaseFile"))?;
            file::copy_files(strand, global, src, dst, range, size, offset, clone, out).await
        })
        .function("rename", async move |strand, args, _out| {
            unpack!(strand, args => from, to, ?:replace);
            let from = path_from_value(strand, &from, Resolution::Lexical)?;
            let to = path_from_value(strand, &to, Resolution::Lexical)?;
            let replace = replace
                .map(|value| util::bool(strand, value, "replace"))
                .transpose()?
                .unwrap_or(true);
            rename(strand, global, from.to_path(), to.to_path(), replace).await
        })
        .function("move", async move |strand, args, _out| {
            unpack!(strand, args => from, to, ?:all, ?:stop, ?:merge);
            let from = path_from_value(strand, &from, Resolution::Lexical)?;
            let to = path_from_value(strand, &to, Resolution::Lexical)?;
            let all = match all {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            let stop = stop_sym(strand, global, stop)?;
            let merge = flag(strand, merge, "merge")?;
            move_(
                strand,
                global,
                from.to_path(),
                to.to_path(),
                all,
                stop,
                merge,
            )
            .await
        })
        .function("symlink", async move |strand, args, _out| {
            unpack!(strand, args => src, dst);
            let src = path_from_value(strand, &src, Resolution::Lexical)?;
            let dst = path_from_value(strand, &dst, Resolution::Lexical)?;
            symlink(strand, global, src.to_path(), dst.to_path()).await
        })
        .function("hard_link", async move |strand, args, _out| {
            unpack!(strand, args => src, dst);
            let src = path_from_value(strand, &src, Resolution::Lexical)?;
            let dst = path_from_value(strand, &dst, Resolution::Lexical)?;
            hard_link(strand, global, src.to_path(), dst.to_path()).await
        })
        .function("symlink_dir", async move |strand, args, _out| {
            unpack!(strand, args => src, dst);
            let src = path_from_value(strand, &src, Resolution::Lexical)?;
            let dst = path_from_value(strand, &dst, Resolution::Lexical)?;
            symlink_dir(strand, global, src.to_path(), dst.to_path()).await
        })
        .function("symlink_file", async move |strand, args, _out| {
            unpack!(strand, args => src, dst);
            let src = path_from_value(strand, &src, Resolution::Lexical)?;
            let dst = path_from_value(strand, &dst, Resolution::Lexical)?;
            symlink_file(strand, global, src.to_path(), dst.to_path()).await
        })
        .function("entries", async move |strand, args, out| {
            unpack!(strand, args => path, ?block);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            entries(strand, global, path, block.as_ref(), out).await
        })
        .function("glob", async move |strand, args, out| {
            unpack!(
                strand,
                args => ?:exclude, ?:max_depth, ?:stop, ?:follow, ?:ignore, ?:hidden, ?:limit,
                ?:sorted, *patterns
            );
            let args = GlobArgs {
                exclude,
                max_depth,
                stop,
                follow,
                ignore,
                hidden,
                limit,
                sorted,
            };
            glob(strand, global, None, patterns.collect(), args, out).await
        })
        .function("create_dir", async move |strand, args, _out| {
            unpack!(strand, args => path, ?:all);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let all = match all {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            create_dir(strand, global, path.to_path(), all).await
        })
        .function("remove_dir", async move |strand, args, _out| {
            unpack!(strand, args => ?:all, ?:ignore, *paths);
            let all = match all {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            let ignore = match ignore {
                Some(v) => v
                    .as_bool(strand)
                    .ok_or_else(|| Error::type_error(strand, "expected Bool"))?,
                None => false,
            };
            for path in paths {
                let path = path_from_value(strand, &path, Resolution::Lexical)?;
                remove_dir(strand, global, path.to_path(), all, ignore).await?;
            }
            Ok(())
        });
    module
        .function("normalize", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let normalized = path.normalize();
            create_path(strand, global, normalized, out)?;
            Ok(())
        })
        .function("absolute", async move |strand, args, out| {
            unpack!(strand, args => path, ?base);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            path_absolute(strand, global, path.to_path(), base, out)
        })
        .function("relative", async move |strand, args, out| {
            unpack!(strand, args => path, ?base);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            path_relative(strand, global, path.to_path(), base, out)
        })
        .function("shorten", async move |strand, args, out| {
            unpack!(strand, args => path, ?base);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            path_shorten(strand, global, path.to_path(), base, out)
        })
        .function("canonical", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            path_canonical(strand, global, path.to_path(), out).await
        })
        .function("read_link", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Absolute)?;
            let local = global.local.get(strand);
            let vfs = local.vfs();
            let target = vfs.read_link(path.to_path()).await.into_sys(strand)?;
            create_path(strand, global, target, out)?;
            Ok(())
        })
        .function_with_slots(
            "with_temp_dir",
            async move |strand, args, out, [mut path]| {
                unpack!(strand, args => callable, ?:parent, ?:prefix, ?:suffix);
                let prefix = temp::name_part(strand, prefix, "prefix", "tmp_")?;
                let suffix = temp::name_part(strand, suffix, "suffix", "")?;
                let parent = temp::resolve_temp_parent(strand, global, parent).await?;
                let temp_path =
                    temp::create_temp_dir(strand, global, parent.to_path(), &prefix, &suffix)
                        .await?;
                create_path(strand, global, temp_path.clone(), &mut path)?;
                let result = call!(strand, callable, &path, out);
                let _ = with_interrupt_mask!(strand, InterruptMask::all(), {
                    let local = global.local.get(strand);
                    let vfs = local.vfs();
                    vfs.remove(temp_path.to_path(), VfsRemoveOptions::new().with_all(true))
                        .await
                });
                result
            },
        )
        .function("create_temp_dir", async move |strand, args, out| {
            unpack!(strand, args => ?:parent, ?:prefix, ?:suffix);
            let prefix = temp::name_part(strand, prefix, "prefix", "tmp_")?;
            let suffix = temp::name_part(strand, suffix, "suffix", "")?;
            let parent = temp::resolve_temp_parent(strand, global, parent).await?;
            let temp_path =
                temp::create_temp_dir(strand, global, parent.to_path(), &prefix, &suffix).await?;
            create_path(strand, global, temp_path, out)?;
            Ok(())
        })
        .function("with_temp_file", async move |strand, args, out| {
            let mut keys = [prefix; temp::WITH_TEMP_FILE_KEYS + CREATE_KEYS];
            keys[..temp::WITH_TEMP_FILE_KEYS].copy_from_slice(&[
                prefix,
                suffix,
                parent,
                global.syms.open.buffer,
            ]);
            keys[temp::WITH_TEMP_FILE_KEYS..].copy_from_slice(&global.syms.open.create_keys());
            let ([func], opts, _) = args
                .unpack::<
                    1,
                    0,
                    0,
                    { temp::WITH_TEMP_FILE_KEYS + CREATE_KEYS },
                    1,
                    { temp::WITH_TEMP_FILE_KEYS + CREATE_KEYS },
                    false,
                    false,
                >(strand, [], keys)?;
            let [prefix, suffix, parent, buffer, create @ ..] = opts;
            temp::with_temp_file(
                strand,
                global,
                func,
                [prefix, suffix, parent, buffer],
                create,
                out,
            )
            .await
        })
        .function("create_temp_file", async move |strand, args, out| {
            let mut keys = [prefix; temp::CREATE_TEMP_FILE_KEYS + CREATE_KEYS];
            keys[..temp::CREATE_TEMP_FILE_KEYS].copy_from_slice(&[prefix, suffix, parent]);
            keys[temp::CREATE_TEMP_FILE_KEYS..].copy_from_slice(&global.syms.open.create_keys());
            let ([], opts, _) = args
                .unpack::<
                    0,
                    0,
                    0,
                    { temp::CREATE_TEMP_FILE_KEYS + CREATE_KEYS },
                    0,
                    { temp::CREATE_TEMP_FILE_KEYS + CREATE_KEYS },
                    false,
                    false,
                >(strand, [], keys)?;
            let [prefix, suffix, parent, create @ ..] = opts;
            temp::create_temp_file_path(strand, global, [prefix, suffix, parent], create, out).await
        })
        .function("replace", async move |strand, args, out| {
            let buffer = global.syms.open.buffer;
            unpack!(strand, args => path, func, ?:buffer, ?:resolve, ?:mode, ?:sync);
            let buffered = buffer
                .map(|buffer| crate::util::bool(strand, buffer, "buffer"))
                .transpose()?
                .unwrap_or(true);
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            let mode = mode
                .map(|mode| parse_mode(strand, global, mode))
                .transpose()?;
            let sync = sync
                .map(|sync| crate::util::bool(strand, sync, "sync"))
                .transpose()?
                .unwrap_or(false);
            let path = path_from_value(strand, &path, Resolution::Absolute)?;
            let options = temp::ReplaceOptions {
                buffered,
                resolve,
                mode,
                sync,
            };
            temp::replace(strand, global, path, func, options, out).await
        })
        .value("BaseFile", global.types.base_file)
        .value("File", global.types.file)
        .value("RawFile", global.types.raw_file)
        .value("FileLock", global.types.file_lock)
        .value("Temp", global.types.temp)
        .value("Metadata", global.types.metadata)
        .value("FsMetadata", global.types.fs_metadata)
        .value("XattrEntry", global.types.xattr_entry)
        .value("DirEntry", global.types.dir_entry)
        .value("Path", global.types.path)
        .commit();

    builder
        .module("fs.unix")
        .value("Metadata", global.types.unix_metadata)
        .value("FsMetadata", global.types.unix_fs_metadata)
        .value("DirEntry", global.types.unix_dir_entry)
        .value("Path", global.types.unix_path)
        .value("Mode", global.types.mode)
        .commit();

    builder
        .module("fs.windows")
        .value("Metadata", global.types.windows_metadata)
        .value("FsMetadata", global.types.windows_fs_metadata)
        .value("DirEntry", global.types.windows_dir_entry)
        .value("Path", global.types.windows_path)
        .value("StreamEntry", global.types.stream_entry)
        .value("AccessMask", global.types.file_access_mask)
        .function("sec_desc", async move |strand, args, out| {
            unpack!(strand, args => path, ?:owner, ?:group, ?:dacl, ?:sacl, ?:resolve);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let mask = sec_desc_mask(strand, owner, group, dacl, sacl)?;
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            sec_desc(strand, global, path.to_path(), mask, resolve, out).await
        })
        .function("update_sec_desc", async move |strand, args, _out| {
            unpack!(strand, args => path, ?:resolve, ...rest);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let windows = strand.force_state::<WindowsSecurityTag>();
            let descriptor = security::sec_desc_from_args(
                strand,
                windows,
                rest,
                &security::SpecPath::root("update_sec_desc"),
            )
            .await?;
            let resolve = resolve_sym(strand, global, resolve, Resolve::Target)?;
            update_sec_desc(strand, global, path.to_path(), &descriptor, resolve).await
        })
        .function("create_junction", async move |strand, args, _out| {
            unpack!(strand, args => target, path);
            let Some(target) = junction_target(strand, &target)? else {
                return Err(Error::type_error(strand, "expected Path or Str"));
            };
            let path = path_from_value(strand, &path, Resolution::Absolute)?;
            let local = global.local.get(strand);
            local
                .vfs()
                .create_junction(path.to_path(), target.to_path())
                .await
                .into_sys(strand)
        })
        .function("read_junction", async move |strand, args, out| {
            unpack!(strand, args => path);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            read_junction(strand, global, path.to_path(), out).await
        })
        .commit();
}
