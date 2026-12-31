use crate::global::ErrorTag;

use dolang::runtime::value::fmt::Format;

use dolang::runtime::object::fmt;
use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Output, Result, Slot, Strand, Type, Value,
    object::TypeBuilder, unpack, with_instance,
};
use dolang_vfs::target::OperatingSystem;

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

#[derive(Default)]
pub(crate) struct CodeObject;

pub(crate) struct CodeAnnex {
    value: i64,
    operating_system: Option<OperatingSystem>,
}

pub(crate) struct CodeSpec {
    name: &'static str,
    module: &'static str,
    errno: bool,
    /// The system whose codes these are. A type without one is an abstract supertype.
    operating_system: Option<OperatingSystem>,
    value: fn(i32) -> i64,
    name_fn: fn(i64) -> Option<&'static str>,
    code_fn: fn(&str) -> Option<i32>,
    raw_fn: fn(i128) -> Option<i32>,
}

fn default_value(raw: i32) -> i64 {
    i64::from(raw)
}

fn no_name(_value: i64) -> Option<&'static str> {
    None
}

fn no_code(_name: &str) -> Option<i32> {
    None
}

fn default_raw(value: i128) -> Option<i32> {
    i32::try_from(value).ok()
}

pub(crate) static ERROR_CODE: CodeSpec = CodeSpec {
    name: "ErrorCode",
    module: "sys",
    errno: false,
    operating_system: None,
    value: default_value,
    name_fn: no_name,
    code_fn: no_code,
    raw_fn: default_raw,
};

pub(crate) static ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.unix",
    errno: true,
    operating_system: None,
    value: default_value,
    name_fn: no_name,
    code_fn: no_code,
    raw_fn: default_raw,
};

pub(crate) static FREEBSD_ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.freebsd",
    errno: true,
    operating_system: Some(OperatingSystem::FreeBsd),
    value: default_value,
    name_fn: |value| {
        i32::try_from(value)
            .ok()
            .and_then(|value| generated::FREEBSD_ERRNO_BY_CODE.get(&value).copied())
    },
    code_fn: |name| generated::FREEBSD_ERRNO_BY_NAME.get(name).copied(),
    raw_fn: default_raw,
};

pub(crate) static LINUX_ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.linux",
    errno: true,
    operating_system: Some(OperatingSystem::Linux),
    value: default_value,
    name_fn: |value| {
        i32::try_from(value)
            .ok()
            .and_then(|value| generated::LINUX_ERRNO_BY_CODE.get(&value).copied())
    },
    code_fn: |name| generated::LINUX_ERRNO_BY_NAME.get(name).copied(),
    raw_fn: default_raw,
};

pub(crate) static MACOS_ERRNO: CodeSpec = CodeSpec {
    name: "Errno",
    module: "sys.macos",
    errno: true,
    operating_system: Some(OperatingSystem::Macos),
    value: default_value,
    name_fn: |value| {
        i32::try_from(value)
            .ok()
            .and_then(|value| generated::MACOS_ERRNO_BY_CODE.get(&value).copied())
    },
    code_fn: |name| generated::MACOS_ERRNO_BY_NAME.get(name).copied(),
    raw_fn: default_raw,
};

pub(crate) static WIN_ERROR: CodeSpec = CodeSpec {
    name: "WinError",
    module: "sys.windows",
    errno: false,
    operating_system: Some(OperatingSystem::Windows),
    value: |raw| i64::from(raw as u32),
    name_fn: |value| {
        u32::try_from(value)
            .ok()
            .and_then(dolang_winterop::error::win_error_name)
    },
    code_fn: |name| dolang_winterop::error::win_error_code(name).map(|value| value as i32),
    raw_fn: |value| u32::try_from(value).ok().map(|value| value as i32),
};

