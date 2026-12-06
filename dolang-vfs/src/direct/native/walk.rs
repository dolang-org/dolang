//! Recursive `remove` and `copy`, and the check `move` makes before falling
//! back to them. A walk's [`Bounds`] say where it stops descending: at
//! crossing points [`Stop`] covers, and at symbolic links unless it follows
//! them. A followed link is classified by what it leads to, so a walk that
//! follows links still stops at a mount point one of them leads to.
//!
//! The walks run on the blocking pool, one directory at a time.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

use super::{Direct, at, at2, preserve::Snapshot};
use crate::{
    error::{Error, ErrorKind, Result},
    file::FileId,
    metadata::{Resolve, Stop},
};

#[cfg(unix)]
pub(super) use unix::WalkDir;
#[cfg(unix)]
use unix::{dir_id, file_links, make_node, remove_root, root_entry};
#[cfg(windows)]
pub(super) use windows::WalkDir;
#[cfg(windows)]
use windows::{copy_stopped, dir_id, file_links, remove_root, root_entry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Dir,
    File,
    Symlink,
    /// A FIFO, socket or device, which Windows never lists.
    #[cfg_attr(windows, allow(dead_code))]
    Other,
}

/// Where a walk stops descending.
#[derive(Clone, Copy, Debug)]
pub(super) struct Bounds {
    /// The crossing points the walk stops at, or `None` for none of them.
    pub(super) stop: Option<Stop>,
    /// Whether the walk follows symbolic links instead of stopping at them.
    pub(super) follow: bool,
}

impl Bounds {
    /// The bounds of a removal, which never follows links.
    pub(super) fn remove(stop: Stop) -> Self {
        Self {
            stop: Some(stop),
            follow: false,
        }
    }

    fn stops(self, level: Resolve) -> bool {
        match level {
            Resolve::Target => false,
            Resolve::Link => !self.follow,
            level => self.stop.is_some_and(|stop| level <= stop.level()),
        }
    }
}

/// An entry found by a walk. A symbolic link the walk follows is classified
/// by what it leads to, and any other entry as itself.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    pub(super) name: OsString,
    pub(super) kind: Kind,
    /// The lowest [`Resolve`] level that opens this entry as itself, if any
    /// does.
    pub(super) level: Option<Resolve>,
    /// Whether the OS removes the entry as a directory: on Windows, a
    /// directory symlink is one.
    pub(super) dir: bool,
    /// Windows file attributes.
    #[cfg(windows)]
    pub(super) attrs: u32,
    /// Where a followed link leads.
    #[cfg(windows)]
    pub(super) target: Option<PathBuf>,
}

impl Entry {
    fn stops(&self, bounds: Bounds) -> bool {
        self.level.is_some_and(|level| bounds.stops(level))
    }

    pub(super) fn descends(&self, bounds: Bounds) -> bool {
        self.kind == Kind::Dir && !self.stops(bounds)
    }

    /// Whether the entry has the Windows hidden attribute.
    pub(super) fn hidden(&self) -> bool {
        #[cfg(windows)]
        {
            self.attrs & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN != 0
        }
        #[cfg(unix)]
        false
    }
}

/// An entry as a walk that only matches names needs it.
pub(super) struct Listed {
    pub(super) name: OsString,
    /// Whether the walk may descend into it.
    pub(super) dir: bool,
    /// Whether it has the Windows hidden attribute.
    pub(super) hidden: bool,
}

pub(super) fn cycle_error(path: &Path) -> Error {
    at(path)(Error::new(ErrorKind::Other, "directory cycle"))
}

/// The directories open on the current path of a walk, for finding cycles
/// through a crossing point that leads back to one of them.
struct Ancestors(HashSet<FileId>);

impl Ancestors {
    fn enter(&mut self, dir: &WalkDir) -> Result<()> {
        if self.0.insert(dir.id()) {
            Ok(())
        } else {
            Err(cycle_error(dir.path()))
        }
    }

    fn leave(&mut self, dir: &WalkDir) {
        self.0.remove(&dir.id());
    }
}

struct Frame<T> {
    dir: WalkDir,
    entries: std::vec::IntoIter<Entry>,
    data: T,
}

