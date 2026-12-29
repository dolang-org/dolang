//! Windows named pipes, as the `net.windows` module.

mod name;
mod pipe;

use std::io;

use dolang::runtime::{
    AllocExt as _, Error, Result, Slot, State, Strand, Sym, Value,
    io::IoResultExt as _,
    object::TypeBuilder,
    unpack,
    vm::{ModuleBuilder, Register},
};
use windows_sys::Win32::Storage::FileSystem::{
    SECURITY_ANONYMOUS, SECURITY_DELEGATION, SECURITY_IDENTIFICATION, SECURITY_IMPERSONATION,
};

use self::pipe::{Instances, Pipe};
use crate::net::{
    family::{Family, Types},
    global::Global,
    listener::{self, Accepted, Listener},
    require_network,
    stream::{self, Stream},
};

/// Idle instances a listener keeps by default. Each is a kernel object.
const BACKLOG: usize = 4;

/// Most idle instances a listener may keep.
const MAX_BACKLOG: i128 = 255;

/// Named pipes, as `net.windows` exposes them.
pub(crate) struct PipeFamily;

impl Family for PipeFamily {
    const MODULE: &'static str = "net.windows";
    const STREAM: &'static str = "Pipe";
    const LISTENER: &'static str = "Listener";
    type Stream = Pipe;
    type Listener = Instances;
    /// The pipe's full name.
    type Address = String;
    type Peer = ();
    type Bound = ();
    type Extra = ();

    fn types<'a, 'v>(global: &'a Global<'v>) -> &'a Types<'v, Self> {
        &global.windows.types
    }

    fn extra(_stream: &Pipe, _peer: ()) -> io::Result<()> {
        Ok(())
    }

    fn stream_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Stream<Self>>,
    ) -> TypeBuilder<'v, 'a, Stream<Self>> {
        builder
    }

    fn listener_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Listener<Self>>,
    ) -> TypeBuilder<'v, 'a, Listener<Self>> {
        builder.get("name", |this, strand, out| {
            strand.store(out, this.annex().address().as_str());
            Ok(())
        })
    }

    fn accepted_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Accepted<Self>>,
    ) -> TypeBuilder<'v, 'a, Accepted<Self>> {
        builder
    }
}

pub(crate) struct Windows<'v> {
    types: Types<'v, PipeFamily>,
    syms: Syms<'v>,
}

#[derive(Clone, Copy)]
struct Syms<'v> {
    impersonate: Sym<'v, 'v>,
    anonymous: Sym<'v, 'v>,
    identification: Sym<'v, 'v>,
    impersonation: Sym<'v, 'v>,
    delegation: Sym<'v, 'v>,
    backlog: Sym<'v, 'v>,
    sec_desc: Sym<'v, 'v>,
    remote: Sym<'v, 'v>,
}

impl<'v> Windows<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            // A pipe has no half-close, so it isn't a `net.Stream`.
            types: Types::new(builder, None),
            syms: Syms {
                impersonate: builder.sym("impersonate"),
                anonymous: builder.sym("ANONYMOUS"),
                identification: builder.sym("IDENTIFICATION"),
                impersonation: builder.sym("IMPERSONATION"),
                delegation: builder.sym("DELEGATION"),
                backlog: builder.sym("backlog"),
                sec_desc: builder.sym("sec_desc"),
                remote: builder.sym("remote"),
            },
        }
    }
}

pub use self::name::resolve as resolve_pipe_name;

fn value_to_name<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, String> {
    let Some(name) = value.as_str(strand) else {
        return Err(Error::type_error(strand, "expected Str"));
    };
    let name = strand.access(|x| name::resolve(name.as_str(x)));
    name.map_err(|reason| Error::value(strand, reason))
}

/// Converts an `impersonate:` argument to flags for opening the pipe.
fn value_to_qos<'v, 's>(
    strand: &mut Strand<'v, 's>,
    syms: &Syms<'v>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, u32> {
    let Some(value) = value else {
        return Ok(SECURITY_IDENTIFICATION);
    };
    let Some(level) = value.as_sym(strand) else {
        return Err(Error::type_error(strand, "impersonate: expected Sym"));
    };
    [
        (syms.anonymous, SECURITY_ANONYMOUS),
        (syms.identification, SECURITY_IDENTIFICATION),
        (syms.impersonation, SECURITY_IMPERSONATION),
        (syms.delegation, SECURITY_DELEGATION),
    ]
    .into_iter()
    .find_map(|(sym, flags)| (sym == level).then_some(flags))
    .ok_or_else(|| Error::value(strand, "impersonate: unknown level"))
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let syms = global.windows.syms;
    let impersonate = syms.impersonate;
    let (backlog, sec_desc, remote) = (syms.backlog, syms.sec_desc, syms.remote);
    module
        .value("Pipe", global.windows.types.stream)
        .value("Listener", global.windows.types.listener)
        .value("Accepted", global.windows.types.accepted)
        .function("connect", async move |strand, args, out| {
            unpack!(strand, args => name, ?block, ?:impersonate);
            let name = value_to_name(strand, &name)?;
            let qos = value_to_qos(strand, &syms, impersonate)?;
            require_network(strand)?;
            let pipe = pipe::connect(name, qos).await.into_do_io(strand)?;
            stream::open::<PipeFamily>(strand, global, pipe, (), block.as_deref(), out).await
        })
        .function("listen", async move |strand, args, out| {
            unpack!(strand, args => name, ?block, ?:backlog, ?:sec_desc, ?:remote);
            let name = value_to_name(strand, &name)?;
            if !name::is_local(&name) {
                return Err(Error::value(strand, "pipe name is on another machine"));
            }
            let backlog = match backlog {
                None => BACKLOG,
                Some(backlog) => match backlog.as_int(strand) {
                    Some(backlog @ 1..=MAX_BACKLOG) => backlog as usize,
                    _ => return Err(Error::value(strand, "backlog out of range")),
                },
            };
            let remote = match remote {
                None => false,
                Some(remote) => match remote.as_bool(strand) {
                    Some(remote) => remote,
                    None => return Err(Error::type_error(strand, "remote: expected Bool")),
                },
            };
            let sec_desc = match sec_desc {
                None => None,
                Some(value) => {
                    Some(dolang_ext_shell::sec_desc_from_value(strand, &value, "sec_desc").await?)
                }
            };
            require_network(strand)?;
            let instances = Instances::new(&name, backlog, sec_desc.as_ref(), !remote);
            let instances = instances.into_do_io(strand)?;
            let block = block.as_deref();
            listener::open::<PipeFamily>(strand, global, instances, name, (), block, out).await
        })
}
