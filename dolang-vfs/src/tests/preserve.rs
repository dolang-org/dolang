//! Metadata and hard links kept by a tree copy, and by a move that falls back
//! to one.

#[cfg(target_os = "linux")]
use std::{ffi::CString, os::unix::ffi::OsStrExt};
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
};

use nix::{
    fcntl::AT_FDCWD,
    sys::{
        stat::{Mode, UtimensatFlags, utimensat},
        time::TimeSpec,
    },
    unistd::mkfifo,
};

use crate::{
    CopyOptions, MoveOptions, Vfs,
    metadata::Stop,
    test_temp::{tempdir, tempdir_in},
};

fn typed(path: &Path) -> crate::path::Path<'_> {
    crate::path::Path::new(path.to_str().unwrap(), crate::path::Kind::native()).unwrap()
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Gives `path` itself, not what it links to, times a distinct `seconds` into
/// the past, with nanoseconds.
fn set_times(path: &Path, seconds: i64) {
    let atime = TimeSpec::new(1_000_000_000 + seconds, 111);
    let mtime = TimeSpec::new(1_100_000_000 + seconds, 222);
    utimensat(
        AT_FDCWD,
        path,
        &atime,
        &mtime,
        UtimensatFlags::NoFollowSymlink,
    )
    .unwrap();
}

/// What a copy should keep of `path`.
fn kept(path: &Path) -> (u32, i64, i64, i64, i64) {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    let mode = if metadata.is_symlink() {
        0
    } else {
        metadata.mode() & 0o7777
    };
    (
        mode,
        metadata.atime(),
        metadata.atime_nsec(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    )
}

/// A directory name long enough that a socket below it, wherever the tree is,
/// has a path too long for a socket address.
macro_rules! long {
    () => {
        "long-directory-name-long-directory-name-long-directory-name-\
         long-directory-name-long-directory-name-long-directory-name"
    };
}

const LONG: &str = long!();
const LONG_SOCKET: &str = concat!(long!(), "/socket");

/// Builds a tree below `root` with files in unusual modes, a read-only
/// directory, a FIFO and sockets, links of every kind, and times on
/// everything, set last.
fn build_tree(root: &Path, outside: &Path) -> Vec<&'static str> {
    std::fs::create_dir(root).unwrap();
    std::fs::write(root.join("file"), "data").unwrap();
    set_mode(&root.join("file"), 0o640);
    std::fs::write(root.join("linked"), "linked").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::hard_link(root.join("linked"), root.join("sub/also-linked")).unwrap();
    std::fs::write(outside, "outside").unwrap();
    std::fs::hard_link(outside, root.join("linked-outside")).unwrap();
    std::os::unix::fs::symlink("file", root.join("link")).unwrap();
    std::fs::create_dir(root.join("setgid")).unwrap();
    set_mode(&root.join("setgid"), 0o2750);
    mkfifo(&root.join("fifo"), Mode::from_bits_truncate(0o640)).unwrap();
    std::fs::hard_link(root.join("fifo"), root.join("sub/fifo-link")).unwrap();
    // The socket node outlives the listener
    drop(std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap());
    std::fs::create_dir(root.join(LONG)).unwrap();
    // Moved there, since it can't be bound there
    std::fs::rename(root.join("socket"), root.join(LONG_SOCKET)).unwrap();
    drop(std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap());
    std::fs::create_dir(root.join("read-only")).unwrap();
    std::fs::write(root.join("read-only/inner"), "inner").unwrap();
    set_mode(&root.join("read-only"), 0o555);
    let paths = vec![
        "file",
        "linked",
        "sub/also-linked",
        "linked-outside",
        "link",
        "setgid",
        "fifo",
        "sub/fifo-link",
        "socket",
        LONG_SOCKET,
        LONG,
        "read-only/inner",
        "read-only",
        "sub",
        "",
    ];
    for (seconds, path) in (0..).zip(&paths) {
        set_times(&root.join(path), seconds);
    }
    paths
}

/// Lets `root`'s temporary directory remove what `build_tree` made
/// read-only.
fn make_writable(root: &Path) {
    set_mode(&root.join("read-only"), 0o755);
}

/// What a copy should keep of each of `paths` below `root`, read before the
/// copy reads them and moves their access times.
fn kept_below(root: &Path, paths: &[&str]) -> Vec<(u32, i64, i64, i64, i64)> {
    paths.iter().map(|path| kept(&root.join(path))).collect()
}

