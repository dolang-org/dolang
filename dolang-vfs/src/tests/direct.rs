use std::collections::HashMap;
use std::{
    io,
    path::{Path, PathBuf},
};

#[cfg(any(windows, target_os = "linux"))]
use crate::metadata::AttrFlags;
#[cfg(any(unix, windows))]
use crate::process::{ProcessControl, Signal, TerminationPolicy};
use crate::test_temp::tempdir;
use crate::{
    GlobOptions, Vfs,
    error::ErrorKind,
    file::{CopyDest, CopyMode, File, FileLockBehavior, FileLockMode, FileLockRange},
    glob,
    metadata::{FileType, MetadataPatch, Resolve, Stop},
};
#[cfg(windows)]
use dolang_winterop::security::SecInfo;

fn typed(path: &Path) -> crate::path::Path<'_> {
    crate::path::Path::new(path.to_str().unwrap(), crate::path::Kind::native()).unwrap()
}

#[cfg(any(windows, target_os = "linux"))]
fn attr_patch(flag: AttrFlags, value: bool) -> MetadataPatch {
    let mut patch = MetadataPatch::new();
    patch.attribute(flag, Some(value));
    patch
}

fn native(path: &Path) -> crate::path::PathBuf {
    crate::path::PathBuf::from_native(path.to_path_buf()).unwrap()
}

fn typed_str(path: &str) -> crate::path::Path<'_> {
    crate::path::Path::new(path, crate::path::Kind::native()).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[tokio::test]
async fn rename_can_refuse_to_replace_destination() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let from = dir.path().join("rename-from");
    let to = dir.path().join("rename-to");
    tokio::fs::write(&from, b"from").await.unwrap();
    tokio::fs::write(&to, b"to").await.unwrap();

    let error = direct
        .rename(typed(&from), typed(&to), false)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(tokio::fs::read(&from).await.unwrap(), b"from");
    assert_eq!(tokio::fs::read(&to).await.unwrap(), b"to");

    tokio::fs::remove_file(&to).await.unwrap();
    direct
        .rename(typed(&from), typed(&to), false)
        .await
        .unwrap();
    assert!(!from.exists());
    assert_eq!(tokio::fs::read(&to).await.unwrap(), b"from");
}

