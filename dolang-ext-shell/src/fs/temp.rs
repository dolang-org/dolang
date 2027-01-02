//! Temporary files and directories, and atomic replacement: `fs.Temp`,
//! `with_temp_file`, `create_temp_file`, `replace` and the temporary
//! directory functions, which share how they name what they create.

use dolang::runtime::{
    AllocExt, Error, Object, Result, Slot, State, Strand, Value, call,
    object::{Mut, Ref, TypeBuilder},
    strand::InterruptMask,
    unpack, with_instance, with_interrupt_mask, with_slots,
};
use dolang_vfs::{
    error::{Error as VfsError, ErrorKind as VfsErrorKind},
    file::File as VfsFile,
    metadata::{FileType, MetadataPatch, Mode as VfsMode, Resolve},
    path::{self as vfs_path, WellKnownPath},
    target::OperatingSystemFamily,
};
use rand::{RngExt, distr::Alphanumeric};

use crate::{
    error::{ErrorExt as _, ResultExt as _},
    fs::{
        file::{cast_file, create_file},
        open_opts::{CREATE_KEYS, OpenSpec},
        path::{create_path, path_from_value},
        resolve::Resolution,
        sync_file,
    },
    global::FsGlobal,
    util,
};

/// How many random characters a temporary name has.
const RANDOM_LEN: usize = 16;

/// How many names to try before giving up.
const ATTEMPTS: usize = 1000;

/// How many symbolic links `replace` follows before giving up.
const MAX_LINKS: usize = 40;

/// The prefix of a temporary name without `prefix:`.
const DEFAULT_PREFIX: &str = "tmp_";

/// The key arguments of `with_temp_file`, before the creation settings.
pub(crate) const WITH_TEMP_FILE_KEYS: usize = 4;

/// The key arguments of `create_temp_file`, before the creation settings.
pub(crate) const CREATE_TEMP_FILE_KEYS: usize = 3;

/// The random part of a temporary name.
fn random_part() -> String {
    rand::rng()
        .sample_iter(Alphanumeric)
        .take(RANDOM_LEN)
        .map(char::from)
        .collect()
}

/// Parses `prefix:` or `suffix:`, which must not name another directory.
pub(crate) fn name_part<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
    name: &'static str,
    default: &str,
) -> Result<'v, 's, String> {
    let Some(value) = value else {
        return Ok(default.to_owned());
    };
    let Some(part) = value.as_str(strand) else {
        return Err(Error::type_error(strand, format!("{name}: expected `Str`")));
    };
    let part = part.to_string();
    if part.contains(['/', '\\']) {
        return Err(Error::value(
            strand,
            format!("{name}: must not contain a path separator"),
        ));
    }
    Ok(part)
}

/// Calls `create` with fresh names in `parent` until one doesn't exist yet,
/// so that creating the entry is what claims its name.
async fn create_unique<T>(
    parent: vfs_path::Path<'_>,
    prefix: &str,
    suffix: &str,
    mut create: impl AsyncFnMut(vfs_path::Path<'_>) -> dolang_vfs::error::Result<T>,
) -> dolang_vfs::error::Result<(vfs_path::PathBuf, T)> {
    for _ in 0..ATTEMPTS {
        let name = format!("{prefix}{}{suffix}", random_part());
        let child = vfs_path::Path::new(&name, parent.kind())?;
        let path = parent.join(child)?;
        match create(path.to_path()).await {
            Ok(created) => return Ok((path, created)),
            Err(e) if e.kind() == VfsErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(VfsError::new(
        VfsErrorKind::AlreadyExists,
        "no unused temporary name found after many attempts",
    ))
}

/// Resolves the `parent:` argument of the temporary file and directory
/// functions: the given path if present, otherwise the target's well-known
/// temp directory (the same one `fs.temp_dir()` returns).
pub(crate) async fn resolve_temp_parent<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    parent: Option<Slot<'v, '_>>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    match parent {
        Some(p) => path_from_value(strand, &p, Resolution::Absolute),
        None => {
            let local = global.local.get(strand);
            let env = local.env().flatten_delta();
            local
                .vfs()
                .well_known_path(WellKnownPath::TempDir, None, &env)
                .await
                .into_sys(strand)?
                .ok_or_else(|| Error::runtime(strand, "temporary directory unavailable"))
        }
    }
}

/// Creates a temporary directory in `parent` with mode `0o700` on Unix.
pub(crate) async fn create_temp_dir<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    parent: vfs_path::Path<'_>,
    prefix: &str,
    suffix: &str,
) -> Result<'v, 's, vfs_path::PathBuf> {
    let mode = has_modes(strand, global).then_some(VfsMode::from_bits_retain(0o700));
    let vfs = global.local.get(strand).vfs().clone();
    create_unique(parent, prefix, suffix, async |path| {
        vfs.create_dir(path, false, mode).await
    })
    .await
    .map(|(path, ())| path)
    .into_sys(strand)
}

/// Creates and opens a temporary file in `parent`, as `spec` says.
async fn create_temp_file<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    parent: vfs_path::Path<'_>,
    prefix: &str,
    suffix: &str,
    spec: &OpenSpec,
) -> Result<'v, 's, (vfs_path::PathBuf, VfsFile)> {
    let vfs = global.local.get(strand).vfs().clone();
    create_unique(parent, prefix, suffix, async |path| {
        let mut opts = vfs.open_options();
        spec.apply(&mut opts);
        opts.open(path).await
    })
    .await
    .into_sys(strand)
}