fn assert_kept(before: &[(u32, i64, i64, i64, i64)], src: &Path, dst: &Path, paths: &[&str]) {
    assert_eq!(before, kept_below(dst, paths));
    let ino = |path: &str| std::fs::metadata(dst.join(path)).unwrap().ino();
    assert_eq!(ino("linked"), ino("sub/also-linked"));
    assert_eq!(ino("fifo"), ino("sub/fifo-link"));
    let file_type = |path: &Path| std::fs::symlink_metadata(path).unwrap().file_type();
    assert!(file_type(&dst.join("fifo")).is_fifo());
    for path in ["socket", LONG_SOCKET] {
        assert!(file_type(&dst.join(path)).is_socket(), "{path}");
    }
    assert_ne!(
        ino("linked"),
        std::fs::metadata(src.join("linked")).unwrap().ino()
    );
    assert_eq!(
        std::fs::metadata(dst.join("linked-outside"))
            .unwrap()
            .nlink(),
        1
    );
    assert_eq!(
        std::fs::read_link(dst.join("link")).unwrap(),
        Path::new("file")
    );
}

#[tokio::test]
async fn copy_keeps_modes_times_and_links() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let paths = build_tree(&src, &dir.path().join("outside"));
    let before = kept_below(&src, &paths);

    direct
        .copy(
            typed(&src),
            typed(&dst),
            CopyOptions::new()
                .with_all(true)
                .with_stop(Some(Stop::Cross)),
        )
        .await
        .unwrap();
    assert_kept(&before, &src, &dst, &paths);
    // Reading the source left its access times alone, except a link's, which
    // `readlink` moves
    #[cfg(target_os = "linux")]
    for (path, before) in paths.iter().zip(&before) {
        if *path != "link" {
            assert_eq!(*before, kept(&src.join(path)), "{path}");
        }
    }
    make_writable(&src);
    make_writable(&dst);
}

#[tokio::test]
async fn copy_of_one_file_keeps_its_metadata() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    std::fs::write(&src, "data").unwrap();
    set_mode(&src, 0o604);
    set_times(&src, 0);
    let before = kept(&src);

    direct
        .copy(typed(&src), typed(&dst), CopyOptions::new())
        .await
        .unwrap();
    assert_eq!(before, kept(&dst));
}

/// A device node needs privilege to make, and its copy fails without it
/// rather than leaving it out.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn copy_of_a_device_node() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = Path::new("/dev/null");
    let dst = dir.path().join("null");
    let result = direct
        .copy(typed(src), typed(&dst), CopyOptions::new())
        .await;
    match result {
        // Root in a user namespace can't make one either
        Ok(()) if nix::unistd::Uid::effective().is_root() => {
            let metadata = std::fs::symlink_metadata(&dst).unwrap();
            assert!(metadata.file_type().is_char_device());
            assert_eq!(metadata.rdev(), std::fs::metadata(src).unwrap().rdev());
        }
        Ok(()) => panic!("made a device node without privilege"),
        Err(err) => assert_eq!(
            err.kind(),
            crate::error::ErrorKind::PermissionDenied,
            "{err}"
        ),
    }
}

#[tokio::test]
async fn copy_keeps_holes() {
    const SIZE: u64 = 8 << 20;

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let file = std::fs::File::create(&src).unwrap();
    file.set_len(SIZE).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, b"start", 0).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, b"end", SIZE - 3).unwrap();
    // Allocation is delayed until the data is flushed: until then, the block
    // count can show holes the filesystem won't keep
    file.sync_all().unwrap();
    drop(file);
    let allocated = |path: &Path| std::fs::metadata(path).unwrap().blocks() * 512;
    if allocated(&src) >= SIZE / 2 {
        eprintln!("skipping: the temporary filesystem doesn't keep holes");
        return;
    }

    direct
        .copy(typed(&src), typed(&dst), CopyOptions::new())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&src).unwrap(), std::fs::read(&dst).unwrap());
    assert!(
        allocated(&dst) < SIZE / 2,
        "source {}, copy {}",
        allocated(&src),
        allocated(&dst)
    );
}

#[cfg(target_os = "linux")]
fn xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let name = CString::new(name).unwrap();
    let mut value = vec![0; 256];
    let len = unsafe {
        libc::lgetxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    let len = usize::try_from(len).ok()?;
    value.truncate(len);
    Some(value)
}

