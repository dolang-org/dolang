//! Portable error types and native operating-system error codes.

use std::{fmt, io};

use serde::{Deserialize, Serialize};

use crate::{path::PathBuf, target::OperatingSystem};

macro_rules! error_codes {
    (
        $by_code:ident,
        $by_name:ident,
        $ty:ty,
        { $($value:literal => $name:literal,)* },
        { $($alias:literal => $alias_value:literal,)* }
    ) => {
        pub(crate) static $by_code: phf::Map<$ty, &'static str> = phf::phf_map! {
            $($value => $name,)*
        };
        pub(crate) static $by_name: phf::Map<&'static str, $ty> = phf::phf_map! {
            $($name => $value,)*
            $($alias => $alias_value,)*
        };
    };
}

mod generated;

/// Portable classification of an I/O or VFS error.
///
/// Most variants correspond directly to [`io::ErrorKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ErrorKind {
    /// An entity was not found.
    NotFound,
    /// The operation lacked the necessary privileges to complete.
    PermissionDenied,
    /// The connection was refused by the remote server.
    ConnectionRefused,
    /// The connection was reset by the remote server.
    ConnectionReset,
    /// The remote host is unreachable.
    HostUnreachable,
    /// The network is unreachable.
    NetworkUnreachable,
    /// The connection was aborted (terminated) by the remote server.
    ConnectionAborted,
    /// The network operation failed because it was not connected yet.
    NotConnected,
    /// A socket address could not be bound because the address is already in use elsewhere.
    AddrInUse,
    /// A nonexistent interface was requested or the requested address was not local.
    AddrNotAvailable,
    /// The system's networking is down.
    NetworkDown,
    /// The operation failed because a pipe was closed.
    BrokenPipe,
    /// An entity already exists.
    AlreadyExists,
    /// The operation needs to block to complete, but the blocking operation was requested to not occur.
    WouldBlock,
    /// A filesystem object is, unexpectedly, not a directory.
    NotADirectory,
    /// The filesystem object is, unexpectedly, a directory.
    IsADirectory,
    /// A non-empty directory was specified where an empty directory was expected.
    DirectoryNotEmpty,
    /// The filesystem or storage medium is read-only, but a write operation was attempted.
    ReadOnlyFilesystem,
    /// Network file handle became stale.
    StaleNetworkFileHandle,
    /// A parameter was incorrect.
    InvalidInput,
    /// Data not valid for the operation were encountered.
    InvalidData,
    /// The I/O operation's timeout expired, causing it to be canceled.
    TimedOut,
    /// An error returned when an operation could not be completed because a call to `write` returned `Ok(0)`.
    WriteZero,
    /// The underlying storage (typically, a filesystem) is full.
    StorageFull,
    /// Seek on unseekable file.
    NotSeekable,
    /// Filesystem quota or object limits were exceeded.
    QuotaExceeded,
    /// File larger than a filesystem or platform limit.
    FileTooLarge,
    /// Resource is busy.
    ResourceBusy,
    /// Executable file is busy.
    ExecutableFileBusy,
    /// Deadlock (avoided).
    Deadlock,
    /// Cross-device or cross-filesystem link or rename.
    CrossesDevices,
    /// Too many (hard) links to the same filesystem object.
    TooManyLinks,
    /// A filename was invalid.
    InvalidFilename,
    /// Program argument list too long.
    ArgumentListTooLong,
    /// This operation was interrupted.
    Interrupted,
    /// This operation is unsupported on this platform or backend.
    Unsupported,
    /// An error returned when an operation could not be completed because an "end of file" was reached prematurely.
    UnexpectedEof,
    /// An operation could not be completed, because it failed to allocate enough memory.
    OutOfMemory,
    /// Any I/O error not part of this list.
    Other,
    /// The file was closed, through this handle or a clone of it.
    Closed,
}

