use crate::url::global::Tag;

use std::hash::{Hash, Hasher};

use dolang::runtime::value::fmt::Format;

use dolang::runtime::object::fmt;

use crate::net::{cast_ip_addr, create_ip_addr};
use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    error::ResultExt,
    object::{ArrayLike, Cast, DictLike, DictViewSink, TypeBuilder},
    unpack,
    value::{Nil, Str},
    vm::Register,
    with_instance,
};
use percent_encoding::percent_decode_str;

use crate::url::global::Global;

pub(crate) struct Url;

pub(crate) struct UrlAnnex<'v> {
    inner: url::Url,
    global: State<'v, Global<'v>>,
}

enum UrlOrStr<'v, 'a> {
    Url(Cast<'v, 'a, Url>),
    Str(Str<'v, 'a>),
}

impl<'v, 'a> UrlOrStr<'v, 'a> {
    /// `global` is `None` when the extension hasn't been initialized, in which case no `Url`
    /// can exist yet.
    fn new<'s>(
        strand: &mut Strand<'v, 's>,
        global: Option<State<'v, Global<'v>>>,
        value: &'a Value<'v>,
    ) -> Result<'v, 's, Self> {
        if let Some(url) = global.and_then(|global| global.types.url.cast(value)) {
            Ok(Self::Url(url))
        } else if let Some(str) = value.as_str(strand) {
            Ok(Self::Str(str))
        } else {
            Err(Error::type_error(strand, "expected Url or Str"))
        }
    }

    fn to_url<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, url::Url> {
        match self {
            Self::Url(url) => Ok(with_instance!(strand, url, |inst| inst
                .annex()
                .inner
                .clone())),
            Self::Str(str) => strand
                .access(|x| url::Url::parse(str.as_str(x)))
                .into_do_data(strand),
        }
    }
}

struct Segments;

impl<'v> ArrayLike<'v> for Segments {
    type Object = Url;
    const MODULE: &'v str = "url";
    const NAME: &'v str = "Segments";

    fn len(&self, this: Instance<'v, '_, Url>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex()
            .inner
            .path_segments()
            .into_iter()
            .flatten()
            .count()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Url>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let segment = annex
            .inner
            .path_segments()
            .into_iter()
            .flatten()
            .nth(index)
            .expect("array view index was normalized");
        strand.store(out, decode_segment(segment).as_str());
        Ok(())
    }
}

struct Query;

impl<'v> DictLike<'v> for Query {
    type Object = Url;
    const MODULE: &'v str = "url";
    const NAME: &'v str = "Query";

    fn len(&self, this: Instance<'v, '_, Url>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().inner.query_pairs().count()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Url>,
        strand: &'a mut Strand<'v, 's>,
        key: &Value<'v>,
        instance: i64,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let Some(key) = key.as_str(strand) else {
            return Ok(false);
        };
        // Query strings can repeat a key; only the matching pairs (not the
        // whole query string) are ever collected, and only when `instance`
        // needs to count from the end.
        let found = strand.access(|x| {
            let annex = this.annex();
            let mut matches = annex
                .inner
                .query_pairs()
                .filter(|(candidate, _)| candidate == key.as_str(x))
                .map(|(_, value)| value.into_owned());
            if instance >= 0 {
                matches.nth(instance as usize)
            } else {
                let matches: Vec<_> = matches.collect();
                let index = matches
                    .len()
                    .checked_sub(instance.unsigned_abs() as usize)?;
                matches.into_iter().nth(index)
            }
        });
        if let Some(value) = found {
            strand.store(out, value.as_str());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn flatten<'s>(
        &self,
        this: Instance<'v, '_, Url>,
        strand: &mut Strand<'v, 's>,
        sink: &mut DictViewSink<'v, '_>,
    ) -> Result<'v, 's, ()> {
        for (key, value) in this.annex().inner.query_pairs() {
            sink.push(strand, key.as_ref(), value.as_ref());
        }
        Ok(())
    }
}

fn create_url_with_global<'v, 'a>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    url: url::Url,
    out: Slot<'v, 'a>,
) {
    global
        .types
        .url
        .create_with_annex(strand, Url, UrlAnnex { inner: url, global }, out);
}

/// Creates a Do `url.Url` object from an owned `url::Url`.
pub fn create_url<'v, 'a>(strand: &mut Strand<'v, '_>, url: url::Url, out: Slot<'v, 'a>) {
    let global = strand.force_state::<Tag>();
    create_url_with_global(global, strand, url, out);
}

/// Converts a Do `url.Url` or `Str` value into an owned `url::Url`.
pub fn value_to_url<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, url::Url> {
    let global = strand.try_state::<Tag>();
    UrlOrStr::new(strand, global, value)?.to_url(strand)
}

fn decode_segment(segment: &str) -> String {
    percent_decode_str(segment).decode_utf8_lossy().into_owned()
}

fn url_name(url: &url::Url) -> Option<String> {
    let segment = url.path_segments().into_iter().flatten().last()?;
    if segment.is_empty() {
        None
    } else {
        Some(decode_segment(segment))
    }
}

