//! Stands in for TCP in the browser, which has no sockets: the types exist, and
//! every function that would open a socket raises.

use dolang::runtime::{
    Error, State, Type,
    value::TypeObject,
    vm::{ModuleBuilder, Register},
};

use crate::net::{base::BaseStream, global::Global, unsupported::types};

types!(
    "net",
    TcpStream: Some(TypeObject::Io),
    TcpListener: Some(TypeObject::Iter),
    Accepted: None::<TypeObject>,
);

pub(crate) struct Tcp<'v> {
    stream: Type<'v, TcpStream>,
    listener: Type<'v, TcpListener>,
    accepted: Type<'v, Accepted>,
}

impl<'v> Tcp<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, base: Type<'v, BaseStream>) -> Self {
        Self {
            stream: builder
                .build_type::<TcpStream>((), ())
                .nominal_supertype(base)
                .build(),
            listener: builder.register_type(),
            accepted: builder.register_type(),
        }
    }
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let mut module = module
        .value("TcpStream", global.tcp.stream)
        .value("TcpListener", global.tcp.listener)
        .value("Accepted", global.tcp.accepted);
    for name in ["connect", "listen", "resolve", "wait_port"] {
        module = module.function(name, async move |strand, _args, _out| {
            Err(Error::unsupported(strand, "sockets in the browser"))
        });
    }
    module
}
