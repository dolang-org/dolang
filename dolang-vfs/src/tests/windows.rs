#![cfg(windows)]

use std::{
    mem,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::test_temp::tempdir;
use crate::{
    CopyOptions, RemoveOptions, Vfs,
    error::Result as VfsResult,
    glob::WalkOptions,
    metadata::MetadataPatch,
    security::{OwnershipIdentity, SecurityInfo},
    server::Server,
    target::TargetInfo,
};
use futures::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    },
    System::{
        IO::{GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        },
    },
};

fn is_elevated() -> bool {
    let mut token = ptr::null_mut();
    assert_ne!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) },
        0
    );
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut elevation: TOKEN_ELEVATION = unsafe { mem::zeroed() };
    let mut returned = 0;
    assert_ne!(
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenElevation,
                (&raw mut elevation).cast(),
                u32::try_from(mem::size_of::<TOKEN_ELEVATION>()).unwrap(),
                &mut returned,
            )
        },
        0
    );
    elevation.TokenIsElevated != 0
}

static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);

async fn stop_pair(client: Vfs, server: JoinHandle<VfsResult<()>>) {
    client.stop().await.unwrap();
    server.await.unwrap().unwrap();
}

#[test]
fn direct_security_info_reports_token_elevation() {
    let security = SecurityInfo::current().unwrap();
    let Some(info) = security.windows() else {
        panic!("Windows query returned Unix security information");
    };
    assert_eq!(info.is_elevated(), is_elevated());
}

fn typed(path: &Path) -> crate::path::Path<'_> {
    crate::path::Path::windows(path.to_str().unwrap()).unwrap()
}

fn typed_str(path: &str) -> crate::path::Path<'_> {
    crate::path::Path::windows(path).unwrap()
}

fn current_process_handle() -> OwnedHandle {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            GetCurrentProcessId(),
        )
    };
    assert!(!handle.is_null());
    unsafe { OwnedHandle::from_raw_handle(handle as _) }
}

fn pipe_pair() -> (OwnedHandle, OwnedHandle) {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt};

    let id = NEXT_PIPE.fetch_add(1, Ordering::Relaxed);
    let name: Vec<u16> = OsStr::new(&format!(r"\\.\pipe\dolang-vfs-{}-{id}", std::process::id()))
        .encode_wide()
        .chain(Some(0))
        .collect();
    let server_raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            65536,
            65536,
            0,
            ptr::null(),
        )
    };
    assert_ne!(server_raw, INVALID_HANDLE_VALUE, "CreateNamedPipeW failed");
    let server = unsafe { OwnedHandle::from_raw_handle(server_raw as _) };

    let event_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    assert!(!event_raw.is_null(), "CreateEventW failed");
    let event = unsafe { OwnedHandle::from_raw_handle(event_raw as _) };

    let mut overlapped = OVERLAPPED {
        hEvent: event.as_raw_handle() as HANDLE,
        ..Default::default()
    };
    let connect_ok = unsafe { ConnectNamedPipe(server.as_raw_handle() as HANDLE, &mut overlapped) };
    let connect_pending = if connect_ok == 0 {
        match unsafe { GetLastError() } {
            ERROR_PIPE_CONNECTED => false,
            ERROR_IO_PENDING => true,
            err => panic!("ConnectNamedPipe failed with error {err}"),
        }
    } else {
        false
    };

    let client_raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    assert_ne!(client_raw, INVALID_HANDLE_VALUE, "CreateFileW failed");
    let client = unsafe { OwnedHandle::from_raw_handle(client_raw as _) };

    if connect_pending {
        let mut transferred = 0;
        let ok = unsafe {
            GetOverlappedResult(
                server.as_raw_handle() as HANDLE,
                &overlapped,
                &mut transferred,
                1,
            )
        };
        assert_ne!(ok, 0, "GetOverlappedResult failed");
    }

    (server, client)
}

async fn connected_pair() -> (Vfs, JoinHandle<VfsResult<()>>) {
    let (client_pipe, server_pipe) = pipe_pair();

    // `Server::from_named_pipe_client` itself runs the RPC handshake, so it
    // must be driven concurrently with the client's own construction below
    // rather than completed first — otherwise each side blocks waiting for
    // the other.
    let server_task = tokio::spawn(async move {
        unsafe { Server::from_named_pipe_client(server_pipe) }
            .await
            .unwrap()
            .serve()
            .await
    });
    let client = unsafe { Vfs::from_named_pipe_server(client_pipe, current_process_handle()) }
        .await
        .unwrap();
    (client, server_task)
}

