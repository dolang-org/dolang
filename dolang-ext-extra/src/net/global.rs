use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};
use dolang_ext_shell::{SysErrorObject, SysErrorType, register_sys_error};

use crate::net::{
    addr::{Ip4Addr, Ip6Addr, IpAddr},
    base::BaseStream,
    sock_addr::SockAddr,
    tcp::Tcp,
    unix::Unix,
    windows::Windows,
};

/// `net.ResolveError`, for a failed lookup no other `sys.Error` class fits.
pub(crate) struct ResolveError;

impl<'v> SysErrorType<'v> for ResolveError {
    const NAME: &'v str = "ResolveError";
    const MODULE: &'v str = "net";
}

pub(crate) struct Types<'v> {
    pub(crate) ip: Type<'v, IpAddr>,
    pub(crate) ip4: Type<'v, Ip4Addr>,
    pub(crate) ip6: Type<'v, Ip6Addr>,
    pub(crate) sock: Type<'v, SockAddr>,
    pub(crate) stream: Type<'v, BaseStream>,
    pub(crate) resolve_error: Type<'v, SysErrorObject<ResolveError>>,
}

pub(crate) struct Syms<'v> {
    pub(crate) scope: Sym<'v, 'v>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
    pub(crate) syms: Syms<'v>,
    pub(crate) tcp: Tcp<'v>,
    pub(crate) unix: Unix<'v>,
    pub(crate) windows: Windows<'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        let ip = builder.register_type();
        let stream = builder.register_type();
        Self {
            types: Types {
                ip,
                ip4: builder
                    .build_type::<Ip4Addr>((), ())
                    .nominal_supertype(ip)
                    .build(),
                ip6: builder
                    .build_type::<Ip6Addr>((), ())
                    .nominal_supertype(ip)
                    .build(),
                sock: builder.register_type(),
                stream,
                resolve_error: register_sys_error(builder),
            },
            syms: Syms {
                scope: builder.sym("scope"),
            },
            tcp: Tcp::new(builder, stream),
            unix: Unix::new(builder, stream),
            windows: Windows::new(builder),
        }
    }
}
