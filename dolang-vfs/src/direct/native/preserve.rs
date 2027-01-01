//! Copies an entry's metadata, everything but its data, as `cp -a` does.
//! Whatever can't be kept, such as ownership without privilege or xattrs on
//! a filesystem without them, is skipped silently.
//!
//! A [`Snapshot`] of the source is taken before its data is read, since
//! reading can move its access time. It is applied after the data, and a
//! directory's after its contents, so that a mode or ACL doesn't stop the
//! copy writing it, and writing it doesn't move its times.

use std::path::Path;

use super::walk::{Bounds, Entry};
use crate::error::{Error, ErrorKind, Result, SystemCode};

#[cfg(unix)]
pub(super) use unix::Snapshot;
#[cfg(windows)]
pub(super) use windows::Snapshot;

/// Whether `err` says the metadata can't be kept here, rather than that
/// something went wrong.
fn unpreservable(err: &Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::Unsupported | ErrorKind::PermissionDenied
    ) {
        return true;
    }
    #[cfg(unix)]
    let codes = [
        libc::EPERM,
        libc::EACCES,
        libc::ENOTSUP,
        libc::EOPNOTSUPP,
        libc::ENOSYS,
        // A namespace or ACL the filesystem rejects
        libc::EINVAL,
        // An xattr removed since it was listed
        #[cfg(target_os = "linux")]
        libc::ENODATA,
        #[cfg(not(target_os = "linux"))]
        libc::ENOATTR,
        // An xattr too big for the destination
        libc::E2BIG,
        libc::ENOSPC,
    ];
    #[cfg(windows)]
    let codes = {
        use windows_sys::Win32::Foundation::{
            ERROR_EAS_NOT_SUPPORTED, ERROR_INVALID_FUNCTION, ERROR_INVALID_OWNER,
            ERROR_NOT_SUPPORTED, ERROR_PRIVILEGE_NOT_HELD,
        };
        [
            ERROR_EAS_NOT_SUPPORTED,
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_OWNER,
            ERROR_NOT_SUPPORTED,
            ERROR_PRIVILEGE_NOT_HELD,
        ]
    };
    #[cfg(unix)]
    {
        err.system_code()
            .is_some_and(|code| codes.iter().any(|&c| code == SystemCode::host(c)))
    }
    #[cfg(windows)]
    {
        err.system_code()
            .and_then(SystemCode::win_error)
            .is_some_and(|code| codes.contains(&code))
    }
}

/// Returns what `result` holds, or `None` if it can't be kept here.
fn kept<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if unpreservable(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// The path to read `entry`'s metadata from, when it was found at `path`, and
/// whether to follow a link there.
#[cfg(unix)]
fn source<'a>(path: &'a Path, entry: &'a Entry, bounds: Bounds) -> (&'a Path, bool) {
    use super::walk::Kind;

    // A link the walk followed is classified by what it leads to
    (path, bounds.follow && entry.kind != Kind::Symlink)
}

#[cfg(windows)]
fn source<'a>(path: &'a Path, entry: &'a Entry, _bounds: Bounds) -> (&'a Path, bool) {
    (entry.target.as_deref().unwrap_or(path), false)
}

#[cfg(unix)]
mod unix {
    use std::path::{Path, PathBuf};

    use nix::{
        fcntl::{AT_FDCWD, AtFlags},
        sys::{
            stat::{
                FchmodatFlags, FileStat, Mode, UtimensatFlags, fchmodat, lstat, stat, utimensat,
            },
            time::TimeSpec,
        },
        unistd::{Gid, Uid, fchownat},
    };

    use super::{kept, source};
    use crate::direct::native::at;
    use crate::{
        direct::native::{
            Direct,
            unix::UnixXattrTarget,
            walk::{Bounds, Entry, Kind},
        },
        error::{Error, Result},
    };

    /// The metadata of a source entry, read before its data.
    pub(in crate::direct::native) struct Snapshot {
        path: PathBuf,
        follow: bool,
        kind: Kind,
        stat: FileStat,
    }