impl From<io::ErrorKind> for ErrorKind {
    fn from(kind: io::ErrorKind) -> Self {
        match kind {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::ConnectionRefused => Self::ConnectionRefused,
            io::ErrorKind::ConnectionReset => Self::ConnectionReset,
            io::ErrorKind::HostUnreachable => Self::HostUnreachable,
            io::ErrorKind::NetworkUnreachable => Self::NetworkUnreachable,
            io::ErrorKind::ConnectionAborted => Self::ConnectionAborted,
            io::ErrorKind::NotConnected => Self::NotConnected,
            io::ErrorKind::AddrInUse => Self::AddrInUse,
            io::ErrorKind::AddrNotAvailable => Self::AddrNotAvailable,
            io::ErrorKind::NetworkDown => Self::NetworkDown,
            io::ErrorKind::BrokenPipe => Self::BrokenPipe,
            io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            io::ErrorKind::WouldBlock => Self::WouldBlock,
            io::ErrorKind::NotADirectory => Self::NotADirectory,
            io::ErrorKind::IsADirectory => Self::IsADirectory,
            io::ErrorKind::DirectoryNotEmpty => Self::DirectoryNotEmpty,
            io::ErrorKind::ReadOnlyFilesystem => Self::ReadOnlyFilesystem,
            io::ErrorKind::StaleNetworkFileHandle => Self::StaleNetworkFileHandle,
            io::ErrorKind::InvalidInput => Self::InvalidInput,
            io::ErrorKind::InvalidData => Self::InvalidData,
            io::ErrorKind::TimedOut => Self::TimedOut,
            io::ErrorKind::WriteZero => Self::WriteZero,
            io::ErrorKind::StorageFull => Self::StorageFull,
            io::ErrorKind::NotSeekable => Self::NotSeekable,
            io::ErrorKind::QuotaExceeded => Self::QuotaExceeded,
            io::ErrorKind::FileTooLarge => Self::FileTooLarge,
            io::ErrorKind::ResourceBusy => Self::ResourceBusy,
            io::ErrorKind::ExecutableFileBusy => Self::ExecutableFileBusy,
            io::ErrorKind::Deadlock => Self::Deadlock,
            io::ErrorKind::CrossesDevices => Self::CrossesDevices,
            io::ErrorKind::TooManyLinks => Self::TooManyLinks,
            io::ErrorKind::InvalidFilename => Self::InvalidFilename,
            io::ErrorKind::ArgumentListTooLong => Self::ArgumentListTooLong,
            io::ErrorKind::Interrupted => Self::Interrupted,
            io::ErrorKind::Unsupported => Self::Unsupported,
            io::ErrorKind::UnexpectedEof => Self::UnexpectedEof,
            io::ErrorKind::OutOfMemory => Self::OutOfMemory,
            _ => Self::Other,
        }
    }
}

impl From<ErrorKind> for io::ErrorKind {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::PermissionDenied => Self::PermissionDenied,
            ErrorKind::ConnectionRefused => Self::ConnectionRefused,
            ErrorKind::ConnectionReset => Self::ConnectionReset,
            ErrorKind::HostUnreachable => Self::HostUnreachable,
            ErrorKind::NetworkUnreachable => Self::NetworkUnreachable,
            ErrorKind::ConnectionAborted => Self::ConnectionAborted,
            ErrorKind::NotConnected => Self::NotConnected,
            ErrorKind::AddrInUse => Self::AddrInUse,
            ErrorKind::AddrNotAvailable => Self::AddrNotAvailable,
            ErrorKind::NetworkDown => Self::NetworkDown,
            ErrorKind::BrokenPipe => Self::BrokenPipe,
            ErrorKind::AlreadyExists => Self::AlreadyExists,
            ErrorKind::WouldBlock => Self::WouldBlock,
            ErrorKind::NotADirectory => Self::NotADirectory,
            ErrorKind::IsADirectory => Self::IsADirectory,
            ErrorKind::DirectoryNotEmpty => Self::DirectoryNotEmpty,
            ErrorKind::ReadOnlyFilesystem => Self::ReadOnlyFilesystem,
            ErrorKind::StaleNetworkFileHandle => Self::StaleNetworkFileHandle,
            ErrorKind::InvalidInput => Self::InvalidInput,
            ErrorKind::InvalidData => Self::InvalidData,
            ErrorKind::TimedOut => Self::TimedOut,
            ErrorKind::WriteZero => Self::WriteZero,
            ErrorKind::StorageFull => Self::StorageFull,
            ErrorKind::NotSeekable => Self::NotSeekable,
            ErrorKind::QuotaExceeded => Self::QuotaExceeded,
            ErrorKind::FileTooLarge => Self::FileTooLarge,
            ErrorKind::ResourceBusy => Self::ResourceBusy,
            ErrorKind::ExecutableFileBusy => Self::ExecutableFileBusy,
            ErrorKind::Deadlock => Self::Deadlock,
            ErrorKind::CrossesDevices => Self::CrossesDevices,
            ErrorKind::TooManyLinks => Self::TooManyLinks,
            ErrorKind::InvalidFilename => Self::InvalidFilename,
            ErrorKind::ArgumentListTooLong => Self::ArgumentListTooLong,
            ErrorKind::Interrupted => Self::Interrupted,
            ErrorKind::Unsupported => Self::Unsupported,
            ErrorKind::UnexpectedEof => Self::UnexpectedEof,
            ErrorKind::OutOfMemory => Self::OutOfMemory,
            ErrorKind::Other | ErrorKind::Closed => Self::Other,
        }
    }
}

