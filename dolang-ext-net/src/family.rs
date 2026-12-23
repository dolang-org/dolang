//! What sets one kind of socket apart from another, such as TCP from Unix.

use std::io;

use dolang::runtime::{Result, Slot, Strand, Type, object::TypeBuilder, vm::Register};

use crate::{
    base::BaseStream,
    global::Global,
    listener::{Accept, Accepted, Listener},
    stream::{Stream, Transport},
};

/// A kind of socket, giving its module's names and its own members to the
/// native types in [`stream`](crate::stream) and [`listener`](crate::listener).
pub(crate) trait Family: Sized + 'static {
    const MODULE: &'static str;
    const STREAM: &'static str;
    const LISTENER: &'static str;
    type Stream: Transport;
    type Listener: Accept<Stream = Self::Stream, Addr = Self::Addr>;
    type Addr: Clone + 'static;
    /// Dropped once a listener stops accepting.
    type Bound: 'static;
    /// State for the members only this family's streams have.
    type Extra: Default + 'static;

    fn types<'a, 'v>(global: &'a Global<'v>) -> &'a Types<'v, Self>;

    fn local_addr(stream: &Self::Stream) -> io::Result<Self::Addr>;

    fn create_addr<'v, 's>(
        strand: &mut Strand<'v, 's>,
        addr: &Self::Addr,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn stream_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Stream<Self>>,
    ) -> TypeBuilder<'v, 'a, Stream<Self>>;
}

pub(crate) struct Types<'v, F: Family> {
    pub(crate) stream: Type<'v, Stream<F>>,
    pub(crate) listener: Type<'v, Listener<F>>,
    pub(crate) accepted: Type<'v, Accepted<F>>,
}

impl<'v, F: Family> Types<'v, F> {
    pub(crate) fn new(builder: &mut Register<'v>, base: Type<'v, BaseStream>) -> Self {
        Self {
            stream: builder
                .build_type::<Stream<F>>((), ())
                .nominal_supertype(base)
                .build(),
            listener: builder.register_type(),
            accepted: builder.register_type(),
        }
    }
}
