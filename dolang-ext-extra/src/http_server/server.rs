//! The HTTP half: serving an accepted connection, and the objects a script
//! handles its requests with.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    future::poll_fn,
    io,
    marker::PhantomData,
    net::SocketAddr,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll, ready},
};

use crate::net::{claim_accepted, open_tcp_stream};
use crate::url::create_url;
use bytes::{Buf as _, Bytes};
use dolang::runtime::{
    AllocExt as _, Arg, Error, Object, Result, Slot, State, Strand, Value, call,
    error::ErrorKind,
    io::{
        self as byte_io, ByteHandle, ByteIo, IntoByteIo, IoCaps, IoResultExt as _, Read,
        Shared as SharedIo,
    },
    object::{self, DictLike, DictViewSink, Instance, TypeBuilder},
    strand::InterruptMask,
    unpack,
    value::{TypeObject, View},
    vm::ModuleBuilder,
    with_instance, with_interrupt_mask, with_interrupt_token, with_slots,
};
use dolang_ext_core::time::{as_datetime, datetime};
use futures::{
    SinkExt as _,
    channel::mpsc as local,
    future::{AbortHandle, Abortable},
    io::{AsyncRead, AsyncWrite},
};
use http::{
    HeaderName, HeaderValue, Method, StatusCode,
    header::{CONTENT_LENGTH, HOST},
    request::Parts,
    uri::Authority,
};
use hyper::body::{Body as _, Incoming};
use tokio::{
    net::TcpStream,
    sync::{Mutex, mpsc, oneshot, watch},
};

use crate::http_server::{
    conn::{self, Exchange, Reclaimable, Reply, ReplyBody, Source},
    global::Global,
};

/// Requests a connection can hold between hyper and its iteration.
const ADMIT_QUEUE: usize = 1;

/// Runs `block` with an already-disconnected `Connection` (yields no requests,
/// and `unwrap` raises `StateError`), used when an `Accepted` was closed
/// before being claimed.
async fn serve_closed<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    block: &Value<'v>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let (abort, _registration) = AbortHandle::new_pair();
    let (_done, finished) = watch::channel(true);
    let zero: SocketAddr = ([0, 0, 0, 0], 0).into();
    with_slots!(strand, |mut connection| {
        global.types.connection.create_with_annex(
            strand,
            Connection,
            ConnectionAnnex {
                global,
                local: zero,
                peer: zero,
                admitted: Rc::new(Mutex::new(None)),
                pending: Rc::new(RefCell::new(Vec::new())),
                abort,
                finished,
                reclaimed: Rc::new(RefCell::new(None)),
                unwrapped: Rc::new(Cell::new(false)),
                closed: Rc::new(Cell::new(true)),
            },
            &mut connection,
        );
        call!(strand, block, &connection, out)
    })
}

