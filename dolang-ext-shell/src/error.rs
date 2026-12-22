use crate::global::{ErrorTag, Tag};

use std::{io, marker::PhantomData};

use dolang::runtime::value::fmt::Format;

use dolang::runtime::object::fmt;
use dolang_vfs::{
    error::{Error as VfsError, ErrorKind},
    path::PathBuf,
    target::OperatingSystem,
};

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type,
    io::{self as runtime_io, IntoIoError, IoError},
    object::{Request, TypeBuilder},
    unpack,
    value::{TypeObject, Value},
    vm::{Builder, Register},
    with_slots,
};

use crate::{
    error_code,
    fs::{
        path::{PathAnnex, create_path, path_from_value},
        resolve::Resolution,
    },
    global::FsTag,
};

macro_rules! sys_error_types {
    ($($type:ident => $kind:ident),+ $(,)?) => {
        $(pub(crate) struct $type;)+

        $(impl<'v> SysErrorType<'v> for $type {
            const NAME: &'v str = stringify!($type);
            const KIND: ErrorKind = ErrorKind::$kind;
        })+
    };
}

pub(crate) struct SysError;

impl<'v> SysErrorType<'v> for SysError {
    const NAME: &'v str = "Error";
    const KIND: ErrorKind = ErrorKind::Other;
    const UNSEALED: bool = true;
}

sys_error_types!(
    InvalidInputError => InvalidInput,
    NotFoundError => NotFound,
    PermissionDeniedError => PermissionDenied,
    AlreadyExistsError => AlreadyExists,
    TimedOutError => TimedOut,
    UnsupportedError => Unsupported,
    ConnectionRefusedError => ConnectionRefused,
    ConnectionResetError => ConnectionReset,
    HostUnreachableError => HostUnreachable,
    NetworkUnreachableError => NetworkUnreachable,
    ConnectionAbortedError => ConnectionAborted,
    NotConnectedError => NotConnected,
    AddrInUseError => AddrInUse,
    AddrNotAvailableError => AddrNotAvailable,
    NetworkDownError => NetworkDown,
    BrokenPipeError => BrokenPipe,
    WouldBlockError => WouldBlock,
    NotADirectoryError => NotADirectory,
    IsADirectoryError => IsADirectory,
    DirectoryNotEmptyError => DirectoryNotEmpty,
    ReadOnlyFilesystemError => ReadOnlyFilesystem,
    StaleNetworkFileHandleError => StaleNetworkFileHandle,
    WriteZeroError => WriteZero,
    StorageFullError => StorageFull,
    NotSeekableError => NotSeekable,
    QuotaExceededError => QuotaExceeded,
    FileTooLargeError => FileTooLarge,
    ResourceBusyError => ResourceBusy,
    ExecutableFileBusyError => ExecutableFileBusy,
    DeadlockError => Deadlock,
    CrossesDevicesError => CrossesDevices,
    TooManyLinksError => TooManyLinks,
    InvalidFilenameError => InvalidFilename,
    ArgumentListTooLongError => ArgumentListTooLong,
    InvalidDataError => InvalidData,
    InterruptedError => Interrupted,
    UnexpectedEofError => UnexpectedEof,
    OutOfMemoryError => OutOfMemory,
);

/// An instance of the `sys.Error` subclass `T` describes.
pub struct SysErrorObject<T>(PhantomData<T>);

impl<T> Default for SysErrorObject<T> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

pub struct SysErrorAnnex {
    pub(crate) message: String,
    pub(crate) system_code: Option<(OperatingSystem, i32)>,
    /// The paths the error happened at: none, one, or the source and then
    /// the destination.
    pub(crate) paths: Vec<PathBuf>,
}

impl SysErrorAnnex {
    fn from_error(error: &VfsError) -> Self {
        Self {
            message: error.message().to_owned(),
            system_code: error
                .system_code()
                .map(|code| (code.operating_system(), code.raw())),
            paths: error.paths().to_vec(),
        }
    }

    fn message(&self) -> String {
        let mut message = match self.paths.as_slice() {
            [] => String::new(),
            [path] => format!("{path}: "),
            [source, destination, ..] => format!("{source} -> {destination}: "),
        };
        message.push_str(&self.message);
        if let Some((operating_system, code)) = self.system_code
            && let Some(name) = error_code::system_code_name(operating_system, code)
        {
            message.push_str(&format!(" ({name})"));
        }
        message
    }
}

/// Lends a `sys.Error` to a byte handle as an [`io::Error`].
struct SysIoError<'a> {
    kind: ErrorKind,
    annex: &'a SysErrorAnnex,
}