#[tokio::test]
async fn query_reports_server_target_including_wine() {
    let (client, server_task) = connected_pair().await;

    assert_eq!(client.target(), &TargetInfo::current());
    assert_eq!(client.target().is_wine(), Some(dolang_winterop::is_wine()));
    assert_eq!(client.security(), &SecurityInfo::current().unwrap());

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn windows_account_lookup_round_trips_over_rpc() {
    let security = SecurityInfo::current().unwrap();
    let Some(info) = security.windows() else {
        unreachable!()
    };
    let (client, server_task) = connected_pair().await;
    let name = client.sid_name(info.user_sid()).await.unwrap();
    let qualified = if name.domain().is_empty() {
        name.name().to_owned()
    } else {
        format!("{}\\{}", name.domain(), name.name())
    };
    assert_eq!(
        client.account_name(&qualified).await.unwrap().sid(),
        info.user_sid()
    );
    assert_eq!(
        client
            .account_name("dolang-account-that-does-not-exist")
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn windows_metadata_and_ownership_round_trip_over_rpc() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ownership.txt");
    let second_path = dir.path().join("ownership-2.txt");
    std::fs::write(&path, b"metadata").unwrap();
    std::fs::write(&second_path, b"metadata").unwrap();
    let (client, server_task) = connected_pair().await;

    let metadata = client.metadata(typed(&path)).await.unwrap();
    let windows = metadata.windows().unwrap();
    let user = windows.user().cloned().expect("owner SID was not fetched");
    let group = windows.group().cloned().expect("group SID was not fetched");

    let mut options = client.open_options();
    options.read(true);
    let file = options.open(typed(&path)).await.unwrap();
    let file_metadata = file.metadata().await.unwrap();
    let file_windows = file_metadata.windows().unwrap();
    assert_eq!(file_windows.user(), Some(&user));
    assert_eq!(file_windows.group(), Some(&group));

    if is_elevated() {
        client
            .update_metadata(
                &[typed(&path), typed(&second_path)],
                MetadataPatch::new().with_user(OwnershipIdentity::Sid(user.clone())),
            )
            .await
            .unwrap();

        let name = client.sid_name(&group).await.unwrap();
        let qualified = if name.domain().is_empty() {
            name.name().to_owned()
        } else {
            format!("{}\\{}", name.domain(), name.name())
        };
        client
            .update_metadata(
                &[typed(&path), typed(&second_path)],
                MetadataPatch::new().with_group(OwnershipIdentity::Name(qualified)),
            )
            .await
            .unwrap();
    }

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn client_or_direct_routes_path_and_open_operations() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("remote.txt");
    let subdir = dir.path().join("entries");
    std::fs::create_dir(&subdir).unwrap();
    std::fs::write(subdir.join("one.txt"), "one").unwrap();

    let (client, server_task) = connected_pair().await;
    let vfs = client.clone();
    assert!(!vfs.is_direct());

    let mut options = vfs.open_options();
    options.write(true).create_new(true);
    let mut file = options.open(typed(&path)).await.unwrap();
    file.write_all(b"transferred handle").await.unwrap();
    file.flush().await.unwrap();
    drop(file);
    assert_eq!(std::fs::read(&path).unwrap(), b"transferred handle");

    let metadata = vfs.metadata(typed(&path)).await.unwrap();
    assert_eq!(metadata.len(), 18);

    let mut entries = vfs.read_dir(typed(&subdir)).await.unwrap();
    let entry = entries.next_entry().await.unwrap().unwrap();
    assert_eq!(entry.file_name(), "one.txt");
    assert!(entries.next_entry().await.unwrap().is_none());

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn spawn_transfers_standard_stream_handles() {
    let (client, server_task) = connected_pair().await;
    let (mut stdin_send, stdin_recv) = client.pipe(None).await.unwrap();
    let (stdout_send, mut stdout_recv) = client.pipe(None).await.unwrap();
    let (stderr_send, mut stderr_recv) = client.pipe(None).await.unwrap();

    let mut command = client.command(typed_str("cmd.exe"));
    command
        .arg("/d")
        .arg("/v:on")
        .arg("/s")
        .arg("/c")
        .arg("set /p line=& echo out:!line!& echo err:!line! 1>&2");
    command.stdin(stdin_recv);
    command.stdout(stdout_send);
    command.stderr(stderr_send);
    let mut child = command.spawn().await.unwrap();

    stdin_send.write_all(b"hello\r\n").await.unwrap();
    drop(stdin_send);
    let status = child.wait().await.unwrap();
    assert!(status.success());

    let mut stdout = String::new();
    let mut stderr = String::new();
    stdout_recv.read_to_string(&mut stdout).await.unwrap();
    stderr_recv.read_to_string(&mut stderr).await.unwrap();
    assert!(stdout.contains("out:hello"), "stdout was {stdout:?}");
    assert!(stderr.contains("err:hello"), "stderr was {stderr:?}");

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn file_stdio_is_reopened_without_overlapped() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("stdio.txt");
    let (client, server_task) = connected_pair().await;

    let mut options = client.open_options();
    options.write(true).create(true).truncate(true);
    let output = options.open(typed(&path)).await.unwrap();
    let mut command = client.command(typed_str("cmd.exe"));
    command
        .arg("/d")
        .arg("/s")
        .arg("/c")
        .arg("echo first")
        .stdout(output);
    let mut child = command.spawn().await.unwrap();
    assert!(child.wait().await.unwrap().success());

    let mut options = client.open_options();
    options.append(true);
    let output = options.open(typed(&path)).await.unwrap();
    let mut command = client.command(typed_str("cmd.exe"));
    command
        .arg("/d")
        .arg("/s")
        .arg("/c")
        .arg("echo second")
        .stdout(output);
    let mut child = command.spawn().await.unwrap();
    assert!(child.wait().await.unwrap().success());

    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(contents.contains("first"), "contents were {contents:?}");
    assert!(contents.contains("second"), "contents were {contents:?}");

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn spawn_failure_returns_remote_os_error() {
    let (client, server_task) = connected_pair().await;
    let result = client
        .command(typed_str("dolang-command-that-does-not-exist.exe"))
        .spawn()
        .await;
    assert!(result.is_err());

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn streams_run_in_the_server_namespace() {
    if dolang_winterop::is_wine() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("streams.txt");
    let stream_path = dir.path().join("streams.txt:zone");
    std::fs::write(&path, "data").unwrap();
    std::fs::write(&stream_path, "stream").unwrap();

    let (client, server_task) = connected_pair().await;
    let streams = client
        .streams(typed(&path), crate::metadata::Resolve::Target)
        .await
        .unwrap();
    assert!(streams.iter().any(|entry| entry.name() == "zone"));

    stop_pair(client, server_task).await;
}

#[tokio::test]
async fn disconnect_ends_the_connected_session_cleanly() {
    let (client, server_task) = connected_pair().await;
    drop(client);
    server_task.await.unwrap().unwrap();
}

/// Creates a junction at `link` to the directory `target`.
async fn junction(link: &Path, target: &Path) -> VfsResult<()> {
    let target = std::path::absolute(target).unwrap();
    Vfs::direct()
        .unwrap()
        .create_junction(typed(link), typed(&target))
        .await
}

/// Creates a junction, or returns `false` to skip the test under Wine, which
/// may not emulate junctions.
async fn try_junction(link: &Path, target: &Path) -> bool {
    match junction(link, target).await {
        Ok(()) => true,
        Err(err) if dolang_winterop::is_wine() => {
            eprintln!("skipping: Wine can't create a junction: {err}");
            false
        }
        Err(err) => panic!("creating junction {}: {err}", link.display()),
    }
}

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

#[tokio::test]
async fn junction_resolves_as_a_mount() {
    use crate::metadata::{FileType, Resolve};
    let dir = tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::fs::create_dir(&target).unwrap();
    if !try_junction(&link, &target).await {
        return;
    }
    let direct = Vfs::direct().unwrap();

    for (resolve, is_mount) in [
        (Resolve::Target, false),
        (Resolve::Link, false),
        (Resolve::Mount, true),
        (Resolve::Cross, true),
    ] {
        let metadata = direct
            .metadata_resolved(typed(&link), resolve)
            .await
            .unwrap();
        let file_type = if is_mount {
            FileType::Junction
        } else {
            FileType::Dir
        };
        assert_eq!(metadata.file_type(), file_type, "{resolve:?}");
        assert_eq!(metadata.is_mount(), is_mount, "{resolve:?}");
        let tag = metadata.windows().unwrap().reparse_tag();
        let expected = is_mount.then_some(IO_REPARSE_TAG_MOUNT_POINT);
        assert_eq!(tag, expected, "{resolve:?}");
    }

    let mut entries = direct.read_dir(typed(dir.path())).await.unwrap();
    let mut found = false;
    while let Some(entry) = entries.next_entry().await.unwrap() {
        if entry.file_name() == "link" {
            assert_eq!(entry.file_type(), FileType::Dir);
            assert_eq!(entry.reparse_tag(), Some(IO_REPARSE_TAG_MOUNT_POINT));
            found = true;
        }
    }
    assert!(found);
}

#[tokio::test]
async fn recursion_stops_at_junctions_by_operation() {
    use crate::metadata::{FileType, Resolve, Stop};
    let dir = tempdir().unwrap();
    let outside = dir.path().join("outside");
    let tree = dir.path().join("tree");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "keep").unwrap();
    std::fs::create_dir(&tree).unwrap();
    if !try_junction(&tree.join("link"), &outside).await {
        return;
    }
    let direct = Vfs::direct().unwrap();

    // `copy` descends into the junction and copies what it leads to
    let copy = dir.path().join("copy");
    direct
        .copy(
            typed(&tree),
            typed(&copy),
            CopyOptions::new().with_all(true),
        )
        .await
        .unwrap();
    let metadata = direct
        .metadata_resolved(typed(&copy.join("link")), Resolve::Cross)
        .await
        .unwrap();
    assert_eq!(metadata.file_type(), FileType::Dir);
    assert!(!metadata.is_mount());
    assert!(copy.join("link/keep.txt").exists());

    // Stopping at mounts copies the junction as a junction
    let copy_mount = dir.path().join("copy_mount");
    direct
        .copy(
            typed(&tree),
            typed(&copy_mount),
            CopyOptions::new()
                .with_all(true)
                .with_stop(Some(Stop::Mount)),
        )
        .await
        .unwrap();
    let metadata = direct
        .metadata_resolved(typed(&copy_mount.join("link")), Resolve::Mount)
        .await
        .unwrap();
    assert!(metadata.is_mount());

    // `remove` removes the junction without touching what it leads to
    direct
        .remove(
            typed(&tree),
            RemoveOptions::new().with_all(true).with_stop(Stop::Cross),
        )
        .await
        .unwrap();
    direct
        .remove(
            typed(&copy_mount),
            RemoveOptions::new().with_all(true).with_stop(Stop::Cross),
        )
        .await
        .unwrap();
    assert!(!tree.exists());
    assert!(outside.join("keep.txt").exists());

    // Without `all`, a junction is removed like a link
    std::fs::create_dir(&tree).unwrap();
    junction(&tree.join("link"), &outside).await.unwrap();
    direct
        .remove(typed(&tree.join("link")), RemoveOptions::new())
        .await
        .unwrap();
    assert!(outside.join("keep.txt").exists());
}

#[tokio::test]
async fn copy_through_junction_cycle_fails() {
    let dir = tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    if !try_junction(&tree.join("loop"), &tree).await {
        return;
    }
    let direct = Vfs::direct().unwrap();

    let err = direct
        .copy(
            typed(&tree),
            typed(&dir.path().join("copy")),
            CopyOptions::new().with_all(true),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("directory cycle"), "{err}");
    // `remove` stops at the junction, so the cycle is harmless to it
    direct
        .remove(
            typed(&tree),
            RemoveOptions::new()
                .with_all(true)
                .with_stop(crate::metadata::Stop::Cross),
        )
        .await
        .unwrap();
    assert!(!tree.exists());
}

async fn glob_strings(
    direct: &Vfs,
    pattern: &str,
    root: &Path,
    stop: Option<crate::metadata::Stop>,
    follow: bool,
) -> crate::error::Result<Vec<String>> {
    let paths = direct
        .glob(
            pattern,
            typed(root),
            WalkOptions::new().with_stop(stop).with_follow(follow),
        )
        .await?;
    Ok(paths
        .iter()
        .map(|path| path.to_string().replace('\\', "/"))
        .collect())
}

#[tokio::test]
async fn glob_descends_junctions_unless_stopped() {
    use crate::metadata::Stop;
    let dir = tempdir().unwrap();
    let outside = dir.path().join("outside");
    let tree = dir.path().join("tree");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "keep").unwrap();
    std::fs::create_dir(&tree).unwrap();
    if !try_junction(&tree.join("link"), &outside).await {
        return;
    }
    let direct = Vfs::direct().unwrap();

    assert_eq!(
        glob_strings(&direct, "**", &tree, None, false)
            .await
            .unwrap(),
        ["", "link", "link/keep.txt"]
    );
    // A junction the search stops at still matches
    assert_eq!(
        glob_strings(&direct, "**", &tree, Some(Stop::Mount), false)
            .await
            .unwrap(),
        ["", "link"]
    );

    // A directory symlink back up the tree is matched as itself without
    // `follow`, and followed into a cycle with it
    if std::os::windows::fs::symlink_dir(&tree, outside.join("up")).is_ok() {
        assert_eq!(
            glob_strings(&direct, "**", &tree, None, false)
                .await
                .unwrap(),
            ["", "link", "link/keep.txt", "link/up"]
        );
        let err = glob_strings(&direct, "**", &tree, None, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("directory cycle"), "{err}");
    }
}

#[tokio::test]
async fn follow_stops_at_junctions_links_lead_to() {
    use crate::metadata::Stop;
    let dir = tempdir().unwrap();
    let outside = dir.path().join("outside");
    let tree = dir.path().join("tree");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "keep").unwrap();
    std::fs::create_dir(&tree).unwrap();
    let junction_path = dir.path().join("junction");
    if !try_junction(&junction_path, &outside).await
        || std::os::windows::fs::symlink_dir(&junction_path, tree.join("link")).is_err()
    {
        return;
    }
    let direct = Vfs::direct().unwrap();

    assert_eq!(
        glob_strings(&direct, "**", &tree, None, false)
            .await
            .unwrap(),
        ["", "link"]
    );
    assert_eq!(
        glob_strings(&direct, "**", &tree, None, true)
            .await
            .unwrap(),
        ["", "link", "link/keep.txt"]
    );
    // Following the link reaches the junction, which `stop` stops at
    assert_eq!(
        glob_strings(&direct, "**", &tree, Some(Stop::Mount), true)
            .await
            .unwrap(),
        ["", "link"]
    );

    // `copy` copies the junction the link leads to as a junction
    let copy = dir.path().join("copy");
    direct
        .copy(
            typed(&tree),
            typed(&copy),
            CopyOptions::new()
                .with_all(true)
                .with_stop(Some(Stop::Mount))
                .with_follow(true),
        )
        .await
        .unwrap();
    let metadata = direct
        .metadata_resolved(typed(&copy.join("link")), crate::metadata::Resolve::Mount)
        .await
        .unwrap();
    assert!(metadata.is_mount());
    assert!(copy.join("link/keep.txt").exists());
}

#[tokio::test]
async fn glob_skips_hidden_attribute_unless_named() {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

    let dir = tempdir().unwrap();
    let tree = dir.path();
    std::fs::create_dir(tree.join("secret")).unwrap();
    for file in ["secret/in.txt", "veiled.txt", "plain.txt"] {
        std::fs::write(tree.join(file), "").unwrap();
    }
    set_attrs(&tree.join("secret"), FILE_ATTRIBUTE_HIDDEN);
    set_attrs(&tree.join("veiled.txt"), FILE_ATTRIBUTE_HIDDEN);
    let direct = Vfs::direct().unwrap();
    let glob = async |pattern, hidden| {
        let options = WalkOptions::new().with_hidden(hidden);
        let paths = direct.glob(pattern, typed(tree), options).await.unwrap();
        paths
            .iter()
            .map(|path| path.to_string().replace('\\', "/"))
            .collect::<Vec<_>>()
    };

    assert_eq!(glob("*", false).await, ["plain.txt"]);
    assert_eq!(glob("**", false).await, ["", "plain.txt"]);
    // Naming an entry finds it
    assert_eq!(glob("veiled.txt", false).await, ["veiled.txt"]);
    assert_eq!(glob("secret/*", false).await, ["secret/in.txt"]);
    assert_eq!(
        glob("**", true).await,
        ["", "plain.txt", "secret", "secret/in.txt", "veiled.txt"]
    );
}

#[tokio::test]
async fn glob_pattern_names_a_drive() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("file.txt"), "").unwrap();
    let direct = Vfs::direct().unwrap();
    let tree = dir.path().to_str().unwrap().replace('\\', "/");
    // Only a path that starts with a plain drive can be written as a pattern
    if tree.as_bytes().get(1) != Some(&b':') {
        return;
    }

    let elsewhere = std::env::temp_dir();
    assert_eq!(
        glob_strings(&direct, &format!("{tree}/*.txt"), &elsewhere, None, false)
            .await
            .unwrap(),
        [format!("{tree}/file.txt")]
    );
}

