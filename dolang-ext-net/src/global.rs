use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::{
    addr::{Ip4Addr, Ip6Addr, IpAddr},
    sock_addr::SockAddr,
};

pub(crate) struct Types<'v> {
    pub(crate) ip: Type<'v, IpAddr>,
    pub(crate) ip4: Type<'v, Ip4Addr>,
    pub(crate) ip6: Type<'v, Ip6Addr>,
    pub(crate) sock: Type<'v, SockAddr>,
}

pub(crate) struct Syms<'v> {
    pub(crate) scope: Sym<'v, 'v>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
    pub(crate) syms: Syms<'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        let ip = builder.register_type();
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
            },
            syms: Syms {
                scope: builder.sym("scope"),
            },
        }
    }
}