#[cfg(target_os = "freebsd")]
#[tokio::test]
async fn rename_without_replacement_is_unsupported() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let from = dir.path().join("rename-from");
    let to = dir.path().join("rename-to");
    tokio::fs::write(&from, b"from").await.unwrap();

    let error = direct
        .rename(typed(&from), typed(&to), false)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert_eq!(tokio::fs::read(&from).await.unwrap(), b"from");
    assert!(!to.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn rename_replaces_an_open_destination() {
    use std::{io::Read as _, os::windows::fs::OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    if dolang_winterop::is_wine() {
        return;
    }

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let from = dir.path().join("rename-from");
    let to = dir.path().join("rename-to");
    tokio::fs::write(&from, b"from").await.unwrap();
    tokio::fs::write(&to, b"to").await.unwrap();
    let mut old_destination = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&to)
        .unwrap();

    direct.rename(typed(&from), typed(&to), true).await.unwrap();
    assert_eq!(tokio::fs::read(&to).await.unwrap(), b"from");
    let mut old_contents = String::new();
    old_destination.read_to_string(&mut old_contents).unwrap();
    assert_eq!(old_contents, "to");
}

#[cfg(unix)]
async fn wait_for_pid(path: &Path) -> libc::pid_t {
    for _ in 0..200 {
        if let Ok(pid) = tokio::fs::read_to_string(path)
            .await
            .and_then(|pid| pid.trim().parse::<libc::pid_t>().map_err(io::Error::other))
        {
            return pid;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("child did not write {}", path.display());
}

#[cfg(unix)]
async fn process_exists(vfs: &Vfs, pid: libc::pid_t) -> bool {
    let pid = u32::try_from(pid).expect("pid should be positive");
    match vfs.describe_process(pid).await {
        Ok(info) => info.exit().is_none(),
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => panic!("unexpected error describing process {pid}: {err}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn background_termination_signals_the_process_group() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let pid_path = dir.path().join("descendant.pid");
    let script = format!("sleep 60 & echo $! > '{}'; wait", pid_path.display());
    let mut command = direct.command(crate::path::Path::unix("sh").unwrap());
    command
        .arg("-c")
        .arg(&script)
        .process_control(ProcessControl::Background)
        .termination_policy(TerminationPolicy::new(
            Signal::Term,
            std::time::Duration::from_secs(1),
            true,
        ));
    let mut child = command.spawn().await.unwrap();
    let descendant = wait_for_pid(&pid_path).await;

    assert!(child.terminate().await.unwrap().is_some());
    for _ in 0..100 {
        if !process_exists(&direct, descendant).await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("background descendant {descendant} survived group termination");
}

#[cfg(unix)]
#[tokio::test]
async fn kill_ends_a_child_whose_terminate_was_cut_short() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let pid_path = dir.path().join("stubborn.pid");
    let script = format!(
        "trap '' TERM; echo $$ > '{}'; while :; do sleep 0.1; done",
        pid_path.display()
    );
    let mut command = direct.command(crate::path::Path::unix("sh").unwrap());
    command
        .arg("-c")
        .arg(&script)
        .termination_policy(TerminationPolicy::new(
            Signal::Term,
            std::time::Duration::from_secs(600),
            true,
        ));
    let mut child = command.spawn().await.unwrap();
    let pid = wait_for_pid(&pid_path).await;

    let cut_short =
        tokio::time::timeout(std::time::Duration::from_millis(100), child.terminate()).await;
    assert!(cut_short.is_err());
    assert!(process_exists(&direct, pid).await);
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.kill())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.unwrap().success());
    assert!(!process_exists(&direct, pid).await);
}

#[cfg(unix)]
#[tokio::test]
async fn force_false_orphans_the_background_process_group() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let pid_path = dir.path().join("group.pid");
    let script = format!(
        "trap '' TERM; echo $$ > '{}'; sleep 60 & wait",
        pid_path.display()
    );
    let mut command = direct.command(crate::path::Path::unix("sh").unwrap());
    command
        .arg("-c")
        .arg(&script)
        .process_control(ProcessControl::Background)
        .termination_policy(TerminationPolicy::new(
            Signal::Term,
            std::time::Duration::from_millis(50),
            false,
        ));
    let mut child = command.spawn().await.unwrap();
    let group = wait_for_pid(&pid_path).await;

    assert_eq!(child.terminate().await.unwrap(), None);
    assert!(process_exists(&direct, group).await);
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

#[cfg(windows)]
async fn assert_windows_termination(control: ProcessControl) {
    let direct = Vfs::direct().unwrap();
    let mut command = direct.command(crate::path::Path::windows("cmd").unwrap());
    command
        .arg("/C")
        .arg("ping -n 60 127.0.0.1 >nul")
        .process_control(control)
        .termination_policy(TerminationPolicy::new(
            Signal::Term,
            std::time::Duration::from_millis(50),
            true,
        ));
    let mut child = command.spawn().await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.terminate())
        .await
        .unwrap()
        .unwrap();
    assert!(status.is_some());
}

#[cfg(windows)]
#[tokio::test]
async fn windows_foreground_process_group_can_be_terminated() {
    assert_windows_termination(ProcessControl::Foreground).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_background_job_can_be_terminated() {
    assert_windows_termination(ProcessControl::Background).await;
}

fn lock_request(
    start: u64,
    end: Option<u64>,
    mode: FileLockMode,
    behavior: FileLockBehavior,
) -> (FileLockRange, FileLockMode, FileLockBehavior) {
    (FileLockRange::new(start, end).unwrap(), mode, behavior)
}

trait FileLockTestExt {
    async fn lock_request(
        &self,
        request: (FileLockRange, FileLockMode, FileLockBehavior),
    ) -> crate::error::Result<Option<crate::file::FileLock>>;
}

impl FileLockTestExt for File {
    async fn lock_request(
        &self,
        (range, mode, behavior): (FileLockRange, FileLockMode, FileLockBehavior),
    ) -> crate::error::Result<Option<crate::file::FileLock>> {
        self.lock(range, mode, behavior).await
    }
}

async fn open_lock_file(direct: &Vfs, path: &Path) -> File {
    direct
        .open_options()
        .read(true)
        .write(true)
        .create(true)
        .open(typed(path))
        .await
        .unwrap()
}

#[cfg(not(target_os = "freebsd"))]
#[tokio::test]
async fn byte_range_locks_contend_and_release() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("locks");
    let first = open_lock_file(&direct, &path).await;
    let second = open_lock_file(&direct, &path).await;

    let mut exclusive = first
        .lock_request(lock_request(
            0,
            Some(10),
            FileLockMode::Exclusive,
            FileLockBehavior::Blocking,
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(
        second
            .lock_request(lock_request(
                0,
                Some(10),
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap()
            .is_none()
    );
    let mut adjacent = second
        .lock_request(lock_request(
            10,
            Some(20),
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    adjacent.release().await.unwrap();
    exclusive.release().await.unwrap();
    assert!(
        second
            .lock_request(lock_request(
                0,
                Some(10),
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap()
            .is_some()
    );
}

/// Runs `script` under `sh` with the given standard streams, waiting for it to
/// exit successfully.
#[cfg(unix)]
async fn run_sh(direct: &Vfs, script: &str, stdin: Option<File>, stdout: Option<File>) {
    let mut command = direct.command(crate::path::Path::unix("sh").unwrap());
    command.arg("-c").arg(script);
    if let Some(stdin) = stdin {
        command.stdin(stdin).unwrap();
    }
    if let Some(stdout) = stdout {
        command.stdout(stdout).unwrap();
    }
    let mut child = command.spawn().await.unwrap();
    assert!(child.wait().await.unwrap().success());
}

// The child shares the open file, and with it the lock on every Unix platform,
// FreeBSD's whole-file `flock` included. The file stays open here, so the lock
// stays the script's.
#[cfg(unix)]
#[tokio::test]
async fn locks_stay_held_across_a_child() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("child-locks");
    let first = open_lock_file(&direct, &path).await;
    let second = open_lock_file(&direct, &path).await;

    let mut held = first
        .lock_request(lock_request(
            0,
            None,
            FileLockMode::Exclusive,
            FileLockBehavior::Blocking,
        ))
        .await
        .unwrap()
        .unwrap();
    run_sh(&direct, "true", None, Some(first.clone())).await;

    assert!(
        second
            .lock_request(lock_request(
                0,
                None,
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap()
            .is_none()
    );
    held.release().await.unwrap();
    first.close().await.unwrap();
}

#[cfg(target_os = "freebsd")]
#[tokio::test]
async fn byte_range_locks_are_rejected() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("byte-range-locks");
    let file = open_lock_file(&direct, &path).await;

    for (start, end) in [(0, Some(10)), (1, None)] {
        let error = file
            .lock_request(lock_request(
                start,
                end,
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }
}

#[tokio::test]
async fn shared_locks_and_same_handle_overlap_rules() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("shared-locks");
    let first = open_lock_file(&direct, &path).await;
    let second = open_lock_file(&direct, &path).await;
    let third = open_lock_file(&direct, &path).await;

    let _first_shared = first
        .lock_request(lock_request(
            0,
            None,
            FileLockMode::Shared,
            FileLockBehavior::Blocking,
        ))
        .await
        .unwrap()
        .unwrap();
    let _second_shared = second
        .lock_request(lock_request(
            0,
            None,
            FileLockMode::Shared,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(
        third
            .lock_request(lock_request(
                0,
                None,
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        first
            .lock_request(lock_request(
                0,
                None,
                FileLockMode::Shared,
                FileLockBehavior::Try,
            ))
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn finite_empty_range_is_rejected() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("empty-lock");
    let first = open_lock_file(&direct, &path).await;

    let error = first
        .lock_request(lock_request(
            4,
            Some(4),
            FileLockMode::Exclusive,
            FileLockBehavior::Blocking,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[cfg(windows)]
#[tokio::test]
async fn finite_empty_range_uses_native_windows_behavior() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("empty-lock");
    let first = open_lock_file(&direct, &path).await;
    let second = open_lock_file(&direct, &path).await;

    let error = first
        .lock_request(lock_request(
            0,
            Some(0),
            FileLockMode::Exclusive,
            FileLockBehavior::Blocking,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);

    let _empty = first
        .lock_request(lock_request(
            4,
            Some(4),
            FileLockMode::Exclusive,
            FileLockBehavior::Blocking,
        ))
        .await
        .unwrap()
        .unwrap();

    let mut same = first
        .lock_request(lock_request(
            4,
            Some(4),
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    same.release().await.unwrap();

    assert!(
        second
            .lock_request(lock_request(
                0,
                None,
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap()
            .is_none()
    );

    let mut same = second
        .lock_request(lock_request(
            4,
            Some(4),
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    same.release().await.unwrap();

    let mut ending_at_offset = second
        .lock_request(lock_request(
            0,
            Some(4),
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    ending_at_offset.release().await.unwrap();

    let mut starting_at_offset = second
        .lock_request(lock_request(
            4,
            Some(8),
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    starting_at_offset.release().await.unwrap();

    let mut open_ended_at_offset = second
        .lock_request(lock_request(
            4,
            None,
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap()
        .unwrap();
    open_ended_at_offset.release().await.unwrap();

    let error = second
        .lock_request(lock_request(
            u64::MAX,
            None,
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);

    assert!(
        second
            .lock_request(lock_request(
                3,
                Some(5),
                FileLockMode::Exclusive,
                FileLockBehavior::Try,
            ))
            .await
            .unwrap()
            .is_none()
    );
}

#[cfg(unix)]
fn failing_exit_command() -> (&'static str, [&'static str; 2]) {
    ("sh", ["-c", "exit 42"])
}

#[cfg(windows)]
fn failing_exit_command() -> (&'static str, [&'static str; 2]) {
    ("cmd", ["/C", "exit 42"])
}

#[cfg(unix)]
fn env_forwarding_command() -> (&'static str, [&'static str; 2]) {
    ("sh", ["-c", r#"test "$TEST_VAR" = value"#])
}

#[cfg(unix)]
fn successful_command() -> (&'static str, [&'static str; 2]) {
    ("sh", ["-c", "exit 0"])
}

#[cfg(windows)]
fn env_forwarding_command() -> (&'static str, [&'static str; 2]) {
    (
        "cmd",
        ["/C", r#"if "%TEST_VAR%"=="value" exit 0 else exit 1"#],
    )
}

#[cfg(windows)]
fn successful_command() -> (&'static str, [&'static str; 2]) {
    ("cmd", ["/C", "exit 0"])
}

#[tokio::test]
async fn direct_open_options_round_trip() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("file.txt");

    let mut options = direct.open_options();
    let mut file = options
        .write(true)
        .create(true)
        .truncate(true)
        .open(typed(&path))
        .await
        .unwrap();
    futures::io::AsyncWriteExt::write_all(&mut file, b"hello")
        .await
        .unwrap();
    futures::io::AsyncWriteExt::flush(&mut file).await.unwrap();
    drop(file);

    let contents = tokio::fs::read_to_string(&path).await.unwrap();
    assert_eq!(contents, "hello");
}

/// A FIFO has no seekable offset, so `pread`/`pwrite` fail on it with
/// `ESPIPE` where plain `read`/`write` succeed. Streaming a non-regular file
/// has to keep working, since `open` reaches FIFOs, terminals and sockets just
/// as readily as it reaches regular files.
#[cfg(unix)]
#[tokio::test]
async fn direct_streams_a_non_seekable_file() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("fifo");
    nix::unistd::mkfifo(path.as_path(), nix::sys::stat::Mode::S_IRWXU).unwrap();

    let mut options = direct.open_options();
    // Opening read-write keeps the FIFO from blocking for a peer.
    let mut file = options
        .read(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();

    futures::io::AsyncWriteExt::write_all(&mut file, b"through the pipe")
        .await
        .unwrap();

    let mut buf = [0u8; 16];
    futures::io::AsyncReadExt::read_exact(&mut file, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"through the pipe");

    file.close().await.unwrap();
}

/// Positional I/O names the offset it acts on and leaves the stream cursor
/// alone, in both directions.
#[tokio::test]
async fn direct_positional_io_ignores_the_cursor() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("positional.bin");
    std::fs::write(&path, b"0123456789").unwrap();

    let mut options = direct.open_options();
    let mut file = options
        .read(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();

    // Move the stream cursor somewhere unrelated first.
    assert_eq!(
        futures::io::AsyncSeekExt::seek(&mut file, io::SeekFrom::Start(7))
            .await
            .unwrap(),
        7
    );

    let mut buf = bytes::BytesMut::with_capacity(4);
    assert_eq!(file.read_at(&mut buf, 2).await.unwrap(), 4);
    assert_eq!(&buf[..], b"2345");

    assert_eq!(
        file.write_at(bytes::Bytes::from_static(b"ab"), 0)
            .await
            .unwrap(),
        2
    );

    // The cursor is exactly where the seek left it.
    assert_eq!(
        futures::io::AsyncSeekExt::stream_position(&mut file)
            .await
            .unwrap(),
        7
    );

    file.close().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"ab23456789");
}

/// Reading past the end reports end of file by returning no bytes, and a
/// short read at the boundary returns only what exists.
#[tokio::test]
async fn direct_read_at_reports_short_reads_and_eof() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("short.bin");
    std::fs::write(&path, b"abcdef").unwrap();

    let mut options = direct.open_options();
    let file = options.read(true).open(typed(&path)).await.unwrap();

    let mut buf = bytes::BytesMut::with_capacity(64);
    assert_eq!(file.read_at(&mut buf, 4).await.unwrap(), 2);
    assert_eq!(&buf[..], b"ef");

    // Reads append into the buffer's spare capacity rather than replacing
    // what is there, so a recycled buffer has to be cleared first.
    let before = buf.len();
    assert_eq!(file.read_at(&mut buf, 99).await.unwrap(), 0);
    assert_eq!(buf.len(), before, "a read past the end adds nothing");

    buf.clear();
    assert_eq!(
        file.read_at(&mut buf, 99).await.unwrap(),
        0,
        "end of file is a zero-length transfer"
    );
    assert!(buf.is_empty());

    file.close().await.unwrap();
}

/// The borrowed-destination read agrees with the owned-buffer one on counts and
/// end of file, and reports only what it actually filled.
#[tokio::test]
async fn direct_read_at_into_fills_the_front_of_the_destination() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("into.bin");
    std::fs::write(&path, b"abcdef").unwrap();

    let mut options = direct.open_options();
    let file = options.read(true).open(typed(&path)).await.unwrap();

    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 64];
    let read = file.read_at_into(&mut buf, 4).await.unwrap();
    assert_eq!(read, 2);
    // Only the reported prefix may be read back; the rest is still
    // uninitialized and stays that way.
    let filled: Vec<u8> = buf[..read]
        .iter()
        .map(|byte| unsafe { byte.assume_init() })
        .collect();
    assert_eq!(filled, b"ef");

    assert_eq!(
        file.read_at_into(&mut buf, 99).await.unwrap(),
        0,
        "end of file is a zero-length transfer"
    );

    let mut empty: [std::mem::MaybeUninit<u8>; 0] = [];
    assert_eq!(
        file.read_at_into(&mut empty, 0).await.unwrap(),
        0,
        "nowhere to put anything is a zero-length transfer, not an error"
    );

    file.close().await.unwrap();
}

/// The borrowed-source write agrees with the owned one, and refuses an explicit
/// offset on an append handle for the same reason `write_at` does.
#[tokio::test]
async fn direct_write_at_from_borrows_its_source() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("from.bin");
    std::fs::write(&path, b"......").unwrap();

    let mut options = direct.open_options();
    let file = options
        .read(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();

    let source = b"xy".to_vec();
    assert_eq!(file.write_at_from(&source, 2).await.unwrap(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), b"..xy..");
    file.close().await.unwrap();

    let mut options = direct.open_options();
    let appender = options
        .append(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();
    let error = appender.write_at_from(&source, 0).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    appender.close().await.unwrap();
}

/// Operations in flight on the file don't keep a child from taking it.
#[cfg(unix)]
#[tokio::test]
async fn a_child_takes_a_busy_file() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("busy.bin");
    std::fs::write(&path, b"abcdef").unwrap();

    let mut options = direct.open_options();
    let file = options.read(true).open(typed(&path)).await.unwrap();

    // A positional operation takes its own reference to the descriptor when it
    // is created, so holding the future without polling it is enough to keep
    // the descriptor shared.
    let mut buf = bytes::BytesMut::with_capacity(8);
    let pending = file.read_at(&mut buf, 0);

    run_sh(&direct, "cat > /dev/null", Some(file.clone()), None).await;
    assert_eq!(pending.await.unwrap(), 6);
    assert_eq!(&buf[..], b"abcdef");
}

#[tokio::test]
async fn clones_share_the_position() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("clone.bin");
    std::fs::write(&path, b"abcdef").unwrap();

    let mut options = direct.open_options();
    let mut file = options.read(true).open(typed(&path)).await.unwrap();
    let mut buf = [0u8; 2];
    futures::io::AsyncReadExt::read_exact(&mut file, &mut buf)
        .await
        .unwrap();

    let mut clone = file.clone();
    futures::io::AsyncReadExt::read_exact(&mut clone, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"cd");
    futures::io::AsyncReadExt::read_exact(&mut file, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"ef");

    futures::io::AsyncSeekExt::seek(&mut clone, io::SeekFrom::Start(1))
        .await
        .unwrap();
    futures::io::AsyncReadExt::read_exact(&mut file, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"bc");
    file.close().await.unwrap();
}

#[tokio::test]
async fn cursors_have_their_own_positions() {
    use futures::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("cursor.bin");
    std::fs::write(&path, b"abcdefgh").unwrap();

    let mut options = direct.open_options();
    let mut file = options
        .read(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();
    let mut buf = [0u8; 2];
    file.read_exact(&mut buf).await.unwrap();

    let mut low = file.cursor(2);
    let mut high = file.cursor(6);
    high.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"gh");
    low.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"cd");
    file.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"cd");
    assert_eq!(high.stream_position().await.unwrap(), 8);

    low.write_all(b"XY").await.unwrap();
    let mut bytes = bytes::BytesMut::with_capacity(8);
    file.read_at(&mut bytes, 0).await.unwrap();
    assert_eq!(&bytes[..], b"abcdXYgh");
    assert_eq!(file.stream_position().await.unwrap(), 4);

    file.close().await.unwrap();
    low.seek(io::SeekFrom::Start(0)).await.unwrap();
    let error = low.read_exact(&mut buf).await.unwrap_err();
    assert_eq!(crate::error::Error::from(error).kind(), ErrorKind::Closed);
}

#[tokio::test]
async fn read_ahead_is_dropped_when_a_clone_moves_the_cursor() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("clone-read-ahead.bin");
    std::fs::write(&path, b"abcdef").unwrap();

    let mut options = direct.open_options();
    let mut file = options.read(true).open(typed(&path)).await.unwrap();
    let mut clone = file.clone();

    // Start a read of the whole file and abandon it, then settle it into
    // read-ahead without delivering anything. Should the first poll already
    // deliver, the cursor is past the end and the seek below still decides
    // what comes next.
    let mut whole = [0u8; 6];

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let _ = futures::io::AsyncRead::poll_read(std::pin::Pin::new(&mut file), &mut cx, &mut whole);
    futures::io::AsyncWriteExt::flush(&mut file).await.unwrap();

    futures::io::AsyncSeekExt::seek(&mut clone, io::SeekFrom::Start(1))
        .await
        .unwrap();
    let mut buf = [0u8; 2];
    futures::io::AsyncReadExt::read_exact(&mut file, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"bc");
    file.close().await.unwrap();
}

#[tokio::test]
async fn closing_a_clone_closes_the_file() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("clone-close.bin");
    std::fs::write(&path, b"abcdef").unwrap();

    let mut options = direct.open_options();
    let mut file = options
        .read(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();
    file.clone().close().await.unwrap();

    let closed = |error: io::Error| crate::error::Error::from(error).kind();
    let mut buf = [0u8; 2];
    let error = futures::io::AsyncReadExt::read(&mut file, &mut buf)
        .await
        .unwrap_err();
    assert_eq!(closed(error), ErrorKind::Closed);
    let error = futures::io::AsyncWriteExt::write(&mut file, b"x")
        .await
        .unwrap_err();
    assert_eq!(closed(error), ErrorKind::Closed);
    let mut positional = bytes::BytesMut::with_capacity(2);
    let error = file.read_at(&mut positional, 0).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Closed);
    assert_eq!(file.metadata().await.unwrap_err().kind(), ErrorKind::Closed);
    file.close().await.unwrap();
}

#[cfg(not(target_os = "freebsd"))]
#[tokio::test]
async fn clones_share_locks_and_any_close_releases_them() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("clone-locks");
    let file = open_lock_file(&direct, &path).await;
    let other = open_lock_file(&direct, &path).await;
    let exclusive = |start, end| {
        lock_request(
            start,
            Some(end),
            FileLockMode::Exclusive,
            FileLockBehavior::Try,
        )
    };

    let _held = file.lock_request(exclusive(0, 10)).await.unwrap().unwrap();
    let clone = file.clone();
    // The OS would let the clone split the lock, since they share it.
    let error = clone.lock_request(exclusive(5, 15)).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    let _clone_held = clone
        .lock_request(exclusive(10, 20))
        .await
        .unwrap()
        .unwrap();

    clone.close().await.unwrap();
    for range in [(0, 10), (10, 20)] {
        assert!(
            other
                .lock_request(exclusive(range.0, range.1))
                .await
                .unwrap()
                .is_some()
        );
    }
}

/// Output continues after what the child wrote, through every clone.
#[cfg(unix)]
#[tokio::test]
async fn a_child_moves_the_output_cursor() {
    use futures::io::{AsyncSeekExt as _, AsyncWriteExt as _};

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("child-output.txt");

    let mut options = direct.open_options();
    let mut file = options
        .write(true)
        .create(true)
        .open(typed(&path))
        .await
        .unwrap();
    let mut clone = file.clone();
    file.write_all(b"a\n").await.unwrap();
    file.flush().await.unwrap();

    run_sh(&direct, "printf 'b\\n'", None, Some(file.clone())).await;

    assert_eq!(clone.stream_position().await.unwrap(), 4);
    clone.write_all(b"c\n").await.unwrap();
    clone.flush().await.unwrap();
    file.close().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"a\nb\nc\n");
}

/// Input picks up after what the child consumed.
#[cfg(unix)]
#[tokio::test]
async fn a_child_moves_the_input_cursor() {
    use futures::io::{AsyncReadExt as _, AsyncSeekExt as _};

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("child-input.txt");
    std::fs::write(&path, b"123456").unwrap();

    let mut options = direct.open_options();
    let mut file = options.read(true).open(typed(&path)).await.unwrap();
    let mut buf = [0; 2];
    file.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"12");

    // `dd` reads exactly what it is asked for, so the position it leaves is
    // known.
    run_sh(
        &direct,
        "dd bs=1 count=2 of=/dev/null 2>/dev/null",
        Some(file.clone()),
        None,
    )
    .await;

    assert_eq!(file.stream_position().await.unwrap(), 4);
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, b"56");
}

/// An append-mode child writes at the end, and the file has no position to
/// follow.
#[cfg(unix)]
#[tokio::test]
async fn a_child_appends_to_an_append_mode_file() {
    use futures::io::AsyncWriteExt as _;

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("child-append.txt");
    std::fs::write(&path, b"a\n").unwrap();

    let mut options = direct.open_options();
    let mut file = options.append(true).open(typed(&path)).await.unwrap();
    run_sh(&direct, "printf 'b\\n'", None, Some(file.clone())).await;
    file.write_all(b"c\n").await.unwrap();
    file.close().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"a\nb\nc\n");
}

/// The point of the positional API: many operations in flight on one handle,
/// with no serialization between them.
#[tokio::test]
async fn direct_positional_reads_run_concurrently() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("windows.bin");
    let payload: Vec<u8> = (0..64u32).map(|i| i as u8).collect();
    std::fs::write(&path, &payload).unwrap();

    let mut options = direct.open_options();
    let file = options.read(true).open(typed(&path)).await.unwrap();

    // Issue every window before awaiting any of them. This only compiles
    // because the operations take `&self` and their futures do not borrow the
    // handle — only their own buffer, which is why each window needs one.
    let mut bufs: Vec<_> = (0..8).map(|_| bytes::BytesMut::with_capacity(8)).collect();
    let pending: Vec<_> = bufs
        .iter_mut()
        .enumerate()
        .map(|(i, buf)| file.read_at(buf, i as u64 * 8))
        .collect();

    for future in pending {
        assert_eq!(future.await.unwrap(), 8);
    }
    let seen: Vec<u8> = bufs.iter().flat_map(|buf| buf.iter().copied()).collect();
    assert_eq!(seen, payload);

    file.close().await.unwrap();
}

/// An append handle has no meaningful notion of "write here", so asking for
/// one is refused rather than silently appending — which is what the kernel
/// would do with the offset thrown away.
#[tokio::test]
async fn direct_write_at_is_rejected_on_an_append_handle() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("append.log");
    std::fs::write(&path, b"start").unwrap();

    let mut options = direct.open_options();
    let file = options.append(true).open(typed(&path)).await.unwrap();

    let error = file
        .write_at(bytes::Bytes::from_static(b"x"), 0)
        .await
        .expect_err("positional write on an append handle");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

    // The atomic append path still works, and reports where it landed.
    let (written, end) = file
        .append(bytes::Bytes::from_static(b"more"))
        .await
        .unwrap();
    assert_eq!(written, 4);
    assert_eq!(end, 9);

    file.close().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"startmore");
}

/// Closing while an operation is still outstanding consumes the handle and
/// lets cleanup finish asynchronously, but says so — the same contract the
/// remote backend has always had for an opaque file still in use.
#[tokio::test]
async fn direct_close_reports_busy_with_an_operation_outstanding() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("busy.bin");
    std::fs::write(&path, vec![7u8; 1024]).unwrap();

    let mut options = direct.open_options();
    let file = options.read(true).open(typed(&path)).await.unwrap();

    let mut buf = bytes::BytesMut::with_capacity(1024);
    let outstanding = file.read_at(&mut buf, 0);
    let error = file
        .close()
        .await
        .expect_err("close with an operation outstanding");
    assert_eq!(error.kind(), crate::error::ErrorKind::ResourceBusy);

    // The detached operation still completes against the descriptor it holds.
    assert_eq!(outstanding.await.unwrap(), 1024);
    assert_eq!(buf.len(), 1024);
}

#[tokio::test]
async fn direct_symlink_metadata_and_read_link() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let target = dir.path().join("target.txt");
    let link = dir.path().join("link.txt");
    tokio::fs::write(&target, "hello").await.unwrap();

    direct
        .symlink(typed_str(""), typed(&target), typed(&link))
        .await
        .unwrap();

    let metadata = direct.symlink_metadata(typed(&link)).await.unwrap();
    assert_eq!(metadata.file_type(), FileType::Symlink);
    assert_eq!(
        direct.read_link(typed(&link)).await.unwrap().as_str(),
        target.to_str().unwrap()
    );
}

#[tokio::test]
async fn direct_metadata_resolve_levels_on_symlink() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    tokio::fs::create_dir(&target).await.unwrap();
    direct
        .symlink(typed_str(""), typed(&target), typed(&link))
        .await
        .unwrap();

    for (resolve, file_type) in [
        (Resolve::Target, FileType::Dir),
        (Resolve::Link, FileType::Symlink),
        (Resolve::Mount, FileType::Symlink),
        (Resolve::Cross, FileType::Symlink),
    ] {
        let metadata = direct
            .metadata_resolved(typed(&link), resolve)
            .await
            .unwrap();
        assert_eq!(metadata.file_type(), file_type, "{resolve:?}");
        assert!(!metadata.is_mount(), "{resolve:?}");
    }
    let metadata = direct
        .metadata_resolved(typed(&target), Resolve::Cross)
        .await
        .unwrap();
    assert!(!metadata.is_mount());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn direct_metadata_marks_mount() {
    let direct = Vfs::direct().unwrap();
    let proc = Path::new("/proc");
    for (resolve, is_mount) in [
        (Resolve::Target, false),
        (Resolve::Link, false),
        (Resolve::Mount, true),
        (Resolve::Cross, true),
    ] {
        let metadata = direct
            .metadata_resolved(typed(proc), resolve)
            .await
            .unwrap();
        assert_eq!(metadata.file_type(), FileType::Dir);
        assert_eq!(metadata.is_mount(), is_mount, "{resolve:?}");
    }
    let metadata = direct
        .metadata_resolved(typed(Path::new("/proc/self/fd")), Resolve::Mount)
        .await
        .unwrap();
    assert!(!metadata.is_mount());
}

/// A tree with a regular file, a nested directory, and a symlink to a
/// directory outside it, whose contents must survive anything done to the
/// tree.
async fn tree_with_outside_link(direct: &Vfs, root: &Path) -> (PathBuf, PathBuf) {
    let tree = root.join("tree");
    let outside = root.join("outside");
    tokio::fs::create_dir_all(tree.join("nested"))
        .await
        .unwrap();
    tokio::fs::write(tree.join("nested/file.txt"), "nested")
        .await
        .unwrap();
    tokio::fs::create_dir(&outside).await.unwrap();
    tokio::fs::write(outside.join("keep.txt"), "keep")
        .await
        .unwrap();
    direct
        .symlink(typed_str(""), typed(&outside), typed(&tree.join("link")))
        .await
        .unwrap();
    (tree, outside)
}

#[tokio::test]
async fn direct_remove_all_stops_at_symlink() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, outside) = tree_with_outside_link(&direct, dir.path()).await;

    for stop in [Stop::Mount, Stop::Cross] {
        let copy = dir.path().join("copy");
        direct
            .copy(typed(&tree), typed(&copy), true, None, false, false)
            .await
            .unwrap();
        direct
            .remove(typed(&copy), true, false, stop)
            .await
            .unwrap();
        assert!(!copy.exists(), "{stop:?}");
        assert!(outside.join("keep.txt").exists(), "{stop:?}");
    }
}

#[tokio::test]
async fn direct_remove_without_all() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, outside) = tree_with_outside_link(&direct, dir.path()).await;

    let err = direct
        .remove(typed(&tree.join("nested")), false, false, Stop::Cross)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::IsADirectory);
    // A link to a directory is removed as a link
    direct
        .remove(typed(&tree.join("link")), false, false, Stop::Cross)
        .await
        .unwrap();
    assert!(outside.join("keep.txt").exists());
    let err = direct
        .remove(typed(&tree.join("missing")), false, false, Stop::Cross)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    direct
        .remove(typed(&tree.join("missing")), true, true, Stop::Cross)
        .await
        .unwrap();
}

#[tokio::test]
async fn direct_copy_follow_follows_links() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, outside) = tree_with_outside_link(&direct, dir.path()).await;
    direct
        .symlink(
            typed_str(""),
            typed(&outside.join("keep.txt")),
            typed(&tree.join("file_link")),
        )
        .await
        .unwrap();
    let copy = dir.path().join("copy");

    direct
        .copy(typed(&tree), typed(&copy), true, None, true, false)
        .await
        .unwrap();
    for path in ["link", "file_link"] {
        let metadata = std::fs::symlink_metadata(copy.join(path)).unwrap();
        assert!(!metadata.file_type().is_symlink(), "{path}");
    }
    assert_eq!(
        std::fs::read_to_string(copy.join("link/keep.txt")).unwrap(),
        "keep"
    );
    assert_eq!(
        std::fs::read_to_string(copy.join("file_link")).unwrap(),
        "keep"
    );

    // The root is followed too
    let from_link = dir.path().join("from_link");
    direct
        .copy(
            typed(&tree.join("link")),
            typed(&from_link),
            true,
            None,
            true,
            false,
        )
        .await
        .unwrap();
    assert!(
        !std::fs::symlink_metadata(&from_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(from_link.join("keep.txt").exists());

    dangling_link(&dir.path().join("missing"), &tree.join("dangling"));
    let err = direct
        .copy(
            typed(&tree),
            typed(&dir.path().join("copy2")),
            true,
            None,
            true,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

/// Creates a link to a missing target, which `Vfs::symlink` can't on Windows,
/// where it needs the target to choose a file or directory link.
fn dangling_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, link).unwrap();
}

async fn glob_strings(
    direct: &Vfs,
    pattern: &str,
    root: &Path,
    stop: Option<Stop>,
    follow: bool,
) -> crate::error::Result<Vec<String>> {
    let paths = direct
        .glob(
            pattern,
            typed(root),
            GlobOptions {
                stop,
                follow,
                ..GlobOptions::default()
            },
        )
        .await?;
    Ok(paths
        .iter()
        .map(|path| path.to_string().replace('\\', "/"))
        .collect())
}

#[tokio::test]
async fn direct_glob_follows_links_only_with_follow() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, _) = tree_with_outside_link(&direct, dir.path()).await;

    for stop in [None, Some(Stop::Mount), Some(Stop::Cross)] {
        assert_eq!(
            glob_strings(&direct, "**", &tree, stop, false)
                .await
                .unwrap(),
            ["", "link", "nested", "nested/file.txt"],
            "{stop:?}"
        );
        assert_eq!(
            glob_strings(&direct, "**", &tree, stop, true)
                .await
                .unwrap(),
            ["", "link", "link/keep.txt", "nested", "nested/file.txt"],
            "{stop:?}"
        );
    }
    // The base is followed either way, from the prefix or the root
    assert_eq!(
        glob_strings(&direct, "link/*", &tree, None, false)
            .await
            .unwrap(),
        ["link/keep.txt"]
    );
    assert_eq!(
        glob_strings(&direct, "*", &tree.join("link"), None, false)
            .await
            .unwrap(),
        ["keep.txt"]
    );
}

#[tokio::test]
async fn direct_glob_follow_reports_dangling_links_and_raises_on_loops() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, _) = tree_with_outside_link(&direct, dir.path()).await;
    dangling_link(&dir.path().join("missing"), &tree.join("dangling"));
    assert_eq!(
        glob_strings(&direct, "*", &tree, None, true).await.unwrap(),
        ["dangling", "link", "nested"]
    );

    direct
        .symlink(typed_str(""), typed(&tree), typed(&tree.join("nested/up")))
        .await
        .unwrap();
    // Without following, the loop is a link like any other
    assert_eq!(
        glob_strings(&direct, "nested/*", &tree, None, false)
            .await
            .unwrap(),
        ["nested/file.txt", "nested/up"]
    );
    let err = glob_strings(&direct, "**", &tree, None, true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("directory cycle"), "{err}");
    assert_eq!(err.paths(), [native(&tree.join("nested").join("up"))]);
    // With `ignore`, the loop matches as itself and isn't descended
    assert_eq!(
        glob_ignoring(&direct, "**", &tree, true).await,
        [
            "",
            "dangling",
            "link",
            "link/keep.txt",
            "nested",
            "nested/file.txt",
            "nested/up"
        ]
    );
}

