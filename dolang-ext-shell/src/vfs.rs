//! The `vfs` modules: VFS contexts and the connections that create them.

use std::{collections::HashMap, sync::Arc};

use dolang::runtime::{
    AllocExt, Arg, Error, Instance, Object, Result, Slot, State, Strand, Value, call, method,
    object::{Mut, Ref, TypeBuilder, fmt},
    redirect,
    strand::InterruptMask,
    unpack,
    value::{Nil, View, fmt::Format},
    vm::Register,
    with_instance, with_interrupt_mask, with_slots,
};
use dolang_vfs::{
    AuthKey, Vfs as VfsVfs, path as vfs_path,
    process::{PipeRecv, PipeSend},
    server::Listener as VfsListener,
};

use crate::{
    error::{self, ErrorExt, ResultExt as _},
    fs::{
        path::{create_path, path_from_value},
        resolve::{Resolution, resolve_relative},
    },
    global::{FsTag, Tag, VfsGlobal},
    local::Local,
    network::{self, NetworkRoute},
    pipe_channel, util,
};

/// Kernel buffer size requested for the local pipe pair carrying a remote
/// `vfs.Vfs` connection's RPC framing. Bigger than the OS default so
/// short reads/writes (and the send-side fragment-size backoff they
/// trigger) are the exception rather than routine.
const REMOTE_VFS_PIPE_BUFFER_SIZE: usize = 1024 * 1024;

/// Negotiates both ends of a `vfs.Vfs` stream's pipe channel into real OS
/// pipes. Factored out of `vfs.launch` so the caller can unconditionally
/// clear the pending pipe-buffer-size hint afterward, success or failure.
async fn negotiate_stream_pipes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    input: &Value<'v>,
    output: &Value<'v>,
) -> Result<
    'v,
    's,
    (
        pipe_channel::RecvGuard,
        PipeRecv,
        pipe_channel::SendGuard,
        PipeSend,
    ),
> {
    let recv_guard = pipe_channel::negotiate_recv(input, strand)
        .await?
        .ok_or_else(|| Error::type_error(strand, "stream iterator is not a pipe channel"))?;
    // Stolen, not duplicated: the session outlives the pipeline stage that
    // would otherwise close the channel's own descriptors, so a copy left in
    // the channel would keep the pipe open past the server's exit and turn a
    // disconnect into a hang. See `SendGuard::steal_send_pipe`.
    let recv = recv_guard.steal_recv_pipe().into_sys(strand)?;

    let send_guard = pipe_channel::negotiate_send(output, strand)
        .await?
        .ok_or_else(|| Error::type_error(strand, "stream sink is not a pipe channel"))?;
    let send = send_guard.steal_send_pipe().into_sys(strand)?;

    Ok((recv_guard, recv, send_guard, send))
}

pub(crate) struct Vfs;

pub(crate) struct VfsAnnex<'v> {
    vfs: VfsVfs,
    /// The network route entering the context establishes by default.
    network: NetworkRoute,
    source: VfsSource,
    global: State<'v, VfsGlobal<'v>>,
}

enum VfsSource {
    Stream,
    Unix(vfs_path::PathBuf),
    Accepted(vfs_path::PathBuf),
    WindowsAdmin,
}