impl PartialEq<io::ErrorKind> for ErrorKind {
    fn eq(&self, other: &io::ErrorKind) -> bool {
        *self == Self::from(*other)
    }
}

impl PartialEq<ErrorKind> for io::ErrorKind {
    fn eq(&self, other: &ErrorKind) -> bool {
        ErrorKind::from(*self) == *other
    }
}

/// A native error code, tagged with the exact numbering scheme it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SystemCode {
    /// A Linux `errno` value.
    LinuxErrno(i32),
    /// A FreeBSD `errno` value.
    FreeBsdErrno(i32),
    /// A macOS `errno` value.
    MacosErrno(i32),
    /// A Win32 error code (`GetLastError`).
    WinError(u32),
    /// A Windows `NTSTATUS` value.
    NtStatus(u32),
}

impl SystemCode {
    /// The system whose numbering scheme this code uses.
    pub const fn operating_system(self) -> OperatingSystem {
        match self {
            Self::LinuxErrno(_) => OperatingSystem::Linux,
            Self::FreeBsdErrno(_) => OperatingSystem::FreeBsd,
            Self::MacosErrno(_) => OperatingSystem::Macos,
            Self::WinError(_) | Self::NtStatus(_) => OperatingSystem::Windows,
        }
    }

    /// Tags a raw `errno` (Unix) or Win32 code (Windows) from the current host.
    #[cfg(any(unix, windows))]
    #[cfg_attr(docsrs, doc(cfg(any(unix, windows))))]
    pub const fn host(raw: i32) -> Self {
        #[cfg(target_os = "linux")]
        return Self::LinuxErrno(raw);
        #[cfg(target_os = "freebsd")]
        return Self::FreeBsdErrno(raw);
        #[cfg(target_os = "macos")]
        return Self::MacosErrno(raw);
        #[cfg(windows)]
        return Self::WinError(raw as u32);
    }

    /// The Win32 error code: the code itself, or an `NTSTATUS` mapped the way
    /// `RtlNtStatusToDosError` would, on any host.
    pub fn win_error(self) -> Option<u32> {
        match self {
            Self::WinError(code) => Some(code),
            Self::NtStatus(status) => dolang_winterop::error::nt_status_win_error(status),
            Self::LinuxErrno(_) | Self::FreeBsdErrno(_) | Self::MacosErrno(_) => None,
        }
    }

    /// Symbolic name (`ENOENT`, `ERROR_FILE_NOT_FOUND`,
    /// `STATUS_AUTH_TAG_MISMATCH`) when known.
    pub fn name(self) -> Option<&'static str> {
        match self {
            Self::LinuxErrno(code) => generated::LINUX_ERRNO_BY_CODE.get(&code).copied(),
            Self::FreeBsdErrno(code) => generated::FREEBSD_ERRNO_BY_CODE.get(&code).copied(),
            Self::MacosErrno(code) => generated::MACOS_ERRNO_BY_CODE.get(&code).copied(),
            Self::WinError(code) => dolang_winterop::error::win_error_name(code),
            Self::NtStatus(status) => dolang_winterop::error::nt_status_name(status),
        }
    }

    /// Looks up a Linux `errno` by its exact symbolic name.
    pub fn from_linux_name(name: &str) -> Option<Self> {
        generated::LINUX_ERRNO_BY_NAME
            .get(name)
            .copied()
            .map(Self::LinuxErrno)
    }

    /// Looks up a FreeBSD `errno` by its exact symbolic name.
    pub fn from_freebsd_name(name: &str) -> Option<Self> {
        generated::FREEBSD_ERRNO_BY_NAME
            .get(name)
            .copied()
            .map(Self::FreeBsdErrno)
    }

    /// Looks up a macOS `errno` by its exact symbolic name.
    pub fn from_macos_name(name: &str) -> Option<Self> {
        generated::MACOS_ERRNO_BY_NAME
            .get(name)
            .copied()
            .map(Self::MacosErrno)
    }

    /// Looks up a Win32 error code by its exact symbolic name.
    pub fn from_win_error_name(name: &str) -> Option<Self> {
        dolang_winterop::error::win_error_code(name).map(Self::WinError)
    }

    /// Looks up an `NTSTATUS` code by its exact symbolic name.
    pub fn from_nt_status_name(name: &str) -> Option<Self> {
        dolang_winterop::error::nt_status_code(name).map(Self::NtStatus)
    }
}