/// Runs `block` with a `Connection` serving `stream`, which is closed by the
/// time this returns unless unwrapped. On a normal exit or any non-abort error,
/// shuts down the connection gracefully and drains under `InterruptMask::DO`;
/// an abort cuts the connection off immediately.
async fn serve<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    stream: TcpStream,
    peer: SocketAddr,
    block: &Value<'v>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let local = stream.local_addr().into_do_io(strand)?;
    let (admit, admitted) = mpsc::channel(ADMIT_QUEUE);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (abort, registration) = AbortHandle::new_pair();
    let (done, mut finished) = watch::channel(false);
    let reclaimed = Rc::new(RefCell::new(None));
    let unwrapped = Rc::new(Cell::new(false));
    let closed = Rc::new(Cell::new(false));
    let task = Abortable::new(
        conn::drive(
            Reclaimable::new(stream, reclaimed.clone()),
            admit,
            shutdown_rx,
            unwrapped.clone(),
        ),
        registration,
    );
    strand.vm().spawn_task(async move {
        let _ = task.await;
        let _ = done.send(true);
    });
    let admitted = Rc::new(Mutex::new(Some(admitted)));
    let pending = Rc::new(RefCell::new(Vec::<Weak<Exchange>>::new()));
    with_slots!(strand, |mut connection| {
        global.types.connection.create_with_annex(
            strand,
            Connection,
            ConnectionAnnex {
                global,
                local,
                peer,
                admitted: admitted.clone(),
                pending: pending.clone(),
                abort: abort.clone(),
                finished: finished.clone(),
                reclaimed: reclaimed.clone(),
                unwrapped: unwrapped.clone(),
                closed: closed.clone(),
            },
            &mut connection,
        );
        let res = call!(strand, block, &connection, out);
        // Stop admitting new requests and finish any unclaimed exchanges so
        // graceful shutdown cannot hang waiting for GC.
        with_interrupt_mask!(strand, InterruptMask::all(), {
            admitted.lock().await.take();
        });
        if unwrapped.get() {
            // `unwrap` already aborted hyper and took ownership of the stream.
            closed.set(true);
            with_interrupt_mask!(strand, InterruptMask::all(), {
                let _ = finished.wait_for(|&done| done).await;
            });
            return res;
        }
        for weak in pending.take() {
            if let Some(exchange) = weak.upgrade()
                && !exchange.is_finished()
            {
                exchange.finish();
            }
        }
        let aborted = strand.interrupt_token().is_aborted()
            || matches!(&res, Err(err) if err.kind() == ErrorKind::Abort);
        let drained = if !aborted {
            let _ = shutdown_tx.send(());
            with_interrupt_mask!(strand, InterruptMask::DO, {
                strand
                    .interrupt_guard(async |_strand| {
                        let _ = finished.wait_for(|&done| done).await;
                        Ok(())
                    })
                    .await
            })
        } else {
            Ok(())
        };
        if aborted || drained.is_err() {
            abort.abort();
            with_interrupt_mask!(strand, InterruptMask::all(), {
                let _ = finished.wait_for(|&done| done).await;
            });
        }
        closed.set(true);
        // Close the underlying stream if it was never unwrapped.
        reclaimed.borrow_mut().take();
        drained?;
        res
    })
}

pub(crate) struct Connection;

pub(crate) struct ConnectionAnnex<'v> {
    global: State<'v, Global<'v>>,
    /// The address the connection was accepted on.
    local: SocketAddr,
    /// The peer's address.
    peer: SocketAddr,
    /// The requests hyper offers. A lock, so strands can share the iteration.
    admitted: Rc<Mutex<Option<mpsc::Receiver<Rc<Exchange>>>>>,
    /// Exchanges handed out by `next`, so leaving `serve` can finish any that
    /// were never claimed.
    pending: Rc<RefCell<Vec<Weak<Exchange>>>>,
    /// Aborts hyper's connection task.
    abort: AbortHandle,
    /// Signals when `conn::drive` has dropped and deposited the stream.
    finished: watch::Receiver<bool>,
    /// Holds the reclaimed stream once `conn::drive` drops.
    reclaimed: Rc<RefCell<Option<TcpStream>>>,
    /// Set once `unwrap` has claimed the stream.
    unwrapped: Rc<Cell<bool>>,
    /// Set once `serve` has exited.
    closed: Rc<Cell<bool>>,
}

