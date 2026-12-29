use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::http_server::server::{Admitted, Connection, Request, Response};

pub(crate) struct Types<'v> {
    pub(crate) connection: Type<'v, Connection>,
    pub(crate) admitted: Type<'v, Admitted>,
    pub(crate) request: Type<'v, Request>,
    pub(crate) response: Type<'v, Response>,
}

pub(crate) struct Syms<'v> {
    pub(crate) tls: Sym<'v, 'v>,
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
                connection: builder.register_type(),
                admitted: builder.register_type(),
                request: builder.register_type(),
                response: builder.register_type(),
            },
            syms: Syms {
                tls: builder.sym("tls"),
            },
        }
    }
}
