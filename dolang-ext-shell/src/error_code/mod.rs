use crate::global::ErrorTag;

use std::marker::PhantomData;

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

pub(crate) struct ErrorCode;
pub(crate) struct Errno;
pub(crate) struct FreeBsdErrno;
pub(crate) struct LinuxErrno;
pub(crate) struct MacosErrno;
pub(crate) struct WinError;

pub(crate) struct CodeObject<T>(PhantomData<T>);

impl<T> Default for CodeObject<T> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

pub(crate) struct CodeAnnex {
    value: i64,
    operating_system: Option<OperatingSystem>,
}

trait CodeType<'v>: Sized + 'v {
    const NAME: &'v str;
    const MODULE: &'v str;
    const ERRNO: bool = false;
    /// The system whose codes these are. A type without one is an abstract supertype.
    const OPERATING_SYSTEM: Option<OperatingSystem> = None;

    fn value(raw: i32) -> i64 {
        i64::from(raw)
    }

    fn name(_value: i64) -> Option<&'static str> {
        None
    }

    fn code(_name: &str) -> Option<i32> {
        None
    }

    fn raw(value: i128) -> Option<i32> {
        i32::try_from(value).ok()
    }
}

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

impl<'v, T: CodeType<'v>> Object<'v> for CodeObject<T> {
    const NAME: &'v str = T::NAME;
    const MODULE: &'v str = T::MODULE;
    const ABSTRACT: bool = T::OPERATING_SYSTEM.is_none();
    type Annex = CodeAnnex;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => value);
        let value = value
            .as_int(strand)
            .and_then(T::raw)
            .ok_or_else(|| Error::value(strand, "system error code is out of range"))?;
        let operating_system =
            T::OPERATING_SYSTEM.ok_or_else(|| Error::type_error(strand, "not instantiable"))?;
        create(strand, this, operating_system, value, out);
        Ok(())
    }

    fn type_index<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let Some(operating_system) = T::OPERATING_SYSTEM else {
            return Err(Error::type_error(strand, "indexing not supported"));
        };
        let name = index
            .as_sym(strand)
            .ok_or_else(|| Error::type_error(strand, "expected `Sym`"))?;
        let raw = T::code(name.as_str(strand)).ok_or_else(|| Error::index(strand))?;
        create(strand, this, operating_system, raw, out);
        Ok(())
    }

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder = builder.get("value", |this, strand, out| {
            strand.store(out, this.annex().value);
            Ok(())
        });
        if T::ERRNO {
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
        if let Some(name) = T::name(this.annex().value) {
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
        fmt!(strand, w, "<{}.{} ", T::MODULE, T::NAME)?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

impl<'v> CodeType<'v> for ErrorCode {
    const NAME: &'v str = "ErrorCode";
    const MODULE: &'v str = "sys";
}

impl<'v> CodeType<'v> for Errno {
    const NAME: &'v str = "Errno";
    const MODULE: &'v str = "sys.unix";
    const ERRNO: bool = true;
}

impl<'v> CodeType<'v> for FreeBsdErrno {
    const NAME: &'v str = "Errno";
    const MODULE: &'v str = "sys.freebsd";
    const ERRNO: bool = true;
    const OPERATING_SYSTEM: Option<OperatingSystem> = Some(OperatingSystem::FreeBsd);

    fn name(value: i64) -> Option<&'static str> {
        i32::try_from(value)
            .ok()
            .and_then(|value| generated::FREEBSD_ERRNO_BY_CODE.get(&value).copied())
    }

    fn code(name: &str) -> Option<i32> {
        generated::FREEBSD_ERRNO_BY_NAME.get(name).copied()
    }
}

impl<'v> CodeType<'v> for LinuxErrno {
    const NAME: &'v str = "Errno";
    const MODULE: &'v str = "sys.linux";
    const ERRNO: bool = true;
    const OPERATING_SYSTEM: Option<OperatingSystem> = Some(OperatingSystem::Linux);

    fn name(value: i64) -> Option<&'static str> {
        i32::try_from(value)
            .ok()
            .and_then(|value| generated::LINUX_ERRNO_BY_CODE.get(&value).copied())
    }

    fn code(name: &str) -> Option<i32> {
        generated::LINUX_ERRNO_BY_NAME.get(name).copied()
    }
}

impl<'v> CodeType<'v> for MacosErrno {
    const NAME: &'v str = "Errno";
    const MODULE: &'v str = "sys.macos";
    const ERRNO: bool = true;
    const OPERATING_SYSTEM: Option<OperatingSystem> = Some(OperatingSystem::Macos);

    fn name(value: i64) -> Option<&'static str> {
        i32::try_from(value)
            .ok()
            .and_then(|value| generated::MACOS_ERRNO_BY_CODE.get(&value).copied())
    }

    fn code(name: &str) -> Option<i32> {
        generated::MACOS_ERRNO_BY_NAME.get(name).copied()
    }
}

impl<'v> CodeType<'v> for WinError {
    const NAME: &'v str = "WinError";
    const MODULE: &'v str = "sys.windows";
    const OPERATING_SYSTEM: Option<OperatingSystem> = Some(OperatingSystem::Windows);

    fn value(raw: i32) -> i64 {
        i64::from(raw as u32)
    }

    fn name(value: i64) -> Option<&'static str> {
        u32::try_from(value)
            .ok()
            .and_then(dolang_winterop::error::win_error_name)
    }

    fn code(name: &str) -> Option<i32> {
        dolang_winterop::error::win_error_code(name).map(|value| value as i32)
    }

    fn raw(value: i128) -> Option<i32> {
        u32::try_from(value).ok().map(|value| value as i32)
    }
}

fn create<'v, 's, T: CodeType<'v>>(
    strand: &mut Strand<'v, 's>,
    ty: Type<'v, CodeObject<T>>,
    operating_system: OperatingSystem,
    raw: i32,
    out: impl Output<'v>,
) {
    ty.create_with_annex(
        strand,
        CodeObject::default(),
        CodeAnnex {
            value: T::value(raw),
            operating_system: T::ERRNO.then_some(operating_system),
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
