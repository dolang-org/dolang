use std::{
    hash::{Hash, Hasher},
    net::{self, Ipv4Addr, Ipv6Addr},
};

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
    with_instance,
};

use crate::net::global::{Global, Tag};

/// The abstract supertype of [`Ip4Addr`] and [`Ip6Addr`]. It has no instances,
/// and the two subtypes implement its methods themselves.
pub(crate) struct IpAddr;

impl<'v> Object<'v> for IpAddr {
    const NAME: &'v str = "IpAddr";
    const MODULE: &'v str = "net";
    const ABSTRACT: bool = true;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();
}

pub(crate) struct Ip4Addr;

pub(crate) struct Ip4Annex<'v> {
    inner: Ipv4Addr,
    global: State<'v, Global<'v>>,
}

pub(crate) struct Ip6Addr;

pub(crate) struct Ip6Annex<'v> {
    inner: Ipv6Addr,
    global: State<'v, Global<'v>>,
}

pub(crate) fn create_with_global<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    addr: net::IpAddr,
    out: Slot<'v, '_>,
) {
    match addr {
        net::IpAddr::V4(inner) => {
            global
                .types
                .ip4
                .create_with_annex(strand, Ip4Addr, Ip4Annex { inner, global }, out)
        }
        net::IpAddr::V6(inner) => {
            global
                .types
                .ip6
                .create_with_annex(strand, Ip6Addr, Ip6Annex { inner, global }, out)
        }
    }
}

/// Creates a Do `net.Ip4Addr` or `net.Ip6Addr` from an address.
pub fn create_ip_addr<'v>(strand: &mut Strand<'v, '_>, addr: net::IpAddr, out: Slot<'v, '_>) {
    let global = strand.force_state::<Tag>();
    create_with_global(global, strand, addr, out);
}

/// Returns the address if `value` is a `net.Ip4Addr` or `net.Ip6Addr`.
pub(crate) fn cast<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    value: &Value<'v>,
) -> Option<net::IpAddr> {
    if let Some(inst) = global.types.ip4.cast(value) {
        Some(with_instance!(strand, inst, |inst| inst.annex().inner).into())
    } else {
        let inst = global.types.ip6.cast(value)?;
        Some(with_instance!(strand, inst, |inst| inst.annex().inner).into())
    }
}

/// Returns the address if `value` is a Do `net.Ip4Addr` or `net.Ip6Addr`.
pub fn cast_ip_addr<'v>(strand: &mut Strand<'v, '_>, value: &Value<'v>) -> Option<net::IpAddr> {
    let global = strand.force_state::<Tag>();
    cast(global, strand, value)
}

/// Builds an address from its bytes in network byte order, the only form the
/// constructors take. `N` is the family's length.
fn from_bytes<'v, 's, const N: usize>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, [u8; N]> {
    let View::Bin(bin) = value.view(strand.vm()) else {
        return Err(Error::type_error(strand, "expected Bin"));
    };
    let bytes = bin.to_vec();
    <[u8; N]>::try_from(bytes.as_slice())
        .map_err(|_| Error::value(strand, format!("expected exactly {N} bytes")))
}

/// Converts a `Str`, a 4- or 16-byte `Bin`, or an existing address.
pub(crate) fn coerce<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, net::IpAddr> {
    if let Some(addr) = cast(global, strand, value) {
        return Ok(addr);
    }
    if let Some(text) = value.as_str(strand) {
        return strand
            .access(|x| text.as_str(x).parse())
            .map_err(|_| Error::data(strand, "invalid IP address"));
    }
    let View::Bin(bin) = value.view(strand.vm()) else {
        return Err(Error::type_error(strand, "expected IpAddr, Str, or Bin"));
    };
    let bytes = bin.to_vec();
    if let Ok(bytes) = <[u8; 4]>::try_from(bytes.as_slice()) {
        Ok(Ipv4Addr::from(bytes).into())
    } else if let Ok(bytes) = <[u8; 16]>::try_from(bytes.as_slice()) {
        Ok(Ipv6Addr::from(bytes).into())
    } else {
        Err(Error::value(strand, "expected exactly 4 or 16 bytes"))
    }
}

impl<'v> Object<'v> for Ip4Addr {
    const NAME: &'v str = "Ip4Addr";
    const MODULE: &'v str = "net";
    const FINAL: bool = true;
    type Annex = Ip4Annex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => bytes);
        let bytes = from_bytes::<4>(strand, &bytes)?;
        create_ip_addr(strand, Ipv4Addr::from(bytes).into(), out);
        Ok(())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<net.Ip4Addr {}>", this.annex().inner)
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().inner)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("bytes", |this, strand, out| {
                strand.store(out, this.annex().inner.octets().as_slice());
                Ok(())
            })
            .get("octets", |this, strand, out| {
                strand.tuple(this.annex().inner.octets().map(i64::from), out);
                Ok(())
            })
            .method("mapped", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let (inner, global) = (this.annex().inner, this.annex().global);
                create_with_global(global, strand, inner.to_ipv6_mapped().into(), out);
                Ok(())
            })
            .method("unmap", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                strand.store(out, this);
                Ok(())
            })
            .type_get("LOCALHOST", |_this, strand, out| {
                create_ip_addr(strand, Ipv4Addr::LOCALHOST.into(), out);
                Ok(())
            })
            .type_get("UNSPECIFIED", |_this, strand, out| {
                create_ip_addr(strand, Ipv4Addr::UNSPECIFIED.into(), out);
                Ok(())
            })
            .type_get("BROADCAST", |_this, strand, out| {
                create_ip_addr(strand, Ipv4Addr::BROADCAST.into(), out);
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ip4.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().inner == other.annex().inner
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
        this.annex().inner.hash(hasher);
        Ok(())
    }

    fn lt<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ip4.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().inner < other.annex().inner
            }))
        } else {
            Err(Error::unsupported(strand, "`<`"))
        }
    }
}

impl<'v> Object<'v> for Ip6Addr {
    const NAME: &'v str = "Ip6Addr";
    const MODULE: &'v str = "net";
    const FINAL: bool = true;
    type Annex = Ip6Annex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => bytes);
        let bytes = from_bytes::<16>(strand, &bytes)?;
        create_ip_addr(strand, Ipv6Addr::from(bytes).into(), out);
        Ok(())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<net.Ip6Addr {}>", this.annex().inner)
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().inner)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("bytes", |this, strand, out| {
                strand.store(out, this.annex().inner.octets().as_slice());
                Ok(())
            })
            .get("segments", |this, strand, out| {
                strand.tuple(this.annex().inner.segments().map(i64::from), out);
                Ok(())
            })
            .method("unmap", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let (inner, global) = (this.annex().inner, this.annex().global);
                match inner.to_ipv4_mapped() {
                    Some(unmapped) => create_with_global(global, strand, unmapped.into(), out),
                    None => strand.store(out, this),
                }
                Ok(())
            })
            .type_get("LOCALHOST", |_this, strand, out| {
                create_ip_addr(strand, Ipv6Addr::LOCALHOST.into(), out);
                Ok(())
            })
            .type_get("UNSPECIFIED", |_this, strand, out| {
                create_ip_addr(strand, Ipv6Addr::UNSPECIFIED.into(), out);
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ip6.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().inner == other.annex().inner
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
        this.annex().inner.hash(hasher);
        Ok(())
    }

    fn lt<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ip6.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().inner < other.annex().inner
            }))
        } else {
            Err(Error::unsupported(strand, "`<`"))
        }
    }
}