#[tokio::test]
async fn glob_through_junction_cycle_fails() {
    let dir = tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    if !try_junction(&tree.join("loop"), &tree).await {
        return;
    }
    let direct = Vfs::direct().unwrap();

    let err = glob_strings(&direct, "**", &tree, None, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("directory cycle"), "{err}");
    assert_eq!(
        glob_strings(
            &direct,
            "**",
            &tree,
            Some(crate::metadata::Stop::Mount),
            false
        )
        .await
        .unwrap(),
        ["", "loop"]
    );
}

/// Sets, reads and clears a junction through `vfs`, by path and by handle.
async fn exercise_junction_ops(vfs: &Vfs) {
    use crate::{
        error::ErrorKind,
        metadata::{FileType, Resolve},
    };
    let dir = tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(&link).unwrap();

    if let Err(err) = vfs.set_junction(typed(&link), Some(typed(&target))).await {
        assert!(dolang_winterop::is_wine(), "setting junction: {err}");
        eprintln!("skipping: Wine can't create a junction: {err}");
        return;
    }
    let read = vfs.read_junction(typed(&link)).await.unwrap();
    assert_eq!(read.as_str(), target.to_str().unwrap());
    let metadata = vfs
        .metadata_resolved(typed(&link), Resolve::Mount)
        .await
        .unwrap();
    assert_eq!(metadata.file_type(), FileType::Junction);

    // A junction is a mount, not a link
    let err = vfs.read_link(typed(&link)).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // Clearing leaves the empty directory, and is a no-op on a plain one
    for _ in 0..2 {
        vfs.set_junction(typed(&link), None).await.unwrap();
        let metadata = vfs
            .metadata_resolved(typed(&link), Resolve::Cross)
            .await
            .unwrap();
        assert_eq!(metadata.file_type(), FileType::Dir);
    }
    let err = vfs.read_junction(typed(&link)).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // The same through a handle on the directory, opened as itself
    let mut options = vfs.open_options();
    options
        .read(true)
        .write(true)
        .backup(true)
        .resolve(Resolve::Mount);
    let file = options.open(typed(&link)).await.unwrap();
    file.set_junction(Some(typed(&target))).await.unwrap();
    drop(file);
    let file = options.open(typed(&link)).await.unwrap();
    let read = file.read_junction().await.unwrap();
    assert_eq!(read.as_str(), target.to_str().unwrap());
    file.set_junction(None).await.unwrap();
    drop(file);
    let metadata = vfs
        .metadata_resolved(typed(&link), Resolve::Cross)
        .await
        .unwrap();
    assert_eq!(metadata.file_type(), FileType::Dir);

    // `create_junction` makes the directory, but won't reuse one
    let created = dir.path().join("created");
    vfs.create_junction(typed(&created), typed(&target))
        .await
        .unwrap();
    let read = vfs.read_junction(typed(&created)).await.unwrap();
    assert_eq!(read.as_str(), target.to_str().unwrap());
    let err = vfs
        .create_junction(typed(&link), typed(&target))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    let metadata = vfs
        .metadata_resolved(typed(&link), Resolve::Cross)
        .await
        .unwrap();
    assert_eq!(metadata.file_type(), FileType::Dir);
}

