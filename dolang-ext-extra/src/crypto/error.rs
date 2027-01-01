use std::io;

use dolang::runtime::{
    AllocExt, Error, Instance, Object, Result, Strand,
    io::{IntoIoError, IoError},
    object::{Request, TypeBuilder, fmt},
    value::{Nil, TypeObject, fmt::Format},
};
use dolang_ext_shell::{invalid_data_error_type, store_system_code};
use dolang_vfs::error::{Error as VfsError, ErrorKind, SystemCode};

use crate::crypto::global::Tag;

pub(crate) struct AuthError;

pub(crate) struct AuthErrorAnnex {
    message: String,
    system_code: Option<SystemCode>,
}

struct AuthIoError<'a> {
    message: &'a str,
    system_code: Option<SystemCode>,
}

impl IntoIoError for AuthIoError<'_> {
    fn io_error(&mut self) -> io::Error {
        match self.system_code {
            Some(code) => VfsError::from_system_code(
                ErrorKind::InvalidData,
                self.message,
                code.operating_system(),
                code.raw(),
            )
            .into_io_error(),
            None => io::Error::new(io::ErrorKind::InvalidData, self.message),
        }
    }
}

impl<'v> Object<'v> for AuthError {
    const NAME: &'v str = "AuthError";
    const MODULE: &'v str = "crypto";
    type Annex = AuthErrorAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder = match invalid_data_error_type(&mut builder) {
            Some(base) => builder.nominal_supertype(base),
            None => builder.nominal_supertype(TypeObject::DataError),
        };
        builder
            .get("code", |this, strand, out| {
                match this.annex().system_code {
                    Some(code) => store_system_code(strand, code, out),
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .get("paths", |_this, strand, out| {
                strand.tuple([Nil; 0], out);
                Ok(())
            })
    }

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<IoError>() {
            let annex = this.annex();
            request.provide::<IoError>(&mut AuthIoError {
                message: &annex.message,
                system_code: annex.system_code,
            })?;
        }
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message)
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<crypto.AuthError ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

/// Builds a `crypto.AuthError` (nominal subclass of `sys.InvalidDataError`).
#[cfg(not(target_os = "windows"))]
pub(crate) fn auth_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    message: impl Into<String>,
) -> Error<'v, 's> {
    let global = strand.state::<Tag>();
    Error::object_with_annex(
        strand,
        global.types.auth_error,
        AuthError,
        AuthErrorAnnex {
            message: message.into(),
            system_code: None,
        },
    )
}

/// Builds a `crypto.AuthError` on Windows, converting `NTSTATUS` to a tagged
/// Win32 [`SystemCode`] via `RtlNtStatusToDosError` when a mapping exists.
#[cfg(target_os = "windows")]
pub(crate) fn auth_error_with_ntstatus<'v, 's>(
    strand: &mut Strand<'v, 's>,
    message: impl Into<String>,
    status: i32,
) -> Error<'v, 's> {
    use dolang_vfs::target::OperatingSystem;
    use windows_sys::Win32::Foundation::{ERROR_MR_MID_NOT_FOUND, RtlNtStatusToDosError};
    let code = unsafe { RtlNtStatusToDosError(status) };
    let system_code = (code != ERROR_MR_MID_NOT_FOUND)
        .then_some(SystemCode::new(OperatingSystem::Windows, code as i32));
    let global = strand.state::<Tag>();
    Error::object_with_annex(
        strand,
        global.types.auth_error,
        AuthError,
        AuthErrorAnnex {
            message: message.into(),
            system_code,
        },
    )
}
