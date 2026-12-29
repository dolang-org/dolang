//! What sets one kind of connection apart from another, such as TCP from Unix
//! sockets.

use std::io;

use dolang::runtime::{Type, object::TypeBuilder, vm::Register};

use crate::net::{
    base::BaseStream,
    global::Global,
    listener::{Accept, Accepted, Listener},
    stream::{Stream, Transport},
};

/// A kind of connection, giving its module's names and its own members to the
/// native types in [`stream`](crate::net::stream) and [`listener`](crate::net::listener).
pub(crate) trait Family: Sized + 'static {
    const MODULE: &'static str;
    const STREAM: &'static str;
    const LISTENER: &'static str;
    type Stream: Transport;
    type Listener: Accept<Stream = Self::Stream, Peer = Self::Peer>;
    /// Where a listener listens.
    type Address: 'static;
    /// What accepting a connection tells about its other end.
    type Peer: Clone + 'static;
    /// Dropped once a listener stops accepting.
    type Bound: 'static;
    /// State for the members only this family's streams have.
    type Extra: 'static;

    fn types<'a, 'v>(global: &'a Global<'v>) -> &'a Types<'v, Self>;

    fn extra(stream: &Self::Stream, peer: Self::Peer) -> io::Result<Self::Extra>;

    fn stream_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Stream<Self>>,
    ) -> TypeBuilder<'v, 'a, Stream<Self>>;

    fn listener_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Listener<Self>>,
    ) -> TypeBuilder<'v, 'a, Listener<Self>>;

    fn accepted_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Accepted<Self>>,
    ) -> TypeBuilder<'v, 'a, Accepted<Self>>;
}

pub(crate) struct Types<'v, F: Family> {
    pub(crate) stream: Type<'v, Stream<F>>,
    pub(crate) listener: Type<'v, Listener<F>>,
    pub(crate) accepted: Type<'v, Accepted<F>>,
}

impl<'v, F: Family> Types<'v, F> {
    /// Registers the types. `base` is `net.Stream` for a family that provides
    /// all of its members.
    pub(crate) fn new(builder: &mut Register<'v>, base: Option<Type<'v, BaseStream>>) -> Self {
        let mut stream = builder.build_type::<Stream<F>>((), ());
        if let Some(base) = base {
            stream = stream.nominal_supertype(base);
        }
        Self {
            stream: stream.build(),
            listener: builder.register_type(),
            accepted: builder.register_type(),
        }
    }
}