impl<'v> Object<'v> for Connection {
    const NAME: &'v str = "Connection";
    const MODULE: &'v str = "http.server";
    type Annex = ConnectionAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            // `next` holds the lock on the requests, so calls already take turns
            .method("locked", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                strand.store(out, this);
                Ok(())
            })
            .method("unwrap", async move |this, strand, args, out| {
                unpack!(strand, args => ?block);
                let annex = this.annex();
                if annex.closed.get() {
                    return Err(Error::state_error(strand, "connection closed"));
                }
                if annex.unwrapped.replace(true) {
                    return Err(Error::state_error(strand, "connection already unwrapped"));
                }
                // Abort hyper before awaiting anything: this drops `admit`
                // immediately so any strand waiting in `Connection.next`
                // wakes up without deadlocking.
                annex.abort.abort();
                let mut finished = annex.finished.clone();
                with_interrupt_mask!(strand, InterruptMask::all(), {
                    let _ = finished.wait_for(|&done| done).await;
                });
                let Some(stream) = annex.reclaimed.borrow_mut().take() else {
                    return Err(Error::state_error(strand, "connection closed"));
                };
                open_tcp_stream(strand, stream, annex.peer, block.as_deref(), out).await
            })
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let annex = this.annex();
        loop {
            let exchange = {
                let mut guard = annex.admitted.lock().await;
                match guard.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => return Ok(false),
                }
            };
            let Some(exchange) = exchange else {
                return Ok(false);
            };
            if exchange.is_gone() {
                continue;
            }
            {
                let mut pending = annex.pending.borrow_mut();
                if pending.len() == pending.capacity() {
                    pending.retain(|weak| weak.upgrade().is_some_and(|ex| !ex.is_finished()));
                }
                pending.push(Rc::downgrade(&exchange));
            }
            annex.global.types.admitted.create_with_annex(
                strand,
                Admitted { claimed: false },
                ExchangeAnnex {
                    global: annex.global,
                    local: annex.local,
                    exchange,
                },
                out,
            );
            return Ok(true);
        }
    }
}

/// The annex of both `Admitted` and `Request`.
#[derive(Clone)]
pub(crate) struct ExchangeAnnex<'v> {
    global: State<'v, Global<'v>>,
    /// The address the request's connection was accepted on.
    local: SocketAddr,
    exchange: Rc<Exchange>,
}

/// Validates a `Host` header or URI authority, rejecting empty hosts and
/// userinfo (`@`) as well as any characters invalid in an HTTP authority
/// (`/`, `?`, `#`, whitespace, etc.).
fn valid_authority(raw: &str) -> Option<Authority> {
    let authority: Authority = raw.parse().ok()?;
    if authority.host().is_empty() || authority.as_str().contains('@') {
        return None;
    }
    Some(authority)
}

/// The URL a request asked for. Its authority is the one the client named,
/// or the connection's own address when it named none that parses.
fn request_url(head: &Parts, local: SocketAddr) -> std::result::Result<url::Url, url::ParseError> {
    // An asterisk or authority target names no path.
    let target = head
        .uri
        .path_and_query()
        .map(|target| target.as_str())
        .filter(|target| target.starts_with('/'))
        .unwrap_or("/");
    let named = match head.uri.authority() {
        Some(authority) => valid_authority(authority.as_str()),
        None => head
            .headers
            .get(HOST)
            .and_then(|value| value.to_str().ok())
            .and_then(valid_authority),
    };
    let named = named.and_then(|host| url::Url::parse(&format!("http://{host}{target}")).ok());
    match named {
        Some(url) => Ok(url),
        None => url::Url::parse(&format!("http://{local}{target}")),
    }
}

fn header_value_to_str(value: &HeaderValue) -> Cow<'_, str> {
    match value.to_str() {
        Ok(value) => Cow::Borrowed(value),
        Err(_) => String::from_utf8_lossy(value.as_bytes()),
    }
}

/// Stores a header value: a `time.DateTime` if it parses as an HTTP date, as
/// the `http` client's `Response.headers` does, and otherwise a string.
fn header_value_or_datetime<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &HeaderValue,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let value_str = header_value_to_str(value);
    if let Ok(time) = httpdate::parse_http_date(value_str.as_ref()) {
        datetime(strand, time, &mut out).map_err(|err| Error::runtime(strand, err))
    } else {
        strand.store(&mut out, value_str.as_ref());
        Ok(())
    }
}

fn header_value_from_slot<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Slot<'v, '_>,
) -> Result<'v, 's, HeaderValue> {
    if let Some(time) = as_datetime(strand, value) {
        return HeaderValue::from_str(&httpdate::fmt_http_date(time))
            .map_err(|err| Error::value(strand, err.to_string()));
    }
    HeaderValue::from_bytes(value.to_string(strand)?.as_bytes())
        .map_err(|err| Error::value(strand, err.to_string()))
}

