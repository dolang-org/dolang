//! The hyper side of a served connection: the task that drives it, and the
//! state each request shares with the VM (see ARCHITECTURE.md). Nothing here
//! touches the VM, so every type is `'static`, as hyper requires.

use std::{
    cell::{Cell, RefCell},
    convert::Infallible,
    error::Error,
    fmt::{self, Display, Formatter},
    future::Future,
    io,
    pin::{Pin, pin},
    rc::Rc,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use dolang::runtime::io::Read;
use futures::{
    StreamExt as _, channel::mpsc as local, future::LocalBoxFuture, io::AsyncRead as _,
    stream::FuturesUnordered,
};
use http::{HeaderName, HeaderValue, StatusCode, request::Parts};
use hyper::{
    body::{Body, Frame, Incoming, SizeHint},
    rt::Executor,
    service::service_fn,
};
use hyper_util::{rt::TokioIo, server::conn::auto};
use tokio::{
    io::{AsyncRead as TokioAsyncRead, AsyncWrite as TokioAsyncWrite, ReadBuf},
    net::TcpStream,
    sync::{Notify, mpsc, oneshot},
};

/// Wraps a transport so that dropping it (when hyper finishes or its task is
/// aborted) deposits the underlying transport into `slot` instead of closing
/// it, allowing `Connection.unwrap` to reclaim it without cloning.
pub(crate) struct Reclaimable<T> {
    inner: Option<T>,
    slot: Rc<RefCell<Option<T>>>,
}

impl<T> Reclaimable<T> {
    pub(crate) fn new(inner: T, slot: Rc<RefCell<Option<T>>>) -> Self {
        Self {
            inner: Some(inner),
            slot,
        }
    }
}

impl<T> Drop for Reclaimable<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            *self.slot.borrow_mut() = Some(inner);
        }
    }
}

impl<T: TokioAsyncRead + Unpin> TokioAsyncRead for Reclaimable<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(self.inner.as_mut().expect("reclaimed")).poll_read(cx, buf)
    }
}

impl<T: TokioAsyncWrite + Unpin> TokioAsyncWrite for Reclaimable<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.inner.as_mut().expect("reclaimed")).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.inner.as_mut().expect("reclaimed")).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.inner.as_mut().expect("reclaimed")).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.inner.as_mut().expect("reclaimed")).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.as_ref().expect("reclaimed").is_write_vectored()
    }
}

/// The head and body of a response, as the VM hands them to the task.
pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    pub(crate) body: ReplyBody,
}

pub(crate) enum ReplyBody {
    Full(Bytes),
    /// Chunks until the sender is dropped.
    Stream(local::Receiver<Bytes>),
    /// A stream to drain.
    Source(Source),
}

/// Most bytes read from a [`Source`] at once.
const SOURCE_CHUNK: usize = 64 * 1024;

/// A stream the task reads the response body from.
pub(crate) struct Source {
    reader: Box<dyn Read>,
    buf: Box<[u8]>,
    /// Reports how the drain ended. Whoever waits for it drops the receiver
    /// to stop the drain, since the reader may not outlive that wait.
    done: oneshot::Sender<io::Result<()>>,
    /// Bytes still to send when the response declares its length. hyper
    /// stops reading a body at its declared length, so the drain must end
    /// there itself.
    remaining: Option<u64>,
}

impl Source {
    pub(crate) fn new(
        reader: Box<dyn Read>,
        done: oneshot::Sender<io::Result<()>>,
        length: Option<u64>,
    ) -> Self {
        Self {
            reader,
            buf: vec![0; SOURCE_CHUNK].into(),
            done,
            remaining: length,
        }
    }

    /// Reads the next chunk, or `None` at the end of the body. A stream that
    /// ends before the declared length is an error.
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        if self.done.poll_closed(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let want = match self.remaining {
            Some(0) => return Poll::Ready(Ok(None)),
            Some(remaining) => self
                .buf
                .len()
                .min(remaining.try_into().unwrap_or(usize::MAX)),
            None => self.buf.len(),
        };
        let len = ready!(Pin::new(&mut self.reader).poll_read(cx, &mut self.buf[..want]))?;
        if let Some(remaining) = &mut self.remaining {
            if len == 0 {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            *remaining -= len as u64;
        }
        Poll::Ready(Ok(
            (len > 0).then(|| Bytes::copy_from_slice(&self.buf[..len]))
        ))
    }
}

impl Reply {
    pub(crate) fn status(status: StatusCode) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: ReplyBody::Full(Bytes::new()),
        }
    }
}