impl<'v> Object<'v> for Url {
    const NAME: &'v str = "Url";
    const MODULE: &'v str = "url";
    type Annex = UrlAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => value);
        let url = value_to_url(strand, &value)?;
        let global = strand.state::<Tag>();
        this.create_with_annex(strand, Url, UrlAnnex { inner: url, global }, out);
        Ok(())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<url.Url {:?}>", this.annex().inner.as_str())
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
            .get("scheme", |this, strand, out| {
                strand.store(out, this.annex().inner.scheme());
                Ok(())
            })
            .get("username", |this, strand, out| {
                let annex = this.annex();
                let username = annex.inner.username();
                if username.is_empty() {
                    strand.store(out, Nil);
                } else {
                    strand.store(out, username);
                }
                Ok(())
            })
            .get("password", |this, strand, out| {
                if let Some(password) = this.annex().inner.password() {
                    strand.store(out, password);
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("host", |this, strand, out| {
                match this.annex().inner.host() {
                    Some(url::Host::Domain(name)) => strand.store(out, name),
                    Some(url::Host::Ipv4(addr)) => create_ip_addr(strand, addr.into(), out),
                    Some(url::Host::Ipv6(addr)) => create_ip_addr(strand, addr.into(), out),
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .get("port", |this, strand, out| {
                if let Some(port) = this.annex().inner.port() {
                    strand.store(out, port);
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("path", |this, strand, out| {
                strand.store(out, this.annex().inner.path());
                Ok(())
            })
            .get("name", |this, strand, out| {
                if let Some(name) = url_name(&this.annex().inner) {
                    strand.store(out, name.as_str());
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("fragment", |this, strand, out| {
                if let Some(fragment) = this.annex().inner.fragment() {
                    strand.store(out, fragment);
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("query_raw", |this, strand, out| {
                if let Some(query) = this.annex().inner.query() {
                    strand.store(out, query);
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("segments", |this, strand, out| {
                strand.array_view(this, Segments, out);
                Ok(())
            })
            .get("query", |this, strand, out| {
                strand.dict_view(this, Query, out);
                Ok(())
            })
            .method("with_query_raw", async move |this, strand, args, out| {
                unpack!(strand, args => query);
                let mut url = this.annex().inner.clone();
                if query.is_nil() {
                    url.set_query(None);
                } else {
                    let query = query
                        .as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "expected Str or nil"))?;
                    strand.access(|x| url.set_query(Some(query.as_str(x))))
                }
                create_url_with_global(this.annex().global, strand, url, out);
                Ok(())
            })
            .method("with_host", async move |this, strand, args, out| {
                unpack!(strand, args => host);
                let mut url = this.annex().inner.clone();
                if let Some(addr) = cast_ip_addr(strand, &host) {
                    url.set_ip_host(addr)
                        .map_err(|()| Error::value(strand, "URL cannot have a host"))?;
                } else {
                    let host = host
                        .as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "expected Str or IpAddr"))?;
                    strand
                        .access(|x| url.set_host(Some(host.as_str(x))))
                        .into_do_data(strand)?;
                }
                create_url_with_global(this.annex().global, strand, url, out);
                Ok(())
            })
            .method("with_port", async move |this, strand, args, out| {
                unpack!(strand, args => port);
                let mut url = this.annex().inner.clone();
                let port = if port.is_nil() {
                    None
                } else {
                    let port = port
                        .as_int(strand)
                        .ok_or_else(|| Error::type_error(strand, "expected Int or nil"))?;
                    let port = u16::try_from(port)
                        .map_err(|_| Error::value(strand, "port out of range"))?;
                    Some(port)
                };
                url.set_port(port)
                    .map_err(|()| Error::value(strand, "URL cannot have a port"))?;
                create_url_with_global(this.annex().global, strand, url, out);
                Ok(())
            })
            .method("with_fragment", async move |this, strand, args, out| {
                unpack!(strand, args => fragment);
                let mut url = this.annex().inner.clone();
                if fragment.is_nil() {
                    url.set_fragment(None);
                } else {
                    let fragment = fragment
                        .as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "expected Str or nil"))?;
                    strand.access(|x| url.set_fragment(Some(fragment.as_str(x))));
                }
                create_url_with_global(this.annex().global, strand, url, out);
                Ok(())
            })
            .method_with_slots(
                "with_query",
                async move |this, strand, args, out, [mut iter, mut item, mut key, mut value]| {
                    unpack!(strand, args => ?pairs, **mut keys);
                    let mut url = this.annex().inner.clone();
                    {
                        let mut query = url.query_pairs_mut();
                        query.clear();
                        // Pairs come from either a single iterable or key arguments.
                        if let Some(pairs) = pairs {
                            if let Some((name, _)) = keys.next() {
                                return Err(Error::unexpected_key(strand, name));
                            }
                            pairs.iter(strand, &mut iter).await?;
                            while iter.next(strand, &mut item).await? {
                                item.index(strand, 0, &mut key)?;
                                item.index(strand, 1, &mut value)?;
                                query.append_pair(
                                    &key.to_string(strand)?,
                                    &value.to_string(strand)?,
                                );
                            }
                        } else {
                            for (name, value) in keys {
                                let name = name.as_str(strand);
                                query.append_pair(name, &value.to_string(strand)?);
                            }
                        }
                    }
                    create_url_with_global(this.annex().global, strand, url, out);
                    Ok(())
                },
            )
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.url.cast(other) {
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
        if let Some(other) = this.annex().global.types.url.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().inner < other.annex().inner
            }))
        } else {
            Err(Error::unsupported(strand, "`<`"))
        }
    }

    fn div<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let segment = other
            .as_str(strand)
            .ok_or_else(|| Error::type_error(strand, "expected `Str`"))?
            .to_string();
        let mut url = this.annex().inner.clone();
        if segment.starts_with('/') {
            url = url.join(&segment).into_do_data(strand)?;
        } else {
            url.path_segments_mut()
                .map_err(|_| Error::value(strand, "URL cannot be extended with path segments"))?
                .push(&segment);
        }
        create_url_with_global(this.annex().global, strand, url, out);
        Ok(())
    }
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("url")
        .value("Url", global.types.url)
        .commit();
}