/// Whether the target has Unix file modes.
fn has_modes<'v>(strand: &Strand<'v, '_>, global: State<'v, FsGlobal<'v>>) -> bool {
    global.local.get(strand).target().os().family() == OperatingSystemFamily::Unix
}

/// The mode of a temporary file while it is written: owner only, where the
/// target has modes.
fn private_mode<'v>(strand: &Strand<'v, '_>, global: State<'v, FsGlobal<'v>>) -> Option<VfsMode> {
    has_modes(strand, global).then_some(VfsMode::from_bits_retain(0o600))
}

/// Parses the creation settings and opens a new temporary file in `parent`.
async fn open_temp<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    [prefix, suffix, parent]: [Option<Slot<'v, '_>>; CREATE_TEMP_FILE_KEYS],
    create: [Option<Slot<'v, '_>>; CREATE_KEYS],
) -> Result<'v, 's, (vfs_path::PathBuf, VfsFile, OpenSpec)> {
    let prefix = name_part(strand, prefix, "prefix", DEFAULT_PREFIX)?;
    let suffix = name_part(strand, suffix, "suffix", "")?;
    let default_mode = private_mode(strand, global);
    let spec = OpenSpec::temp(strand, global, create, default_mode).await?;
    let parent = resolve_temp_parent(strand, global, parent).await?;
    let (path, file) =
        create_temp_file(strand, global, parent.to_path(), &prefix, &suffix, &spec).await?;
    Ok((path, file, spec))
}

/// Closes `file`, first writing out pending writes, and with `sync`, flushes
/// it to storage. A file the caller already closed is synced through `path`.
async fn finish<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    file: &Value<'v>,
    path: vfs_path::Path<'_>,
    sync: bool,
) -> Result<'v, 's, ()> {
    let cast = cast_file(global, file).expect("a temporary file is a native file");
    let was_open = cast.finish(strand, sync).await?;
    if sync && !was_open {
        sync_file(strand, global, path, false).await?;
    }
    Ok(())
}

/// Closes `file` and removes `path`, ignoring failures: for cleanup after
/// another error, or of a file nobody wants.
async fn discard<'v>(
    strand: &mut Strand<'v, '_>,
    global: State<'v, FsGlobal<'v>>,
    file: &Value<'v>,
    path: vfs_path::Path<'_>,
) {
    let cast = cast_file(global, file).expect("a temporary file is a native file");
    let _ = cast.close(strand).await;
    let vfs = global.local.get(strand).vfs().clone();
    let _ = vfs
        .remove(path, dolang_vfs::RemoveOptions::new().with_ignore(true))
        .await;
}

/// Flushes the directory `dir` to storage, so that a rename into it is
/// durable. Windows has no such flush, and makes a rename durable with the
/// file system's journal.
async fn sync_dir<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    dir: vfs_path::Path<'_>,
) -> Result<'v, 's, ()> {
    if !has_modes(strand, global) {
        return Ok(());
    }
    let vfs = global.local.get(strand).vfs().clone();
    let file = vfs
        .open_options()
        .read(true)
        .open(dir)
        .await
        .into_sys(strand)?;
    let synced = file.sync_all().await;
    let closed = file.close().await;
    synced.into_sys(strand)?;
    closed.into_sys(strand)
}