async fn glob_ignoring(direct: &Vfs, pattern: &str, root: &Path, follow: bool) -> Vec<String> {
    let paths = direct
        .glob(
            pattern,
            typed(root),
            GlobOptions {
                follow,
                ignore: true,
                ..GlobOptions::default()
            },
        )
        .await
        .unwrap();
    paths
        .iter()
        .map(|path| path.to_string().replace('\\', "/"))
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_ignore_skips_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    // Permissions don't stop the superuser
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, _) = tree_with_outside_link(&direct, dir.path()).await;
    let nested = tree.join("nested");
    let lock = async |path: &Path, mode| {
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .await
            .unwrap();
    };

    lock(&nested, 0o000).await;
    let strict = glob_strings(&direct, "**", &tree, None, false).await;
    let below = glob_ignoring(&direct, "**", &tree, false).await;
    // Nor does an unreadable root
    let at_root = glob_ignoring(&direct, "*", &nested, false).await;
    lock(&nested, 0o755).await;

    let err = strict.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
    assert_eq!(below, ["", "link", "nested"]);
    assert!(at_root.is_empty(), "{at_root:?}");
}

async fn glob_with(direct: &Vfs, pattern: &str, root: &Path, options: GlobOptions) -> Vec<String> {
    let paths = direct.glob(pattern, typed(root), options).await.unwrap();
    paths
        .iter()
        .map(|path| path.to_string().replace('\\', "/"))
        .collect()
}

