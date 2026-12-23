//! Stands in for TCP in the browser, which has no sockets: the types exist, and
//! every function that would open a socket raises.

use dolang::runtime::{
    Error, Object, State, Type,
    object::TypeBuilder,
    value::TypeObject,
    vm::{ModuleBuilder, Register},
};

use crate::{base::BaseStream, global::Global};

/// Defines native types with no members, all in one module.
macro_rules! types {
    ($module:literal, $($name:ident: $super:expr),+ $(,)?) => {
        $(
            pub(crate) struct $name;

            impl<'v> Object<'v> for $name {
                const NAME: &'v str = stringify!($name);
                const MODULE: &'v str = $module;
                type Annex = ();
                type Type = ();
                type TypeAnnex = ();

                fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
                    match $super {
                        Some(supertype) => builder.supertype(supertype),
                        None => builder,
                    }
                }
            }
        )+
    };
}

pub(crate) use types;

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