fn host_io_error_for_code(code: SystemCode) -> Option<io::Error> {
    #[cfg(target_os = "linux")]
    if let SystemCode::LinuxErrno(raw) = code {
        return Some(io::Error::from_raw_os_error(raw));
    }
    #[cfg(target_os = "freebsd")]
    if let SystemCode::FreeBsdErrno(raw) = code {
        return Some(io::Error::from_raw_os_error(raw));
    }
    #[cfg(target_os = "macos")]
    if let SystemCode::MacosErrno(raw) = code {
        return Some(io::Error::from_raw_os_error(raw));
    }
    #[cfg(windows)]
    match code {
        SystemCode::WinError(raw) => return Some(io::Error::from_raw_os_error(raw as i32)),
        SystemCode::NtStatus(_) => {
            return code
                .win_error()
                .map(|raw| io::Error::from_raw_os_error(raw as i32));
        }
        _ => {}
    }
    let _ = code;
    None
}

fn fallback_code_message(code: SystemCode) -> String {
    if let Some(name) = code.name() {
        return name.to_string();
    }
    match code {
        SystemCode::LinuxErrno(raw) => format!("Linux errno {raw}"),
        SystemCode::FreeBsdErrno(raw) => format!("FreeBSD errno {raw}"),
        SystemCode::MacosErrno(raw) => format!("macOS errno {raw}"),
        SystemCode::WinError(raw) => format!("WinError {raw}"),
        SystemCode::NtStatus(status) => format!("NTSTATUS 0x{status:08X}"),
    }
}

/// An error returned by a VFS operation.
///
/// In addition to a portable [`ErrorKind`], this retains the original message,
/// the originating system's native error number when available, and up to two
/// paths the failing operation acted on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    system_code: Option<SystemCode>,
    paths: Vec<PathBuf>,
}

impl Error {
    /// Creates an error without a native error number.
    pub fn new(kind: ErrorKind, message: impl ToString) -> Self {
        Self {
            kind,
            message: message.to_string(),
            system_code: None,
            paths: Vec::new(),
        }
    }

    /// Creates an unclassified error from a displayable value.
    pub fn other(error: impl ToString) -> Self {
        Self::new(ErrorKind::Other, error.to_string())
    }

    /// Classifies and describes `code`.
    ///
    /// Uses the host's facilities when the code's system matches the host, or
    /// the code's [`SystemCode::win_error`] on Windows for `NtStatus`.
    /// Otherwise the kind is [`ErrorKind::Other`] and the message is the
    /// symbolic name (or a formatted fallback when unnamed).
    pub fn from_system_code(code: SystemCode) -> Self {
        match host_io_error_for_code(code) {
            Some(error) => Self {
                kind: error.kind().into(),
                message: error.to_string(),
                system_code: Some(code),
                paths: Vec::new(),
            },
            None => Self {
                kind: ErrorKind::Other,
                message: fallback_code_message(code),
                system_code: Some(code),
                paths: Vec::new(),
            },
        }
    }

    /// Classifies `code` like [`Self::from_system_code`], keeping a
    /// caller-supplied message.
    pub fn from_system_code_with_message(code: SystemCode, message: impl Into<String>) -> Self {
        let kind =
            host_io_error_for_code(code).map_or(ErrorKind::Other, |error| error.kind().into());
        Self {
            kind,
            message: message.into(),
            system_code: Some(code),
            paths: Vec::new(),
        }
    }

    /// Attaches a native code, keeping this error's kind and message.
    #[must_use]
    pub fn with_system_code(mut self, code: SystemCode) -> Self {
        self.system_code = Some(code);
        self
    }

    /// Captures the calling thread's last operating-system error.
    pub fn last_os_error() -> Self {
        io::Error::last_os_error().into()
    }

    /// Returns this error's portable classification.
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns the human-readable error message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the tagged native error number, if one was supplied.
    pub const fn system_code(&self) -> Option<SystemCode> {
        self.system_code
    }