#[tokio::test]
async fn direct_glob_root_that_is_no_directory_holds_nothing() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "").unwrap();
    let options = GlobOptions::default();

    assert!(glob_with(&direct, "*", &file, options).await.is_empty());
    assert!(glob_with(&direct, "a/*", &file, options).await.is_empty());
    let missing = dir.path().join("missing");
    assert!(glob_with(&direct, "*", &missing, options).await.is_empty());
    assert!(glob_with(&direct, "**", &missing, options).await.is_empty());
}

async fn drain(stream: &mut glob::Stream) -> Vec<String> {
    let mut paths = Vec::new();
    while let Some(path) = stream.next().await.unwrap() {
        paths.push(path.to_string().replace('\\', "/"));
    }
    paths
}

#[tokio::test]
async fn direct_glob_stream_yields_what_glob_returns() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let tree = dir.path();
    // More than the first few batches hold
    for sub in ["a", "b", "c"] {
        std::fs::create_dir_all(tree.join(sub)).unwrap();
        for file in 0..200 {
            std::fs::write(tree.join(format!("{sub}/{file:03}.txt")), "").unwrap();
        }
    }
    let options = GlobOptions::default();

    for pattern in ["**", "*/*5.txt", "b/001.txt", "missing/*"] {
        let mut stream = direct
            .glob_stream(pattern, typed(tree), options)
            .await
            .unwrap();
        let expected = glob_with(&direct, pattern, tree, options).await;
        assert_eq!(drain(&mut stream).await, expected, "{pattern}");
        // Over stays over
        assert!(stream.next().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn direct_glob_limit_keeps_the_first_matches() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let tree = dir.path();
    for file in ["a/one.txt", "a/two.txt", "z/three.txt"] {
        std::fs::create_dir_all(tree.join(file).parent().unwrap()).unwrap();
        std::fs::write(tree.join(file), "").unwrap();
    }
    let all = ["", "a", "a/one.txt", "a/two.txt", "z", "z/three.txt"];

    for limit in [0, 1, 3, 6, 7] {
        let options = GlobOptions {
            limit: Some(limit),
            ..GlobOptions::default()
        };
        let expected = &all[..limit.min(all.len())];
        assert_eq!(glob_with(&direct, "**", tree, options).await, expected);
        let mut stream = direct
            .glob_stream("**", typed(tree), options)
            .await
            .unwrap();
        assert_eq!(drain(&mut stream).await, expected, "{limit}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_limit_reads_no_further() {
    use std::os::unix::fs::PermissionsExt;

    // Permissions don't stop the superuser
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let tree = dir.path();
    for sub in ["a", "locked"] {
        std::fs::create_dir_all(tree.join(sub)).unwrap();
        std::fs::write(tree.join(sub).join("f.txt"), "").unwrap();
    }
    let locked = tree.join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let options = GlobOptions {
        limit: Some(1),
        ..GlobOptions::default()
    };
    // The walk ends before the directory it can't read
    let found = direct.glob("*/*.txt", typed(tree), options).await;
    let all = direct
        .glob("*/*.txt", typed(tree), GlobOptions::default())
        .await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(found.unwrap().len(), 1);
    assert_eq!(all.unwrap_err().kind(), ErrorKind::PermissionDenied);
}

/// Makes a tree with enough directories that a walk reads many at once.
fn bushy_tree(root: &Path) {
    for (a, b, c) in triples(5, 5, 4) {
        let dir = root.join(format!("d{a}/d{b}/d{c}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("f{c}.txt")), "").unwrap();
        std::fs::write(dir.join("g-h.rs"), "").unwrap();
    }
}

fn triples(a: usize, b: usize, c: usize) -> impl Iterator<Item = (usize, usize, usize)> {
    (0..a).flat_map(move |a| (0..b).flat_map(move |b| (0..c).map(move |c| (a, b, c))))
}

/// Options for a walk that reads one directory at a time: a sorted walk
/// with a limit does.
fn one_at_a_time() -> GlobOptions {
    GlobOptions {
        limit: Some(usize::MAX),
        ..GlobOptions::default()
    }
}

#[tokio::test]
async fn direct_glob_finds_the_same_reading_many_directories_at_once() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    bushy_tree(dir.path());
    let unordered = GlobOptions {
        unordered: true,
        ..GlobOptions::default()
    };
    for pattern in ["**", "**/*.txt", "d1/*/d2/*", "**/d3/**", "d0/d0/d0/f0.txt"] {
        let expected = glob_with(&direct, pattern, dir.path(), one_at_a_time()).await;
        assert!(!expected.is_empty(), "{pattern}");
        let found = glob_with(&direct, pattern, dir.path(), GlobOptions::default()).await;
        assert_eq!(found, expected, "{pattern}");

        let mut found = glob_with(&direct, pattern, dir.path(), unordered).await;
        found.sort_unstable_by(|a, b| Path::new(a).cmp(Path::new(b)));
        assert_eq!(found, expected, "{pattern}");

        let mut stream = direct
            .glob_stream(pattern, typed(dir.path()), unordered)
            .await
            .unwrap();
        let mut found = drain(&mut stream).await;
        found.sort_unstable_by(|a, b| Path::new(a).cmp(Path::new(b)));
        assert_eq!(found, expected, "{pattern}");
    }

    // A limit ends an unordered walk with that many of the matches
    let all = glob_with(&direct, "**/*.txt", dir.path(), one_at_a_time()).await;
    let some = GlobOptions {
        limit: Some(7),
        ..unordered
    };
    let found = glob_with(&direct, "**/*.txt", dir.path(), some).await;
    assert_eq!(found.len(), 7);
    assert!(found.iter().all(|path| all.contains(path)), "{found:?}");

    // A stream that is dropped leaves nothing behind that needs the tree
    let mut stream = direct
        .glob_stream("**", typed(dir.path()), unordered)
        .await
        .unwrap();
    assert!(stream.next().await.unwrap().is_some());
    drop(stream);
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_raises_the_same_error_reading_many_directories_at_once() {
    use std::os::unix::fs::PermissionsExt;

    // Permissions don't stop the superuser
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let tree = dir.path();
    bushy_tree(tree);
    // A file where a directory is looked up is a different error
    std::fs::remove_dir_all(tree.join("d3/d1")).unwrap();
    let locked = [tree.join("d1/d2"), tree.join("d4")];
    for dir in &locked {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let ignoring = |options| GlobOptions {
        ignore: true,
        ..options
    };
    let expected = direct.glob("**", typed(tree), one_at_a_time()).await;
    let found = direct.glob("**", typed(tree), GlobOptions::default()).await;
    let expected_ignoring = direct
        .glob("**", typed(tree), ignoring(one_at_a_time()))
        .await;
    let found_ignoring = direct
        .glob("**", typed(tree), ignoring(GlobOptions::default()))
        .await;
    for dir in &locked {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let expected = expected.unwrap_err();
    let found = found.unwrap_err();
    assert_eq!(expected.kind(), ErrorKind::PermissionDenied, "{expected}");
    // The first in order, not whichever was read first
    assert!(expected.to_string().contains("d1/d2"), "{expected}");
    assert_eq!(found.to_string(), expected.to_string());
    assert_eq!(found_ignoring.unwrap(), expected_ignoring.unwrap());
}

#[tokio::test]
async fn direct_glob_stream_rejects_a_pattern_when_opened() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let err = direct
        .glob_stream("a/**b", typed(dir.path()), GlobOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_stream_raises_after_earlier_matches() {
    use std::os::unix::fs::PermissionsExt;

    // Permissions don't stop the superuser
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let tree = dir.path();
    for sub in ["a", "locked", "z"] {
        std::fs::create_dir_all(tree.join(sub)).unwrap();
        std::fs::write(tree.join(sub).join("f.txt"), "").unwrap();
    }
    let locked = tree.join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut stream = direct
        .glob_stream("**/*.txt", typed(tree), GlobOptions::default())
        .await
        .unwrap();
    let mut found = Vec::new();
    let err = loop {
        match stream.next().await {
            Ok(Some(path)) => found.push(path.to_string()),
            Ok(None) => panic!("the walk ended without an error"),
            Err(err) => break err,
        }
    };
    let after = stream.next().await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(found, ["a/f.txt"]);
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
    // The error ended the walk
    assert!(after.unwrap().is_none());
}

#[tokio::test]
async fn direct_glob_hides_dot_files() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let tree = dir.path();
    std::fs::create_dir_all(tree.join(".hidden")).unwrap();
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    for file in [".env", ".hidden/in.txt", "plain.txt", "sub/.inner"] {
        std::fs::write(tree.join(file), "").unwrap();
    }
    let glob = async |pattern, hidden| {
        let options = GlobOptions {
            hidden,
            ..GlobOptions::default()
        };
        glob_with(&direct, pattern, tree, options).await
    };

    assert_eq!(glob("*", false).await, ["plain.txt", "sub"]);
    assert_eq!(glob("**", false).await, ["", "plain.txt", "sub"]);
    assert!(glob("*.txt", false).await == ["plain.txt"]);
    // Only a component that starts with a literal `.` matches one
    assert_eq!(glob(".*", false).await, [".env", ".hidden"]);
    assert_eq!(glob(".hidden/*", false).await, [".hidden/in.txt"]);
    assert_eq!(glob("**/.inner", false).await, ["sub/.inner"]);
    assert_eq!(
        glob("**", true).await,
        [
            "",
            ".env",
            ".hidden",
            ".hidden/in.txt",
            "plain.txt",
            "sub",
            "sub/.inner"
        ]
    );
}

#[tokio::test]
async fn direct_glob_follows_only_leading_literals() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, outside) = tree_with_outside_link(&direct, dir.path()).await;
    direct
        .symlink(
            typed_str(""),
            typed(&outside),
            typed(&tree.join("nested/inner")),
        )
        .await
        .unwrap();

    // Named from the start, a link is gone through
    assert_eq!(
        glob_strings(&direct, "nested/inner/keep.txt", &tree, None, false)
            .await
            .unwrap(),
        ["nested/inner/keep.txt"]
    );
    assert_eq!(
        glob_strings(&direct, "nested/inner/*", &tree, None, false)
            .await
            .unwrap(),
        ["nested/inner/keep.txt"]
    );
    // Below a wildcard, a name is a link like any other
    assert_eq!(
        glob_strings(&direct, "*/inner", &tree, None, false)
            .await
            .unwrap(),
        ["nested/inner"]
    );
    assert!(
        glob_strings(&direct, "*/inner/keep.txt", &tree, None, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        glob_strings(&direct, "*/inner/keep.txt", &tree, None, true)
            .await
            .unwrap(),
        ["nested/inner/keep.txt"]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_rooted_pattern_ignores_root() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, _) = tree_with_outside_link(&direct, dir.path()).await;
    let tree = tree.to_str().unwrap();

    assert_eq!(
        glob_strings(
            &direct,
            &format!("{tree}/*"),
            Path::new("/nowhere"),
            None,
            false
        )
        .await
        .unwrap(),
        [format!("{tree}/link"), format!("{tree}/nested")]
    );
    assert_eq!(
        glob_strings(&direct, "/", Path::new("/nowhere"), None, false)
            .await
            .unwrap(),
        ["/"]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_walks_each_place_patterns_start_from() {
    use crate::glob::Patterns;

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    for file in ["a.txt", "sub/b.txt", "sub/c.txt"] {
        std::fs::create_dir_all(dir.path().join(file).parent().unwrap()).unwrap();
        std::fs::write(dir.path().join(file), "").unwrap();
    }
    let tree = dir.path().to_str().unwrap();
    let owned = |patterns: &[&str]| patterns.iter().map(|s| (*s).to_owned()).collect();
    let rooted = format!("{tree}/sub/*");
    let glob = async |exclude: &[&str], limit| {
        let patterns = Patterns {
            include: owned(&["sub/b.*", &rooted, "*.txt"]),
            exclude: owned(exclude),
        };
        let options = GlobOptions {
            limit,
            ..GlobOptions::default()
        };
        let found = direct.glob(patterns, typed(dir.path()), options).await;
        found.map(|paths| {
            let strings = paths.iter().map(|path| path.as_str().to_owned());
            strings.collect::<Vec<_>>()
        })
    };

    // The root of the filesystem comes before the directory searched
    let all = [
        format!("{tree}/sub/b.txt"),
        format!("{tree}/sub/c.txt"),
        "a.txt".to_owned(),
        "sub/b.txt".to_owned(),
    ];
    assert_eq!(glob(&[], None).await.unwrap(), all);
    assert_eq!(glob(&[], Some(3)).await.unwrap(), all[..3]);
    // An exclusion applies where it starts from
    assert_eq!(
        glob(&["sub", &format!("{tree}/sub/c.*")], None)
            .await
            .unwrap(),
        [all[0].clone(), all[2].clone()]
    );
    let err = glob(&["/x/**y"], None).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("/x/**y"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn direct_glob_looks_up_literals_without_listing() {
    use std::os::unix::fs::PermissionsExt;

    // Permissions don't stop the superuser
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let sealed = dir.path().join("sealed");
    std::fs::create_dir_all(sealed.join("open")).unwrap();
    std::fs::write(sealed.join("open/file.txt"), "").unwrap();
    // Searchable, but not listable
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o111)).unwrap();

    let named = glob_strings(&direct, "sealed/open/*.txt", dir.path(), None, false).await;
    let below = glob_strings(&direct, "*/open/file.txt", dir.path(), None, false).await;
    let listed = glob_strings(&direct, "sealed/*", dir.path(), None, false).await;
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(named.unwrap(), ["sealed/open/file.txt"]);
    assert_eq!(below.unwrap(), ["sealed/open/file.txt"]);
    assert_eq!(listed.unwrap_err().kind(), ErrorKind::PermissionDenied);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn direct_glob_stops_at_mounts() {
    let direct = Vfs::direct().unwrap();
    let root = Path::new("/");
    // A mount point the search stops at still matches
    assert_eq!(
        glob_strings(&direct, "pro?", root, Some(Stop::Mount), false)
            .await
            .unwrap(),
        ["proc"]
    );
    assert!(
        glob_strings(&direct, "pro?/*", root, Some(Stop::Mount), false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        glob_strings(&direct, "pro?/self", root, None, false)
            .await
            .unwrap(),
        ["proc/self"]
    );
    // Below a wildcard, a name is stopped at as a listed entry is
    assert_eq!(
        glob_strings(&direct, "pro?", Path::new("/"), Some(Stop::Mount), false)
            .await
            .unwrap(),
        ["proc"]
    );
    let below = async |pattern| {
        glob_strings(&direct, pattern, Path::new("/"), Some(Stop::Mount), false)
            .await
            .unwrap()
    };
    assert!(below("{proc,nowhere}/self").await.is_empty());
    // Leading literals aren't
    assert_eq!(below("proc/sel?").await, ["proc/self"]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn direct_follow_stops_at_mounts_links_lead_to() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, _) = tree_with_outside_link(&direct, dir.path()).await;
    std::os::unix::fs::symlink("/proc", tree.join("proc")).unwrap();

    // The link to an ordinary directory is followed, and the one to a mount
    // point is stopped at, but still matches
    assert_eq!(
        glob_strings(&direct, "*/*", &tree, Some(Stop::Mount), true)
            .await
            .unwrap(),
        ["link/keep.txt", "nested/file.txt"]
    );
    assert_eq!(
        glob_strings(&direct, "pro?", &tree, Some(Stop::Mount), true)
            .await
            .unwrap(),
        ["proc"]
    );
    assert_eq!(
        glob_strings(&direct, "proc/sel?", &tree, None, true)
            .await
            .unwrap(),
        ["proc/self"]
    );

    // `copy` copies the mount point as an empty directory
    std::fs::remove_dir_all(tree.join("nested")).unwrap();
    let copy = dir.path().join("copy");
    direct
        .copy(
            typed(&tree),
            typed(&copy),
            true,
            Some(Stop::Mount),
            true,
            false,
        )
        .await
        .unwrap();
    assert!(copy.join("link/keep.txt").exists());
    let proc = std::fs::symlink_metadata(copy.join("proc")).unwrap();
    assert!(proc.is_dir());
    assert_eq!(std::fs::read_dir(copy.join("proc")).unwrap().count(), 0);
}

#[tokio::test]
async fn direct_copy_all_keeps_links_as_links() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let (tree, outside) = tree_with_outside_link(&direct, dir.path()).await;
    let copy = dir.path().join("copy");

    direct
        .copy(
            typed(&tree),
            typed(&copy),
            true,
            Some(Stop::Cross),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(copy.join("nested/file.txt")).unwrap(),
        "nested"
    );
    let link = direct
        .symlink_metadata(typed(&copy.join("link")))
        .await
        .unwrap();
    assert_eq!(link.file_type(), FileType::Symlink);
    assert_eq!(std::fs::read_link(copy.join("link")).unwrap(), outside);
}

#[tokio::test]
async fn direct_copy_symlink_preserves_link() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let target = dir.path().join("target.txt");
    let link = dir.path().join("link.txt");
    let copied = dir.path().join("copied.txt");
    tokio::fs::write(&target, "hello").await.unwrap();

    direct
        .symlink(typed_str(""), typed(&target), typed(&link))
        .await
        .unwrap();
    direct
        .copy(typed(&link), typed(&copied), false, None, false, false)
        .await
        .unwrap();

    let metadata = direct.symlink_metadata(typed(&copied)).await.unwrap();
    assert_eq!(metadata.file_type(), FileType::Symlink);
    assert_eq!(
        direct.read_link(typed(&copied)).await.unwrap().as_str(),
        target.to_str().unwrap()
    );
}

#[tokio::test]
async fn direct_hard_link_round_trip() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let target = dir.path().join("target.txt");
    let link = dir.path().join("link.txt");
    tokio::fs::write(&target, "hello").await.unwrap();

    direct
        .hard_link(typed(&target), typed(&link))
        .await
        .unwrap();

    assert_eq!(tokio::fs::read_to_string(&link).await.unwrap(), "hello");
}

#[cfg(windows)]
#[tokio::test]
async fn direct_metadata_windows_attributes() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("readonly.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    let mut permissions = tokio::fs::metadata(&path).await.unwrap().permissions();
    permissions.set_readonly(true);
    tokio::fs::set_permissions(&path, permissions)
        .await
        .unwrap();

    let metadata = direct.metadata(typed(&path)).await.unwrap();

    assert!(metadata.windows().is_some());
    let attrs = metadata.win_attrs().unwrap();
    assert_ne!(attrs, 0);
    assert_ne!(attrs & 0x0000_0001, 0);
    assert_ne!(attrs & 0x1, 0);
}

#[tokio::test]
async fn direct_fs_metadata_basic() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("fsmeta.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    let metadata = direct
        .fs_metadata(typed(&path), Resolve::Target)
        .await
        .unwrap();
    assert!(metadata.capacity() > 0);
    assert!(metadata.free() > 0);
    assert!(metadata.available() > 0);
    assert!(metadata.block_size().is_some_and(|size| size > 0) || cfg!(windows));
}

#[tokio::test]
async fn direct_file_fs_metadata_basic() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("fsmeta-file.txt");
    tokio::fs::write(&path, "hello").await.unwrap();
    let file = direct
        .open_options()
        .read(true)
        .open(typed(&path))
        .await
        .unwrap();

    let metadata = file.fs_metadata().await.unwrap();
    assert!(metadata.capacity() > 0);
    assert!(metadata.free() > 0);
    assert!(metadata.available() > 0);
}

#[cfg(windows)]
#[tokio::test]
async fn direct_security_descriptor_path_and_file() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("security.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    let mask = SecInfo::OWNER | SecInfo::GROUP | SecInfo::DACL;
    let descriptor = direct
        .sec_desc(typed(&path), mask, Resolve::Target)
        .await
        .unwrap();
    assert_eq!(descriptor.mask(), mask);
    assert!(descriptor.owner_loaded());
    assert!(descriptor.owner().is_some());
    assert!(descriptor.group_loaded());
    assert!(descriptor.dacl_loaded());

    let dacl = direct
        .sec_desc(typed(&path), SecInfo::DACL, Resolve::Target)
        .await
        .unwrap();
    // Writing the file's own DACL back must succeed: the handle is opened with
    // exactly the rights that write needs, and the ACEs are the ones Windows
    // just handed us. Tolerating PermissionDenied here is what let a missing
    // READ_CONTROL on the handle go unnoticed — the assertion below was never
    // reached, because every DACL write took the error branch.
    direct
        .update_sec_desc(typed(&path), &dacl, Resolve::Target)
        .await
        .unwrap();
    let round_trip = direct
        .sec_desc(typed(&path), SecInfo::DACL, Resolve::Target)
        .await
        .unwrap();
    // Wine marks a new file's ACEs as explicit rather than inherited, then
    // re-applies the parent's inheritable ACEs on write, so the DACL grows.
    if !dolang_winterop::is_wine() {
        assert_eq!(round_trip.dacl(), dacl.dacl());
    }

    let file = direct
        .open_options()
        .read(true)
        .open(typed(&path))
        .await
        .unwrap();
    let file_descriptor = file.sec_desc(SecInfo::OWNER).await.unwrap();
    assert!(file_descriptor.owner().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn direct_security_descriptors_are_unsupported() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("security.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    let error = direct
        .sec_desc(
            typed(&path),
            dolang_winterop::security::SecInfo::empty(),
            Resolve::Target,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

#[cfg(unix)]
#[tokio::test]
async fn direct_update_metadata_rejects_created_timestamp() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("timestamps.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    let err = direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            MetadataPatch::new().with_created(1_000_000_000),
        )
        .await
        .unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
}

#[cfg(windows)]
#[tokio::test]
async fn direct_windows_attrs() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("attrs.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::READONLY, true),
        )
        .await
        .unwrap();

    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_ne!(attrs & 0x1, 0);

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::READONLY, false),
        )
        .await
        .unwrap();

    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_eq!(attrs & 0x1, 0);

    if dolang_winterop::is_wine() {
        return;
    }

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::COMPRESSED, true),
        )
        .await
        .unwrap();

    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_ne!(attrs & 0x800, 0);

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::COMPRESSED, false),
        )
        .await
        .unwrap();

    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_eq!(attrs & 0x800, 0);

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::SPARSE, true),
        )
        .await
        .unwrap();
    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_ne!(attrs & 0x200, 0);

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::SPARSE, false),
        )
        .await
        .unwrap();
    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_eq!(attrs & 0x200, 0);
}