/// Lazy dict-like view of a request's headers. A name can repeat, so `get`
/// selects among its values as `Dict.get` does.
struct Headers<T>(PhantomData<T>);

impl<'v, T: Object<'v, Annex = ExchangeAnnex<'v>>> DictLike<'v> for Headers<T> {
    type Object = T;
    const MODULE: &'v str = "http.server";
    const NAME: &'v str = "Headers";

    fn len(&self, this: Instance<'v, '_, T>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().exchange.head.headers.len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, T>,
        strand: &'a mut Strand<'v, 's>,
        key: &Value<'v>,
        instance: i64,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let Some(key) = key.as_str(strand) else {
            return Ok(false);
        };
        let Some(name) = strand.access(|x| HeaderName::from_bytes(key.as_str(x).as_bytes()).ok())
        else {
            return Ok(false);
        };
        let annex = this.annex();
        let mut values = annex.exchange.head.headers.get_all(&name).iter();
        let found = if instance >= 0 {
            values.nth(instance as usize)
        } else {
            let values: Vec<_> = values.collect();
            let index = values.len().checked_sub(instance.unsigned_abs() as usize);
            index.and_then(|index| values.get(index).copied())
        };
        match found {
            Some(value) => {
                header_value_or_datetime(strand, value, out)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn flatten<'s>(
        &self,
        this: Instance<'v, '_, T>,
        strand: &mut Strand<'v, 's>,
        sink: &mut DictViewSink<'v, '_>,
    ) -> Result<'v, 's, ()> {
        for (name, value) in &this.annex().exchange.head.headers {
            with_slots!(strand, |mut tmp| {
                header_value_or_datetime(strand, value, Slot::reborrow(&mut tmp))?;
                sink.push(strand, name.as_str(), &tmp);
                Ok(())
            })?;
        }
        Ok(())
    }
}

/// Adds the getters for a request's head.
fn head<'v, 'a, T: Object<'v, Annex = ExchangeAnnex<'v>>>(
    builder: TypeBuilder<'v, 'a, T>,
) -> TypeBuilder<'v, 'a, T> {
    builder
        .get("method", |this, strand, out| {
            strand.store(out, this.annex().exchange.head.method.as_str());
            Ok(())
        })
        .get("path", |this, strand, out| {
            strand.store(out, this.annex().exchange.head.uri.path());
            Ok(())
        })
        .get("query", |this, strand, out| {
            match this.annex().exchange.head.uri.query() {
                Some(query) => strand.store(out, query),
                None => strand.store(out, dolang::runtime::value::Nil),
            }
            Ok(())
        })
        .get("url", |this, strand, out| {
            let annex = this.annex();
            let url = request_url(&annex.exchange.head, annex.local)
                .map_err(|err| Error::data(strand, err.to_string()))?;
            create_url(strand, url, out);
            Ok(())
        })
        .get("headers", |this, strand, out| {
            strand.dict_view(this, Headers(PhantomData), out);
            Ok(())
        })
}

pub(crate) struct Admitted {
    /// `with` was called.
    claimed: bool,
}

impl<'v> Object<'v> for Admitted {
    const NAME: &'v str = "Admitted";
    const MODULE: &'v str = "http.server";
    type Annex = ExchangeAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        head(builder).method("with", async move |this, strand, args, out| {
            unpack!(strand, args => block);
            {
                let mut borrow = this.borrow_mut(strand)?;
                if borrow.claimed {
                    return Err(Error::state_error(strand, "request already claimed"));
                }
                borrow.claimed = true;
            }
            let annex = this.annex();
            let exchange = annex.exchange.clone();
            with_slots!(strand, |mut request| {
                annex.global.types.request.create_with_annex(
                    strand,
                    Request,
                    annex.clone(),
                    &mut request,
                );
                // The block runs under its own token, which is canceled if the
                // peer goes away. It inherits the strand's cancellation unless
                // the strand masks it, and then sees only its own.
                let mask = strand.interrupt_mask();
                let outer = strand.interrupt_token();
                let token = outer.nested(mask & InterruptMask::CANCELED);
                let (abort, registration) = AbortHandle::new_pair();
                let watch = {
                    let (exchange, token) = (exchange.clone(), token.clone());
                    async move {
                        exchange.gone().await;
                        token.cancel();
                    }
                };
                strand.vm().spawn_task(async move {
                    let _ = Abortable::new(watch, registration).await;
                });
                let res = with_interrupt_mask!(strand, mask - InterruptMask::CANCELED, {
                    with_interrupt_token!(
                        strand,
                        token.clone(),
                        call!(strand, block, &request, out)
                    )
                });
                abort.abort();
                exchange.finish();
                let interrupted = outer.is_canceled() || outer.is_timed_out() || outer.is_aborted();
                match res {
                    // The strand wasn't canceled, only the block, so the
                    // cancellation leaves as the reason for it.
                    Err(err)
                        if err.kind() == ErrorKind::Canceled
                            && token.is_canceled()
                            && !interrupted =>
                    {
                        Err(io::Error::from(io::ErrorKind::BrokenPipe)).into_do_io(strand)
                    }
                    res => res,
                }
            })
        })
    }
}

/// Reads a request's body.
struct BodyRead {
    body: Incoming,
    /// The unread rest of the current chunk.
    chunk: Bytes,
}

impl BodyRead {
    /// Reads the next chunk, or `None` at the end of the body.
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        loop {
            match ready!(Pin::new(&mut self.body).poll_frame(cx)) {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Poll::Ready(Ok(Some(data)));
                    }
                }
                Some(Err(err)) => return Poll::Ready(Err(io::Error::other(err))),
                None => return Poll::Ready(Ok(None)),
            }
        }
    }
}

