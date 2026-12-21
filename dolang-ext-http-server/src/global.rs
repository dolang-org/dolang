use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::{
    net::{Accepted, Listener},
    server::{Admitted, Connection, Request, Response},
};

pub(crate) struct Types<'v> {
    pub(crate) listener: Type<'v, Listener>,
    pub(crate) accepted: Type<'v, Accepted>,
    pub(crate) connection: Type<'v, Connection>,
    pub(crate) admitted: Type<'v, Admitted>,
    pub(crate) request: Type<'v, Request>,
    pub(crate) response: Type<'v, Response>,
}

pub(crate) struct Syms<'v> {
    pub(crate) host: Sym<'v, 'v>,
    pub(crate) port: Sym<'v, 'v>,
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
        Self {
            types: Types {
                listener: builder.register_type(),
                accepted: builder.register_type(),
                connection: builder.register_type(),
                admitted: builder.register_type(),
                request: builder.register_type(),
                response: builder.register_type(),
            },
            syms: Syms {
                host: builder.sym("host"),
                port: builder.sym("port"),
            },
        }
    }
}