    impl Snapshot {
        /// Reads the metadata of `entry`, found at `src`.
        pub(in crate::direct::native) fn take(
            src: &Path,
            entry: &Entry,
            bounds: Bounds,
        ) -> Result<Self> {
            let (path, follow) = source(src, entry, bounds);
            let stat = if follow { stat(path) } else { lstat(path) }.map_err(at(path))?;
            Ok(Self {
                path: path.to_path_buf(),
                follow,
                kind: entry.kind,
                stat,
            })
        }

        /// The source's metadata.
        pub(in crate::direct::native) fn stat(&self) -> &FileStat {
            &self.stat
        }

        /// Gives `dst` the metadata: the owner, then xattrs and ACLs, the mode
        /// and the times. The owner comes first, since `chown` clears setuid
        /// and setgid bits and file capabilities.
        pub(in crate::direct::native) fn apply(&self, dst: &Path) -> Result<()> {
            self.write(dst).map_err(at(dst))
        }

        fn write(&self, dst: &Path) -> Result<()> {
            let Self {
                ref path,
                follow,
                kind,
                ref stat,
            } = *self;
            let chown = |uid: Option<Uid>| {
                let gid = Some(Gid::from_raw(stat.st_gid));
                kept(
                    fchownat(AT_FDCWD, dst, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)
                        .map_err(Error::from),
                )
            };
            // Without privilege, only the group can change, to one the caller
            // is in
            if chown(Some(Uid::from_raw(stat.st_uid)))?.is_none() {
                chown(None)?;
            }
            copy_xattrs(path, dst, follow)?;
            #[cfg(any(target_os = "freebsd", target_os = "macos"))]
            copy_acls(path, dst, follow, kind)?;
            // A link has no mode of its own on Linux, and none that matters
            // elsewhere
            if kind != Kind::Symlink {
                let mode = Mode::from_bits_truncate(stat.st_mode & 0o7777);
                kept(
                    fchmodat(AT_FDCWD, dst, mode, FchmodatFlags::FollowSymlink)
                        .map_err(Error::from),
                )?;
            }
            let atime = TimeSpec::new(stat.st_atime, stat.st_atime_nsec);
            let mtime = TimeSpec::new(stat.st_mtime, stat.st_mtime_nsec);
            kept(
                utimensat(
                    AT_FDCWD,
                    dst,
                    &atime,
                    &mtime,
                    UtimensatFlags::NoFollowSymlink,
                )
                .map_err(Error::from),
            )?;
            Ok(())
        }
    }

    /// Copies xattrs, which on Linux include POSIX ACLs, but not the SELinux
    /// label: `dst` keeps the one policy gave it.
    fn copy_xattrs(src: &Path, dst: &Path, follow: bool) -> Result<()> {
        #[cfg(target_os = "linux")]
        let namespace = None;
        // FreeBSD keeps ACLs in the system namespace, which `copy_acls`
        // copies instead
        #[cfg(not(target_os = "linux"))]
        let namespace = Direct::unix_xattr_namespace(crate::file::XattrNamespace::Default)?;
        let src = Direct::xattr_path(src)?;
        let dst = Direct::xattr_path(dst)?;
        let from = UnixXattrTarget::Path(&src, follow);
        let to = UnixXattrTarget::Path(&dst, false);
        let Some(entries) = kept(Direct::unix_list_xattrs(from, namespace))? else {
            return Ok(());
        };
        for entry in entries {
            let namespace = entry.namespace.as_deref();
            if namespace == Some("security") && entry.name == "selinux" {
                continue;
            }
            let name = Direct::xattr_name(&entry.name, namespace)?;
            if let Some(value) = kept(Direct::unix_get_xattr(from, &name))? {
                kept(Direct::unix_set_xattr(to, &name, &value))?;
            }
        }
        Ok(())
    }