/// One request's state, shared by the task and the request's VM objects.
pub(crate) struct Exchange {
    pub(crate) head: Parts,
    /// The request body, until something reads it or the exchange ends.
    body: RefCell<Option<Incoming>>,
    /// Sends the response, until one is sent or the exchange ends.
    reply: RefCell<Option<oneshot::Sender<Reply>>>,
    /// A response was sent.
    responded: Cell<bool>,
    /// The handler is done with the request.
    finished: Cell<bool>,
    /// The handler failed after sending the head, so the body must not end
    /// cleanly.
    aborted: Cell<bool>,
    /// The peer or the connection went away before the response completed.
    gone: Cell<bool>,
    /// The connection was unwrapped, so `gone()` must not cancel an in-flight
    /// `Admitted.with` block.
    unwrapped: Rc<Cell<bool>>,
    gone_notify: Notify,
}

impl Exchange {
    pub(crate) fn is_gone(&self) -> bool {
        self.gone.get()
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished.get()
    }

    pub(crate) fn has_responded(&self) -> bool {
        self.responded.get()
    }

    /// Resolves once the exchange is gone due to the peer leaving or an abort,
    /// but stays pending if the connection was unwrapped.
    pub(crate) async fn gone(&self) {
        loop {
            let notified = self.gone_notify.notified();
            if self.gone.get() {
                if self.unwrapped.get() {
                    std::future::pending::<()>().await;
                }
                return;
            }
            notified.await;
        }
    }

    /// Marks the peer gone and drops what the task lent the VM. When `notify`
    /// is false (the connection was unwrapped), waiters are not woken so an
    /// in-flight `Admitted.with` block is not canceled while using the
    /// reclaimed `Io`.
    fn sever(&self, notify: bool) {
        self.gone.set(true);
        self.body.take();
        self.reply.take();
        if notify {
            self.gone_notify.notify_waiters();
        }
    }

    /// Sends the response. Fails if the peer is gone.
    pub(crate) fn respond(&self, reply: Reply) -> io::Result<()> {
        let sender = self.reply.take().ok_or(io::ErrorKind::BrokenPipe)?;
        self.responded.set(true);
        sender
            .send(reply)
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// Makes a streamed response body end with an error, not cleanly.
    pub(crate) fn abort(&self) {
        self.aborted.set(true);
    }

    /// Ends the handler's use of the request: an unanswered one gets a 500,
    /// and the unread body is dropped.
    pub(crate) fn finish(&self) {
        self.finished.set(true);
        self.body.take();
        if !self.responded.get() {
            let _ = self.respond(Reply::status(StatusCode::INTERNAL_SERVER_ERROR));
        }
    }

    /// Takes the request body. `None` once it was taken, or the exchange
    /// finished or went away.
    pub(crate) fn take_body(&self) -> Option<Incoming> {
        self.body.take()
    }
}

/// Severs its exchange when dropped, which happens when hyper gives up on
/// the request: the peer reset the stream, the connection ended, or the task
/// was aborted.
struct Guard {
    exchange: Option<Rc<Exchange>>,
    unwrapped: Rc<Cell<bool>>,
}

impl Guard {
    fn disarm(mut self) {
        self.exchange = None;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(exchange) = &self.exchange {
            exchange.sever(!self.unwrapped.get());
        }
    }
}

/// A streamed response body cut short by its handler.
#[derive(Debug)]
pub(crate) struct Aborted;

impl Display for Aborted {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("response aborted")
    }
}

impl Error for Aborted {}

/// A response body. Until hyper has taken all of it, dropping it severs the
/// exchange.
pub(crate) struct Outgoing {
    body: Option<ReplyBody>,
    exchange: Option<Rc<Exchange>>,
    guard: Option<Guard>,
}

impl Outgoing {
    fn empty() -> Self {
        Self {
            body: None,
            exchange: None,
            guard: None,
        }
    }

    /// Ends a drained body, dropping its reader before reporting `res`.
    fn drained(&mut self, res: io::Result<()>) {
        if let Some(ReplyBody::Source(source)) = self.body.take() {
            let Source { reader, done, .. } = source;
            drop(reader);
            let _ = done.send(res);
        }
        self.done();
    }

    fn done(&mut self) {
        self.body = None;
        if let Some(guard) = self.guard.take() {
            guard.disarm();
        }
    }
}