    /// Returns the paths the failing operation acted on: none, the one path, or
    /// the source and then the destination.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Records the path the error happened at, unless paths are already
    /// recorded, so the innermost, most specific ones win.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        if self.paths.is_empty() {
            self.paths.push(path.into());
        }
        self
    }

    /// Records the source and destination paths the error happened at,
    /// unless paths are already recorded, so the innermost, most specific
    /// ones win.
    #[must_use]
    pub fn with_paths(
        mut self,
        source: impl Into<PathBuf>,
        destination: impl Into<PathBuf>,
    ) -> Self {
        if self.paths.is_empty() {
            self.paths = vec![source.into(), destination.into()];
        }
        self
    }

    /// Converts this error into [`io::Error`], preserving its portable kind.
    pub fn into_io_error(self) -> io::Error {
        io::Error::new(self.kind.into(), self)
    }
}

impl From<SystemCode> for Error {
    fn from(code: SystemCode) -> Self {
        Self::from_system_code(code)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        // An error that crossed an `io` interface, such as the cursor traits,
        // comes back as itself rather than as its `io` kind.
        let error = match error.downcast::<Self>() {
            Ok(error) => return error,
            Err(error) => error,
        };
        let kind = error.kind().into();
        let message = error.to_string();
        let err = Self::new(kind, message);
        #[cfg(any(unix, windows))]
        if let Some(raw) = error.raw_os_error() {
            return err.with_system_code(SystemCode::host(raw));
        }
        err
    }
}

#[cfg(not(web))]
impl From<dolang_rpc::Error> for Error {
    fn from(error: dolang_rpc::Error) -> Self {
        match error {
            dolang_rpc::Error::Io(error) => error.into(),
            dolang_rpc::Error::Serialize(_)
            | dolang_rpc::Error::Deserialize(_)
            | dolang_rpc::Error::Protocol(_) => Self::new(ErrorKind::InvalidData, error),
            dolang_rpc::Error::Auth(_) => Self::new(ErrorKind::PermissionDenied, error),
            dolang_rpc::Error::ConnectionClosed => Self::new(ErrorKind::ConnectionReset, error),
            dolang_rpc::Error::Cancelled => Self::new(ErrorKind::Interrupted, error),
            dolang_rpc::Error::UnsupportedCapability => Self::new(ErrorKind::Unsupported, error),
            other => Self::new(ErrorKind::Other, other),
        }
    }
}

impl From<std::ffi::NulError> for Error {
    fn from(error: std::ffi::NulError) -> Self {
        io::Error::from(error).into()
    }
}