/// Walks the tree below the directory `root`, calling `leaf` for each entry
/// it doesn't descend into, `enter` before descending into a directory, and
/// `leave` after, with the directory's parent.
fn walk<T>(
    root: WalkDir,
    data: T,
    bounds: Bounds,
    mut leaf: impl FnMut(&WalkDir, &Entry, &T) -> Result<()>,
    mut enter: impl FnMut(&WalkDir, &Entry, &T) -> Result<Option<T>>,
    mut leave: impl FnMut(&WalkDir, Entry, T) -> Result<()>,
) -> Result<()> {
    let mut ancestors = Ancestors(HashSet::new());
    ancestors.enter(&root)?;
    let mut root = root;
    let entries = root.entries(false)?.into_iter();
    let mut stack = vec![(
        Frame {
            dir: root,
            entries,
            data,
        },
        None::<Entry>,
    )];
    while let Some((frame, _)) = stack.last_mut() {
        let Some(entry) = frame.entries.next() else {
            let (frame, entry) = stack.pop().expect("stack is not empty");
            ancestors.leave(&frame.dir);
            let Frame { dir, data, .. } = frame;
            drop(dir);
            if let (Some(entry), Some((parent, _))) = (entry, stack.last()) {
                leave(&parent.dir, entry, data)?;
            }
            continue;
        };
        if !entry.descends(bounds) {
            leaf(&frame.dir, &entry, &frame.data)?;
            continue;
        }
        let Some(data) = enter(&frame.dir, &entry, &frame.data)? else {
            continue;
        };
        let mut dir = match frame.dir.open_child(&entry, bounds) {
            Ok(dir) => dir,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        ancestors.enter(&dir)?;
        let entries = dir.entries(false)?.into_iter();
        stack.push((Frame { dir, entries, data }, Some(entry)));
    }
    Ok(())
}

/// Ignores an entry that vanished while a walk was removing it.
fn ignore_vanished(result: Result<()>) -> Result<()> {
    match result {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Removes `path` and, if it is a directory `stop` doesn't stop at, everything
/// below it. A stopping point is removed as itself, which fails for a mount
/// point or a non-empty directory. The first error ends the walk.
pub(super) fn remove(path: &Path, stop: Stop) -> Result<()> {
    let bounds = Bounds::remove(stop);
    let root = root_entry(path, false)?;
    if root.descends(bounds) {
        let dir = WalkDir::open(path, bounds)?;
        walk(
            dir,
            (),
            bounds,
            |dir, entry, ()| ignore_vanished(dir.remove(entry)),
            |_, _, ()| Ok(Some(())),
            |dir, entry, ()| ignore_vanished(dir.remove(&entry)),
        )?;
    }
    remove_root(path, &root)
}

/// Classifies the entry at `path` as listing its directory would, following
/// it with `follow` unless it is a dangling link. An entry that isn't there
/// is `None`.
pub(super) fn lookup(path: &Path, follow: bool) -> Result<Option<Entry>> {
    match root_entry(path, follow) {
        Ok(entry) => Ok(Some(entry)),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Removes `path` without descending into it, which fails for a directory a
/// walk would have to descend into. A Windows junction or directory symlink is
/// removed like any other link.
pub(super) fn remove_entry(path: &Path) -> Result<()> {
    let root = root_entry(path, false)?;
    if root.descends(Bounds::remove(Stop::Mount)) {
        return Err(Direct::directory_requires_all_error());
    }
    remove_root(path, &root)
}

/// Where each file with other links was first copied to, so that its other
/// links in the tree are linked to that copy rather than copied again.
type Links = HashMap<FileId, PathBuf>;

fn unsupported(src: &Path) -> Error {
    at(src)(Error::new(ErrorKind::Unsupported, "unsupported file type"))
}

/// What a merge finds at `dst`, without following a link there.
fn existing(dst: &Path) -> Result<Option<Entry>> {
    match root_entry(dst, false) {
        Ok(entry) => Ok(Some(entry)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The error for a merge that finds a directory and a non-directory in the
/// same place: `src` and `dst` are the source and destination, and `dir` says
/// whether the source is the directory.
fn mismatch(src: &Path, dst: &Path, dir: bool) -> Error {
    at2(src, dst)(if dir {
        Error::new(
            ErrorKind::NotADirectory,
            "can't merge a directory into a non-directory",
        )
    } else {
        Error::new(
            ErrorKind::IsADirectory,
            "can't replace a directory with a non-directory",
        )
    })
}

/// Checks that the directories `src` and `dst` aren't the same one, which a
/// merge would empty as it went.
fn check_distinct(src: &Path, dst: &Path) -> Result<()> {
    if dir_id(src)? == dir_id(dst)? {
        return Err(at2(src, dst)(Error::new(
            ErrorKind::InvalidInput,
            "source and destination are the same directory",
        )));
    }
    Ok(())
}

/// Makes the directory `dst` for a copy of the directory `src`, or with
/// `merge`, uses a directory already there. A link there is never followed.
fn make_dir(src: &Path, dst: &Path, merge: bool) -> Result<()> {
    if merge {
        match existing(dst)? {
            None => {}
            Some(found) if found.kind == Kind::Dir => return check_distinct(src, dst),
            Some(_) => return Err(mismatch(src, dst, true)),
        }
    }
    std::fs::create_dir(dst).map_err(at(dst))
}

/// Whether a stopping point is copied as an empty directory, rather than as
/// a link or Windows reparse point.
fn stopped_as_dir(entry: &Entry) -> bool {
    entry.kind == Kind::Dir
        && (cfg!(unix) || !matches!(entry.level, Some(Resolve::Link | Resolve::Mount)))
}

/// Copies `entry` as [`copy_leaf`] does, in a merge: an empty directory a
/// stopping point is copied as merges into a directory at `dst`, and any
/// other non-directory there is removed first.
fn merge_leaf(
    src: &Path,
    dst: &Path,
    entry: &Entry,
    bounds: Bounds,
    links: &mut Links,
) -> Result<()> {
    match existing(dst)? {
        None => {}
        Some(found) if found.kind == Kind::Dir => {
            if entry.stops(bounds) && stopped_as_dir(entry) {
                return Snapshot::take(src, entry, bounds)?.apply(dst);
            }
            return Err(mismatch(src, dst, false));
        }
        Some(_) if entry.kind == Kind::Dir => return Err(mismatch(src, dst, true)),
        Some(found) => remove_root(dst, &found)?,
    }
    copy_leaf(src, dst, entry, bounds, links)
}

/// Copies `entry`, at `src`, to `dst` without descending into it, with its
/// metadata.
fn copy_leaf(
    src: &Path,
    dst: &Path,
    entry: &Entry,
    bounds: Bounds,
    links: &mut Links,
) -> Result<()> {
    if entry.stops(bounds) {
        let snapshot = Snapshot::take(src, entry, bounds)?;
        copy_stopped(src, dst, entry)?;
        return snapshot.apply(dst);
    }
    match entry.kind {
        Kind::File => copy_linkable(src, dst, entry, bounds, links, |_| {
            copy_data(src, dst, bounds)
        }),
        // A FIFO, socket or device, made anew
        #[cfg(unix)]
        Kind::Other => copy_linkable(src, dst, entry, bounds, links, |snapshot| {
            make_node(src, dst, snapshot.stat())
        }),
        // Only a walk that follows links reaches a link it doesn't stop at,
        // and only when it leads nowhere
        Kind::Symlink => Err(at(src)(Error::new(
            ErrorKind::NotFound,
            "dangling symbolic link",
        ))),
        #[cfg(unix)]
        Kind::Dir => Err(unsupported(src)),
        #[cfg(windows)]
        Kind::Dir | Kind::Other => Err(unsupported(src)),
    }
}

/// Copies the file or node `entry`, at `src`, to `dst` with `make`, or links
/// `dst` to an earlier copy of it.
fn copy_linkable(
    src: &Path,
    dst: &Path,
    entry: &Entry,
    bounds: Bounds,
    links: &mut Links,
    make: impl FnOnce(&Snapshot) -> Result<()>,
) -> Result<()> {
    let (id, nlink) = file_links(src, entry, bounds)?;
    if nlink > 1
        && let Some(first) = links.get(&id)
    {
        return std::fs::hard_link(first, dst).map_err(at2(first, dst));
    }
    let snapshot = Snapshot::take(src, entry, bounds)?;
    make(&snapshot)?;
    snapshot.apply(dst)?;
    if nlink > 1 {
        links.insert(id, dst.to_path_buf());
    }
    Ok(())
}

/// Copies a stopping point as itself.
#[cfg(unix)]
fn copy_stopped(src: &Path, dst: &Path, entry: &Entry) -> Result<()> {
    match entry.kind {
        Kind::Symlink => {
            let target = std::fs::read_link(src).map_err(at(src))?;
            std::os::unix::fs::symlink(target, dst).map_err(at2(src, dst))
        }
        // The mount point, without what is mounted there, as `cp -x` does
        _ => std::fs::create_dir(dst).map_err(at(dst)),
    }
}

/// Copies the data of the file at `src` to `dst`, keeping holes.
#[cfg(unix)]
fn copy_data(src: &Path, dst: &Path, bounds: Bounds) -> Result<()> {
    use std::{os::unix::fs::OpenOptionsExt, sync::Arc};

    let open = |flags| {
        let flags = if bounds.follow {
            flags
        } else {
            flags | libc::O_NOFOLLOW
        };
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(src)
    };
    // Reading leaves the access time alone where Linux allows: only for a
    // file the caller owns, without privilege
    #[cfg(target_os = "linux")]
    let from = match open(libc::O_NOATIME) {
        Err(err) if err.raw_os_error() == Some(libc::EPERM) => open(0),
        result => result,
    };
    #[cfg(not(target_os = "linux"))]
    let from = open(0);
    let from = Arc::new(from.map_err(at(src))?);
    // A clone shares all its blocks, and fails if `dst` exists
    #[cfg(target_os = "macos")]
    {
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};

        let path = std::ffi::CString::new(dst.as_os_str().as_bytes()).map_err(at(dst))?;
        if unsafe { libc::fclonefileat(from.as_raw_fd(), libc::AT_FDCWD, path.as_ptr(), 0) } == 0 {
            return Ok(());
        }
    }
    // Private until its snapshot gives it its mode
    let to = Arc::new(
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(dst)
            .map_err(at(dst))?,
    );
    super::copy::copy_file_blocking(&from, &to).map_err(at2(src, dst))
}

/// Copies the file at `src` to `dst`, with its streams, EAs and attributes.
#[cfg(windows)]
fn copy_data(src: &Path, dst: &Path, _bounds: Bounds) -> Result<()> {
    std::fs::copy(src, dst).map_err(at2(src, dst))?;
    Ok(())
}

/// Copies `from` to `to`, with metadata. A directory needs `all`, and is
/// copied with everything below it, copying the points `bounds` stops at as
/// themselves: a link as a link, and a mount point or other directory as an
/// empty directory. Files linked to each other in the tree are linked to each
/// other in the copy. When `bounds` follows links, `from` is followed too, and
/// what links lead to is copied.
///
/// With `merge`, a directory the copy would make that exists is copied into,
/// and gets the source's metadata. Any other entry the copy would make is
/// removed first, so the copy doesn't write through its other links. A
/// directory and a non-directory in the same place raise, and so does a link
/// where the source has a directory: links there are never followed.
pub(super) fn copy(from: &Path, to: &Path, all: bool, bounds: Bounds, merge: bool) -> Result<()> {
    let mut links = Links::new();
    let root = root_entry(from, bounds.follow)?;
    if !root.descends(bounds) {
        return copy_leaf(from, to, &root, bounds, &mut links).map_err(at2(from, to));
    }
    if !all {
        return Err(Direct::directory_requires_all_error());
    }
    let snapshot = Snapshot::take(from, &root, bounds)?;
    make_dir(from, to, merge).map_err(at2(from, to))?;
    let dir = WalkDir::open(from, bounds)?;
    walk(
        dir,
        // The walk leaves the root without calling `leave`, which applies
        // the snapshot of every other directory
        (to.to_path_buf(), None),
        bounds,
        |dir, entry, (dst, _)| {
            let src = dir.path().join(&entry.name);
            let dst = dst.join(&entry.name);
            let copy = if merge { merge_leaf } else { copy_leaf };
            copy(&src, &dst, entry, bounds, &mut links).map_err(at2(&src, &dst))
        },
        |dir, entry, (dst, _)| {
            let src = dir.path().join(&entry.name);
            let snapshot = Snapshot::take(&src, entry, bounds)?;
            let dst = dst.join(&entry.name);
            make_dir(&src, &dst, merge).map_err(at2(&src, &dst))?;
            Ok(Some((dst, Some(snapshot))))
        },
        // After the contents, so a read-only directory can still be filled
        // and its times are left as they were
        |_, _, (dst, snapshot)| snapshot.map_or(Ok(()), |snapshot| snapshot.apply(&dst)),
    )?;
    snapshot.apply(to)
}

/// Moves the directory `from` into the directory at `to`, if there is one,
/// and returns whether there was. Each entry is renamed into place, replacing
/// a non-directory there, unless a directory is there too: then the move
/// descends, and gives the directory the source's metadata once it is
/// merged. Across devices, the move merges as [`copy`] does instead, then
/// removes the source, stopping at `stop` and checking first, as `move` does.
pub(super) fn merge_move(from: &Path, to: &Path, stop: Stop) -> Result<bool> {
    match existing(to)? {
        None => return Ok(false),
        Some(found) if found.kind == Kind::Dir => {}
        Some(_) => return Err(mismatch(from, to, true)),
    }
    check_distinct(from, to)?;
    if dir_id(from)?.volume != dir_id(to)?.volume {
        check_removable(from, stop)?;
        copy(from, to, true, Bounds::remove(stop), true)?;
        remove(from, stop)?;
        return Ok(true);
    }
    // A rename moves a link or mount point as itself
    let bounds = Bounds::remove(Stop::Mount);
    let root = root_entry(from, false)?;
    let snapshot = Snapshot::take(from, &root, bounds)?;
    let dir = WalkDir::open(from, bounds)?;
    walk(
        dir,
        (to.to_path_buf(), None),
        bounds,
        |dir, entry, (dst, _)| {
            let src = dir.path().join(&entry.name);
            let dst = dst.join(&entry.name);
            move_entry(&src, &dst, entry, stop).map_err(at2(&src, &dst))
        },
        |dir, entry, (dst, _)| {
            let src = dir.path().join(&entry.name);
            let dst = dst.join(&entry.name);
            match existing(&dst)? {
                None => {
                    move_entry(&src, &dst, entry, stop).map_err(at2(&src, &dst))?;
                    Ok(None)
                }
                // Before renaming entries out changes its times
                Some(found) if found.kind == Kind::Dir => {
                    let snapshot = Snapshot::take(&src, entry, bounds)?;
                    Ok(Some((dst, Some(snapshot))))
                }
                Some(_) => Err(mismatch(&src, &dst, true)),
            }
        },
        |parent, entry, (dst, snapshot)| {
            if let Some(snapshot) = snapshot {
                snapshot.apply(&dst)?;
            }
            parent.remove(&entry)
        },
    )?;
    snapshot.apply(to)?;
    remove_root(from, &root)?;
    Ok(true)
}

/// Renames `entry`, at `src`, to `dst` for a merging move, replacing a
/// non-directory there. Across devices, as when `dst` is below a mount point,
/// it copies and then removes instead, as `move` does.
fn move_entry(src: &Path, dst: &Path, entry: &Entry, stop: Stop) -> Result<()> {
    let found = existing(dst)?;
    if let Some(found) = &found {
        if found.kind == Kind::Dir {
            return Err(mismatch(src, dst, false));
        }
        if entry.kind == Kind::Dir {
            return Err(mismatch(src, dst, true));
        }
        // Windows renames over neither a directory link nor a read-only file
        #[cfg(windows)]
        remove_root(dst, found)?;
    }
    match std::fs::rename(src, dst) {
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
            check_removable(src, stop)?;
            #[cfg(unix)]
            if let Some(found) = &found {
                remove_root(dst, found)?;
            }
            copy(src, dst, true, Bounds::remove(stop), false)?;
            remove(src, stop)
        }
        result => result.map_err(at2(src, dst)),
    }
}

/// Checks that `remove` with `stop` would be able to remove everything below
/// `path`, as far as can be seen without removing anything: that it holds no
/// mount point, and no non-empty directory it would stop at.
pub(super) fn check_removable(path: &Path, stop: Stop) -> Result<()> {
    let bounds = Bounds::remove(stop);
    let check = |path: &Path, entry: &Entry| -> Result<()> {
        if entry.kind != Kind::Dir || !entry.stops(bounds) {
            return Ok(());
        }
        // A Windows junction or volume mount point is removed like a link
        if cfg!(unix) && entry.level == Some(Resolve::Mount) {
            return Err(at(path)(Error::new(
                ErrorKind::ResourceBusy,
                "is a mount point",
            )));
        }
        if std::fs::read_dir(path).map_err(at(path))?.next().is_some() {
            return Err(at(path)(Error::new(
                ErrorKind::DirectoryNotEmpty,
                "can't remove a non-empty directory that `stop` stops at",
            )));
        }
        Ok(())
    };
    let root = root_entry(path, false)?;
    if !root.descends(bounds) {
        return check(path, &root);
    }
    let dir = WalkDir::open(path, bounds)?;
    walk(
        dir,
        (),
        bounds,
        |dir, entry, ()| check(&dir.path().join(&entry.name), entry),
        |_, _, ()| Ok(Some(())),
        |_, _, ()| Ok(()),
    )
}

#[cfg(unix)]
mod unix {
    use std::{
        ffi::{CString, OsString},
        os::{
            fd::{AsFd, OwnedFd},
            unix::ffi::{OsStrExt, OsStringExt},
        },
        path::{Path, PathBuf},
    };

    use nix::{
        dir::Dir,
        fcntl::{OFlag, open, openat},
        sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, mknod},
        unistd::{UnlinkatFlags, unlinkat},
    };

    use super::{Bounds, Entry, Kind, Listed, at};
    use crate::{
        direct::native::mount,
        error::{Error, Result},
        file::FileId,
        metadata::Resolve,
    };

    const DIR_FLAGS: OFlag = OFlag::O_RDONLY
        .union(OFlag::O_DIRECTORY)
        .union(OFlag::O_NOFOLLOW)
        .union(OFlag::O_CLOEXEC);

    // `dev_t` and `ino_t` are signed or narrower on some targets, as std's
    // `MetadataExt` also casts
    #[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    fn dev_ino(stat: &FileStat) -> (u64, u64) {
        (stat.st_dev as u64, stat.st_ino as u64)
    }

    fn kind(stat: &FileStat) -> Kind {
        match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => Kind::Dir,
            libc::S_IFREG => Kind::File,
            libc::S_IFLNK => Kind::Symlink,
            _ => Kind::Other,
        }
    }

    /// Classifies the entry `name` in `dir` (the working directory when
    /// `None`), at `path`, whose containing directory is on `parent_dev`.
    /// With `follow`, `name` is a link and `stat` describes what it leads to.
    fn classify(
        dir: Option<std::os::fd::BorrowedFd<'_>>,
        name: OsString,
        path: &Path,
        stat: &FileStat,
        parent_dev: Option<u64>,
        follow: bool,
    ) -> Result<Entry> {
        let kind = kind(stat);
        let (dev, _) = dev_ino(stat);
        let level = match kind {
            Kind::Symlink => Some(Resolve::Link),
            Kind::Dir => {
                let cname = CString::new(name.as_bytes())?;
                if mount::is_mount_root(dir, &cname, path, dev, parent_dev, follow) {
                    Some(Resolve::Mount)
                } else if parent_dev.is_some_and(|parent_dev| parent_dev != dev) {
                    Some(Resolve::Cross)
                } else {
                    None
                }
            }
            Kind::File | Kind::Other => None,
        };
        Ok(Entry {
            name,
            kind,
            level,
            dir: kind == Kind::Dir,
        })
    }

    /// Classifies `path`, following it with `follow` unless it is a dangling
    /// link.
    pub(super) fn root_entry(path: &Path, follow: bool) -> Result<Entry> {
        let mut stat = nix::sys::stat::lstat(path).map_err(at(path))?;
        let mut followed = false;
        if follow
            && kind(&stat) == Kind::Symlink
            && let Ok(target) = nix::sys::stat::stat(path)
        {
            stat = target;
            followed = true;
        }
        // The root of the filesystem is a mount point, with no parent to
        // compare with
        let parent_dev = match path.parent() {
            Some(parent) => {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                Some(dev_ino(&nix::sys::stat::stat(parent).map_err(at(parent))?).0)
            }
            None => None,
        };
        let mut entry = classify(
            None,
            path.as_os_str().to_owned(),
            path,
            &stat,
            parent_dev,
            followed,
        )
        .map_err(at(path))?;
        if parent_dev.is_none() && entry.kind == Kind::Dir {
            entry.level = Some(Resolve::Mount);
        }
        Ok(entry)
    }

    /// Identifies the file `entry`, at `path`, and counts its links.
    pub(super) fn file_links(path: &Path, _entry: &Entry, bounds: Bounds) -> Result<(FileId, u64)> {
        let stat = if bounds.follow {
            nix::sys::stat::stat(path)
        } else {
            nix::sys::stat::lstat(path)
        }
        .map_err(at(path))?;
        let (volume, index) = dev_ino(&stat);
        // `nlink_t` is narrower on some targets
        #[allow(clippy::unnecessary_cast)]
        Ok((FileId { volume, index }, stat.st_nlink as u64))
    }

    /// Identifies the directory at `path`, following links to it.
    pub(super) fn dir_id(path: &Path) -> Result<FileId> {
        let (volume, index) = dev_ino(&nix::sys::stat::stat(path).map_err(at(path))?);
        Ok(FileId { volume, index })
    }

    /// Makes `dst` a FIFO, socket or device node like the one at `src`, whose
    /// metadata is `stat`. It is private until its snapshot gives it its mode.
    /// A device node needs privilege, and raises without it.
    pub(super) fn make_node(src: &Path, dst: &Path, stat: &FileStat) -> Result<()> {
        let private = Mode::S_IRUSR | Mode::S_IWUSR;
        let format = stat.st_mode & libc::S_IFMT;
        match format {
            libc::S_IFIFO => nix::unistd::mkfifo(dst, private).map_err(at(dst))?,
            libc::S_IFCHR | libc::S_IFBLK => {
                let kind = SFlag::from_bits_truncate(format);
                mknod(dst, kind, private, stat.st_rdev).map_err(|errno| {
                    at(dst)(Error::from_raw_os_error_with_message(
                        errno as i32,
                        format!("can't make a device node: {}", errno.desc()),
                    ))
                })?;
            }
            libc::S_IFSOCK => make_socket(dst).map_err(at(dst))?,
            _ => return Err(super::unsupported(src)),
        }
        Ok(())
    }

    /// Makes `dst` a socket node, as Linux allows without privilege.
    #[cfg(target_os = "linux")]
    fn make_socket(dst: &Path) -> Result<()> {
        Ok(mknod(
            dst,
            SFlag::S_IFSOCK,
            Mode::S_IRUSR | Mode::S_IWUSR,
            0,
        )?)
    }

    /// Makes `dst` a socket node by binding a socket there, which leaves the
    /// node behind once it closes.
    #[cfg(not(target_os = "linux"))]
    fn make_socket(dst: &Path) -> Result<()> {
        use std::os::fd::AsRawFd;

        #[cfg(not(target_os = "freebsd"))]
        use nix::sys::socket::bind;
        use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, socket};

        // macOS has no `SOCK_CLOEXEC`, and the socket closes right away
        #[cfg(target_os = "macos")]
        let flags = SockFlag::empty();
        #[cfg(not(target_os = "macos"))]
        let flags = SockFlag::SOCK_CLOEXEC;
        let sock = socket(AddressFamily::Unix, SockType::Stream, flags, None)?;
        // A path too long for an address is bound relative to its directory,
        // which works for any name that fits
        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        let (dir, name) = {
            let dir = match dst.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            let name = dst
                .file_name()
                .ok_or_else(|| Error::from(nix::errno::Errno::EINVAL))?;
            (dir, UnixAddr::new(name)?)
        };
        #[cfg(target_os = "freebsd")]
        {
            use nix::sys::socket::SockaddrLike;

            unsafe extern "C" {
                fn bindat(
                    fd: libc::c_int,
                    s: libc::c_int,
                    addr: *const libc::sockaddr,
                    len: libc::socklen_t,
                ) -> libc::c_int;
            }

            let dir = open(dir, DIR_FLAGS.difference(OFlag::O_NOFOLLOW), Mode::empty())?;
            // SAFETY: both descriptors are open, and `name` is a valid
            // address of the length given
            let (addr, len) = (SockaddrLike::as_ptr(&name), SockaddrLike::len(&name));
            let result = unsafe { bindat(dir.as_raw_fd(), sock.as_raw_fd(), addr, len) };
            nix::errno::Errno::result(result)?;
        }
        #[cfg(target_os = "macos")]
        if let Ok(addr) = UnixAddr::new(dst) {
            bind(sock.as_raw_fd(), &addr)?;
        } else {
            unsafe extern "C" {
                /// Sets the calling thread's own working directory.
                fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
            }

            let dir = open(dir, DIR_FLAGS.difference(OFlag::O_NOFOLLOW), Mode::empty())?;
            // On a thread of its own, so no other thread's working directory
            // changes
            std::thread::scope(|scope| {
                scope
                    .spawn(|| -> Result<()> {
                        // SAFETY: the descriptor is open
                        let result = unsafe { pthread_fchdir_np(dir.as_raw_fd()) };
                        nix::errno::Errno::result(result)?;
                        Ok(bind(sock.as_raw_fd(), &name)?)
                    })
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })?;
        }
        #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
        bind(sock.as_raw_fd(), &UnixAddr::new(dst)?)?;
        Ok(())
    }

    pub(super) fn remove_root(path: &Path, entry: &Entry) -> Result<()> {
        if entry.dir {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
        .map_err(at(path))
    }

    /// A directory open for walking, by descriptor, so no component of its
    /// path is looked up again once it is open.
    pub(in crate::direct::native) struct WalkDir {
        fd: OwnedFd,
        path: PathBuf,
        dev: u64,
        id: FileId,
        /// Whether the walk follows symbolic links.
        follow: bool,
    }

    fn dir_flags(follow: bool) -> OFlag {
        if follow {
            DIR_FLAGS.difference(OFlag::O_NOFOLLOW)
        } else {
            DIR_FLAGS
        }
    }

    impl WalkDir {
        fn new(fd: OwnedFd, path: PathBuf, follow: bool) -> Result<Self> {
            let (dev, ino) = dev_ino(&fstat(&fd).map_err(at(&path))?);
            Ok(Self {
                fd,
                path,
                dev,
                id: FileId {
                    volume: dev,
                    index: ino,
                },
                follow,
            })
        }

        pub(in crate::direct::native) fn open(path: &Path, bounds: Bounds) -> Result<Self> {
            let fd = open(path, dir_flags(bounds.follow), Mode::empty()).map_err(at(path))?;
            Self::new(fd, path.to_path_buf(), bounds.follow)
        }

        /// Opens `path` through any link there, whatever `bounds` stops at.
        pub(in crate::direct::native) fn open_through(path: &Path, bounds: Bounds) -> Result<Self> {
            let fd = open(path, dir_flags(true), Mode::empty()).map_err(at(path))?;
            Self::new(fd, path.to_path_buf(), bounds.follow)
        }

        pub(super) fn open_child(&self, entry: &Entry, _bounds: Bounds) -> Result<Self> {
            let path = self.path.join(&entry.name);
            let fd = openat(
                &self.fd,
                entry.name.as_os_str(),
                dir_flags(self.follow),
                Mode::empty(),
            )
            .map_err(at(&path))?;
            Self::new(fd, path, self.follow)
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(in crate::direct::native) fn id(&self) -> FileId {
            self.id
        }

        /// Lists the directory. With `lenient`, a link that can't be
        /// followed is listed as itself.
        pub(in crate::direct::native) fn entries(&mut self, lenient: bool) -> Result<Vec<Entry>> {
            self.list(lenient).map_err(at(&self.path))
        }

        fn list(&mut self, lenient: bool) -> Result<Vec<Entry>> {
            // A fresh open file description, so listing doesn't move the
            // offset of the one `self.fd` shares with nothing else. Listing
            // through it leaves the access time alone where Linux allows,
            // so a copy keeps it, even when a move's check listed first.
            #[cfg(target_os = "linux")]
            let fd = match openat(&self.fd, ".", DIR_FLAGS | OFlag::O_NOATIME, Mode::empty()) {
                // Only for a directory the caller owns, without privilege
                Err(nix::errno::Errno::EPERM) => openat(&self.fd, ".", DIR_FLAGS, Mode::empty()),
                result => result,
            }?;
            #[cfg(not(target_os = "linux"))]
            let fd = openat(&self.fd, ".", DIR_FLAGS, Mode::empty())?;
            let mut dir = Dir::from_fd(fd)?;
            let mut entries = Vec::new();
            for entry in dir.iter() {
                let entry = entry?;
                let name = entry.file_name().to_bytes();
                if name == b"." || name == b".." {
                    continue;
                }
                let name = OsString::from_vec(name.to_vec());
                let fd = self.fd.as_fd();
                let entry = Self::entry(fd, &self.path, self.dev, self.follow, name, lenient);
                entries.extend(entry?);
            }
            Ok(entries)
        }

        /// Classifies the entry `name`, through `fd`, which is open on the
        /// directory. Returns `None` if it has been removed since it was
        /// listed.
        fn entry(
            fd: std::os::fd::BorrowedFd<'_>,
            dir: &Path,
            dev: u64,
            follow: bool,
            name: OsString,
            lenient: bool,
        ) -> Result<Option<Entry>> {
            let mut stat = match fstatat(
                fd,
                name.as_os_str(),
                nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(stat) => stat,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(err) => return Err(at(&dir.join(&name))(err)),
            };
            let mut followed = false;
            if follow && kind(&stat) == Kind::Symlink {
                match fstatat(fd, name.as_os_str(), nix::fcntl::AtFlags::empty()) {
                    Ok(target) => {
                        stat = target;
                        followed = true;
                    }
                    // Dangling, or a loop of links
                    Err(nix::errno::Errno::ENOENT | nix::errno::Errno::ELOOP) => {}
                    Err(_) if lenient => {}
                    Err(err) => return Err(at(&dir.join(&name))(err)),
                }
            }
            let path = dir.join(&name);
            let entry = classify(Some(fd), name, &path, &stat, Some(dev), followed);
            entry.map(Some).map_err(at(&path))
        }

        /// Lists the directory for a walk that needs only each entry's name
        /// and whether to descend into it. An entry is looked at only where
        /// the listing doesn't say enough: its kind is unknown, it is a
        /// directory the walk might stop at, or it is a link to follow.
        pub(in crate::direct::native) fn into_listing(
            self,
            bounds: Bounds,
            lenient: bool,
        ) -> Result<Vec<Listed>> {
            use nix::dir::Type;

            // Read through the one descriptor: each other one made or closed
            // here is another turn at the lock on the process's table of
            // them, which a walk on several threads contends for
            let Self {
                fd,
                path,
                dev,
                follow,
                ..
            } = self;
            let mut dir = Dir::from_fd(fd).map_err(at(&path))?;
            let mut found = Vec::new();
            let mut entries = dir.iter();
            for entry in entries.by_ref() {
                let entry = entry.map_err(at(&path))?;
                let name = entry.file_name().to_bytes();
                if name != b"." && name != b".." {
                    found.push((OsString::from_vec(name.to_vec()), entry.file_type()));
                }
            }
            // Dropped, it would rewind the directory, for nothing
            std::mem::forget(entries);
            let mut listed = Vec::with_capacity(found.len());
            for (name, kind) in found {
                let look = match kind {
                    Some(Type::Directory) => bounds.stop.is_some(),
                    Some(Type::Symlink) => follow,
                    Some(_) => false,
                    None => true,
                };
                if !look {
                    listed.push(Listed {
                        name,
                        dir: kind == Some(Type::Directory),
                        hidden: false,
                    });
                } else if let Some(entry) =
                    Self::entry(dir.as_fd(), &path, dev, follow, name, lenient)?
                {
                    listed.push(Listed {
                        dir: entry.descends(bounds),
                        hidden: entry.hidden(),
                        name: entry.name,
                    });
                }
            }
            Ok(listed)
        }

        pub(super) fn remove(&self, entry: &Entry) -> Result<()> {
            let flag = if entry.dir {
                UnlinkatFlags::RemoveDir
            } else {
                UnlinkatFlags::NoRemoveDir
            };
            unlinkat(&self.fd, entry.name.as_os_str(), flag)
                .map_err(at(&self.path.join(&entry.name)))
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        ffi::OsString,
        os::windows::io::{AsHandle, AsRawHandle, OwnedHandle},
        path::{Path, PathBuf},
    };

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
    };

    use super::{Bounds, Entry, Kind, at};
    use crate::{
        direct::{
            Direct,
            native::win_dir::{self, DirIter, RawEntry},
        },
        error::{Error, ErrorKind, Result},
        file::FileId,
        metadata::Resolve,
    };

    fn classify(name: OsString, attrs: u32, tag: Option<u32>) -> Entry {
        let raw = RawEntry { name, attrs, tag };
        let kind = match raw.file_type() {
            crate::metadata::FileType::Symlink => Kind::Symlink,
            crate::metadata::FileType::Dir => Kind::Dir,
            _ => Kind::File,
        };
        let dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
        // A reparse point that isn't a name surrogate only stops a walk when
        // it is a directory: there is nothing to descend into in a file
        let level = tag
            .map(Resolve::of_reparse_tag)
            .filter(|&level| dir || level < Resolve::Cross);
        Entry {
            name: raw.name,
            kind,
            level,
            dir,
            attrs,
            target: None,
        }
    }

    /// Classifies `entry`, at `path`, by what it leads to if it is a link,
    /// leaving it as it is if the link leads nowhere. Only symbolic links are
    /// followed, so a link to a junction leads to the junction, which the
    /// OS would go through.
    fn follow_link(path: &Path, entry: Entry) -> Result<Entry> {
        // As many links as Windows itself follows in one path
        const MAX_LINKS: usize = 63;
        if entry.kind != Kind::Symlink {
            return Ok(entry);
        }
        let mut target = path.to_path_buf();
        for _ in 0..MAX_LINKS {
            let link = match std::fs::read_link(&target) {
                Ok(link) => link,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(entry),
                Err(err) => return Err(err.into()),
            };
            target = match target.parent() {
                Some(parent) => parent.join(link),
                None => link,
            };
            let (attrs, tag) = match Direct::probe_entry(&target) {
                Ok(probe) => probe,
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(entry),
                Err(err) => return Err(err),
            };
            let followed = classify(entry.name.clone(), attrs, tag);
            if followed.kind != Kind::Symlink {
                return Ok(Entry {
                    target: Some(target),
                    ..followed
                });
            }
        }
        // A loop of links, which leads nowhere
        Ok(entry)
    }

    /// Classifies `path`, following it with `follow` unless it is a dangling
    /// link.
    pub(super) fn root_entry(path: &Path, follow: bool) -> Result<Entry> {
        let (attrs, tag) = Direct::probe_entry(path).map_err(at(path))?;
        let entry = classify(path.as_os_str().to_owned(), attrs, tag);
        if follow {
            follow_link(path, entry).map_err(at(path))
        } else {
            Ok(entry)
        }
    }

    fn remove_path(path: &Path, entry: &Entry) -> Result<()> {
        if entry.dir {
            return Ok(std::fs::remove_dir(path)?);
        }
        if entry.attrs & FILE_ATTRIBUTE_READONLY != 0 {
            let mut permissions = std::fs::symlink_metadata(path)?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions)?;
        }
        Ok(std::fs::remove_file(path)?)
    }

    pub(super) fn remove_root(path: &Path, entry: &Entry) -> Result<()> {
        remove_path(path, entry).map_err(at(path))
    }

    /// Identifies the file `entry`, at `path`, and counts its links.
    pub(super) fn file_links(path: &Path, entry: &Entry, _bounds: Bounds) -> Result<(FileId, u64)> {
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };

        let file =
            Direct::open_for_metadata(entry.target.as_deref().unwrap_or(path), Resolve::Link)
                .map_err(at(path))?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open, and `info` is a writable output buffer
        // of the right size
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
            return Err(at(path)(Error::last_os_error()));
        }
        let id = FileId {
            volume: u64::from(info.dwVolumeSerialNumber),
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        };
        Ok((id, u64::from(info.nNumberOfLinks)))
    }

    /// Identifies the directory at `path`, following links to it.
    pub(super) fn dir_id(path: &Path) -> Result<FileId> {
        let handle = win_dir::open_dir(path, false, true).map_err(at(path))?;
        crate::direct::File::handle_id(handle.as_handle()).map_err(at(path))
    }

    /// Copies a stopping point as itself: a link or mount point as a reparse
    /// point, byte for byte, and any other directory, such as a cloud folder,
    /// as an empty directory. A followed link's stopping point is what it
    /// leads to.
    pub(super) fn copy_stopped(src: &Path, dst: &Path, entry: &Entry) -> Result<()> {
        let src = entry.target.as_deref().unwrap_or(src);
        match entry.level {
            Some(Resolve::Link | Resolve::Mount) => {
                Direct::copy_reparse_point_sync(src, dst, entry.dir)
            }
            _ => std::fs::create_dir(dst).map_err(at(dst)),
        }
    }

    /// A directory open for walking. Its handle doesn't share delete access,
    /// so it can't be renamed, or replaced with a link, while the walk is
    /// inside it.
    pub(in crate::direct::native) struct WalkDir {
        iter: DirIter,
        path: PathBuf,
        id: FileId,
        /// Whether the walk follows symbolic links.
        follow: bool,
    }

    impl WalkDir {
        pub(in crate::direct::native) fn open(path: &Path, bounds: Bounds) -> Result<Self> {
            Self::open_at(path, bounds, false).map_err(at(path))
        }

        /// Opens `path` through any link or junction there, whatever `bounds`
        /// stops at.
        pub(in crate::direct::native) fn open_through(path: &Path, bounds: Bounds) -> Result<Self> {
            Self::open_at(path, bounds, true).map_err(at(path))
        }

        fn open_at(path: &Path, bounds: Bounds, through: bool) -> Result<Self> {
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };

            let handle = win_dir::open_dir(path, true, false)?;
            let handle: OwnedHandle = match Direct::reparse_tag(handle.as_handle())? {
                None => handle,
                Some(tag) if through || !bounds.stops(Resolve::of_reparse_tag(tag)) => {
                    drop(handle);
                    win_dir::open_dir(path, false, false)?
                }
                Some(_) => {
                    return Err(Error::new(ErrorKind::Other, "changed while being walked"));
                }
            };
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: the handle is open, and `info` is a writable output
            // buffer of the right size
            if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &raw mut info) } == 0 {
                return Err(Error::last_os_error());
            }
            // A file opens too, and only fails once it is listed
            if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                return Err(Error::new(ErrorKind::NotADirectory, "not a directory"));
            }
            let id = FileId {
                volume: u64::from(info.dwVolumeSerialNumber),
                index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            };
            Ok(Self {
                iter: DirIter::new(handle),
                path: path.to_path_buf(),
                id,
                follow: bounds.follow,
            })
        }

        pub(super) fn open_child(&self, entry: &Entry, bounds: Bounds) -> Result<Self> {
            Self::open(&self.path.join(&entry.name), bounds)
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(in crate::direct::native) fn id(&self) -> FileId {
            self.id
        }

        /// Lists the directory. With `lenient`, a link that can't be
        /// followed is listed as itself.
        pub(in crate::direct::native) fn entries(&mut self, lenient: bool) -> Result<Vec<Entry>> {
            let mut entries = Vec::new();
            while let Some(raw) = self.iter.next_entry().map_err(at(&self.path))? {
                let mut entry = classify(raw.name, raw.attrs, raw.tag);
                if self.follow {
                    let path = self.path.join(&entry.name);
                    entry = match follow_link(&path, entry.clone()) {
                        Ok(followed) => followed,
                        Err(_) if lenient => entry,
                        Err(err) => return Err(at(&path)(err)),
                    };
                }
                entries.push(entry);
            }
            Ok(entries)
        }

        /// Lists the directory for a walk that needs only each entry's name
        /// and whether to descend into it.
        pub(in crate::direct::native) fn into_listing(
            mut self,
            bounds: Bounds,
            lenient: bool,
        ) -> Result<Vec<super::Listed>> {
            let entries = self.entries(lenient)?.into_iter();
            let listed = entries.map(|entry| super::Listed {
                dir: entry.descends(bounds),
                hidden: entry.hidden(),
                name: entry.name,
            });
            Ok(listed.collect())
        }

        pub(super) fn remove(&self, entry: &Entry) -> Result<()> {
            let path = self.path.join(&entry.name);
            remove_path(&path, entry).map_err(at(&path))
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;

    use super::{Bounds, Kind, WalkDir, check_removable, root_entry};
    use crate::{
        error::ErrorKind,
        metadata::{Resolve, Stop},
    };

    #[test]
    fn classifies_mount_points() {
        for path in ["/", "/proc"] {
            let entry = root_entry(Path::new(path), false).unwrap();
            assert_eq!(entry.kind, Kind::Dir, "{path}");
            assert_eq!(entry.level, Some(Resolve::Mount), "{path}");
        }
        let mut root = WalkDir::open(Path::new("/"), Bounds::remove(Stop::Cross)).unwrap();
        let proc = root
            .entries(false)
            .unwrap()
            .into_iter()
            .find(|entry| entry.name == "proc")
            .unwrap();
        assert_eq!(proc.level, Some(Resolve::Mount));
    }

    #[test]
    fn classifies_ordinary_entries() {
        let dir = crate::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("dir")).unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        std::os::unix::fs::symlink("dir", dir.path().join("link")).unwrap();
        let mut walk = WalkDir::open(dir.path(), Bounds::remove(Stop::Cross)).unwrap();
        let mut entries: Vec<_> = walk
            .entries(false)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.name.into_string().unwrap(), entry.kind, entry.level))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            entries,
            [
                ("dir".to_owned(), Kind::Dir, None),
                ("file".to_owned(), Kind::File, None),
                ("link".to_owned(), Kind::Symlink, Some(Resolve::Link)),
            ]
        );
    }

    #[test]
    fn mount_point_is_not_removable() {
        let err = check_removable(Path::new("/proc"), Stop::Cross).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceBusy);
        let dir = crate::test_temp::tempdir().unwrap();
        check_removable(dir.path(), Stop::Cross).unwrap();
    }
}