impl IntoIoError for SysIoError<'_> {
    fn io_error(&mut self) -> io::Error {
        let message = self.annex.message.clone();
        let error = match self.annex.system_code {
            Some((operating_system, code)) => {
                VfsError::from_system_code(self.kind, message, operating_system, code)
            }
            None => VfsError::new(self.kind, message),
        };
        match self.annex.paths.as_slice() {
            [] => error,
            [path] => error.with_path(path.clone()),
            [source, destination, ..] => error.with_paths(source.clone(), destination.clone()),
        }
        .into_io_error()
    }
}

/// Describes a native class of the `sys.Error` family.
pub trait SysErrorType<'v>: Sized + 'v {
    const NAME: &'v str;
    const MODULE: &'v str = "sys";
    /// The kind the class answers with when it crosses a byte handle.
    const KIND: ErrorKind = ErrorKind::Other;
    /// Whether any module may inherit from the class.
    const UNSEALED: bool = false;
}

impl<'v, T: SysErrorType<'v>> Object<'v> for SysErrorObject<T> {
    const NAME: &'v str = T::NAME;
    const MODULE: &'v str = T::MODULE;
    const UNSEALED: bool = T::UNSEALED;
    type Annex = SysErrorAnnex;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let syms = &strand.force_state::<ErrorTag>().syms;
        let (code, paths) = (syms.code, syms.paths);
        unpack!(strand, args => message, ?:code, ?:paths);
        let message = message
            .as_str(strand)
            .ok_or_else(|| Error::type_error(strand, "message: expected Str"))?
            .to_string();
        let system_code = match code {
            Some(code) => Some(error_code::extract_system_code(strand, &code).ok_or_else(
                || Error::type_error(strand, "code: expected a concrete sys.ErrorCode"),
            )?),
            None => None,
        };
        let paths = match paths {
            Some(paths) => paths_from_value(strand, &paths)?,
            None => Vec::new(),
        };
        this.create_with_annex(
            strand,
            SysErrorObject::default(),
            SysErrorAnnex {
                message,
                system_code,
                paths,
            },
            out,
        );
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("code", |this, strand, out| {
                if let Some((operating_system, code)) = this.annex().system_code {
                    error_code::create_system_code(strand, operating_system, code, out);
                }
                Ok(())
            })
            .get("paths", |this, strand, out| {
                let paths = this.annex().paths.clone();
                let fs = strand.force_state::<FsTag>();
                with_slots!(strand, |mut first, mut second| {
                    let mut items = Vec::new();
                    for (path, slot) in paths.into_iter().zip([&mut first, &mut second]) {
                        create_path(strand, fs, path, &mut *slot)?;
                        items.push(&*slot);
                    }
                    strand.tuple(items, out);
                });
                Ok(())
            })
    }

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        request.provide::<IoError>(&mut SysIoError {
            kind: T::KIND,
            annex: &this.annex(),
        })
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<{}.{} ", T::MODULE, T::NAME)?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

/// Reads the `paths:` of a `sys.Error`: a tuple of at most two paths, each a
/// `Path` or a `Str`.
fn paths_from_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Vec<PathBuf>> {
    let Some(tuple) = value.as_tuple(strand).filter(|tuple| tuple.len() <= 2) else {
        return Err(Error::type_error(
            strand,
            "paths: expected a Tuple of at most two paths",
        ));
    };
    let fs = strand.force_state::<FsTag>();
    let mut paths = Vec::new();
    for index in 0..tuple.len() {
        with_slots!(strand, |mut item| {
            tuple.get(strand, index, &mut item)?;
            let path = path_from_value(strand, &item, Resolution::Lexical)?;
            // A malformed stream suffix raises here rather than in `paths`
            let annex = PathAnnex::try_new(strand, path, fs)?;
            paths.push(annex.path_buf());
        });
    }
    Ok(paths)
}

fn create_sys_error<'v, 's, T: SysErrorType<'v>>(
    strand: &mut Strand<'v, 's>,
    ty: Type<'v, SysErrorObject<T>>,
    annex: SysErrorAnnex,
) -> Error<'v, 's> {
    Error::object_with_annex(strand, ty, SysErrorObject::<T>::default(), annex)
}