#[cfg(windows)]
#[tokio::test]
async fn direct_windows_streams() {
    if dolang_winterop::is_wine() {
        return;
    }

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("streams.txt");
    let stream_path = dir.path().join("streams.txt:zone");
    tokio::fs::write(&path, "base").await.unwrap();
    tokio::fs::write(&stream_path, "stream").await.unwrap();

    let file = direct
        .open_options()
        .read(true)
        .open(typed(&path))
        .await
        .unwrap();
    let streams = file.streams().await.unwrap();
    assert!(streams.iter().any(|entry| {
        entry.name().is_empty()
            && entry.stream_type() == "DATA"
            && entry.size() == 4
            && entry.alloc_size() >= entry.size()
    }));
    assert!(streams.iter().any(|entry| {
        entry.name() == "zone"
            && entry.stream_type() == "DATA"
            && entry.size() == 6
            && entry.alloc_size() >= entry.size()
    }));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn direct_metadata_of_unreadable_file() {
    use std::os::unix::fs::PermissionsExt;

    // Permissions don't stop the superuser
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("execute-only");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o111)).unwrap();

    let metadata = direct.metadata(typed(&path)).await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let metadata = metadata.unwrap();
    assert_eq!(metadata.file_type, FileType::File);
    assert_eq!(metadata.linux_attrs(), None);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn direct_linux_attrs() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("attrs.txt");
    tokio::fs::write(&path, "hello").await.unwrap();

    let _attrs = match direct.metadata(typed(&path)).await {
        Ok(metadata) => metadata.linux_attrs().unwrap(),
        Err(err)
            if matches!(
                err.system_code(),
                Some(
                    code
                ) if matches!(
                    code,
                    crate::error::SystemCode::LinuxErrno(
                        libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL
                    )
                )
            ) =>
        {
            return;
        }
        Err(err) => panic!("attrs failed: {err}"),
    };

    if let Err(err) = direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::NO_DUMP, true),
        )
        .await
    {
        if matches!(
            err.system_code(),
            Some(crate::error::SystemCode::LinuxErrno(
                libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL | libc::EPERM
            ))
        ) || err.kind() == io::ErrorKind::PermissionDenied
        {
            return;
        }
        panic!("update_metadata failed: {err}");
    }

    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .linux_attrs()
        .unwrap();
    assert_ne!(attrs & 0x40, 0);

    direct
        .update_metadata(
            &[typed(&path).to_path_buf()],
            attr_patch(AttrFlags::NO_DUMP, false),
        )
        .await
        .unwrap();
    let attrs = direct
        .metadata(typed(&path))
        .await
        .unwrap()
        .linux_attrs()
        .unwrap();
    assert_eq!(attrs & 0x40, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn direct_metadata_handles_unix_socket_without_inode_attrs() {
    use std::os::unix::net::UnixListener;

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("metadata.sock");
    let _listener = UnixListener::bind(&path).unwrap();

    let metadata = direct.metadata(typed(&path)).await.unwrap();
    assert_eq!(metadata.file_type(), FileType::Socket);
    assert_eq!(metadata.linux_attrs(), None);
}

#[tokio::test]
async fn direct_copy_move_and_glob() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let nested = src.join("nested");
    let copied = dir.path().join("copied");
    let moved = dir.path().join("moved");

    tokio::fs::create_dir_all(&nested).await.unwrap();
    tokio::fs::write(nested.join("file.txt"), "hello")
        .await
        .unwrap();

    direct
        .copy(typed(&src), typed(&copied), true, None, false, false)
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read_to_string(copied.join("nested").join("file.txt"))
            .await
            .unwrap(),
        "hello"
    );

    direct
        .move_(typed(&copied), typed(&moved), true, Stop::Cross, false)
        .await
        .unwrap();
    assert!(!copied.exists());

    let matches = direct
        .glob("**/*.txt", typed(dir.path()), GlobOptions::default())
        .await
        .unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(
        matches
            .iter()
            .filter(|path| path.file_name().is_some_and(|name| name == "file.txt"))
            .count(),
        2
    );
}