impl AsyncRead for BodyRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        while self.chunk.is_empty() {
            match ready!(self.poll_chunk(cx))? {
                Some(chunk) => self.chunk = chunk,
                None => return Poll::Ready(Ok(0)),
            }
        }
        let len = buf.len().min(self.chunk.len());
        buf[..len].copy_from_slice(&self.chunk[..len]);
        self.chunk.advance(len);
        Poll::Ready(Ok(len))
    }
}

/// Takes a request's body to read it, which only one reader may.
fn take_body<'v, 's>(strand: &mut Strand<'v, 's>, exchange: &Exchange) -> Result<'v, 's, BodyRead> {
    match exchange.take_body() {
        Some(body) => Ok(BodyRead {
            body,
            chunk: Bytes::new(),
        }),
        None if exchange.is_gone() => {
            Err(io::Error::from(io::ErrorKind::ConnectionReset)).into_do_io(strand)
        }
        None if exchange.is_finished() => Err(Error::state_error(strand, "request finished")),
        None => Err(Error::state_error(strand, "body already read")),
    }
}

/// The bytes of a `Str` or `Bin` argument.
fn bytes<'v, 's>(strand: &mut Strand<'v, 's>, value: &Slot<'v, '_>) -> Result<'v, 's, Bytes> {
    if let Some(bin) = value.as_bin(strand) {
        return Ok(Bytes::from(bin.to_vec()));
    }
    if value.as_str(strand).is_some() {
        return Ok(Bytes::from(value.to_string(strand)?));
    }
    Err(Error::type_error(strand, "expected Str or Bin"))
}

pub(crate) struct Request;