/// Registers another module's direct subclass of `sys.Error`.
///
/// In a VM without the shell extension, which has no `sys.Error`, the class
/// inherits from `std.RuntimeError` instead.
pub fn register_sys_error<'v, T: SysErrorType<'v>>(
    builder: &mut Register<'v>,
) -> Type<'v, SysErrorObject<T>> {
    if builder.try_state::<Tag>().is_none() {
        return builder
            .build_type::<SysErrorObject<T>>((), ())
            .nominal_supertype(TypeObject::RuntimeError)
            .build();
    }
    let sys_error = builder.force_state::<ErrorTag>().types.sys_error;
    builder
        .build_type::<SysErrorObject<T>>((), ())
        .nominal_supertype(sys_error)
        .build()
}

/// Raises `error` as the `sys` class for its kind, or as `fallback` when no
/// class is more specific than `sys.Error`.
pub fn sys_error_or<'v, 's, T: SysErrorType<'v>>(
    strand: &mut Strand<'v, 's>,
    error: io::Error,
    fallback: Type<'v, SysErrorObject<T>>,
) -> Error<'v, 's> {
    let error = VfsError::from(error);
    if error.kind() != ErrorKind::Other {
        return sys_error(strand, error);
    }
    create_sys_error(strand, fallback, SysErrorAnnex::from_error(&error))
}

pub(crate) struct ProcError;

pub(crate) struct ProcErrorAnnex {
    pub(crate) name: String,
    pub(crate) status: dolang_vfs::process::ProcessStatus,
    pub(crate) operating_system: OperatingSystem,
}

impl ProcErrorAnnex {
    fn message(&self) -> String {
        if let Some(signal) = self.status.signal() {
            return format!("{} terminated by signal: {}", self.name, signal);
        }

        if let Some(code) = self.status.code() {
            format!("{} exited with status: {}", self.name, code)
        } else {
            format!("{} exited unsuccessfully", self.name)
        }
    }
}

