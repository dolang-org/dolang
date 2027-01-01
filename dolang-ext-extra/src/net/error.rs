//! `net.ResolveError`.

use std::io;

use dolang::runtime::{
    AllocExt, Instance, Object, Result, Strand,
    io::{IntoIoError, IoError},
    object::{Request, TypeBuilder, fmt},
    value::{Nil, TypeObject, fmt::Format},
};
use dolang_ext_shell::{SysErrorType, store_system_code, sys_error_type};
use dolang_vfs::error::{Error as VfsError, ErrorKind, SystemCode};

/// `net.ResolveError`, a subclass of `sys.Error` for a host name that can't
/// be resolved.
pub(crate) struct ResolveError;

pub(crate) struct ResolveErrorAnnex {
    message: String,
    system_code: Option<SystemCode>,
}

struct ResolveIoError<'a> {
    annex: &'a ResolveErrorAnnex,
}

impl IntoIoError for ResolveIoError<'_> {
    fn io_error(&mut self) -> io::Error {
        match self.annex.system_code {
            Some(code) => VfsError::from_system_code(
                ErrorKind::Other,
                self.annex.message.clone(),
                code.operating_system(),
                code.raw(),
            )
            .into_io_error(),
            None => io::Error::other(self.annex.message.clone()),
        }
    }
}

impl<'v> Object<'v> for ResolveError {
    const NAME: &'v str = "ResolveError";
    const MODULE: &'v str = "net";
    type Annex = ResolveErrorAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder = match sys_error_type(&mut builder, SysErrorType::Error) {
            Some(base) => builder.nominal_supertype(base),
            None => builder.nominal_supertype(TypeObject::RuntimeError),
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
            request.provide::<IoError>(&mut ResolveIoError {
                annex: &this.annex(),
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
        fmt!(strand, w, "<net.ResolveError ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

/// Raises a failure of host name resolution: the `sys` class that fits the
/// `io::Error` if there is one, or else `net.ResolveError`.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn resolve_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: dolang::runtime::State<'v, crate::net::global::Global<'v>>,
    error: io::Error,
) -> dolang::runtime::Error<'v, 's> {
    use dolang_ext_shell::ErrorExt as _;

    let error = VfsError::from(error);
    if error.kind() != ErrorKind::Other {
        return error.into_sys(strand);
    }
    dolang::runtime::Error::object_with_annex(
        strand,
        global.types.resolve_error,
        ResolveError,
        ResolveErrorAnnex {
            message: error.message().to_owned(),
            system_code: error.system_code(),
        },
    )
}