#[cfg(target_os = "linux")]
fn set_xattr(path: &Path, name: &str, value: &[u8]) -> std::io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let name = CString::new(name).unwrap();
    let result = unsafe {
        libc::lsetxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// A POSIX ACL, as Linux stores it in `system.posix_acl_*`, granting the
/// user `uid` read and search access.
#[cfg(target_os = "linux")]
fn posix_acl(uid: u32) -> Vec<u8> {
    const VERSION: u32 = 2;
    let entries: [(u16, u16, u32); 5] = [
        // USER_OBJ, USER, GROUP_OBJ, MASK, OTHER
        (0x01, 7, u32::MAX),
        (0x02, 5, uid),
        (0x04, 5, u32::MAX),
        (0x10, 5, u32::MAX),
        (0x20, 0, u32::MAX),
    ];
    let mut acl = VERSION.to_le_bytes().to_vec();
    for (tag, perm, id) in entries {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    acl
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn copy_keeps_xattrs_and_acls() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("file"), "data").unwrap();
    if let Err(err) = set_xattr(&src.join("file"), "user.dolang", b"value") {
        eprintln!("skipping: the temporary filesystem has no user xattrs: {err}");
        return;
    }
    set_xattr(&src, "user.dolang", b"dir").unwrap();
    let acls = [
        ("file", "system.posix_acl_access"),
        ("", "system.posix_acl_access"),
        ("", "system.posix_acl_default"),
    ];
    let with_acls = set_xattr(&src.join("file"), acls[0].1, &posix_acl(12345)).is_ok();
    if with_acls {
        for (path, name) in &acls[1..] {
            set_xattr(&src.join(path), name, &posix_acl(12345)).unwrap();
        }
    } else {
        eprintln!("not checking ACLs: the temporary filesystem has none");
    }

    let before = kept(&src.join("file"));

    direct
        .copy(typed(&src), typed(&dst), CopyOptions::new().with_all(true))
        .await
        .unwrap();
    assert_eq!(
        xattr(&dst.join("file"), "user.dolang").as_deref(),
        Some(&b"value"[..])
    );
    assert_eq!(xattr(&dst, "user.dolang").as_deref(), Some(&b"dir"[..]));
    if with_acls {
        for (path, name) in acls {
            assert_eq!(
                xattr(&src.join(path), name),
                xattr(&dst.join(path), name),
                "{path} {name}"
            );
        }
        // The mode, whose group bits are the ACL's mask
        assert_eq!(before.0, kept(&dst.join("file")).0);
    }
}

/// A move between filesystems falls back to a copy, which keeps what a
/// rename would.
#[tokio::test]
async fn move_across_filesystems_keeps_metadata() {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        eprintln!("skipping: no /dev/shm");
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let Ok(other) = tempdir_in(shm) else {
        eprintln!("skipping: can't write to /dev/shm");
        return;
    };
    if std::fs::metadata(dir.path()).unwrap().dev()
        == std::fs::metadata(other.path()).unwrap().dev()
    {
        eprintln!("skipping: /dev/shm and the temporary directory share a filesystem");
        return;
    }
    let src = other.path().join("src");
    let dst = dir.path().join("dst");
    let paths = build_tree(&src, &other.path().join("outside"));
    // Removing the source needs to write to every directory in it
    make_writable(&src);
    let before = kept_below(&src, &paths);

    direct
        .move_path(
            typed(&src),
            typed(&dst),
            MoveOptions::new().with_all(true).with_stop(Stop::Cross),
        )
        .await
        .unwrap();
    assert!(!src.exists());
    assert_eq!(before, kept_below(&dst, &paths));
    let ino = |path: &str| std::fs::metadata(dst.join(path)).unwrap().ino();
    assert_eq!(ino("linked"), ino("sub/also-linked"));
    assert_eq!(ino("fifo"), ino("sub/fifo-link"));
    assert!(
        std::fs::symlink_metadata(dst.join(LONG_SOCKET))
            .unwrap()
            .file_type()
            .is_socket()
    );
    make_writable(&dst);
}

/// Fills `root` with some of what `build_tree` makes, in other kinds and
/// modes, for a merge to replace, and an entry of its own for it to keep.
/// `outside` is a hard link to `root/linked`, which the merge must not write
/// through.
fn build_merge_target(root: &Path, outside: &Path) {
    std::fs::create_dir(root).unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    set_mode(&root.join("sub"), 0o700);
    std::fs::create_dir(root.join("read-only")).unwrap();
    std::fs::write(root.join("read-only/inner"), "old").unwrap();
    std::fs::write(root.join("linked"), "old").unwrap();
    std::fs::hard_link(root.join("linked"), outside).unwrap();
    // A file where the source has a link, and a link where it has a file
    std::fs::write(root.join("link"), "old").unwrap();
    std::os::unix::fs::symlink("elsewhere", root.join("file")).unwrap();
    std::fs::write(root.join("extra"), "extra").unwrap();
}

/// Checks what `build_merge_target` left that a merge should keep.
fn assert_merged(root: &Path, outside: &Path) {
    assert_eq!(
        std::fs::read_to_string(root.join("extra")).unwrap(),
        "extra"
    );
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "old");
    assert_eq!(
        std::fs::read_to_string(root.join("linked")).unwrap(),
        "linked"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("read-only/inner")).unwrap(),
        "inner"
    );
}