#[tokio::test]
async fn junction_set_read_and_clear() {
    exercise_junction_ops(&Vfs::direct().unwrap()).await;
}

#[tokio::test]
async fn junction_set_read_and_clear_over_rpc() {
    let (client, server) = connected_pair().await;
    exercise_junction_ops(&client).await;
    stop_pair(client, server).await;
}

#[tokio::test]
async fn junction_needs_an_empty_directory_and_absolute_target() {
    use crate::error::ErrorKind;
    let dir = tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(&link).unwrap();
    let direct = Vfs::direct().unwrap();

    let err = direct
        .set_junction(typed(&link), Some(typed_str(r"relative\target")))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    let err = direct
        .create_junction(typed(&dir.path().join("other")), typed_str("relative"))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(!dir.path().join("other").exists());

    std::fs::write(link.join("file"), "x").unwrap();
    assert!(
        direct
            .set_junction(typed(&link), Some(typed(&target)))
            .await
            .is_err()
    );
    assert!(link.join("file").exists());
}

#[tokio::test]
async fn read_link_reads_symlinks_but_not_junctions() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::write(&target, "x").unwrap();
    let absolute = dir.path().join("absolute");
    let relative = dir.path().join("relative");
    if std::os::windows::fs::symlink_file(&target, &absolute).is_err()
        || std::os::windows::fs::symlink_file("target", &relative).is_err()
    {
        eprintln!("skipping: can't create symbolic links");
        return;
    }
    let direct = Vfs::direct().unwrap();
    let read = direct.read_link(typed(&absolute)).await.unwrap();
    assert_eq!(read.as_str(), target.to_str().unwrap());
    let read = direct.read_link(typed(&relative)).await.unwrap();
    assert_eq!(read.as_str(), "target");
    let err = direct.read_link(typed(&target)).await.unwrap_err();
    assert_eq!(err.kind(), crate::error::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn read_link_reads_wsl_symlinks_as_unix_paths() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::{
        Wdk::Storage::FileSystem::IO_REPARSE_TAG_LX_SYMLINK,
        Win32::{
            Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
            System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT},
        },
    };

    let dir = tempdir().unwrap();
    let link = dir.path().join("link");
    std::fs::write(&link, "").unwrap();
    // REPARSE_DATA_BUFFER for a WSL symlink: tag, data length, reserved,
    // then a version and the UTF-8 target
    let target = b"/usr/bin/../lib";
    let mut buf = Vec::new();
    buf.extend(IO_REPARSE_TAG_LX_SYMLINK.cast_unsigned().to_le_bytes());
    buf.extend(u16::try_from(4 + target.len()).unwrap().to_le_bytes());
    buf.extend(0u16.to_le_bytes());
    buf.extend(2u32.to_le_bytes());
    buf.extend(target);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&link)
        .unwrap();
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            buf.as_ptr().cast(),
            u32::try_from(buf.len()).unwrap(),
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
        )
    };
    drop(file);
    if ok == 0 {
        eprintln!(
            "skipping: can't create a WSL symlink: {}",
            std::io::Error::last_os_error()
        );
        return;
    }

    let read = Vfs::direct()
        .unwrap()
        .read_link(typed(&link))
        .await
        .unwrap();
    assert_eq!(read.kind(), crate::path::Kind::Unix);
    assert_eq!(read.as_str(), "/usr/bin/../lib");
}

