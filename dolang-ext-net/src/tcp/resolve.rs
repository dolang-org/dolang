//! Host names and interface names to socket addresses.

use std::{
    io,
    net::{IpAddr, SocketAddr},
};

use dolang::runtime::{
    AllocExt as _, Error, Result, Slot, State, Strand, Value, unpack, vm::ModuleBuilder, with_slots,
};
use dolang_ext_shell::sys_error_or;

use super::require_network;
use crate::{
    addr,
    global::Global,
    sock_addr::{self, Parts},
};

/// What a script names a socket's address by.
pub(super) enum Endpoint {
    Addr(Parts),
    Name(String, u16),
}

impl Endpoint {
    /// An endpoint from a host, which is an `IpAddr` or a `Str`, and a port.
    pub(super) fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        global: State<'v, Global<'v>>,
        host: &Value<'v>,
        port: u16,
    ) -> Result<'v, 's, Self> {
        if let Some(addr) = addr::cast(global, strand, host) {
            return Ok(Self::from_ip(addr, port));
        }
        let Some(name) = host.as_str(strand) else {
            return Err(Error::type_error(strand, "host: expected Str or IpAddr"));
        };
        let name = strand.access(|x| name.as_str(x).to_owned());
        Ok(Self::Name(name, port))
    }

    pub(super) fn from_ip(addr: IpAddr, port: u16) -> Self {
        Self::Addr(Parts::new(addr, port))
    }

    /// Splits the leading arguments of `connect` and `wait_port`: a host and a
    /// port, or a `SockAddr`, which leaves `port` for the argument after it.
    pub(super) fn from_args<'v, 'a, 's>(
        strand: &mut Strand<'v, 's>,
        global: State<'v, Global<'v>>,
        host: &Value<'v>,
        port: Option<Slot<'v, 'a>>,
    ) -> Result<'v, 's, (Self, Option<Slot<'v, 'a>>)> {
        if let Some(parts) = sock_addr::cast(global, strand, host) {
            return Ok((Self::Addr(parts), port));
        }
        let Some(port) = port else {
            return Err(Error::missing_positional(strand, 1));
        };
        let port = sock_addr::value_to_port(strand, &port)?;
        Ok((Self::new(strand, global, host, port)?, None))
    }

    /// The endpoint's addresses, in the system's order of preference and
    /// without repeats. There is at least one.
    ///
    /// The system's resolver runs on another thread. Dropping the future leaves
    /// it to finish there.
    pub(super) async fn resolve(&self) -> io::Result<Vec<SocketAddr>> {
        let (name, port) = match self {
            Self::Addr(parts) => return Ok(vec![parts.to_socket_addr()?]),
            Self::Name(name, port) => (name, *port),
        };
        let mut addrs = Vec::new();
        for addr in tokio::net::lookup_host((name.as_str(), port)).await? {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        if addrs.is_empty() {
            return Err(io::Error::other("host name has no addresses"));
        }
        Ok(addrs)
    }
}

/// Raises a failure of [`Endpoint::resolve`].
pub(super) fn resolve_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    error: io::Error,
) -> Error<'v, 's> {
    sys_error_or(strand, error, global.types.resolve_error)
}

pub(super) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    module.function("resolve", async move |strand, args, mut out| {
        unpack!(strand, args => host, ?port);
        let port = match port {
            Some(port) => sock_addr::value_to_port(strand, &port)?,
            None => 0,
        };
        let endpoint = Endpoint::new(strand, global, &host, port)?;
        require_network(strand)?;
        let addrs = match endpoint.resolve().await {
            Ok(addrs) => addrs,
            Err(error) => return Err(resolve_error(strand, global, error)),
        };
        strand.new_array(&mut out);
        with_slots!(strand, |mut item| {
            for addr in addrs {
                sock_addr::create_sock_addr(strand, addr, Slot::reborrow(&mut item));
                let array = out.as_array(strand).expect("the new array");
                array.push(strand, &item)?;
            }
            Ok(())
        })
    })
}