impl<'v> Object<'v> for Request {
    const NAME: &'v str = "Request";
    const MODULE: &'v str = "http.server";
    type Annex = ExchangeAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let status = builder.sym("status");
        let headers = builder.sym("headers");
        head(builder)
            .method("body", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let mut read = take_body(strand, &this.annex().exchange)?;
                let mut body = Vec::new();
                while let Some(chunk) =
                    poll_fn(|cx| read.poll_chunk(cx)).await.into_do_io(strand)?
                {
                    body.extend_from_slice(&chunk);
                }
                strand.store(out, &body[..]);
                Ok(())
            })
            .method("io", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let read = take_body(strand, &this.annex().exchange)?;
                strand.store(out, ByteHandle::read(read));
                Ok(())
            })
            .method("respond", async move |this, strand, args, mut out| {
                unpack!(strand, args => ?body, ?:status, ?:headers);
                let annex = this.annex();
                let exchange = &annex.exchange;
                let status = match status {
                    Some(status) => status
                        .as_int(strand)
                        .and_then(|status| u16::try_from(status).ok())
                        .and_then(|status| StatusCode::from_u16(status).ok())
                        .ok_or_else(|| Error::value(strand, "status out of range"))?,
                    None => StatusCode::OK,
                };
                let mut fields = Vec::new();
                if let Some(headers) = headers {
                    let dict = headers
                        .as_dict(strand)
                        .ok_or_else(|| Error::type_error(strand, "headers must be a dict"))?;
                    with_slots!(strand, |mut key, mut value| {
                        let mut pairs = dict.pairs();
                        while pairs.next(
                            strand,
                            Slot::reborrow(&mut key),
                            Slot::reborrow(&mut value),
                        )? {
                            let name = HeaderName::from_bytes(key.to_string(strand)?.as_bytes())
                                .map_err(|err| Error::value(strand, err.to_string()))?;
                            fields.push((name, header_value_from_slot(strand, &value)?));
                        }
                        Ok(())
                    })?;
                }
                if exchange.is_finished() {
                    return Err(Error::state_error(strand, "request finished"));
                }
                if exchange.has_responded() {
                    return Err(Error::state_error(strand, "response already sent"));
                }
                let content = match &body {
                    None => Content::Whole(Bytes::new()),
                    Some(body) if body.is_nil() => Content::Whole(Bytes::new()),
                    Some(body)
                        if body.as_bin(strand).is_some() || body.as_str(strand).is_some() =>
                    {
                        Content::Whole(bytes(strand, body)?)
                    }
                    // A stream is drained, and anything else is the block
                    // that writes the body.
                    Some(body) => {
                        let handle = byte_io::get(strand, body, |strand, caps| {
                            if caps.contains(IoCaps::READ) {
                                Ok(())
                            } else {
                                Err(Error::value(strand, "body must be readable"))
                            }
                        });
                        match handle {
                            Ok(handle) => {
                                Content::Source(handle.into_read().expect("body is readable"))
                            }
                            Err(err) if err.kind() == ErrorKind::Unsupported => {
                                Content::Block(body)
                            }
                            Err(err) => return Err(err),
                        }
                    }
                };
                let bodiless = bodiless(&exchange.head.method, status);
                let block = match content {
                    // hyper drops the body of a response that has none
                    // without reading it, which would look like the peer
                    // leaving. Such a response may declare the length of the
                    // body it stands for.
                    Content::Whole(_) | Content::Source(_) if bodiless => {
                        let reply = Reply {
                            status,
                            headers: fields,
                            body: ReplyBody::Full(Bytes::new()),
                        };
                        return exchange.respond(reply).into_do_io(strand);
                    }
                    Content::Whole(whole) => {
                        if declared_length(&fields).is_some_and(|n| n != whole.len() as u64) {
                            return Err(Error::value(
                                strand,
                                "content-length differs from the body's length",
                            ));
                        }
                        let reply = Reply {
                            status,
                            headers: fields,
                            body: ReplyBody::Full(whole),
                        };
                        return exchange.respond(reply).into_do_io(strand);
                    }
                    Content::Source(reader) => {
                        let (done, drained) = oneshot::channel();
                        let length = declared_length(&fields);
                        let reply = Reply {
                            status,
                            headers: fields,
                            body: ReplyBody::Source(Source::new(reader, done, length)),
                        };
                        exchange.respond(reply).into_do_io(strand)?;
                        // The stream is its owner's again once this returns,
                        // and leaving early stops the task reading it.
                        let res = match drained.await {
                            Ok(res) => res,
                            Err(_) => Err(io::ErrorKind::BrokenPipe.into()),
                        };
                        return res.into_do_io(strand);
                    }
                    Content::Block(block) => block,
                };
                // A response with no body takes the block's writes and
                // drops them, as it leaves a stream undrained.
                let (chunks, body) = if bodiless {
                    (None, ReplyBody::Full(Bytes::new()))
                } else {
                    let (chunks, receiver) = local::channel(0);
                    (Some(chunks), ReplyBody::Stream(receiver))
                };
                let reply = Reply {
                    status,
                    headers: fields,
                    body,
                };
                exchange.respond(reply).into_do_io(strand)?;
                with_slots!(strand, |mut response| {
                    annex.global.types.response.create_with_annex(
                        strand,
                        Response {
                            writer: Some(SharedIo::new(ChunkWriter(chunks))),
                        },
                        exchange.clone(),
                        &mut response,
                    );
                    let res = call!(strand, block, &response, &mut out);
                    if res.is_err() {
                        exchange.abort();
                    }
                    let writer = with_instance!(
                        strand,
                        annex.global.types.response.cast(&response).unwrap(),
                        |response| response
                            .borrow_mut(strand)
                            .map(|mut response| response.writer.take())
                    );
                    // Ending the writer ends the body, and every handle lent
                    // from it.
                    let closed = match writer {
                        Ok(writer) => {
                            with_interrupt_mask!(strand, InterruptMask::all(), {
                                end(writer).await;
                            });
                            Ok(())
                        }
                        Err(err) => Err(err),
                    };
                    // The block's value is dropped.
                    strand.store(out, dolang::runtime::value::Nil);
                    res.and(closed)
                })
            })
    }
}