impl<'v> Object<'v> for Vfs {
    const NAME: &'v str = "Vfs";
    const MODULE: &'v str = "vfs";
    const SLOTS: usize = 1;
    type Annex = VfsAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match &this.annex().source {
            VfsSource::Stream => fmt!(strand, w, "<vfs.Vfs stream>"),
            VfsSource::Unix(socket) => {
                fmt!(strand, w, "<vfs.Vfs socket: {socket:?}>")
            }
            VfsSource::Accepted(socket) => {
                fmt!(strand, w, "<vfs.Vfs accepted: {socket:?}>")
            }
            VfsSource::WindowsAdmin => {
                fmt!(strand, w, "<vfs.Vfs windows admin>")
            }
        }
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .method("with", async move |this, strand, args, out| {
                let borrow = this.annex();
                let network_sym = borrow.global.syms.network;
                unpack!(strand, args => func, ?network_sym: network);
                let network = route_arg(strand, borrow.global, network.as_deref(), borrow.network)?;
                Local::with_vfs(
                    strand,
                    borrow.global.local,
                    borrow.vfs.clone(),
                    network,
                    async move |strand| call!(strand, func, out),
                )
                .await
            })
            .method("stop", async move |this, strand, _args, _out| {
                // Stopping ends the RPC session too, which releases the stdio
                // pipe handles. Joining always waits for the launcher to observe
                // the helper's exit.
                let annex = this.annex();
                let stop_result = annex.vfs.clone().stop().await;
                let join_result = if matches!(&annex.source, VfsSource::Stream) {
                    async {
                        with_slots!(strand, |mut stream, mut output| {
                            let borrow = this.borrow(strand)?;
                            strand.store(&mut stream, Ref::slot::<0>(&borrow));
                            drop(borrow);
                            method!(strand, &stream, annex.global.syms.join, &mut output)
                        })
                    }
                    .await
                } else {
                    Ok(())
                };
                match (stop_result, join_result) {
                    // Joining is cleanup, so it must happen even when the
                    // stop request failed. Preserve that request's error when
                    // both operations fail.
                    (Err(error), _) => Err(error.into_sys(strand)),
                    (Ok(()), result) => result,
                }
            })
    }
}

/// A socket bound for an agent to connect to; see `vfs.unix.listen`.
pub(crate) struct Listener;

pub(crate) struct ListenerAnnex<'v> {
    /// Shared with the scoped form of `vfs.unix.listen`, which closes it without
    /// going through the object.
    listener: Arc<VfsListener>,
    path: vfs_path::PathBuf,
    global: State<'v, VfsGlobal<'v>>,
}

impl<'v> Object<'v> for Listener {
    const NAME: &'v str = "Listener";
    const MODULE: &'v str = "vfs.unix";
    type Annex = ListenerAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let path = &this.annex().path;
        fmt!(strand, w, "<vfs.unix.Listener socket: {path:?}>")
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .method("accept", async move |this, strand, args, out| {
                let annex = this.annex();
                let network_sym = annex.global.syms.network;
                unpack!(strand, args => ?network_sym: network);
                let network = route_arg(
                    strand,
                    annex.global,
                    network.as_deref(),
                    NetworkRoute::Target,
                )?;
                let vfs = error::io_result(strand, annex.listener.accept().await)?;
                annex.global.types.vfs.create_with_annex(
                    strand,
                    Vfs,
                    VfsAnnex {
                        vfs,
                        network,
                        source: VfsSource::Accepted(annex.path.clone()),
                        global: annex.global,
                    },
                    out,
                );
                Ok(())
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                error::io_result(strand, this.annex().listener.close().await)
            })
    }
}

fn route_from_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, VfsGlobal<'v>>,
    value: &Value<'v>,
) -> Result<'v, 's, NetworkRoute> {
    match value.as_sym(strand) {
        Some(sym) if sym == global.syms.host => Ok(NetworkRoute::Host),
        Some(sym) if sym == global.syms.target => Ok(NetworkRoute::Target),
        _ => Err(Error::value(strand, "expected :HOST: or :TARGET:")),
    }
}

/// Extracts a `network:` argument, where `nil` means the same as omitting it.
fn route_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, VfsGlobal<'v>>,
    value: Option<&Value<'v>>,
    default: NetworkRoute,
) -> Result<'v, 's, NetworkRoute> {
    match value {
        Some(value) if !value.is_nil() => route_from_value(strand, global, value),
        _ => Ok(default),
    }
}

