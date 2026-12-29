//! Opening sockets by name. `socket2` makes them on every system, since Tokio
//! has no Unix sockets on Windows and takes no backlog elsewhere.

use std::{io, path::PathBuf, time::Duration};

use socket2::{Domain, SockAddr, Socket, Type};
use tokio::time::sleep;

use super::{addr::Name, sys};
use crate::net::socket::SocketTransport as _;

/// Time between attempts to connect to a listener whose backlog is full.
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

fn sock_addr(name: &Name) -> io::Result<SockAddr> {
    match name {
        Name::Path(path) => SockAddr::unix(path),
        #[cfg(any(target_os = "linux", target_os = "android"))]
        Name::Abstract(name) => {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

            let name = [&[0], &**name].concat();
            SockAddr::unix(OsStr::from_bytes(&name))
        }
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

fn new_socket() -> io::Result<Socket> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Connects to a listener. While its backlog is full this waits, as a blocking
/// connect does; a nonblocking one fails instead.
pub(super) async fn connect(name: &Name) -> io::Result<sys::UnixStream> {
    let addr = sock_addr(name)?;
    loop {
        let socket = new_socket()?;
        let error = match socket.connect(&addr) {
            Ok(()) => return sys::stream(socket),
            Err(error) if sys::is_connecting(&error) => {
                let stream = sys::stream(socket)?;
                stream.writable().await?;
                match stream.sock_ref().take_error()? {
                    Some(error) => error,
                    None => return Ok(stream),
                }
            }
            Err(error) => error,
        };
        if !sys::is_backlog_full(&error) {
            return Err(error);
        }
        sleep(RETRY_INTERVAL).await;
    }
}

/// The file a listener's path names, unlinked when this drops.
pub(crate) struct Bound(Option<(PathBuf, FileId)>);

/// Tells a file apart from another at the same path. On Windows that would
/// take opening the file, which a socket doesn't allow, so all are the same.
#[derive(PartialEq)]
struct FileId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[cfg(unix)]
fn file_id(path: &std::path::Path) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::symlink_metadata(path)?;
    Ok(FileId {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

#[cfg(windows)]
fn file_id(path: &std::path::Path) -> io::Result<FileId> {
    std::fs::symlink_metadata(path).map(|_| FileId {})
}

impl Drop for Bound {
    fn drop(&mut self) {
        // Another server may have replaced the socket with its own.
        if let Some((path, id)) = &self.0
            && file_id(path).is_ok_and(|found| found == *id)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(super) fn listen(name: &Name, backlog: u32) -> io::Result<(sys::UnixListener, Bound)> {
    let socket = new_socket()?;
    socket.bind(&sock_addr(name)?)?;
    let bound = Bound(match name {
        Name::Path(path) => Some((path.clone(), file_id(path)?)),
        _ => None,
    });
    socket.listen(i32::try_from(backlog).unwrap_or(i32::MAX))?;
    Ok((sys::listener(socket)?, bound))
}