/// What `respond` was given as the body.
enum Content<'a, 'v, 'b> {
    Whole(Bytes),
    Source(Box<dyn Read>),
    Block(&'a Slot<'v, 'b>),
}

/// The length a response's headers declare for its body.
fn declared_length(fields: &[(HeaderName, HeaderValue)]) -> Option<u64> {
    let (_, value) = fields.iter().find(|(name, _)| name == CONTENT_LENGTH)?;
    value.to_str().ok()?.parse().ok()
}

/// Whether a response to `method` with `status` carries no body.
fn bodiless(method: &Method, status: StatusCode) -> bool {
    method == Method::HEAD
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
}

/// Writes a response body: each write is a chunk the task sends as it is.
/// Without a sender the response has no body, and writes are dropped.
struct ChunkWriter(Option<local::Sender<Bytes>>);

impl ChunkWriter {
    /// Sends a chunk, waiting while the connection is behind.
    async fn send(&mut self, chunk: Bytes) -> io::Result<()> {
        let Some(sender) = &mut self.0 else {
            return Ok(());
        };
        let sent = sender.send(chunk).await;
        sent.map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

impl AsyncWrite for ChunkWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let Some(sender) = &mut self.0 else {
            return Poll::Ready(Ok(buf.len()));
        };
        let ready = ready!(sender.poll_ready(cx));
        let sent = ready.and_then(|()| sender.start_send(Bytes::copy_from_slice(buf)));
        Poll::Ready(match sent {
            Ok(()) => Ok(buf.len()),
            Err(_) => Err(io::ErrorKind::BrokenPipe.into()),
        })
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Ends a response body, once a write in progress on a lent handle is done.
async fn end(writer: Option<SharedIo<ChunkWriter>>) {
    if let Some(mut writer) = writer {
        writer.close().await;
    }
}

/// A response body being written, shared with the handles it lends.
pub(crate) struct Response {
    /// Until the `respond` block exits or the response is closed.
    writer: Option<SharedIo<ChunkWriter>>,
}

impl<'v> IntoByteIo<'v> for Response {
    fn caps<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, IoCaps> {
        Ok(IoCaps::WRITE)
    }

    fn get<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, ByteHandle> {
        let writer = self.writer.as_ref().expect("response is finished");
        Ok(ByteHandle::write(writer.clone()))
    }
}

impl<'v> Object<'v> for Response {
    const NAME: &'v str = "Response";
    const MODULE: &'v str = "http.server";
    type Annex = Rc<Exchange>;
    type Type = ();
    type TypeAnnex = ();

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut object::Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let mut borrow = this.borrow_mut(request)?;
            if borrow.writer.is_none() {
                return Err(Error::state_error(request, "response finished"));
            }
            request.provide::<ByteIo>(&mut *borrow)?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let mut builder = builder
            .supertype(TypeObject::Io)
            .get("writable", |this, strand, out| {
                let open = this.borrow(strand)?.writer.is_some();
                strand.store(out, open);
                Ok(())
            });
        // A write takes all of it, so `write_some` is `write`.
        for name in ["write", "write_some"] {
            builder = builder.method(name, async move |this, strand, args, out| {
                let mut data = Vec::new();
                for arg in args {
                    let piece = match arg {
                        Arg::Pos(piece) => piece,
                        Arg::Key(key, _) => return Err(Error::unexpected_key(strand, key)),
                    };
                    match piece.view(strand) {
                        View::Str(s) => data.extend_from_slice(s.pin().as_bytes()),
                        View::Bin(b) => data.extend_from_slice(&b.pin()),
                        _ => return Err(Error::type_error(strand, "expected bytes")),
                    }
                }
                let writer = this.borrow(strand)?.writer.clone();
                let Some(mut writer) = writer else {
                    return Err(Error::state_error(strand, "response finished"));
                };
                let len = data.len();
                if len > 0 {
                    let sent = async { writer.lock().await?.send(Bytes::from(data)).await };
                    sent.await.into_do_io(strand)?;
                }
                strand.store(out, len);
                Ok(())
            });
        }
        builder.method("close", async move |this, strand, args, _out| {
            unpack!(strand, args =>);
            let writer = this.borrow_mut(strand)?.writer.take();
            end(writer).await;
            Ok(())
        })
    }
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let tls = global.syms.tls;
    module
        .value("Connection", global.types.connection)
        .value("Admitted", global.types.admitted)
        .value("Request", global.types.request)
        .value("Response", global.types.response)
        .function("serve_stream", async move |strand, args, out| {
            unpack!(strand, args => accepted, block, ?:tls);
            if let Some(tls) = tls
                && !matches!(tls.view(strand), View::Nil)
            {
                return Err(Error::unsupported(strand, "TLS is not yet supported"));
            }
            match claim_accepted(strand, &accepted)? {
                Some((stream, peer)) => serve(strand, global, stream, peer, &block, out).await,
                None => serve_closed(strand, global, &block, out).await,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts_with_host(host: Option<&str>, target: &str) -> Parts {
        let mut builder = http::Request::builder().uri(target);
        if let Some(host) = host {
            builder = builder.header(HOST, host);
        }
        builder.body(()).unwrap().into_parts().0
    }

    #[test]
    fn request_url_validates_host_header() {
        let local: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let ok = request_url(&parts_with_host(Some("example.com:8443"), "/a?b=1"), local).unwrap();
        assert_eq!(ok.as_str(), "http://example.com:8443/a?b=1");

        let ipv6 = request_url(&parts_with_host(Some("[::1]:9000"), "/"), local).unwrap();
        assert_eq!(ipv6.as_str(), "http://[::1]:9000/");

        for bad in [
            "evil.com/injected",
            "user@evil.com",
            "evil.com?x=1",
            "evil.com#frag",
            "",
        ] {
            let url = request_url(&parts_with_host(Some(bad), "/real"), local).unwrap();
            assert_eq!(
                url.as_str(),
                "http://127.0.0.1:8080/real",
                "bad host: {bad}"
            );
        }
    }
}