    /// Copies the ACLs that aren't xattrs: NFSv4 or POSIX on FreeBSD, and
    /// macOS's own.
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    fn copy_acls(src: &Path, dst: &Path, follow: bool, kind: Kind) -> Result<()> {
        use crate::{metadata::Resolve, security::AclKind};

        let resolve = if follow {
            Resolve::Target
        } else {
            Resolve::Link
        };
        let copy = |acl_kind, default| -> Result<bool> {
            let Some(Some(acl)) = kept(Direct::acl_from_path(src, acl_kind, default, resolve))?
            else {
                return Ok(false);
            };
            kept(Direct::set_acl_path(
                dst,
                acl_kind,
                Some(&acl),
                default,
                Resolve::Link,
            ))?;
            Ok(true)
        };
        #[cfg(target_os = "macos")]
        copy(AclKind::Macos, false)?;
        #[cfg(target_os = "freebsd")]
        if !copy(AclKind::Nfs4, false)? {
            copy(AclKind::Posix, false)?;
            if kind == Kind::Dir {
                copy(AclKind::Posix, true)?;
            }
        }
        let _ = kind;
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        ffi::OsString,
        fs::{FileTimes, OpenOptions},
        os::windows::{
            ffi::OsStrExt,
            fs::{FileTimesExt, OpenOptionsExt},
            io::AsHandle,
        },
        path::{Path, PathBuf},
    };

