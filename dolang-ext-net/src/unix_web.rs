//! Stands in for Unix sockets in the browser, as `tcp_web.rs` does for TCP.

use dolang::runtime::{
    Error, Object, State, Type,
    object::TypeBuilder,
    value::TypeObject,
    vm::{ModuleBuilder, Register},
};

use crate::{base::BaseStream, global::Global, tcp::types};

types!(
    "net.unix",
    Stream: Some(TypeObject::Io),
    Listener: Some(TypeObject::Iter),
    Accepted: None::<TypeObject>,
    Addr: None::<TypeObject>,
    Cred: None::<TypeObject>,
);

pub(crate) struct Unix<'v> {
    stream: Type<'v, Stream>,
    listener: Type<'v, Listener>,
    accepted: Type<'v, Accepted>,
    addr: Type<'v, Addr>,
    cred: Type<'v, Cred>,
}

impl<'v> Unix<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, base: Type<'v, BaseStream>) -> Self {
        Self {
            stream: builder
                .build_type::<Stream>((), ())
                .nominal_supertype(base)
                .build(),
            listener: builder.register_type(),
            accepted: builder.register_type(),
            addr: builder.register_type(),
            cred: builder.register_type(),
        }
    }
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let mut module = module
        .value("Stream", global.unix.stream)
        .value("Listener", global.unix.listener)
        .value("Accepted", global.unix.accepted)
        .value("Addr", global.unix.addr)
        .value("Cred", global.unix.cred);
    for name in ["connect", "listen"] {
        module = module.function(name, async move |strand, _args, _out| {
            Err(Error::unsupported(strand, "sockets in the browser"))
        });
    }
    module
}