/// Follows the symbolic links at `path` to the path they end at, which may
/// not exist.
async fn resolve_final_link<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    mut path: vfs_path::PathBuf,
) -> Result<'v, 's, vfs_path::PathBuf> {
    let vfs = global.local.get(strand).vfs().clone();
    for _ in 0..MAX_LINKS {
        match vfs.metadata_resolved(path.to_path(), Resolve::Link).await {
            Ok(metadata) if metadata.file_type() == FileType::Symlink => {}
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == VfsErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e.into_sys(strand)),
        }
        let dest = vfs.read_link(path.to_path()).await.into_sys(strand)?;
        path = match path.to_path().parent() {
            Some(parent) => parent.resolve(dest.to_path()).into_sys(strand)?,
            None => dest,
        };
    }
    Err(VfsError::new(VfsErrorKind::Other, "too many levels of symbolic links").into_sys(strand))
}

/// The mode a replacement for `target` gets: that of the file it replaces,
/// or for a new file, what a plain create would give it.
async fn replacement_mode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    target: vfs_path::Path<'_>,
) -> Result<'v, 's, VfsMode> {
    let vfs = global.local.get(strand).vfs().clone();
    match vfs.metadata_resolved(target, Resolve::Link).await {
        Ok(metadata) if metadata.file_type() != FileType::Symlink => {
            if let Some(unix) = metadata.unix() {
                return Ok(VfsMode::from_bits_retain(unix.mode().bits() & 0o7777));
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == VfsErrorKind::NotFound => {}
        Err(e) => return Err(e.into_sys(strand)),
    }
    let umask = vfs.umask().map_or(0o022, |umask| umask.bits());
    Ok(VfsMode::from_bits_retain(0o666 & !umask))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TempState {
    /// Removed when the block exits.
    Armed,
    /// Kept where it is.
    Kept,
    /// Renamed into place.
    Persisted,
}

/// `fs.Temp`: a temporary file and its path. Slot 0 holds the open file.
pub(crate) struct Temp {
    path: vfs_path::PathBuf,
    state: TempState,
}

impl<'v> Object<'v> for Temp {
    const NAME: &'v str = "Temp";
    const MODULE: &'v str = "fs";
    const SLOTS: usize = 1;
    type Annex = State<'v, FsGlobal<'v>>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let replace = builder.sym("replace");
        let sync = builder.sym("sync");
        builder
            .get("path", |this, strand, out| {
                let path = this.borrow(strand)?.path.clone();
                create_path(strand, *this.annex(), path, out)
            })
            .get("file", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, Ref::slot::<0>(&borrow));
                Ok(())
            })
            .method_with_slots(
                "persist",
                async move |this, strand, args, _out, [mut file]| {
                    unpack!(strand, args => dst, ?:replace, ?:sync);
                    let replace = replace
                        .map(|replace| util::bool(strand, replace, "replace"))
                        .transpose()?
                        .unwrap_or(true);
                    let sync = sync
                        .map(|sync| util::bool(strand, sync, "sync"))
                        .transpose()?
                        .unwrap_or(false);
                    let global = *this.annex();
                    let dst = path_from_value(strand, &dst, Resolution::Absolute)?;
                    let (path, state) = {
                        let borrow = this.borrow(strand)?;
                        strand.store(&mut file, Ref::slot::<0>(&borrow));
                        (borrow.path.clone(), borrow.state)
                    };
                    if state == TempState::Persisted {
                        return Err(Error::state_error(
                            strand,
                            "temporary file was already persisted",
                        ));
                    }
                    with_interrupt_mask!(strand, InterruptMask::all(), {
                        finish(strand, global, &file, path.to_path(), sync).await?;
                        let vfs = global.local.get(strand).vfs().clone();
                        vfs.rename(path.to_path(), dst.to_path(), replace)
                            .await
                            .into_sys(strand)?;
                        this.borrow_mut(strand)?.state = TempState::Persisted;
                        if sync && let Some(parent) = dst.to_path().parent() {
                            sync_dir(strand, global, parent).await?;
                        }
                        Ok(())
                    })
                },
            )
            .method("keep", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let path = {
                    let mut borrow = this.borrow_mut(strand)?;
                    if borrow.state == TempState::Armed {
                        borrow.state = TempState::Kept;
                    }
                    borrow.path.clone()
                };
                create_path(strand, *this.annex(), path, out)
            })
    }
}