    use dolang_winterop::security::{SecDesc, SecInfo, with_restore_privilege};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_HIDDEN,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, FILE_ATTRIBUTE_TEMPORARY,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_EA,
        FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA, SetFileAttributesW,
    };

    use super::{kept, source};
    use crate::direct::native::at;
    use crate::{
        direct::native::{
            Direct,
            walk::{Bounds, Entry, Kind},
        },
        error::{Error, Result},
        metadata::Resolve,
    };

    /// The attributes `SetFileAttributesW` sets.
    const SETTABLE: u32 = FILE_ATTRIBUTE_READONLY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_ARCHIVE
        | FILE_ATTRIBUTE_TEMPORARY
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;

    /// Opens `path` itself, without following a reparse point, for `access`.
    fn open(path: &Path, access: u32) -> Result<std::fs::File> {
        Ok(OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?)
    }

    /// The metadata of a source entry, read before its data, or what of it
    /// can be: the security descriptor, EAs and streams are read as they are
    /// copied.
    pub(in crate::direct::native) struct Snapshot {
        path: PathBuf,
        kind: Kind,
        attrs: u32,
        times: FileTimes,
    }

    impl Snapshot {
        /// Reads the metadata of `entry`, found at `src`.
        pub(in crate::direct::native) fn take(
            src: &Path,
            entry: &Entry,
            bounds: Bounds,
        ) -> Result<Self> {
            let (path, _) = source(src, entry, bounds);
            let times = || -> std::io::Result<FileTimes> {
                let metadata = std::fs::symlink_metadata(path)?;
                Ok(FileTimes::new()
                    .set_accessed(metadata.accessed()?)
                    .set_modified(metadata.modified()?)
                    .set_created(metadata.created()?))
            };
            Ok(Self {
                path: path.to_path_buf(),
                kind: entry.kind,
                attrs: entry.attrs,
                times: times().map_err(at(path))?,
            })
        }

        /// Gives `dst` the metadata. `CopyFileExW` already copied a file's
        /// EAs, streams and attributes, so only the times and security
        /// descriptor are left for one. The descriptor comes last, since the
        /// DACL may take away the access the other steps need.
        pub(in crate::direct::native) fn apply(&self, dst: &Path) -> Result<()> {
            self.write(dst).map_err(at(dst))
        }

        fn write(&self, dst: &Path) -> Result<()> {
            let src = self.path.as_path();
            if self.kind != Kind::File {
                copy_eas(src, dst)?;
                if self.kind == Kind::Dir {
                    copy_streams(src, dst)?;
                }
                let attrs = match self.attrs & SETTABLE {
                    0 => FILE_ATTRIBUTE_NORMAL,
                    attrs => attrs,
                };
                let wide: Vec<u16> = dst.as_os_str().encode_wide().chain([0]).collect();
                if unsafe { SetFileAttributesW(wide.as_ptr(), attrs) } == 0 {
                    kept(Err::<(), _>(Error::last_os_error()))?;
                }
                if self.kind == Kind::Dir && self.attrs & FILE_ATTRIBUTE_COMPRESSED != 0 {
                    kept(Direct::set_windows_compression(&wide, true))?;
                }
            }
            kept(
                open(dst, FILE_WRITE_ATTRIBUTES).and_then(|file| Ok(file.set_times(self.times)?)),
            )?;
            copy_security(src, dst)
        }
    }

    /// Copies extended attributes.
    fn copy_eas(src: &Path, dst: &Path) -> Result<()> {
        let Some(from) = kept(open(src, FILE_READ_EA))? else {
            return Ok(());
        };
        let Some(entries) = kept(unsafe { Direct::windows_list_xattrs(from.as_handle()) })? else {
            return Ok(());
        };
        if entries.is_empty() {
            return Ok(());
        }
        let Some(to) = kept(open(dst, FILE_WRITE_EA))? else {
            return Ok(());
        };
        for entry in entries {
            let name = entry.name.as_bytes();
            if let Some(value) = kept(unsafe { Direct::windows_get_xattr(from.as_handle(), name) })?
            {
                kept(unsafe { Direct::windows_set_xattr(to.as_handle(), name, &value) })?;
            }
        }
        Ok(())
    }

    /// Copies a directory's named data streams. `CopyFileExW` copies a
    /// file's.
    fn copy_streams(src: &Path, dst: &Path) -> Result<()> {
        let Some(file) = kept(Direct::open_for_metadata(src, Resolve::Link))? else {
            return Ok(());
        };
        let Some(streams) = kept(unsafe { Direct::windows_list_streams(file.as_handle()) })? else {
            return Ok(());
        };
        let with_stream = |path: &Path, name: &str| {
            let mut path = OsString::from(path);
            path.push(":");
            path.push(name);
            PathBuf::from(path)
        };
        for stream in streams {
            if stream.name.is_empty() || stream.r#type != "DATA" {
                continue;
            }
            let mut from = std::fs::File::open(with_stream(src, &stream.name))?;
            let to = std::fs::File::create(with_stream(dst, &stream.name));
            if let Some(mut to) = kept(to.map_err(Error::from))? {
                std::io::copy(&mut from, &mut to)?;
            }
        }
        Ok(())
    }

    /// Copies the owner, group, DACL and SACL. The owner can only be someone
    /// else with `SeRestorePrivilege`, and the SACL only with
    /// `SeSecurityPrivilege`.
    fn copy_security(src: &Path, dst: &Path) -> Result<()> {
        let read = |mask| kept(Direct::sec_desc_from_path(src, mask, Resolve::Link));
        let write =
            |descriptor: &SecDesc| Direct::update_sec_desc_path(dst, descriptor, Resolve::Link);
        if let Some(descriptor) = read(SecInfo::OWNER | SecInfo::GROUP | SecInfo::DACL)? {
            let privileged = kept(with_restore_privilege(|| write(&descriptor)))?;
            if privileged.is_none() {
                // Without the privilege, the DACL can still be kept, and the
                // owner when it is the caller or a group it may own. The DACL
                // goes first, while `dst`'s owner is still the caller.
                if let Some(dacl) = read(SecInfo::DACL)? {
                    kept(write(&dacl))?;
                }
                if let Some(owner) = read(SecInfo::OWNER | SecInfo::GROUP)? {
                    kept(write(&owner))?;
                }
            }
        }
        if let Some(sacl) = read(SecInfo::SACL)? {
            kept(write(&sacl))?;
        }
        Ok(())
    }
}
