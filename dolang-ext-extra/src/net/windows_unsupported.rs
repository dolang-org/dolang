//! Stands in for named pipes outside Windows.

use dolang::runtime::{
    Error, State, Type,
    value::TypeObject,
    vm::{ModuleBuilder, Register},
};

use crate::net::{global::Global, unsupported::types};

types!(
    "net.windows",
    Pipe: Some(TypeObject::Io),
    Listener: Some(TypeObject::Iter),
    Accepted: None::<TypeObject>,
);

pub(crate) struct Windows<'v> {
    pipe: Type<'v, Pipe>,
    listener: Type<'v, Listener>,
    accepted: Type<'v, Accepted>,
}

impl<'v> Windows<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            pipe: builder.register_type(),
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
        .value("Pipe", global.windows.pipe)
        .value("Listener", global.windows.listener)
        .value("Accepted", global.windows.accepted);
    for name in ["connect", "listen"] {
        module = module.function(name, async move |strand, _args, _out| {
            Err(Error::unsupported(strand, "named pipes outside Windows"))
        });
    }
    module
}