#[tokio::test]
async fn merging_copy_keeps_metadata() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let outside = dir.path().join("dst-outside");
    let paths = build_tree(&src, &dir.path().join("outside"));
    build_merge_target(&dst, &outside);
    let before = kept_below(&src, &paths);

    direct
        .copy(
            typed(&src),
            typed(&dst),
            CopyOptions::new()
                .with_all(true)
                .with_stop(Some(Stop::Cross))
                .with_merge(true),
        )
        .await
        .unwrap();
    assert_kept(&before, &src, &dst, &paths);
    assert_merged(&dst, &outside);
    make_writable(&src);
    make_writable(&dst);
}

/// Whether `rename` itself moves a symlink's access time on the filesystem
/// holding `dir`, as happens under some sandboxes.
fn rename_moves_symlink_atime(dir: &Path) -> bool {
    let from = dir.join("probe-from");
    let to = dir.join("probe-to");
    std::os::unix::fs::symlink("target", &from).unwrap();
    set_times(&from, 0);
    let before = kept(&from);
    std::fs::rename(&from, &to).unwrap();
    let after = kept(&to);
    std::fs::remove_file(&to).unwrap();
    (before.1, before.2) != (after.1, after.2)
}

#[tokio::test]
async fn merging_move_renames_into_place() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let outside = dir.path().join("dst-outside");
    let paths = build_tree(&src, &dir.path().join("outside"));
    make_writable(&src);
    build_merge_target(&dst, &outside);
    let mut before = kept_below(&src, &paths);
    let ino = |root: &Path, path: &str| std::fs::metadata(root.join(path)).unwrap().ino();
    let inode = ino(&src, "linked");
    let link_inode = std::fs::symlink_metadata(src.join("link")).unwrap().ino();

    direct
        .move_path(
            typed(&src),
            typed(&dst),
            MoveOptions::new()
                .with_all(true)
                .with_stop(Stop::Cross)
                .with_merge(true),
        )
        .await
        .unwrap();
    assert!(!src.exists());
    let mut after = kept_below(&dst, &paths);
    // A rename that moves a directory to a new parent rewrites its `..`,
    // which UFS, as FreeBSD CI runs on, counts as a change to it
    #[cfg(target_os = "freebsd")]
    for (path, (before, after)) in paths.iter().zip(before.iter_mut().zip(&mut after)) {
        if ["setgid", LONG].contains(path) {
            (before.3, before.4) = (0, 0);
            (after.3, after.4) = (0, 0);
        }
    }
    if rename_moves_symlink_atime(dir.path()) {
        eprintln!("not checking link atime: rename moves a symlink's access time here");
        for (path, (before, after)) in paths.iter().zip(before.iter_mut().zip(&mut after)) {
            if *path == "link" {
                (before.1, before.2) = (0, 0);
                (after.1, after.2) = (0, 0);
            }
        }
    }
    assert_eq!(before, after);
    assert_eq!(ino(&dst, "linked"), inode);
    assert_eq!(ino(&dst, "sub/also-linked"), inode);
    assert_eq!(
        std::fs::symlink_metadata(dst.join("link")).unwrap().ino(),
        link_inode
    );
    assert_merged(&dst, &outside);
}

#[tokio::test]
async fn merging_move_across_filesystems_keeps_metadata() {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        eprintln!("skipping: no /dev/shm");
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let Ok(other) = tempdir_in(shm) else {
        eprintln!("skipping: can't write to /dev/shm");
        return;
    };
    if std::fs::metadata(dir.path()).unwrap().dev()
        == std::fs::metadata(other.path()).unwrap().dev()
    {
        eprintln!("skipping: /dev/shm and the temporary directory share a filesystem");
        return;
    }
    let src = other.path().join("src");
    let dst = dir.path().join("dst");
    let outside = dir.path().join("dst-outside");
    let paths = build_tree(&src, &other.path().join("outside"));
    make_writable(&src);
    build_merge_target(&dst, &outside);
    let before = kept_below(&src, &paths);

    direct
        .move_path(
            typed(&src),
            typed(&dst),
            MoveOptions::new()
                .with_all(true)
                .with_stop(Stop::Cross)
                .with_merge(true),
        )
        .await
        .unwrap();
    assert!(!src.exists());
    assert_eq!(before, kept_below(&dst, &paths));
    let ino = |path: &str| std::fs::metadata(dst.join(path)).unwrap().ino();
    assert_eq!(ino("linked"), ino("sub/also-linked"));
    assert_eq!(ino("fifo"), ino("sub/fifo-link"));
    assert_merged(&dst, &outside);
    make_writable(&dst);
}