/// Gives `path` itself distinct creation, access and write times `seconds`
/// apart from other entries'.
fn set_all_times(path: &Path, seconds: u64) {
    use std::{
        fs::{FileTimes, OpenOptions},
        os::windows::fs::{FileTimesExt, OpenOptionsExt},
        time::{Duration, SystemTime},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
    };

    let at = |base: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(base + seconds);
    let times = FileTimes::new()
        .set_created(at(1_000_000_000))
        .set_accessed(at(1_100_000_000))
        .set_modified(at(1_200_000_000));
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .unwrap()
        .set_times(times)
        .unwrap();
}

fn set_attrs(path: &Path, attrs: u32) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attrs) }, 0);
}

/// What a copy should keep of `path`: its settable attributes and its times.
fn kept_attrs_and_times(
    path: &Path,
) -> (
    u32,
    std::time::SystemTime,
    std::time::SystemTime,
    std::time::SystemTime,
) {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY};

    let metadata = std::fs::symlink_metadata(path).unwrap();
    (
        metadata.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY),
        metadata.created().unwrap(),
        metadata.accessed().unwrap(),
        metadata.modified().unwrap(),
    )
}

#[tokio::test]
async fn copy_keeps_attributes_times_streams_and_links() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY};

    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("file"), "data").unwrap();
    std::fs::write(src.join("linked"), "linked").unwrap();
    std::fs::create_dir(src.join("sub")).unwrap();
    std::fs::hard_link(src.join("linked"), src.join("sub/also-linked")).unwrap();
    // Wine has no alternate data streams
    let with_streams = !dolang_winterop::is_wine();
    if with_streams {
        std::fs::write(src.join("sub:stream"), "stream").unwrap();
    }
    set_attrs(
        &src.join("file"),
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY,
    );
    set_attrs(&src.join("sub"), FILE_ATTRIBUTE_HIDDEN);
    let paths = ["file", "linked", "sub/also-linked", "sub", ""];
    for (seconds, path) in (0..).zip(paths) {
        set_all_times(&src.join(path), seconds);
    }
    // Anything that lists a directory, such as a virus scanner looking at
    // the new copy, moves its access time, so a directory's isn't compared
    let compared = |root: &Path| -> Vec<_> {
        paths
            .iter()
            .map(|path| {
                let path = root.join(path);
                let mut kept = kept_attrs_and_times(&path);
                if path.is_dir() {
                    kept.2 = std::time::SystemTime::UNIX_EPOCH;
                }
                kept
            })
            .collect()
    };
    let before = compared(&src);

    direct
        .copy(typed(&src), typed(&dst), CopyOptions::new().with_all(true))
        .await
        .unwrap();
    assert_eq!(before, compared(&dst));
    if with_streams {
        assert_eq!(std::fs::read(dst.join("sub:stream")).unwrap(), b"stream");
    }
    // The two names share one copy, apart from the source's
    std::fs::write(dst.join("linked"), "changed").unwrap();
    assert_eq!(
        std::fs::read(dst.join("sub/also-linked")).unwrap(),
        b"changed"
    );
    assert_eq!(std::fs::read(src.join("linked")).unwrap(), b"linked");
    set_attrs(&src.join("file"), FILE_ATTRIBUTE_HIDDEN);
    set_attrs(&dst.join("file"), FILE_ATTRIBUTE_HIDDEN);
}

