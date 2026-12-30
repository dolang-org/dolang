use std::{
    fmt::{self, Display, Formatter},
    hash::{Hash, Hasher},
    net::{self, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{TypeBuilder, fmt as object_fmt},
    unpack,
    value::{Nil, View, fmt::Format},
    with_instance,
};

use crate::net::{
    addr,
    global::{Global, Tag},
};

/// The interface a link-local IPv6 address belongs to, kept as it was given:
/// nothing looks the interface up until the address is used.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Scope {
    Index(u32),
    Name(Box<str>),
}

/// What a `net.SockAddr` holds.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Parts {
    addr: net::IpAddr,
    port: u16,
    scope: Option<Scope>,
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl Parts {
    pub(crate) fn new(addr: net::IpAddr, port: u16) -> Self {
        Self {
            addr,
            port,
            scope: None,
        }
    }

    /// The address for the system's use, looking up a scope given by name.
    pub(crate) fn to_socket_addr(&self) -> std::io::Result<SocketAddr> {
        let index = match &self.scope {
            None => 0,
            Some(Scope::Index(index)) => *index,
            Some(Scope::Name(name)) => interface_index(name)?,
        };
        Ok(match self.addr {
            net::IpAddr::V4(addr) => (addr, self.port).into(),
            net::IpAddr::V6(addr) => net::SocketAddrV6::new(addr, self.port, 0, index).into(),
        })
    }
}

#[cfg(unix)]
fn interface_index(name: &str) -> std::io::Result<u32> {
    Ok(nix::net::if_::if_nametoindex(name)?)
}

#[cfg(windows)]
fn interface_index(name: &str) -> std::io::Result<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::if_nametoindex;

    let name = std::ffi::CString::new(name)?;
    // SAFETY: the name is a live C string.
    match unsafe { if_nametoindex(name.as_ptr().cast()) } {
        0 => Err(std::io::Error::other("no such network interface")),
        index => Ok(index),
    }
}

impl Display for Parts {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match (&self.addr, &self.scope) {
            (net::IpAddr::V4(addr), _) => write!(f, "{addr}:{}", self.port),
            (net::IpAddr::V6(addr), None) => write!(f, "[{addr}]:{}", self.port),
            (net::IpAddr::V6(addr), Some(Scope::Index(index))) => {
                write!(f, "[{addr}%{index}]:{}", self.port)
            }
            (net::IpAddr::V6(addr), Some(Scope::Name(name))) => {
                write!(f, "[{addr}%{name}]:{}", self.port)
            }
        }
    }
}

/// Parses a scope as it appears after `%`: digits are an index, anything else a
/// name.
fn parse_scope(text: &str) -> Option<Scope> {
    if text.is_empty() || text.contains(['%', ']']) {
        None
    } else if text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok().map(Scope::Index)
    } else {
        Some(Scope::Name(text.into()))
    }
}

/// Parses `1.2.3.4:80`, `[::1]:80` or `[fe80::1%eth0]:22`.
fn parse(text: &str) -> Option<Parts> {
    let (host, port) = text.rsplit_once(':')?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port.parse().ok()?;
    let Some(host) = host.strip_prefix('[') else {
        let addr = host.parse::<Ipv4Addr>().ok()?.into();
        return Some(Parts {
            addr,
            port,
            scope: None,
        });
    };
    let host = host.strip_suffix(']')?;
    let (addr, scope) = match host.split_once('%') {
        Some((addr, scope)) => (addr, Some(parse_scope(scope)?)),
        None => (host, None),
    };
    let addr = addr.parse::<Ipv6Addr>().ok()?.into();
    Some(Parts { addr, port, scope })
}

pub(crate) fn value_to_port<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, u16> {
    let View::Int(port) = value.view(strand.vm()) else {
        return Err(Error::type_error(strand, "expected Int"));
    };
    u16::try_from(port).map_err(|_| Error::value(strand, "port is outside 0 to 65535"))
}

fn value_to_scope<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Option<Scope>> {
    if value.is_nil() {
        return Ok(None);
    }
    if let Some(text) = value.as_str(strand) {
        // A name of digits would print as an index and parse back as one
        return match strand.access(|x| parse_scope(text.as_str(x))) {
            Some(scope @ Scope::Name(_)) => Ok(Some(scope)),
            _ => Err(Error::value(strand, "invalid interface name")),
        };
    }
    let View::Int(index) = value.view(strand.vm()) else {
        return Err(Error::type_error(strand, "expected Str, Int, or nil"));
    };
    match u32::try_from(index) {
        Ok(index) => Ok(Some(Scope::Index(index))),
        Err(_) => Err(Error::value(strand, "interface index is out of range")),
    }
}

/// Rejects a scope on an IPv4 address, which has none.
fn check<'v, 's>(strand: &mut Strand<'v, 's>, parts: Parts) -> Result<'v, 's, Parts> {
    if parts.addr.is_ipv4() && parts.scope.is_some() {
        Err(Error::value(strand, "an IPv4 address has no scope"))
    } else {
        Ok(parts)
    }
}