impl<'v> Object<'v> for ProcError {
    const NAME: &'v str = "Error";
    const MODULE: &'v str = "proc";
    type Annex = ProcErrorAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder =
            builder
                .nominal_supertype(TypeObject::RuntimeError)
                .get("rc", |this, strand, out| {
                    if let Some(code) = this.annex().status.code() {
                        strand.store(out, i64::from(code));
                    }
                    Ok(())
                });
        builder.get("signal", move |this, strand, out| {
            if matches!(this.annex().operating_system, OperatingSystem::Windows) {
                strand.store(out, dolang::runtime::value::Nil);
                return Ok(());
            }
            if let Some(signal) = this.annex().status.signal() {
                strand.store(out, i64::from(signal));
            } else {
                strand.store(out, dolang::runtime::value::Nil);
            }
            Ok(())
        })
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<proc.Error ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

/// Maps an I/O error through the runtime's entry point, which also recognizes an error
/// a Do stream raised through a byte handle.
pub(crate) fn io_error<'v, 's>(strand: &mut Strand<'v, 's>, error: io::Error) -> Error<'v, 's> {
    runtime_io::error(strand, error)
}

/// Installs the VM's I/O error handler, which maps native errors to `sys.Error`.
pub(crate) fn install(builder: &mut Builder<'_>) {
    builder.io_error_handler(|strand, error| vfs_error(strand, error.into()));
}

pub(crate) fn vfs_error<'v, 's>(strand: &mut Strand<'v, 's>, error: VfsError) -> Error<'v, 's> {
    sys_error(strand, error)
}

fn sys_error<'v, 's>(strand: &mut Strand<'v, 's>, error: VfsError) -> Error<'v, 's> {
    let global = strand.force_state::<ErrorTag>();
    if error.kind() == ErrorKind::Closed {
        return Error::state_error(strand, error.to_string());
    }
    let annex = SysErrorAnnex::from_error(&error);
    match error.kind() {
        ErrorKind::Other => create_sys_error(strand, global.types.sys_error, annex),
        ErrorKind::InvalidInput => create_sys_error(strand, global.types.invalid_input, annex),
        ErrorKind::NotFound => create_sys_error(strand, global.types.not_found, annex),
        ErrorKind::PermissionDenied => {
            create_sys_error(strand, global.types.permission_denied, annex)
        }
        ErrorKind::AlreadyExists => create_sys_error(strand, global.types.already_exists, annex),
        ErrorKind::TimedOut => create_sys_error(strand, global.types.timed_out, annex),
        ErrorKind::Unsupported => create_sys_error(strand, global.types.unsupported, annex),
        ErrorKind::ConnectionRefused => {
            create_sys_error(strand, global.types.connection_refused, annex)
        }
        ErrorKind::ConnectionReset => {
            create_sys_error(strand, global.types.connection_reset, annex)
        }
        ErrorKind::HostUnreachable => {
            create_sys_error(strand, global.types.host_unreachable, annex)
        }
        ErrorKind::NetworkUnreachable => {
            create_sys_error(strand, global.types.network_unreachable, annex)
        }
        ErrorKind::ConnectionAborted => {
            create_sys_error(strand, global.types.connection_aborted, annex)
        }
        ErrorKind::NotConnected => create_sys_error(strand, global.types.not_connected, annex),
        ErrorKind::AddrInUse => create_sys_error(strand, global.types.addr_in_use, annex),
        ErrorKind::AddrNotAvailable => {
            create_sys_error(strand, global.types.addr_not_available, annex)
        }
        ErrorKind::NetworkDown => create_sys_error(strand, global.types.network_down, annex),
        ErrorKind::BrokenPipe => create_sys_error(strand, global.types.broken_pipe, annex),
        ErrorKind::WouldBlock => create_sys_error(strand, global.types.would_block, annex),
        ErrorKind::NotADirectory => create_sys_error(strand, global.types.not_adirectory, annex),
        ErrorKind::IsADirectory => create_sys_error(strand, global.types.is_adirectory, annex),
        ErrorKind::DirectoryNotEmpty => {
            create_sys_error(strand, global.types.directory_not_empty, annex)
        }
        ErrorKind::ReadOnlyFilesystem => {
            create_sys_error(strand, global.types.read_only_filesystem, annex)
        }
        ErrorKind::StaleNetworkFileHandle => {
            create_sys_error(strand, global.types.stale_network_file_handle, annex)
        }
        ErrorKind::WriteZero => create_sys_error(strand, global.types.write_zero, annex),
        ErrorKind::StorageFull => create_sys_error(strand, global.types.storage_full, annex),
        ErrorKind::NotSeekable => create_sys_error(strand, global.types.not_seekable, annex),
        ErrorKind::QuotaExceeded => create_sys_error(strand, global.types.quota_exceeded, annex),
        ErrorKind::FileTooLarge => create_sys_error(strand, global.types.file_too_large, annex),
        ErrorKind::ResourceBusy => create_sys_error(strand, global.types.resource_busy, annex),
        ErrorKind::ExecutableFileBusy => {
            create_sys_error(strand, global.types.executable_file_busy, annex)
        }
        ErrorKind::Deadlock => create_sys_error(strand, global.types.deadlock, annex),
        ErrorKind::CrossesDevices => create_sys_error(strand, global.types.crosses_devices, annex),
        ErrorKind::TooManyLinks => create_sys_error(strand, global.types.too_many_links, annex),
        ErrorKind::InvalidFilename => {
            create_sys_error(strand, global.types.invalid_filename, annex)
        }
        ErrorKind::ArgumentListTooLong => {
            create_sys_error(strand, global.types.argument_list_too_long, annex)
        }
        ErrorKind::InvalidData => create_sys_error(strand, global.types.invalid_data, annex),
        ErrorKind::Interrupted => create_sys_error(strand, global.types.interrupted, annex),
        ErrorKind::UnexpectedEof => create_sys_error(strand, global.types.unexpected_eof, annex),
        ErrorKind::OutOfMemory => create_sys_error(strand, global.types.out_of_memory, annex),
        _ => create_sys_error(strand, global.types.sys_error, annex),
    }
}

pub trait ErrorExt {
    fn into_sys<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's>;
}

impl ErrorExt for io::Error {
    fn into_sys<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        io_error(strand, self)
    }
}

impl ErrorExt for VfsError {
    fn into_sys<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        vfs_error(strand, self)
    }
}

pub(crate) fn io_result<'v, 's, T>(
    strand: &mut Strand<'v, 's>,
    result: std::result::Result<T, impl ErrorExt>,
) -> Result<'v, 's, T> {
    result.map_err(|error| error.into_sys(strand))
}

pub trait ResultExt<T> {
    fn into_sys<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T>;
}

impl<T, E: ErrorExt> ResultExt<T> for std::result::Result<T, E> {
    fn into_sys<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T> {
        self.map_err(|error| error.into_sys(strand))
    }
}

pub(crate) fn proc_status_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    name: &str,
    status: dolang_vfs::process::ProcessStatus,
) -> Error<'v, 's> {
    let global = strand.force_state::<ErrorTag>();
    let operating_system = global.local.get(strand).target().os();
    Error::object_with_annex(
        strand,
        global.types.proc_error,
        ProcError,
        ProcErrorAnnex {
            name: name.to_owned(),
            status,
            operating_system,
        },
    )
}