#[tokio::test]
async fn direct_remove_dir_ignore_prunes_empty_branches() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let root = dir.path().join("root");
    tokio::fs::create_dir_all(root.join("keep").join("child"))
        .await
        .unwrap();
    tokio::fs::create_dir_all(root.join("prune").join("leaf"))
        .await
        .unwrap();
    tokio::fs::write(root.join("keep").join("file.txt"), "hello")
        .await
        .unwrap();

    direct.remove_dir(typed(&root), true, true).await.unwrap();

    assert!(root.exists());
    assert!(root.join("keep").exists());
    assert!(!root.join("prune").exists());
}

#[tokio::test]
async fn direct_basic_spawn() {
    let direct = Vfs::direct().unwrap();
    let (program, args) = successful_command();
    let mut command = direct.command(typed_str(program));
    command.arg(args[0]).arg(args[1]);
    let mut child = command.spawn().await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn direct_spawn_failure() {
    let direct = Vfs::direct().unwrap();
    let result = direct
        .command(typed_str("nonexistent_command_12345"))
        .spawn()
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn direct_exit_code() {
    let direct = Vfs::direct().unwrap();
    let (program, args) = failing_exit_command();
    let mut command = direct.command(typed_str(program));
    command.arg(args[0]).arg(args[1]);
    let mut child = command.spawn().await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(!status.success());
    assert_eq!(status.code(), Some(42));
}

#[tokio::test]
async fn direct_env_vars() {
    let direct = Vfs::direct().unwrap();
    let (program, args) = env_forwarding_command();
    let mut command = direct.command(typed_str(program));
    command.arg(args[0]).arg(args[1]).env("TEST_VAR", "value");
    let mut child = command.spawn().await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn direct_well_known_home_dir_prefers_absolute_home_override() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([(String::from("HOME"), Some(String::from("/tmp/test-home")))]);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::HomeDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), "/tmp/test-home");
}

