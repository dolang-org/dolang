use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::crypto::ed25519::{PrivateKey, PublicKey};

pub(crate) struct Types<'v> {
    pub(crate) ed25519_public_key: Type<'v, PublicKey>,
    pub(crate) ed25519_private_key: Type<'v, PrivateKey>,
}

pub(crate) struct Syms<'v> {
    pub(crate) format: Sym<'v, 'v>,
    pub(crate) raw: Sym<'v, 'v>,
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
                ed25519_public_key: builder.register_type(),
                ed25519_private_key: builder.register_type(),
            },
            syms: Syms {
                format: builder.sym("format"),
                raw: builder.sym("RAW"),
            },
        }
    }
}