#[tokio::test]
async fn copy_keeps_a_protected_dacl() {
    use dolang_winterop::security::{
        AccessMask, AceBuf, AceBuildOptions, AclBuf, SecDescUpdate, SecInfo, Sid, WellKnownSid,
    };

    use crate::metadata::Resolve;

    if dolang_winterop::is_wine() {
        // Wine neither keeps the protected flag nor writes the DACL as given
        eprintln!("skipping: Wine doesn't keep DACLs as written");
        return;
    }
    let direct = Vfs::direct().unwrap();
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    std::fs::write(&src, "data").unwrap();
    let descriptor = direct
        .sec_desc(typed(&src), SecInfo::OWNER | SecInfo::DACL, Resolve::Link)
        .await
        .unwrap();
    let owner = descriptor.owner().unwrap().clone();
    let aces = [
        AceBuf::allow(&owner, AccessMask::GENERIC_ALL, AceBuildOptions::new()).unwrap(),
        AceBuf::allow(
            &Sid::from(WellKnownSid::Everyone),
            AccessMask::GENERIC_READ,
            AceBuildOptions::new(),
        )
        .unwrap(),
    ];
    let dacl = AclBuf::from_aces(aces, None).unwrap();
    let protected = descriptor
        .with(SecDescUpdate::new().dacl(Some(dacl)).dacl_protected(true))
        .unwrap();
    direct
        .update_sec_desc(typed(&src), &protected, Resolve::Link)
        .await
        .unwrap();

    direct
        .copy(typed(&src), typed(&dst), CopyOptions::new())
        .await
        .unwrap();
    let read = |path| direct.sec_desc(typed(path), SecInfo::OWNER | SecInfo::DACL, Resolve::Link);
    let (before, after) = (read(&src).await.unwrap(), read(&dst).await.unwrap());
    assert!(before.dacl_protected());
    assert!(after.dacl_protected());
    assert_eq!(before.dacl(), after.dacl());
    assert_eq!(before.owner(), after.owner());
}