#[cfg(unix)]
#[tokio::test]
async fn direct_well_known_temp_dir_prefers_tmpdir_override() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([(String::from("TMPDIR"), Some(String::from("/tmp/test-temp")))]);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::TempDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), "/tmp/test-temp");
}

#[cfg(unix)]
#[tokio::test]
async fn direct_well_known_temp_dir_falls_back_to_tmp() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([(String::from("TMPDIR"), None)]);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::TempDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), "/tmp");
}

#[cfg(windows)]
fn windows_temp_env(user_profile: Option<&str>) -> HashMap<String, Option<String>> {
    HashMap::from([
        (String::from("TMP"), None),
        (String::from("TEMP"), None),
        (String::from("USERPROFILE"), user_profile.map(String::from)),
    ])
}

#[cfg(windows)]
#[tokio::test]
async fn direct_well_known_temp_dir_falls_back_to_userprofile_override() {
    if crate::direct::Direct::is_local_system().unwrap() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let env = windows_temp_env(Some(r"C:\test-profile"));

    let path = direct
        .well_known_path(crate::path::WellKnownPath::TempDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), r"C:\test-profile");
}

#[cfg(windows)]
#[tokio::test]
async fn direct_well_known_temp_dir_falls_back_to_windows_dir() {
    if crate::direct::Direct::is_local_system().unwrap() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let env = windows_temp_env(None);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::TempDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    let windows =
        crate::direct::Direct::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Windows)
            .unwrap();
    assert_eq!(Path::new(path.as_str()), windows);
}

#[cfg(windows)]
#[tokio::test]
async fn direct_well_known_temp_dir_rejects_relative_userprofile_override() {
    if crate::direct::Direct::is_local_system().unwrap() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let env = windows_temp_env(Some("relative-profile"));

    let err = direct
        .well_known_path(crate::path::WellKnownPath::TempDir, None, &env)
        .await
        .unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[cfg(unix)]
#[tokio::test]
async fn direct_well_known_home_dir_rejects_relative_home_override() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([(String::from("HOME"), Some(String::from("relative-home")))]);

    let err = direct
        .well_known_path(crate::path::WellKnownPath::HomeDir, None, &env)
        .await
        .unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn direct_well_known_cache_dir_prefers_xdg_override() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([
        (
            String::from("XDG_CACHE_HOME"),
            Some(String::from("/tmp/test-cache")),
        ),
        (String::from("HOME"), Some(String::from("/tmp/test-home"))),
    ]);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::CacheDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), "/tmp/test-cache");
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn direct_well_known_cache_dir_falls_back_to_home() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([
        (String::from("HOME"), Some(String::from("/tmp/test-home"))),
        (String::from("XDG_CACHE_HOME"), None),
    ]);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::CacheDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), "/tmp/test-home/.cache");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn direct_well_known_cache_dir_uses_macos_convention() {
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([
        (String::from("HOME"), Some(String::from("/tmp/test-home"))),
        (
            String::from("XDG_CACHE_HOME"),
            Some(String::from("/tmp/test-cache")),
        ),
    ]);

    let path = direct
        .well_known_path(crate::path::WellKnownPath::CacheDir, None, &env)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(path.as_str(), "/tmp/test-home/Library/Caches");
}

/// Opens `path`, creating it with `content`, for reading and writing.
async fn open_rw(vfs: &Vfs, path: &Path, content: &[u8]) -> File {
    std::fs::write(path, content).unwrap();
    vfs.open_options()
        .read(true)
        .write(true)
        .open(typed(path))
        .await
        .unwrap()
}