#[cfg(unix)]
impl From<nix::errno::Errno> for Error {
    fn from(error: nix::errno::Errno) -> Self {
        Self::from_system_code(SystemCode::host(error as i32))
    }
}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        error.into_io_error()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.paths.as_slice() {
            [] => {}
            [path] => write!(f, "{path}: ")?,
            [source, destination, ..] => write!(f, "{source} -> {destination}: ")?,
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// The result type returned by VFS operations.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::{Error, ErrorKind, OperatingSystem, SystemCode};
    use crate::path::PathBuf;
    #[cfg(not(web))]
    use std::io;

    #[test]
    fn system_code_projects_operating_system() {
        assert_eq!(
            SystemCode::LinuxErrno(2).operating_system(),
            OperatingSystem::Linux
        );
        assert_eq!(
            SystemCode::FreeBsdErrno(2).operating_system(),
            OperatingSystem::FreeBsd
        );
        assert_eq!(
            SystemCode::MacosErrno(2).operating_system(),
            OperatingSystem::Macos
        );
        assert_eq!(
            SystemCode::WinError(5).operating_system(),
            OperatingSystem::Windows
        );
        assert_eq!(
            SystemCode::NtStatus(0xC000_A002).operating_system(),
            OperatingSystem::Windows
        );
    }

    #[test]
    fn system_code_win_error_and_names() {
        assert_eq!(SystemCode::WinError(5).win_error(), Some(5));
        assert_eq!(SystemCode::NtStatus(0xC007_0005).win_error(), Some(5));
        assert_eq!(SystemCode::LinuxErrno(2).win_error(), None);
        assert_eq!(SystemCode::LinuxErrno(2).name(), Some("ENOENT"));
        assert_eq!(SystemCode::WinError(2).name(), Some("ERROR_FILE_NOT_FOUND"));
        assert_eq!(
            SystemCode::NtStatus(0xC000_A002).name(),
            Some("STATUS_AUTH_TAG_MISMATCH")
        );
        assert_eq!(
            SystemCode::from_nt_status_name("STATUS_AUTH_TAG_MISMATCH"),
            Some(SystemCode::NtStatus(0xC000_A002))
        );
    }

    #[test]
    fn system_code_postcard_round_trip() {
        for code in [
            SystemCode::LinuxErrno(2),
            SystemCode::FreeBsdErrno(2),
            SystemCode::MacosErrno(2),
            SystemCode::WinError(5),
            SystemCode::NtStatus(0xC000_A002),
        ] {
            let bytes = postcard::to_stdvec(&code).unwrap();
            let decoded: SystemCode = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(decoded, code);
        }
    }

    #[test]
    fn paths_render_before_the_message() {
        let error = Error::new(ErrorKind::NotFound, "not found");
        assert!(error.paths().is_empty());
        assert_eq!(error.to_string(), "not found");
        let error = error.with_path(PathBuf::from_unix("/a").unwrap());
        assert_eq!(error.message(), "not found");
        assert_eq!(error.to_string(), "/a: not found");
        let error = Error::new(ErrorKind::PermissionDenied, "denied").with_paths(
            PathBuf::from_unix("/a").unwrap(),
            PathBuf::from_windows(r"C:\b").unwrap(),
        );
        assert_eq!(error.paths()[1], PathBuf::from_windows(r"C:\b").unwrap());
        assert_eq!(error.to_string(), r"/a -> C:\b: denied");
    }

    #[test]
    fn innermost_paths_win() {
        let error = Error::new(ErrorKind::NotFound, "not found")
            .with_path(PathBuf::from_unix("/inner").unwrap())
            .with_paths(
                PathBuf::from_unix("/src").unwrap(),
                PathBuf::from_unix("/dst").unwrap(),
            )
            .with_path(PathBuf::from_unix("/outer").unwrap());
        assert_eq!(error.paths(), [PathBuf::from_unix("/inner").unwrap()]);
    }

    #[test]
    #[cfg(not(web))]
    fn paths_survive_io_error() {
        let error = Error::new(ErrorKind::NotFound, "not found")
            .with_path(PathBuf::from_unix("/a").unwrap());
        let error = Error::from(error.into_io_error());
        assert_eq!(error.paths(), [PathBuf::from_unix("/a").unwrap()]);
    }

    #[test]
    #[cfg(not(web))]
    fn io_error_preserves_formatted_message_and_origin() {
        #[cfg(unix)]
        let raw = libc::ENOENT;
        #[cfg(windows)]
        let raw = windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32;

        let io_error = io::Error::from_raw_os_error(raw);
        let message = io_error.to_string();
        let error = Error::from(io_error);
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(error.message(), message);
        assert_eq!(error.system_code(), Some(SystemCode::host(raw)));
    }

    #[test]
    fn foreign_system_code_keeps_supplied_message() {
        let error = Error::new(ErrorKind::PermissionDenied, "access is denied")
            .with_system_code(SystemCode::WinError(5));
        assert_eq!(error.message(), "access is denied");
        assert_eq!(error.system_code(), Some(SystemCode::WinError(5)));
    }

    #[test]
    #[cfg(not(web))]
    fn nt_status_error_displays_symbolic_name_when_unmapped() {
        let error = Error::from_system_code(SystemCode::NtStatus(0xC000_042E));
        assert_eq!(error.system_code(), Some(SystemCode::NtStatus(0xC000_042E)));
        assert_eq!(error.to_string(), "STATUS_PKU2U_CERT_FAILURE");
    }

    #[test]
    #[cfg(not(any(web, windows)))]
    fn nt_status_error_displays_symbolic_name_on_foreign_host() {
        let error = Error::from_system_code(SystemCode::NtStatus(0xC000_A002));
        assert_eq!(error.system_code(), Some(SystemCode::NtStatus(0xC000_A002)));
        assert_eq!(error.to_string(), "STATUS_AUTH_TAG_MISMATCH");
    }

    #[test]
    #[cfg(not(web))]
    fn system_code_with_message_derives_kind_and_preserves_details() {
        #[cfg(unix)]
        let raw = libc::ENOENT;
        #[cfg(windows)]
        let raw = windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32;

        let code = SystemCode::host(raw);
        let error = Error::from_system_code_with_message(code, "custom message");
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(error.message(), "custom message");
        assert_eq!(error.system_code(), Some(code));
    }
}
