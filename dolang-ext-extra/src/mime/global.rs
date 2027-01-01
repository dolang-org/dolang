use dolang::runtime::{
    Type,
    vm::{Register, StateTag},
};

use crate::mime::module::ExtList;

pub(crate) struct Types<'v> {
    pub(crate) ext_list: Type<'v, ExtList>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            types: Types {
                ext_list: builder.register_type(),
            },
        }
    }
}