#[tokio::test]
async fn copy_data_moves_a_range_between_two_files() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("src.bin");
    let dst_path = dir.path().join("dst.bin");
    let src = open_rw(&direct, &src_path, b"0123456789").await;
    let dst = open_rw(&direct, &dst_path, b"XXXXXXXXXX").await;

    assert_eq!(
        src.copy_data(&dst, 2, CopyDest::At(3), Some(3), CopyMode::Auto)
            .await
            .unwrap()
            .count,
        3
    );
    // A length past the end of the source is short, not an error.
    assert_eq!(
        src.copy_data(&dst, 8, CopyDest::At(0), Some(100), CopyMode::Auto)
            .await
            .unwrap()
            .count,
        2
    );
    // An empty request transfers nothing.
    assert_eq!(
        src.copy_data(&dst, 0, CopyDest::At(0), Some(0), CopyMode::Auto)
            .await
            .unwrap()
            .count,
        0
    );
    dst.close().await.unwrap();

    // `CopyDest::Append` goes through the handle's append behavior, so it
    // belongs to a handle opened for appending. No length at all means "to
    // end of source".
    let appending = direct
        .open_options()
        .append(true)
        .open(typed(&dst_path))
        .await
        .unwrap();
    let appended = src
        .copy_data(&appending, 9, CopyDest::Append, None, CopyMode::Auto)
        .await
        .unwrap();
    assert_eq!(appended.count, 1);
    assert_eq!(appended.destination_end, Some(11));

    src.close().await.unwrap();
    appending.close().await.unwrap();
    assert_eq!(std::fs::read(&dst_path).unwrap(), b"89X234XXXX9");
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
#[tokio::test]
async fn positional_copy_replaces_prefilled_bytes_with_sparse_holes() {
    use std::os::unix::fs::{FileExt as _, MetadataExt as _};

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("sparse-src.bin");
    let raw_src = std::fs::File::create(&src_path).unwrap();
    raw_src.write_all_at(&vec![b'A'; 4096], 4096).unwrap();
    raw_src.write_all_at(&vec![b'B'; 4096], 12 * 1024).unwrap();
    raw_src.set_len(20 * 1024).unwrap();

    let src = direct
        .open_options()
        .read(true)
        .open(typed(&src_path))
        .await
        .unwrap();

    for (name, mode) in [("auto", CopyMode::Auto), ("never", CopyMode::Never)] {
        let dst_path = dir.path().join(format!("sparse-dst-{name}.bin"));
        // Shorter than the copied logical end so the trailing source hole must
        // extend the destination after replacing its existing prefix.
        std::fs::write(&dst_path, vec![0xaa; 22 * 1024]).unwrap();
        let dst = direct
            .open_options()
            .read(true)
            .write(true)
            .open(typed(&dst_path))
            .await
            .unwrap();
        let result = src
            .copy_data(&dst, 0, CopyDest::At(4096), Some(20 * 1024), mode)
            .await
            .unwrap();
        assert_eq!(result.count, 20 * 1024);
        dst.close().await.unwrap();

        let copied = std::fs::read(&dst_path).unwrap();
        assert_eq!(&copied[..4096], &vec![0xaa; 4096]);
        assert_eq!(&copied[4096..8192], &vec![0; 4096]);
        assert_eq!(&copied[8192..12_288], &vec![b'A'; 4096]);
        assert_eq!(&copied[12_288..16_384], &vec![0; 4096]);
        assert_eq!(&copied[16_384..20_480], &vec![b'B'; 4096]);
        assert_eq!(&copied[20_480..24_576], &vec![0; 4096]);
        assert_eq!(copied.len(), 24_576);

        let metadata = std::fs::metadata(&dst_path).unwrap();
        if raw_src.metadata().unwrap().blocks() * 512 < 20 * 1024 {
            // Filesystems that expose source extents should leave at least
            // some of the replaced range unallocated when punching works.
            assert!(metadata.blocks() * 512 < metadata.len());
        }
    }
    src.close().await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn windows_positional_copy_preserves_sparse_holes_without_marking_destination() {
    use std::os::windows::fs::FileExt as _;

    if dolang_winterop::is_wine() {
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("sparse-src.bin");
    let dst_path = dir.path().join("dense-dst.bin");
    std::fs::write(&src_path, []).unwrap();
    direct
        .update_metadata(
            &[typed(&src_path).to_path_buf()],
            attr_patch(AttrFlags::SPARSE, true),
        )
        .await
        .unwrap();
    let raw_src = std::fs::OpenOptions::new()
        .write(true)
        .open(&src_path)
        .unwrap();
    raw_src.seek_write(&vec![b'A'; 4096], 4096).unwrap();
    raw_src.seek_write(&vec![b'B'; 4096], 12 * 1024).unwrap();
    raw_src.set_len(20 * 1024).unwrap();
    std::fs::write(&dst_path, vec![0xaa; 22 * 1024]).unwrap();

    let src = direct
        .open_options()
        .read(true)
        .open(typed(&src_path))
        .await
        .unwrap();
    let dst = direct
        .open_options()
        .read(true)
        .write(true)
        .open(typed(&dst_path))
        .await
        .unwrap();
    let result = src
        .copy_data(
            &dst,
            0,
            CopyDest::At(4096),
            Some(20 * 1024),
            CopyMode::Never,
        )
        .await
        .unwrap();
    assert_eq!(result.count, 20 * 1024);
    src.close().await.unwrap();
    dst.close().await.unwrap();

    let copied = std::fs::read(&dst_path).unwrap();
    assert_eq!(&copied[..4096], &vec![0xaa; 4096]);
    assert_eq!(&copied[4096..8192], &vec![0; 4096]);
    assert_eq!(&copied[8192..12_288], &vec![b'A'; 4096]);
    assert_eq!(&copied[12_288..16_384], &vec![0; 4096]);
    assert_eq!(&copied[16_384..20_480], &vec![b'B'; 4096]);
    assert_eq!(&copied[20_480..24_576], &vec![0; 4096]);
    assert_eq!(copied.len(), 24_576);
    let attrs = direct
        .metadata(typed(&dst_path))
        .await
        .unwrap()
        .win_attrs()
        .unwrap();
    assert_eq!(attrs & 0x200, 0);
}

#[tokio::test]
async fn copy_data_is_bounded_and_callers_can_loop_short_results() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("big-src.bin");
    let dst_path = dir.path().join("big-dst.bin");
    // Deliberately not a multiple of the chunk size, so the final round is a
    // partial one.
    let content: Vec<u8> = (0..2_500_123u32).map(|i| (i % 251) as u8).collect();
    let src = open_rw(&direct, &src_path, &content).await;
    let dst = open_rw(&direct, &dst_path, b"").await;

    let first = src
        .copy_data(&dst, 0, CopyDest::At(0), None, CopyMode::Auto)
        .await
        .unwrap();
    assert_eq!(first.count, 2 * 1024 * 1024);
    let second = src
        .copy_data(
            &dst,
            first.count,
            CopyDest::At(first.count),
            None,
            CopyMode::Auto,
        )
        .await
        .unwrap();
    assert_eq!(first.count + second.count, content.len() as u64);
    assert_eq!(
        src.copy_data(
            &dst,
            content.len() as u64,
            CopyDest::At(content.len() as u64),
            None,
            CopyMode::Auto,
        )
        .await
        .unwrap()
        .count,
        0
    );

    src.close().await.unwrap();
    dst.close().await.unwrap();
    assert_eq!(std::fs::read(&dst_path).unwrap(), content);
}

#[tokio::test]
async fn copy_data_rejects_overlapping_regions_of_one_file() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("overlap.bin");
    let first = open_rw(&direct, &path, b"0123456789").await;
    let second = direct
        .open_options()
        .read(true)
        .write(true)
        .open(typed(&path))
        .await
        .unwrap();

    // Two distinct handles, one file: the identity check is what catches this,
    // not the handles being the same object.
    let error = first
        .copy_data(&second, 0, CopyDest::At(4), Some(8), CopyMode::Auto)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);

    // Disjoint regions of the same file are fine.
    assert_eq!(
        first
            .copy_data(&second, 0, CopyDest::At(6), Some(3), CopyMode::Auto)
            .await
            .unwrap()
            .count,
        3
    );

    first.close().await.unwrap();
    second.close().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"0123450129");
}

#[tokio::test]
async fn copy_data_refuses_to_promise_block_sharing() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("mode-src.bin");
    let dst_path = dir.path().join("mode-dst.bin");
    let src = open_rw(&direct, &src_path, b"0123456789").await;
    let dst = open_rw(&direct, &dst_path, b"").await;

    // Required cloning is conditional on the filesystem. A supported clone
    // copies the full range; an incapable pair reports `Unsupported`.
    match src
        .copy_data(&dst, 0, CopyDest::At(0), Some(10), CopyMode::Require)
        .await
    {
        Ok(result) => assert_eq!(result.count, 10),
        Err(error) => assert_eq!(error.kind(), ErrorKind::Unsupported),
    }
    dst.set_size(0).await.unwrap();
    // Requiring a clone at EOF is an empty success, and append cannot promise
    // block sharing even when the filesystem otherwise supports it.
    assert_eq!(
        src.copy_data(&dst, 10, CopyDest::At(0), None, CopyMode::Require)
            .await
            .unwrap()
            .count,
        0
    );
    let append = direct
        .open_options()
        .append(true)
        .open(typed(&dst_path))
        .await
        .unwrap();
    assert_eq!(
        src.copy_data(&append, 0, CopyDest::Append, Some(4), CopyMode::Require)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::Unsupported
    );
    for mode in [CopyMode::Auto, CopyMode::Never] {
        assert_eq!(
            src.copy_data(&dst, 0, CopyDest::At(0), Some(4), mode)
                .await
                .unwrap()
                .count,
            4
        );
    }

    src.close().await.unwrap();
    dst.close().await.unwrap();
    append.close().await.unwrap();
    assert_eq!(std::fs::read(&dst_path).unwrap(), b"0123");
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn direct_well_known_data_and_state_dirs() {
    use crate::path::WellKnownPath::{DataDir, DataLocalDir, StateDir};
    let direct = Vfs::direct().unwrap();
    for (key, variable, fallback) in [
        (DataDir, "XDG_DATA_HOME", ".local/share"),
        (DataLocalDir, "XDG_DATA_HOME", ".local/share"),
        (StateDir, "XDG_STATE_HOME", ".local/state"),
    ] {
        for (value, expected) in [
            (None, format!("/tmp/test-home/{fallback}")),
            (Some("/tmp/override"), "/tmp/override".into()),
        ] {
            let env = HashMap::from([
                ("HOME".into(), Some("/tmp/test-home".into())),
                (variable.into(), value.map(str::to_owned)),
            ]);
            for app in [None, Some("My App")] {
                let path = direct
                    .well_known_path(key, app, &env)
                    .await
                    .unwrap()
                    .unwrap();
                let expected = match app {
                    Some(app) => format!("{expected}/{app}"),
                    None => expected.clone(),
                };
                assert_eq!(path.as_str(), expected);
            }
        }
        for value in ["relative", ""] {
            let env = HashMap::from([(variable.into(), Some(value.into()))]);
            let error = direct.well_known_path(key, None, &env).await.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }
    }
}

#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn direct_well_known_data_dirs_and_absent_state() {
    use crate::path::WellKnownPath::{DataDir, DataLocalDir, StateDir};
    let direct = Vfs::direct().unwrap();
    let env = HashMap::from([
        ("HOME".into(), Some("/tmp/test-home".into())),
        ("XDG_DATA_HOME".into(), Some("relative-ignored".into())),
        ("XDG_STATE_HOME".into(), Some("relative-ignored".into())),
    ]);
    for key in [DataDir, DataLocalDir] {
        let base = direct
            .well_known_path(key, None, &env)
            .await
            .unwrap()
            .unwrap();
        let scoped = direct
            .well_known_path(key, Some("My App"), &env)
            .await
            .unwrap()
            .unwrap();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(base.as_str(), "/tmp/test-home/Library/Application Support");
            assert_eq!(
                scoped,
                base.join(crate::path::Path::unix("My App").unwrap())
                    .unwrap()
            );
        }
        #[cfg(windows)]
        {
            assert!(base.is_absolute());
            assert_eq!(
                scoped,
                base.join(crate::path::Path::windows("My App").unwrap())
                    .unwrap()
                    .join(crate::path::Path::windows("data").unwrap())
                    .unwrap()
            );
        }
    }
    for app in [None, Some("My App")] {
        assert_eq!(
            direct.well_known_path(StateDir, app, &env).await.unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn errors_name_the_paths_they_happened_at() {
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing");
    let error = direct.metadata(typed(&missing)).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(error.paths(), [native(&missing)]);

    // A walk names the entry it failed at, not the operation's arguments
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    tokio::fs::create_dir_all(src.join("sub")).await.unwrap();
    tokio::fs::create_dir(&dst).await.unwrap();
    tokio::fs::write(dst.join("sub"), "file").await.unwrap();
    let error = direct
        .copy(typed(&src), typed(&dst), true, None, false, true)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotADirectory);
    assert_eq!(
        error.paths(),
        [native(&src.join("sub")), native(&dst.join("sub"))]
    );
    assert_eq!(
        error.to_string(),
        format!(
            "{} -> {}: {}",
            src.join("sub").display(),
            dst.join("sub").display(),
            error.message()
        )
    );
}