pub(crate) fn system_code_name(
    operating_system: OperatingSystem,
    raw: i32,
) -> Option<&'static str> {
    match operating_system {
        OperatingSystem::FreeBsd => generated::FREEBSD_ERRNO_BY_CODE.get(&raw).copied(),
        OperatingSystem::Linux => generated::LINUX_ERRNO_BY_CODE.get(&raw).copied(),
        OperatingSystem::Macos => generated::MACOS_ERRNO_BY_CODE.get(&raw).copied(),
        OperatingSystem::Windows => dolang_winterop::error::win_error_name(raw as u32),
        _ => None,
    }
}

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
        let value = value
            .as_int(strand)
            .and_then(spec.raw_fn)
            .ok_or_else(|| Error::value(strand, "system error code is out of range"))?;
        let operating_system = spec
            .operating_system
            .ok_or_else(|| Error::type_error(strand, "not instantiable"))?;
        create(strand, this, operating_system, value, out);
        Ok(())
    }

    fn type_index<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let spec = *this.annex(strand);
        let Some(operating_system) = spec.operating_system else {
            return Err(Error::type_error(strand, "indexing not supported"));
        };
        let name = index
            .as_sym(strand)
            .ok_or_else(|| Error::type_error(strand, "expected `Sym`"))?;
        let raw = (spec.code_fn)(name.as_str(strand)).ok_or_else(|| Error::index(strand))?;
        create(strand, this, operating_system, raw, out);
        Ok(())
    }

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let spec = *builder.type_annex();
        builder = builder
            .module(spec.module)
            .name(spec.name)
            .is_abstract(spec.operating_system.is_none())
            .get("value", |this, strand, out| {
                strand.store(out, this.annex().value);
                Ok(())
            });
        if spec.errno {
            let linux = builder.sym("LINUX");
            let macos = builder.sym("MACOS");
            let freebsd = builder.sym("FREEBSD");
            builder = builder.get("os", move |this, strand, out| {
                let os = match this.annex().operating_system {
                    Some(OperatingSystem::FreeBsd) => freebsd,
                    Some(OperatingSystem::Linux) => linux,
                    Some(OperatingSystem::Macos) => macos,
                    Some(OperatingSystem::Windows) | None => unreachable!("invalid errno OS"),
                    Some(_) => {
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
        builder
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let spec = *this.ty(strand).annex(strand);
        if let Some(name) = (spec.name_fn)(this.annex().value) {
            fmt!(strand, w, "{}", name)
        } else {
            fmt!(strand, w, "{}", this.annex().value)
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
    operating_system: OperatingSystem,
    raw: i32,
    out: impl Output<'v>,
) {
    let spec = *ty.annex(strand);
    ty.create_with_annex(
        strand,
        CodeObject,
        CodeAnnex {
            value: (spec.value)(raw),
            operating_system: spec.errno.then_some(operating_system),
        },
        out,
    );
}

pub(crate) fn create_system_code<'v, 's>(
    strand: &mut Strand<'v, 's>,
    operating_system: OperatingSystem,
    raw: i32,
    out: impl Output<'v>,
) {
    let global = strand.force_state::<ErrorTag>();
    match operating_system {
        OperatingSystem::FreeBsd => create(
            strand,
            global.types.freebsd_errno,
            operating_system,
            raw,
            out,
        ),
        OperatingSystem::Linux => {
            create(strand, global.types.linux_errno, operating_system, raw, out)
        }
        OperatingSystem::Macos => {
            create(strand, global.types.macos_errno, operating_system, raw, out)
        }
        OperatingSystem::Windows => {
            create(strand, global.types.win_error, operating_system, raw, out)
        }
        _ => {}
    }
}

pub(crate) fn extract_system_code<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Option<(OperatingSystem, i32)> {
    let global = strand.try_state::<ErrorTag>()?;
    if let Some(value) = global.types.freebsd_errno.cast(value) {
        return with_instance!(strand, value, |value| {
            Some((OperatingSystem::FreeBsd, value.annex().value as i32))
        });
    }
    if let Some(value) = global.types.linux_errno.cast(value) {
        return with_instance!(strand, value, |value| {
            Some((OperatingSystem::Linux, value.annex().value as i32))
        });
    }
    if let Some(value) = global.types.macos_errno.cast(value) {
        return with_instance!(strand, value, |value| {
            Some((OperatingSystem::Macos, value.annex().value as i32))
        });
    }
    if let Some(value) = global.types.win_error.cast(value) {
        return with_instance!(strand, value, |value| {
            Some((OperatingSystem::Windows, value.annex().value as u32 as i32))
        });
    }
    None
}
