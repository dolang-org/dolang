//! Resolution of path arguments against the strand's current directory.
//!
//! A Windows drive-relative path (`D:file`) doesn't survive a join onto the
//! current directory: the join replaces the directory and leaves the path
//! relative. Win32 resolves one against the current directory when it's on
//! the same drive, and otherwise against the per-drive directory recorded in
//! the `=D:` environment variable. This does the same with the strand's own
//! current directory and environment, so a path means what a child process
//! started from the strand would take it to mean.

use dolang::runtime::{Result, Strand, strand::LocalKey};
use dolang_vfs::path::{self as vfs_path, WindowsPrefix};

use crate::{error::ResultExt as _, local::Local};

/// How far a path argument is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resolution {
    /// Leaves the path unchanged, for constructing a `Path`, pure path
    /// operations and error formatting.
    Lexical,
    /// Resolves a drive-relative path (`D:file`) only. Other relative paths
    /// join onto the current directory correctly and are left alone.
    Drive,
    /// Resolves a drive-relative path, then joins onto the current directory,
    /// failing for an absolute path of the other kind. This is for anything
    /// passed to the VFS, which knows no strand.
    Absolute,
}

/// Returns the drive letter of a drive-prefixed Windows path.
pub(crate) fn drive_letter(path: vfs_path::Path<'_>) -> Option<char> {
    match path.windows_prefix()? {
        WindowsPrefix::Disk(disk) | WindowsPrefix::VerbatimDisk(disk) => Some(disk),
        _ => None,
    }
}

/// Returns the name of the environment variable holding drive `disk`'s
/// current directory: `=C:` for drive C.
pub(crate) fn drive_variable(disk: char) -> String {
    format!("={}:", disk.to_ascii_uppercase())
}

/// Resolves `path` as `mode` says, against `cwd` and the per-drive directories
/// `drive_dir` returns for a drive letter.
///
/// Drive resolution applies only to a Windows path on a Windows `target`. A
/// per-drive directory that isn't an absolute path on its drive is ignored in
/// favor of the drive's root, as Win32 does.
fn resolve(
    path: vfs_path::Path<'_>,
    mode: Resolution,
    target: vfs_path::Kind,
    cwd: vfs_path::Path<'_>,
    drive_dir: impl FnOnce(char) -> Option<String>,
) -> dolang_vfs::error::Result<vfs_path::PathBuf> {
    if mode == Resolution::Lexical {
        return Ok(path.to_path_buf());
    }
    let path = resolve_drive(path, target, cwd, drive_dir)?;
    if mode == Resolution::Drive {
        return Ok(path);
    }
    // An absolute path replaces the directory, but one of the other kind still
    // fails the conversion, since the VFS couldn't use it.
    cwd.resolve(path.to_path())
}

fn resolve_drive(
    path: vfs_path::Path<'_>,
    target: vfs_path::Kind,
    cwd: vfs_path::Path<'_>,
    drive_dir: impl FnOnce(char) -> Option<String>,
) -> dolang_vfs::error::Result<vfs_path::PathBuf> {
    let disk = match path.windows_prefix() {
        Some(WindowsPrefix::Disk(disk))
            if target == vfs_path::Kind::Windows && !path.is_absolute() =>
        {
            disk
        }
        _ => return Ok(path.to_path_buf()),
    };
    let on_disk = |path: vfs_path::Path<'_>| {
        drive_letter(path).is_some_and(|other| other.eq_ignore_ascii_case(&disk))
    };
    let base = if on_disk(cwd) {
        cwd.to_path_buf()
    } else {
        drive_dir(disk)
            .and_then(|dir| vfs_path::PathBuf::from_windows(dir).ok())
            .filter(|dir| dir.is_absolute() && on_disk(dir.to_path()))
            .unwrap_or_else(|| {
                vfs_path::PathBuf::from_windows(format!(r"{disk}:\")).expect("drive root is valid")
            })
    };
    let rest = &path.as_str()[disk.len_utf8() + 1..];
    if rest.is_empty() {
        Ok(base)
    } else {
        base.resolve(vfs_path::Path::windows(rest)?)
    }
}

/// Resolves `path` as `mode` says, against the current directory and
/// environment in `local`.
pub(crate) fn resolve_local(
    local: &Local,
    path: vfs_path::Path<'_>,
    mode: Resolution,
) -> dolang_vfs::error::Result<vfs_path::PathBuf> {
    let target = local.target().os().path_kind();
    let cwd = local.cwd().clone();
    let env = local.env();
    resolve(path, mode, target, cwd.to_path(), |disk| {
        env.get(&drive_variable(disk)).map(|dir| dir.into_owned())
    })
}

/// Resolves `path` as `mode` says, against the strand's current directory and
/// environment.
pub(crate) fn resolve_path<'v, 's>(
    strand: &mut Strand<'v, 's>,
    local: LocalKey<'v, Local>,
    path: vfs_path::Path<'_>,
    mode: Resolution,
) -> Result<'v, 's, vfs_path::PathBuf> {
    resolve_local(local.get(strand), path, mode).into_sys(strand)
}

/// Resolves a relative `path` as [`Resolution::Absolute`] does, but keeps an
/// absolute path of either kind as it is.
pub(crate) fn resolve_relative<'v, 's>(
    strand: &mut Strand<'v, 's>,
    local: LocalKey<'v, Local>,
    path: vfs_path::Path<'_>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        resolve_path(strand, local, path, Resolution::Absolute)
    }
}

/// Resolves `path` against an explicit `base` directory, keeping an already
/// absolute path unchanged.
pub(crate) fn resolve_against_base<'v, 's>(
    strand: &mut Strand<'v, 's>,
    local: LocalKey<'v, Local>,
    path: vfs_path::Path<'_>,
    base: vfs_path::Path<'_>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let env = local.get(strand).env();
    resolve(path, Resolution::Absolute, base.kind(), base, |disk| {
        env.get(&drive_variable(disk)).map(|dir| dir.into_owned())
    })
    .into_sys(strand)
}