/// Implements `fs.with_temp_file`.
pub(crate) async fn with_temp_file<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    func: Slot<'v, '_>,
    [prefix, suffix, parent, buffer]: [Option<Slot<'v, '_>>; WITH_TEMP_FILE_KEYS],
    create: [Option<Slot<'v, '_>>; CREATE_KEYS],
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let buffered = buffer
        .map(|buffer| util::bool(strand, buffer, "buffer"))
        .transpose()?
        .unwrap_or(true);
    let (path, vfs_file, spec) =
        open_temp(strand, global, [prefix, suffix, parent], create).await?;
    with_slots!(strand, |mut file, mut temp| {
        create_file(strand, global, vfs_file, spec.caps(), buffered, &mut file);
        let ty = global.types.temp;
        let state = Temp {
            path: path.clone(),
            state: TempState::Armed,
        };
        ty.create_with_annex(strand, state, global, &mut temp);
        with_instance!(strand, ty.cast(&temp).unwrap(), |instance| {
            let mut borrow = instance.borrow_mut(strand)?;
            strand.store(Mut::slot_mut::<0>(&mut borrow), &file);
            Ok(())
        })?;
        let result = call!(strand, func, &temp, out);
        let closed = with_interrupt_mask!(strand, InterruptMask::all(), {
            async {
                let cast = cast_file(global, &file).expect("a temporary file is a native file");
                let closed = cast.close(strand).await;
                let armed = with_instance!(strand, ty.cast(&temp).unwrap(), |instance| {
                    instance
                        .borrow(strand)
                        .map(|temp| temp.state == TempState::Armed)
                })?;
                if armed {
                    // Ignoring a missing file, which the block may have moved
                    let vfs = global.local.get(strand).vfs().clone();
                    let _ = vfs
                        .remove(
                            path.to_path(),
                            dolang_vfs::RemoveOptions::new().with_ignore(true),
                        )
                        .await;
                }
                closed
            }
            .await
        });
        result.and(closed)
    })
}

/// Implements `fs.create_temp_file`.
pub(crate) async fn create_temp_file_path<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    keys: [Option<Slot<'v, '_>>; CREATE_TEMP_FILE_KEYS],
    create: [Option<Slot<'v, '_>>; CREATE_KEYS],
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let (path, file, _) = open_temp(strand, global, keys, create).await?;
    file.close().await.into_sys(strand)?;
    create_path(strand, global, path, out)
}

/// What `fs.replace` was asked to do, besides what to write.
pub(crate) struct ReplaceOptions {
    pub(crate) buffered: bool,
    pub(crate) resolve: Resolve,
    pub(crate) mode: Option<VfsMode>,
    pub(crate) sync: bool,
}

/// Implements `fs.replace`.
pub(crate) async fn replace<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::PathBuf,
    func: Slot<'v, '_>,
    options: ReplaceOptions,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let ReplaceOptions {
        buffered,
        resolve,
        mode,
        sync,
    } = options;
    if mode.is_some() && !has_modes(strand, global) {
        // The `sys` class, as `open` raises for a creation setting the target
        // lacks
        return Err(VfsError::new(
            VfsErrorKind::Unsupported,
            "mode: file modes are not supported on this target",
        )
        .into_sys(strand));
    }
    let target = match resolve {
        Resolve::Target => resolve_final_link(strand, global, path).await?,
        _ => path,
    };
    let (parent, name) = match (target.to_path().parent(), target.to_path().file_name()) {
        (Some(parent), Some(name)) => (parent.to_path_buf(), name.to_owned()),
        _ => {
            return Err(Error::value(strand, "replace: the path has no file name"));
        }
    };
    let default_mode = private_mode(strand, global);
    let spec = OpenSpec::temp(strand, global, std::array::from_fn(|_| None), default_mode).await?;
    let (temp, vfs_file) = create_temp_file(
        strand,
        global,
        parent.to_path(),
        &format!(".{name}."),
        "",
        &spec,
    )
    .await?;
    with_slots!(strand, |mut file| {
        create_file(strand, global, vfs_file, spec.caps(), buffered, &mut file);
        let result = call!(strand, func, &file, out);
        with_interrupt_mask!(strand, InterruptMask::all(), {
            let committed = match result {
                Ok(()) => {
                    async {
                        finish(strand, global, &file, temp.to_path(), sync).await?;
                        let vfs = global.local.get(strand).vfs().clone();
                        if has_modes(strand, global) {
                            let mode = match mode {
                                Some(mode) => mode,
                                None => replacement_mode(strand, global, target.to_path()).await?,
                            };
                            let mut patch = MetadataPatch::new();
                            patch.mode(mode);
                            vfs.update_metadata(&[temp.to_path()], patch)
                                .await
                                .into_sys(strand)?;
                        }
                        vfs.rename(temp.to_path(), target.to_path(), true)
                            .await
                            .into_sys(strand)?;
                        if sync {
                            sync_dir(strand, global, parent.to_path()).await?;
                        }
                        Ok(())
                    }
                    .await
                }
                Err(error) => Err(error),
            };
            if committed.is_err() {
                discard(strand, global, &file, temp.to_path()).await;
            }
            committed
        })
    })
}