pub(crate) struct SockAddr;

pub(crate) struct SockAnnex<'v> {
    parts: Parts,
    global: State<'v, Global<'v>>,
}

fn create_with_global<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    parts: Parts,
    out: Slot<'v, '_>,
) {
    global
        .types
        .sock
        .create_with_annex(strand, SockAddr, SockAnnex { parts, global }, out);
}

/// Creates a Do `net.SockAddr` from a socket address. A nonzero IPv6 scope ID
/// becomes an interface index.
pub fn create_sock_addr<'v>(strand: &mut Strand<'v, '_>, addr: SocketAddr, out: Slot<'v, '_>) {
    let scope = match addr {
        SocketAddr::V6(addr) if addr.scope_id() != 0 => Some(Scope::Index(addr.scope_id())),
        _ => None,
    };
    let parts = Parts {
        addr: addr.ip(),
        port: addr.port(),
        scope,
    };
    let global = strand.force_state::<Tag>();
    create_with_global(global, strand, parts, out);
}

/// Returns the parts if `value` is a `net.SockAddr`.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn cast<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    value: &Value<'v>,
) -> Option<Parts> {
    let inst = global.types.sock.cast(value)?;
    Some(with_instance!(strand, inst, |inst| inst
        .annex()
        .parts
        .clone()))
}

/// Converts a `Str` or an existing `net.SockAddr`.
pub(crate) fn coerce<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    if global.types.sock.cast(value).is_some() {
        strand.store(out, value);
        return Ok(());
    }
    let Some(text) = value.as_str(strand) else {
        return Err(Error::type_error(strand, "expected SockAddr or Str"));
    };
    let Some(parts) = strand.access(|x| parse(text.as_str(x))) else {
        return Err(Error::data(strand, "invalid socket address"));
    };
    create_with_global(global, strand, parts, out);
    Ok(())
}

fn value_to_addr<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, net::IpAddr> {
    addr::cast(global, strand, value).ok_or_else(|| Error::type_error(strand, "expected IpAddr"))
}

impl<'v> Object<'v> for SockAddr {
    const NAME: &'v str = "SockAddr";
    const MODULE: &'v str = "net";
    const FINAL: bool = true;
    type Annex = SockAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<Tag>();
        let scope = global.syms.scope;
        unpack!(strand, args => addr, port, ?:scope);
        let parts = Parts {
            addr: value_to_addr(global, strand, &addr)?,
            port: value_to_port(strand, &port)?,
            scope: match scope {
                Some(scope) => value_to_scope(strand, &scope)?,
                None => None,
            },
        };
        let parts = check(strand, parts)?;
        create_with_global(global, strand, parts, out);
        Ok(())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        object_fmt!(strand, w, "<net.SockAddr {}>", this.annex().parts)
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        object_fmt!(strand, w, "{}", this.annex().parts)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("addr", |this, strand, out| {
                let annex = this.annex();
                let (parts, global) = (&annex.parts, annex.global);
                addr::create_with_global(global, strand, parts.addr, out);
                Ok(())
            })
            .get("port", |this, strand, out| {
                strand.store(out, i64::from(this.annex().parts.port));
                Ok(())
            })
            .get("scope", |this, strand, out| {
                match &this.annex().parts.scope {
                    None => strand.store(out, Nil),
                    Some(Scope::Index(index)) => strand.store(out, i64::from(*index)),
                    Some(Scope::Name(name)) => strand.store(out, &**name),
                }
                Ok(())
            })
            .method("with_addr", async move |this, strand, args, out| {
                unpack!(strand, args => addr);
                let annex = this.annex();
                let (parts, global) = (&annex.parts, annex.global);
                let parts = Parts {
                    addr: value_to_addr(global, strand, &addr)?,
                    ..parts.clone()
                };
                let parts = check(strand, parts)?;
                create_with_global(global, strand, parts, out);
                Ok(())
            })
            .method("with_port", async move |this, strand, args, out| {
                unpack!(strand, args => port);
                let annex = this.annex();
                let (parts, global) = (&annex.parts, annex.global);
                let parts = Parts {
                    port: value_to_port(strand, &port)?,
                    ..parts.clone()
                };
                create_with_global(global, strand, parts, out);
                Ok(())
            })
            .method("with_scope", async move |this, strand, args, out| {
                unpack!(strand, args => scope);
                let annex = this.annex();
                let (parts, global) = (&annex.parts, annex.global);
                let parts = Parts {
                    scope: value_to_scope(strand, &scope)?,
                    ..parts.clone()
                };
                let parts = check(strand, parts)?;
                create_with_global(global, strand, parts, out);
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.sock.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().parts == other.annex().parts
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().parts.hash(hasher);
        Ok(())
    }
}