/// Extracts raw bytes from a `Str` or `Bin` argument.
fn bytes_from_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    name: &str,
) -> Result<'v, 's, Vec<u8>> {
    if let Some(value) = value.as_str(strand) {
        Ok(strand.access(|x| value.as_str(x).as_bytes().to_vec()))
    } else if let Some(value) = value.as_bin(strand) {
        Ok(value.to_vec())
    } else {
        Err(Error::type_error(
            strand,
            format!("{name}: expected Str or Bin"),
        ))
    }
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, VfsGlobal<'v>>) {
    let key_sym = builder.sym("key");
    let elevate = builder.sym("elevate");
    let cd = builder.sym("cd");
    let env_sym = builder.sym("env");
    let network_sym = global.syms.network;
    let selinux_context = builder.sym("selinux_context");

    builder
        .module("vfs")
        .function("launch", async move |strand, args, mut out| {
            unpack!(strand, args => callable, ?network_sym: network);
            let network = route_arg(strand, global, network.as_deref(), NetworkRoute::Target)?;
            with_slots!(strand, |mut to_bg_send,
                                 mut to_bg_recv,
                                 mut from_bg_send,
                                 mut from_bg_recv,
                                 mut handle,
                                 mut tmp| {
                // The remote VFS connection's RPC framing runs over these
                // pipes, so they want a generous kernel buffer to make
                // short reads/writes (and the fragment-size backoff they
                // trigger) rare rather than routine. Fixed at
                // construction time so it can't be forgotten when the
                // channel is later negotiated into a real OS pipe.
                pipe_channel::make_pair(
                    strand,
                    Slot::reborrow(&mut to_bg_send),
                    Slot::reborrow(&mut to_bg_recv),
                    Some(REMOTE_VFS_PIPE_BUFFER_SIZE),
                );
                pipe_channel::make_pair(
                    strand,
                    Slot::reborrow(&mut from_bg_send),
                    Slot::reborrow(&mut from_bg_recv),
                    Some(REMOTE_VFS_PIPE_BUFFER_SIZE),
                );

                // Bundled into a plain tuple so `callable`/the background
                // strand's input/output stay rooted together as the
                // single `arg` value `spawn_background` keeps alive until
                // the background strand starts running.
                let close_sym = global.syms.close;
                with_slots!(strand, |mut arg| {
                    strand.tuple([&callable, &to_bg_recv, &from_bg_send], &mut arg);
                    strand.spawn_background(
                        &arg,
                        None,
                        &mut handle,
                        async move |strand, arg, out| {
                            let Some(tuple) = arg.as_tuple(strand) else {
                                unreachable!("spawn_background arg is not a tuple")
                            };
                            with_slots!(strand, |mut callable, mut input, mut output, mut tmp| {
                                tuple.get(strand, 0, &mut callable)?;
                                tuple.get(strand, 1, &mut input)?;
                                tuple.get(strand, 2, &mut output)?;
                                let res = redirect!(
                                    strand,
                                    input: &input,
                                    output: &output,
                                    call!(strand, &callable, out)
                                );
                                // Plain close, no poisoning: these pipe
                                // ends get negotiated into a raw OS
                                // pipe before any RPC framing runs
                                // over them, which loses Do object-
                                // passing semantics anyway. `Vfs.stop`
                                // always joins and checks status, and a
                                // dead server surfaces its own errors
                                // on the next VFS operation.
                                let _ = method!(strand, &input, close_sym, &mut tmp);
                                let _ = method!(strand, &output, close_sym, &mut tmp);
                                res
                            })
                        },
                    )
                })?;

                let (recv_guard, recv, send_guard, send) =
                    negotiate_stream_pipes(strand, &from_bg_recv, &to_bg_send).await?;

                let vfs = match VfsVfs::new_split(recv, send).await {
                    Ok(client) => client,
                    Err(negotiate_error) => {
                        let join = global.syms.join;
                        return match method!(strand, &handle, join, &mut tmp) {
                            Ok(()) => Err(negotiate_error.into_sys(strand)),
                            Err(launcher_error) => Err(launcher_error),
                        };
                    }
                };
                drop((recv_guard, send_guard));
                global.types.vfs.create_with_annex(
                    strand,
                    Vfs,
                    VfsAnnex {
                        vfs,
                        network,
                        source: VfsSource::Stream,
                        global,
                    },
                    &mut out,
                );
                with_instance!(strand, global.types.vfs.cast(&out).unwrap(), |this| {
                    strand.store(Mut::slot_mut::<0>(&mut this.borrow_mut_unwrap()), &handle);
                });
                Ok(())
            })
        })
        .function("exe", async move |strand, args, out| {
            unpack!(strand, args =>);
            match global.local.get(strand).vfs_exe() {
                Some(path) => {
                    let fs = strand.force_state::<FsTag>();
                    create_path(strand, fs, path, out)?;
                }
                None => strand.store(out, Nil),
            }
            Ok(())
        })
        .function("is_host", async move |strand, args, out| {
            unpack!(strand, args =>);
            let is_host = global.local.get(strand).is_host();
            strand.store(out, is_host);
            Ok(())
        })
        .function("with_host", async move |strand, mut args, out| {
            let func = match args.next() {
                None => return Err(Error::missing_positional(strand, 0)),
                Some(Arg::Pos(slot)) => slot,
                Some(Arg::Key(sym, _)) => return Err(Error::unexpected_key(strand, sym)),
            };

            unpack!(strand, args =>);
            let host_vfs = strand.state::<Tag>().host().into_sys(strand)?;
            Local::with_vfs(
                strand,
                global.local,
                host_vfs,
                NetworkRoute::Target,
                async move |strand| call!(strand, func, out),
            )
            .await
        })
        .function("network", async move |strand, args, out| {
            unpack!(strand, args =>);
            let sym = match network::network(strand) {
                network::Network::Host => global.syms.host,
                network::Network::Target(_) => global.syms.target,
            };
            strand.store(out, sym);
            Ok(())
        })
        .function("with_network", async move |strand, mut args, out| {
            let route = match args.next() {
                None => return Err(Error::missing_positional(strand, 0)),
                Some(Arg::Pos(slot)) => slot,
                Some(Arg::Key(sym, _)) => return Err(Error::unexpected_key(strand, sym)),
            };
            let route = route_from_value(strand, global, &route)?;
            let func = match args.next() {
                None => return Err(Error::missing_positional(strand, 1)),
                Some(Arg::Pos(slot)) => slot,
                Some(Arg::Key(sym, _)) => return Err(Error::unexpected_key(strand, sym)),
            };
            unpack!(strand, args =>);
            let local = global.local.get(strand);
            let orig = local.replace_network(route);
            let result = call!(strand, func, out);
            global.local.get(strand).replace_network(orig);
            result
        })
        .value("Vfs", global.types.vfs)
        .commit();

    builder
        .module("vfs.unix")
        .function("connect", async move |strand, args, out| {
            unpack!(strand, args => path, ?key_sym: key, ?network_sym: network);
            let network = route_arg(strand, global, network.as_deref(), NetworkRoute::Target)?;
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let path = resolve_relative(strand, global.local, path.to_path())?;
            let key = key
                .map(|key| bytes_from_value(strand, &key, "key"))
                .transpose()?
                .map(|bytes| error::io_result(strand, AuthKey::new(&bytes)))
                .transpose()?;
            let vfs = global.local.get(strand).vfs();
            let vfs =
                error::io_result(strand, vfs.unix_socket(path.to_path(), key.as_ref()).await)?;
            let source = VfsSource::Unix(path.clone());

            global.types.vfs.create_with_annex(
                strand,
                Vfs,
                VfsAnnex {
                    vfs,
                    network,
                    source,
                    global,
                },
                out,
            );
            Ok(())
        })
        .function("listen", async move |strand, args, out| {
            unpack!(strand, args => path, ?block, ?key_sym: key, ?:selinux_context);
            let path = path_from_value(strand, &path, Resolution::Lexical)?;
            let path = resolve_relative(strand, global.local, path.to_path())?;
            let key = key
                .map(|key| bytes_from_value(strand, &key, "key"))
                .transpose()?
                .map(|bytes| error::io_result(strand, AuthKey::new(&bytes)))
                .transpose()?;
            let selinux_context = selinux_context
                .filter(|context| !context.is_nil())
                .map(|context| {
                    let Some(context) = context.as_str(strand) else {
                        return Err(Error::type_error(strand, "selinux_context: expected Str"));
                    };
                    Ok(strand.access(|x| context.as_str(x).to_owned()))
                })
                .transpose()?;
            let vfs = global.local.get(strand).vfs();
            let listener = Arc::new(error::io_result(
                strand,
                vfs.listen_unix(path.to_path(), key.as_ref(), selinux_context.as_deref())
                    .await,
            )?);
            let annex = ListenerAnnex {
                listener: listener.clone(),
                path,
                global,
            };
            let Some(block) = block else {
                global
                    .types
                    .listener
                    .create_with_annex(strand, Listener, annex, out);
                return Ok(());
            };
            with_slots!(strand, |mut handle| {
                global
                    .types
                    .listener
                    .create_with_annex(strand, Listener, annex, &mut handle);
                let result = call!(strand, block, &handle, out);
                // Masked so that cancelling the block cannot skip the unlink,
                // which is what the scoped form exists to guarantee.
                let cleanup = with_interrupt_mask!(strand, InterruptMask::all(), {
                    error::io_result(strand, listener.close().await)
                });
                match (result, cleanup) {
                    (Ok(()), Ok(())) => Ok(()),
                    (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
                    (Err(cause), Err(error)) => Err(error.caused_by(strand, cause)),
                }
            })
        })
        .value("Listener", global.types.listener)
        .commit();

    builder
        .module("vfs.windows")
        .function("admin", async move |strand, args, out| {
            unpack!(strand, args => ?:elevate, ?:cd, ?env_sym: env_value, ?network_sym: network);
            let network = route_arg(strand, global, network.as_deref(), NetworkRoute::Target)?;
            let elevate = match elevate {
                Some(elevate) => util::bool(strand, elevate, "elevate")?,
                None => true,
            };
            let cwd = match cd {
                Some(cd) => {
                    let cd = path_from_value(strand, &cd, Resolution::Lexical)?;
                    resolve_relative(strand, global.local, cd.to_path())?
                }
                None => global.local.get(strand).cwd().clone(),
            };
            let mut env_overrides = HashMap::new();
            if let Some(env_value) = env_value {
                let View::Dict(env_value) = env_value.view(strand) else {
                    return Err(Error::type_error(strand, "env: expected Dict"));
                };
                let mut pairs = env_value.pairs();
                with_slots!(strand, |mut key, mut value| {
                    while pairs.next(strand, &mut key, &mut value)? {
                        let key = match key.view(strand) {
                            View::Str(key) => key.to_string(),
                            View::Sym(key) => key.as_str(strand).to_string(),
                            _ => {
                                return Err(Error::type_error(
                                    strand,
                                    "env key: expected Str or Sym",
                                ));
                            }
                        };
                        let value = if value.is_nil() {
                            None
                        } else if value.as_sym(strand) == Some(global.syms.inherit) {
                            global
                                .local
                                .get(strand)
                                .env()
                                .get(&key)
                                .map(|value| value.into_owned())
                        } else {
                            Some(value.to_string(strand)?)
                        };
                        env_overrides.insert(key, value);
                    }
                    Ok(())
                })?;
            }
            let vfs = global.local.get(strand).vfs();
            let vfs = error::io_result(
                strand,
                vfs.windows_admin(cwd.to_path(), env_overrides, elevate)
                    .await,
            )?;
            global.types.vfs.create_with_annex(
                strand,
                Vfs,
                VfsAnnex {
                    vfs,
                    network,
                    source: VfsSource::WindowsAdmin,
                    global,
                },
                out,
            );
            Ok(())
        })
        .commit();
}
