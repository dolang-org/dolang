use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::uuid::{guid::Guid, module::Uuid};

pub(crate) struct Types<'v> {
    pub(crate) uuid: Type<'v, Uuid>,
    pub(crate) guid: Type<'v, Guid>,
}

pub(crate) struct Syms<'v> {
    pub(crate) ncs: Sym<'v, 'v>,
    pub(crate) rfc4122: Sym<'v, 'v>,
    pub(crate) microsoft: Sym<'v, 'v>,
    pub(crate) future: Sym<'v, 'v>,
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
                uuid: builder.register_type(),
                guid: builder.register_type(),
            },
            syms: Syms {
                ncs: builder.sym("NCS"),
                rfc4122: builder.sym("RFC4122"),
                microsoft: builder.sym("MICROSOFT"),
                future: builder.sym("FUTURE"),
            },
        }
    }
}