impl Body for Outgoing {
    type Data = Bytes;
    type Error = Aborted;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Aborted>>> {
        let chunk = match &mut self.body {
            None => return Poll::Ready(None),
            Some(ReplyBody::Full(bytes)) => {
                let bytes = std::mem::take(bytes);
                self.done();
                return Poll::Ready((!bytes.is_empty()).then(|| Ok(Frame::data(bytes))));
            }
            Some(ReplyBody::Stream(chunks)) => ready!(chunks.poll_next_unpin(cx)),
            Some(ReplyBody::Source(source)) => {
                let chunk = ready!(source.poll_chunk(cx));
                let last = source.remaining == Some(0);
                return Poll::Ready(match chunk {
                    Ok(Some(chunk)) => {
                        if last {
                            self.drained(Ok(()));
                        }
                        Some(Ok(Frame::data(chunk)))
                    }
                    Ok(None) => {
                        self.drained(Ok(()));
                        None
                    }
                    Err(err) => {
                        self.drained(Err(err));
                        Some(Err(Aborted))
                    }
                });
            }
        };
        match chunk {
            Some(chunk) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            None => {
                let aborted = self.exchange.as_ref().is_some_and(|x| x.aborted.get());
                self.done();
                Poll::Ready(aborted.then_some(Err(Aborted)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        match &self.body {
            None => SizeHint::with_exact(0),
            Some(ReplyBody::Full(bytes)) => SizeHint::with_exact(bytes.len() as u64),
            Some(ReplyBody::Source(Source {
                remaining: Some(remaining),
                ..
            })) => SizeHint::with_exact(*remaining),
            Some(ReplyBody::Stream(_) | ReplyBody::Source(_)) => SizeHint::default(),
        }
    }
}

fn status_only(status: StatusCode) -> hyper::Response<Outgoing> {
    let mut response = hyper::Response::new(Outgoing::empty());
    *response.status_mut() = status;
    response
}

/// hyper's service: offers the request to the connection's iteration and
/// waits for the response.
async fn exchange(
    request: hyper::Request<Incoming>,
    admit: mpsc::Sender<Rc<Exchange>>,
    unwrapped: Rc<Cell<bool>>,
) -> Result<hyper::Response<Outgoing>, Infallible> {
    let (head, body) = request.into_parts();
    let (reply, replied) = oneshot::channel();
    let exchange = Rc::new(Exchange {
        head,
        body: RefCell::new(Some(body)),
        reply: RefCell::new(Some(reply)),
        responded: Cell::new(false),
        finished: Cell::new(false),
        aborted: Cell::new(false),
        gone: Cell::new(false),
        unwrapped: unwrapped.clone(),
        gone_notify: Notify::new(),
    });
    let guard = Guard {
        exchange: Some(exchange.clone()),
        unwrapped,
    };
    if admit.send(exchange.clone()).await.is_err() {
        return Ok(status_only(StatusCode::SERVICE_UNAVAILABLE));
    }
    // An error here means the request was dropped unanswered.
    let Ok(reply) = replied.await else {
        return Ok(status_only(StatusCode::INTERNAL_SERVER_ERROR));
    };
    let mut response = hyper::Response::new(Outgoing {
        body: Some(reply.body),
        exchange: Some(exchange),
        guard: Some(guard),
    });
    *response.status_mut() = reply.status;
    let headers = response.headers_mut();
    for (name, value) in reply.headers {
        headers.append(name, value);
    }
    Ok(response)
}

/// Runs HTTP/2 stream tasks inside [`drive`]'s own task set, so aborting it
/// drops them too.
#[derive(Clone)]
struct LocalExec(local::UnboundedSender<LocalBoxFuture<'static, ()>>);

impl<F: Future<Output = ()> + 'static> Executor<F> for LocalExec {
    fn execute(&self, fut: F) {
        let _ = self.0.unbounded_send(Box::pin(fut));
    }
}

/// Serves one connection until it ends, offering each request on `admit`.
/// Once `shutdown` fires, the connection shuts down gracefully.
pub(crate) async fn drive(
    stream: Reclaimable<TcpStream>,
    admit: mpsc::Sender<Rc<Exchange>>,
    mut shutdown: oneshot::Receiver<()>,
    unwrapped: Rc<Cell<bool>>,
) {
    let (exec_tx, mut exec_rx) = local::unbounded();
    let builder = auto::Builder::new(LocalExec(exec_tx));
    let service = service_fn(move |request| exchange(request, admit.clone(), unwrapped.clone()));
    let mut conn = pin!(builder.serve_connection(TokioIo::new(stream), service));
    let mut tasks = FuturesUnordered::<LocalBoxFuture<'static, ()>>::new();
    let mut stopping = false;
    loop {
        tokio::select! {
            _ = conn.as_mut() => break,
            _ = &mut shutdown, if !stopping => {
                stopping = true;
                conn.as_mut().graceful_shutdown();
            }
            Some(task) = exec_rx.next() => tasks.push(task),
            Some(()) = tasks.next(), if !tasks.is_empty() => {}
        }
    }
}
