//! Resolution of path arguments against the strand's current directory.
//!
//! A Windows drive-relative path (`D:file`) doesn't survive a join onto the
//! current directory: the join replaces the directory and leaves the path
//! relative. Win32 resolves one against the current directory when it's on
//! the same drive, and otherwise against the per-drive directory recorded in
//! the `=D:` environment variable. This does the same with the strand's own
//! current directory and environment, so a path means what a child process
//! started from the strand would take it to mean.

use dolang::runtime::{Error, Result, Strand, strand::LocalKey};
use dolang_vfs::path::{self as vfs_path, WindowsPrefix};

use crate::local::Local;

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
    let path = resolve_drive(path, target, cwd, drive_dir);
    if mode == Resolution::Drive {
        return Ok(path);
    }
    // An absolute path replaces the directory, but one of the other kind still
    // fails the conversion, since the VFS couldn't use it.
    let path = path.to_kind(cwd.kind())?;
    Ok(cwd.join(path.as_str()))
}

fn resolve_drive(
    path: vfs_path::Path<'_>,
    target: vfs_path::Kind,
    cwd: vfs_path::Path<'_>,
    drive_dir: impl FnOnce(char) -> Option<String>,
) -> vfs_path::PathBuf {
    let disk = match path.windows_prefix() {
        Some(WindowsPrefix::Disk(disk))
            if target == vfs_path::Kind::Windows && !path.is_absolute() =>
        {
            disk
        }
        _ => return path.to_path_buf(),
    };
    let on_disk = |path: vfs_path::Path<'_>| {
        drive_letter(path).is_some_and(|other| other.eq_ignore_ascii_case(&disk))
    };
    let base = if on_disk(cwd) {
        cwd.to_path_buf()
    } else {
        drive_dir(disk)
            .map(vfs_path::PathBuf::from_windows)
            .filter(|dir| dir.is_absolute() && on_disk(dir.to_path()))
            .unwrap_or_else(|| vfs_path::PathBuf::from_windows(format!(r"{disk}:\")))
    };
    let rest = &path.as_str()[disk.len_utf8() + 1..];
    if rest.is_empty() {
        base
    } else {
        base.join(rest)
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
    resolve_local(local.get(strand), path, mode)
        .map_err(|error| Error::type_error(strand, error.to_string()))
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

#[cfg(test)]
mod tests {
    use super::{Resolution, resolve};
    use dolang_vfs::path::{self as vfs_path, Path};

    const WINDOWS: vfs_path::Kind = vfs_path::Kind::Windows;
    const UNIX: vfs_path::Kind = vfs_path::Kind::Unix;

    fn windows(path: &str, mode: Resolution, cwd: &str, drive_dir: Option<&str>) -> String {
        let resolved = resolve(
            Path::windows(path),
            mode,
            WINDOWS,
            Path::windows(cwd),
            |_| drive_dir.map(ToOwned::to_owned),
        );
        resolved.unwrap().as_str().to_owned()
    }

    #[test]
    fn lexical_leaves_paths_unchanged() {
        let mode = Resolution::Lexical;
        assert_eq!(windows("D:foo", mode, r"C:\work", Some(r"D:\x")), "D:foo");
        assert_eq!(windows("foo", mode, r"C:\work", None), "foo");
    }

    #[test]
    fn drive_resolves_only_drive_relative_paths() {
        let mode = Resolution::Drive;
        assert_eq!(windows("D:foo", mode, r"C:\work", None), r"D:\foo");
        assert_eq!(windows(r"foo\bar", mode, r"C:\work", None), r"foo\bar");
        assert_eq!(windows(r"\foo", mode, r"C:\work", None), r"\foo");
        assert_eq!(windows(r"D:\foo", mode, r"C:\work", None), r"D:\foo");
    }

    #[test]
    fn absolute_joins_onto_the_current_directory() {
        let mode = Resolution::Absolute;
        assert_eq!(windows("D:foo", mode, r"C:\work", None), r"D:\foo");
        assert_eq!(
            windows(r"foo\bar", mode, r"C:\work", None),
            r"C:\work\foo\bar"
        );
        assert_eq!(windows(r"\foo", mode, r"C:\work", None), r"C:\foo");
        assert_eq!(windows(r"D:\foo", mode, r"C:\work", None), r"D:\foo");
    }

    #[test]
    fn current_drive_resolves_against_the_current_directory() {
        let mode = Resolution::Drive;
        assert_eq!(
            windows("C:foo", mode, r"C:\work", Some(r"C:\x")),
            r"C:\work\foo"
        );
        assert_eq!(windows("c:foo", mode, r"C:\work", None), r"C:\work\foo");
        assert_eq!(windows("C:foo", mode, r"c:\work", None), r"c:\work\foo");
        assert_eq!(
            windows("C:foo", mode, r"\\?\C:\work", None),
            r"\\?\C:\work\foo"
        );
        assert_eq!(windows("C:", mode, r"C:\work", None), r"C:\work");
    }

    #[test]
    fn other_drive_resolves_against_its_variable() {
        let mode = Resolution::Drive;
        assert_eq!(
            windows("D:foo", mode, r"C:\work", Some(r"D:\x")),
            r"D:\x\foo"
        );
        assert_eq!(
            windows("d:foo", mode, r"C:\work", Some(r"D:\x")),
            r"D:\x\foo"
        );
        assert_eq!(windows("D:", mode, r"C:\work", Some(r"D:\x")), r"D:\x");
        assert_eq!(windows("D:", mode, r"C:\work", None), r"D:\");
        assert_eq!(
            windows("D:foo", mode, r"\\server\share\dir", Some(r"D:\x")),
            r"D:\x\foo"
        );
    }

    #[test]
    fn invalid_variable_falls_back_to_the_drive_root() {
        let mode = Resolution::Drive;
        assert_eq!(windows("D:foo", mode, r"C:\work", Some("x")), r"D:\foo");
        assert_eq!(windows("D:foo", mode, r"C:\work", Some("D:x")), r"D:\foo");
        assert_eq!(windows("D:foo", mode, r"C:\work", Some(r"E:\x")), r"D:\foo");
        assert_eq!(windows("D:foo", mode, r"C:\work", Some("")), r"D:\foo");
    }

    #[test]
    fn unix_paths_and_targets_skip_drive_resolution() {
        let unix_path = resolve(
            Path::unix("D:foo"),
            Resolution::Drive,
            WINDOWS,
            Path::windows(r"C:\work"),
            |_| Some(r"D:\x".to_owned()),
        );
        assert_eq!(unix_path.unwrap().as_str(), "D:foo");

        let unix_target = resolve(
            Path::windows("D:foo"),
            Resolution::Drive,
            UNIX,
            Path::unix("/work"),
            |_| Some(r"D:\x".to_owned()),
        );
        assert_eq!(unix_target.unwrap().as_str(), "D:foo");
    }

    #[test]
    fn absolute_converts_to_the_current_directory_kind() {
        let resolved = resolve(
            Path::windows(r"foo\bar"),
            Resolution::Absolute,
            UNIX,
            Path::unix("/work"),
            |_| None,
        );
        assert_eq!(resolved.unwrap().as_str(), "/work/foo/bar");
        let rooted = resolve(
            Path::windows(r"\foo"),
            Resolution::Absolute,
            UNIX,
            Path::unix("/work"),
            |_| None,
        );
        assert!(rooted.is_err());
        let foreign = resolve(
            Path::windows(r"C:\foo"),
            Resolution::Absolute,
            UNIX,
            Path::unix("/work"),
            |_| None,
        );
        assert!(foreign.is_err());
    }
}
