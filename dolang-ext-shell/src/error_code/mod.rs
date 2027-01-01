use crate::global::ErrorTag;

use dolang::runtime::value::fmt::Format;

use dolang::runtime::object::fmt;
use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Output, Result, Slot, Strand, Type, Value,
    object::TypeBuilder, unpack, value::Nil, with_instance,
};
use dolang_vfs::{error::SystemCode, target::OperatingSystem};

#[derive(Default)]
pub(crate) struct CodeObject;

pub(crate) struct CodeAnnex {
    code: SystemCode,
}

pub(crate) struct CodeSpec {
    name: &'static str,
    module: &'static str,
    /// `true` for the `Errno` hierarchy (adds the `.os` getter).
    errno: bool,
    /// `true` for `NtStatus` (adds the `.win_error()` method).
    nt_status: bool,
    /// Constructs a concrete code from an integer; `None` marks an abstract supertype.
    make: Option<fn(i128) -> Option<SystemCode>>,
    lookup: fn(&str) -> Option<SystemCode>,
}

fn code_value(code: SystemCode) -> i64 {
    match code {
        SystemCode::LinuxErrno(value)
        | SystemCode::FreeBsdErrno(value)
        | SystemCode::MacosErrno(value) => i64::from(value),
        SystemCode::WinError(value) | SystemCode::NtStatus(value) => i64::from(value),
        _ => 0,
    }
}

fn no_lookup(_name: &str) -> Option<SystemCode> {
    None
}

pub(crate) static ERROR_CODE: CodeSpec = CodeSpec {
    name: "ErrorCode",
    module: "sys",
    errno: false,
    nt_status: false,
    make: None,
    lookup: no_lookup,
};

pub(crate) static ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.unix",
    errno: true,
    nt_status: false,
    make: None,
    lookup: no_lookup,
};

pub(crate) static FREEBSD_ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.freebsd",
    errno: true,
    nt_status: false,
    make: Some(|value| i32::try_from(value).ok().map(SystemCode::FreeBsdErrno)),
    lookup: SystemCode::from_freebsd_name,
};

pub(crate) static LINUX_ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.linux",
    errno: true,
    nt_status: false,
    make: Some(|value| i32::try_from(value).ok().map(SystemCode::LinuxErrno)),
    lookup: SystemCode::from_linux_name,
};

pub(crate) static MACOS_ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.macos",
    errno: true,
    nt_status: false,
    make: Some(|value| i32::try_from(value).ok().map(SystemCode::MacosErrno)),
    lookup: SystemCode::from_macos_name,
};

pub(crate) static WIN_ERROR: CodeSpec = CodeSpec {
    name: "WinError",
    module: "sys.windows",
    errno: false,
    nt_status: false,
    make: Some(|value| u32::try_from(value).ok().map(SystemCode::WinError)),
    lookup: SystemCode::from_win_error_name,
};

pub(crate) static NT_STATUS: CodeSpec = CodeSpec {
    name: "NtStatus",
    module: "sys.windows",
    errno: false,
    nt_status: true,
    make: Some(|value| u32::try_from(value).ok().map(SystemCode::NtStatus)),
    lookup: SystemCode::from_nt_status_name,
};

impl<'v> Object<'v> for CodeObject {
    const NAME: &'v str = "ErrorCode";
    const MODULE: &'v str = "sys";
    type Annex = CodeAnnex;
    type Type = ();
    type TypeAnnex = &'static CodeSpec;

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let spec = *this.annex(strand);
        unpack!(strand, args => value);
        let make = spec
            .make
            .ok_or_else(|| Error::type_error(strand, "not instantiable"))?;
        let code = value
            .as_int(strand)
            .and_then(make)
            .ok_or_else(|| Error::value(strand, "system error code is out of range"))?;
        create(strand, this, code, out);
        Ok(())
    }

    fn type_index<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let spec = *this.annex(strand);
        if spec.make.is_none() {
            return Err(Error::type_error(strand, "indexing not supported"));
        }
        let name = index
            .as_sym(strand)
            .ok_or_else(|| Error::type_error(strand, "expected `Sym`"))?;
        let code = (spec.lookup)(name.as_str(strand)).ok_or_else(|| Error::index(strand))?;
        create(strand, this, code, out);
        Ok(())
    }

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let spec = *builder.type_annex();
        builder = builder
            .module(spec.module)
            .name(spec.name)
            .is_abstract(spec.make.is_none())
            .get("value", |this, strand, out| {
                strand.store(out, code_value(this.annex().code));
                Ok(())
            });
        if spec.errno {
            let linux = builder.sym("LINUX");
            let macos = builder.sym("MACOS");
            let freebsd = builder.sym("FREEBSD");
            builder = builder.get("os", move |this, strand, out| {
                let os = match this.annex().code.operating_system() {
                    OperatingSystem::FreeBsd => freebsd,
                    OperatingSystem::Linux => linux,
                    OperatingSystem::Macos => macos,
                    OperatingSystem::Windows => unreachable!("invalid errno OS"),
                    _ => {
                        return Err(Error::unsupported(
                            strand,
                            "this errno operating system is not representable",
                        ));
                    }
                };
                strand.store(out, os);
                Ok(())
            });
        }
        if spec.nt_status {
            builder = builder.method("win_error", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let win_error = this.annex().code.win_error();
                match win_error {
                    Some(code) => create_system_code(strand, SystemCode::WinError(code), out),
                    None => strand.store(out, Nil),
                }
                Ok(())
            });
        }
        builder
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let code = this.annex().code;
        if let Some(name) = code.name() {
            fmt!(strand, w, "{}", name)
        } else {
            fmt!(strand, w, "{}", code_value(code))
        }
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<{}.{} ", this.type_module(), this.type_name())?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

fn create<'v, 's>(
    strand: &mut Strand<'v, 's>,
    ty: Type<'v, CodeObject>,
    code: SystemCode,
    out: impl Output<'v>,
) {
    ty.create_with_annex(strand, CodeObject, CodeAnnex { code }, out);
}

pub(crate) fn create_system_code<'v, 's>(
    strand: &mut Strand<'v, 's>,
    code: SystemCode,
    out: impl Output<'v>,
) {
    let global = strand.force_state::<ErrorTag>();
    match code {
        SystemCode::FreeBsdErrno(_) => create(strand, global.types.freebsd_errno, code, out),
        SystemCode::LinuxErrno(_) => create(strand, global.types.linux_errno, code, out),
        SystemCode::MacosErrno(_) => create(strand, global.types.macos_errno, code, out),
        SystemCode::WinError(_) => create(strand, global.types.win_error, code, out),
        SystemCode::NtStatus(_) => create(strand, global.types.nt_status, code, out),
        _ => {}
    }
}

pub(crate) fn extract_system_code<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Option<SystemCode> {
    let global = strand.try_state::<ErrorTag>()?;
    for ty in [
        global.types.freebsd_errno,
        global.types.linux_errno,
        global.types.macos_errno,
        global.types.win_error,
        global.types.nt_status,
    ] {
        if let Some(instance) = ty.cast(value) {
            return with_instance!(strand, instance, |instance| Some(instance.annex().code));
        }
    }
    None
}
