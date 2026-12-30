//! Request bodies.
//!
//! A `Str` or `Bin` is sent whole, an `Io` is read through its byte handle, and a block
//! writes the body to a stream. Native targets stream the last two while the request is
//! sent. The browser's fetch API cannot stream request bodies, so on wasm the body is
//! collected before sending.

use dolang::runtime::{
    Error, Result, Strand, Value,
    error::ErrorKind,
    io::{self, IoCaps},
    value::TypeObject,
};

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) use browser::{Bodies, send_block};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) use native::{Bodies, send_block};

/// What a request was given as a body.
pub(crate) enum Content {
    Text(String),
    Bytes(Vec<u8>),
    Stream(Box<dyn io::Read>),
    /// The value is a block that writes the body.
    Block,
}

impl Content {
    /// Classifies `value`, raising a `TypeError` if it can't be a body.
    pub(crate) fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        value: &Value<'v>,
    ) -> Result<'v, 's, Self> {
        if let Some(bin) = value.as_bin(strand) {
            return Ok(Self::Bytes(bin.to_vec()));
        }
        if let Some(str) = value.as_str(strand) {
            return Ok(Self::Text(str.to_string()));
        }
        let handle = io::get(strand, value, |strand, caps| {
            if caps.contains(IoCaps::READ) {
                Ok(())
            } else {
                Err(Error::value(strand, "body must be readable"))
            }
        });
        match handle {
            Ok(handle) => match handle.into_read() {
                Ok(reader) => Ok(Self::Stream(reader)),
                Err(_) => Err(Error::value(strand, "body must be readable")),
            },
            Err(err) if err.kind() != ErrorKind::Unsupported => Err(err),
            Err(_) if value.is_instance_of(strand, TypeObject::Func) => Ok(Self::Block),
            Err(_) => Err(Error::type_error(
                strand,
                "body: expected Str, Bin, Io or a block",
            )),
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod native {
    use std::{
        fmt,
        future::{Future as _, poll_fn},
        pin::{Pin, pin},
        sync::{Arc, Mutex, MutexGuard, PoisonError},
        task::{Context, Poll, Waker, ready},
    };

    use bytes::Bytes;
    use dolang::runtime::{
        AllocExt as _, Error, Result, State, Strand, Value, call,
        io::{self, ByteHandle, Shared},
        method,
        strand::InterruptMask,
        with_interrupt_mask, with_slots,
    };
    use futures::{
        AsyncReadExt as _, AsyncWrite, FutureExt as _, Stream,
        channel::mpsc::{Receiver, Sender, channel},
        stream,
    };

    use crate::http::{global::Global, module::ResultExt as _};

    /// The most bytes one read or write of a body takes.
    const CHUNK_SIZE: usize = 64 * 1024;

    /// The error reqwest sees when a body fails; the real one waits in [`Bodies`], or is
    /// the block's.
    #[derive(Debug)]
    struct BodyError;

    impl fmt::Display for BodyError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "request body stream error")
        }
    }

    impl std::error::Error for BodyError {}

    /// Streamed request bodies, and the first error any of them raised.
    pub(crate) struct Bodies {
        error: Arc<Mutex<Option<std::io::Error>>>,
    }

    impl Bodies {
        pub(crate) fn new() -> Self {
            Self {
                error: Arc::new(Mutex::new(None)),
            }
        }

        /// Returns a body that streams `reader` while the request is sent.
        pub(crate) async fn add<'v, 's>(
            &mut self,
            _strand: &mut Strand<'v, 's>,
            reader: Box<dyn io::Read>,
        ) -> Result<'v, 's, reqwest::Body> {
            let error = self.error.clone();
            let stream = stream::try_unfold(reader, move |mut reader| {
                let error = error.clone();
                async move {
                    let mut buf = vec![0; CHUNK_SIZE];
                    match reader.read(&mut buf).await {
                        Ok(0) => Ok(None),
                        Ok(len) => {
                            buf.truncate(len);
                            Ok(Some((Bytes::from(buf), reader)))
                        }
                        Err(err) => {
                            if let Ok(mut slot) = error.lock() {
                                slot.get_or_insert(err);
                            }
                            Err(BodyError)
                        }
                    }
                }
            });
            Ok(reqwest::Body::wrap_stream(stream))
        }

        /// Sends the request, failing with a body's own error if one failed.
        pub(crate) async fn send<'v, 's>(
            self,
            strand: &mut Strand<'v, 's>,
            builder: reqwest::RequestBuilder,
        ) -> Result<'v, 's, reqwest::Response> {
            let response = builder.send().await;
            if let Some(err) = self.error.lock().ok().and_then(|mut slot| slot.take()) {
                return Err(io::error(strand, err));
            }
            response.into_http(strand)
        }
    }

    /// Sends the request with the body that `block` writes.
    ///
    /// The server may answer, or stop reading, before the block is done. The block runs
    /// on, and once nothing reads the body its writes raise a `BrokenPipeError`. If that
    /// error leaves the block, the outcome of the request replaces it.
    pub(crate) async fn send_block<'v, 's>(
        strand: &mut Strand<'v, 's>,
        global: State<'v, Global<'v>>,
        builder: reqwest::RequestBuilder,
        block: &Value<'v>,
    ) -> Result<'v, 's, reqwest::Response> {
        let (sender, receiver) = channel(0);
        let body = Arc::new(Mutex::new(Body {
            receiver: Some(receiver),
            end: None,
            waker: None,
        }));
        // Fails the body unless the block completes it, also if this future is dropped.
        let mut upload = Upload {
            body: body.clone(),
            armed: true,
        };
        let send = builder
            .body(reqwest::Body::wrap_stream(BodyStream(body)))
            .send();
        let mut send = pin!(send.fuse());
        let mut early = None;
        let mut writer = Shared::new(ChunkWriter(sender));

        let res = with_slots!(strand, |mut stream, mut tmp| {
            strand.store(&mut stream, ByteHandle::write(writer.clone()));
            let res = {
                let mut call = pin!(async { call!(strand, block, &stream, &mut tmp) });
                poll_fn(|cx| {
                    // Connecting, and so reading the body, starts here.
                    if early.is_none()
                        && let Poll::Ready(response) = send.as_mut().poll(cx)
                    {
                        early = Some(response);
                    }
                    call.as_mut().poll(cx)
                })
                .await
            };
            if res.is_err() {
                upload.fail();
            }
            // Ends the body, and every handle lent from the stream. A write in progress on
            // one of them finishes first, which may need the request to go on.
            {
                let mut close = pin!(writer.close());
                poll_fn(|cx| {
                    if early.is_none()
                        && let Poll::Ready(response) = send.as_mut().poll(cx)
                    {
                        early = Some(response);
                    }
                    close.as_mut().poll(cx)
                })
                .await;
            }
            let _ = with_interrupt_mask!(strand, InterruptMask::DO, {
                method!(strand, stream, global.syms.close, &mut tmp)
            });
            res
        });

        if let Err(mut err) = res
            && !(upload.abandoned() && is_broken_pipe(strand, global, &mut err).await?)
        {
            return Err(err);
        }
        let response = match early {
            Some(response) => response,
            None => send.await,
        };
        // The connection may still be sending the end of the body.
        upload.armed = false;
        response.into_http(strand)
    }

    /// Whether `err` is a `sys.BrokenPipeError`.
    async fn is_broken_pipe<'v, 's>(
        strand: &mut Strand<'v, 's>,
        global: State<'v, Global<'v>>,
        err: &mut Error<'v, 's>,
    ) -> Result<'v, 's, bool> {
        // An abort, or a jump out of the block, has no value to test.
        if !err.catchable() {
            return Ok(false);
        }
        with_slots!(strand, |mut value, mut sys, mut class| {
            err.get_value(strand, &mut value);
            strand.import("sys", &mut sys).await?;
            sys.get(strand, global.syms.broken_pipe, &mut class)?;
            Ok(value.is_instance_of(strand, &class))
        })
    }

    /// The reading end of a body that a block writes.
    struct Body {
        /// Until the body ends.
        receiver: Option<Receiver<Bytes>>,
        end: Option<End>,
        /// The connection's, while it waits for a chunk.
        waker: Option<Waker>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum End {
        /// The block completed the body.
        Complete,
        /// The block failed.
        Failed,
        /// The connection stopped reading.
        Abandoned,
    }

    impl Body {
        /// Ends the body, which fails any later write. The first end holds.
        fn end(&mut self, end: End) {
            if self.end.is_none() {
                self.end = Some(end);
                self.receiver = None;
                if let Some(waker) = self.waker.take() {
                    waker.wake();
                }
            }
        }
    }

    fn lock(body: &Mutex<Body>) -> MutexGuard<'_, Body> {
        body.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The block's hold on its body.
    struct Upload {
        body: Arc<Mutex<Body>>,
        armed: bool,
    }

    impl Upload {
        fn fail(&self) {
            lock(&self.body).end(End::Failed);
        }

        fn abandoned(&self) -> bool {
            lock(&self.body).end == Some(End::Abandoned)
        }
    }

    impl Drop for Upload {
        fn drop(&mut self) {
            if self.armed {
                self.fail();
            }
        }
    }

    /// The body as reqwest reads it.
    struct BodyStream(Arc<Mutex<Body>>);

    impl Stream for BodyStream {
        type Item = std::result::Result<Bytes, BodyError>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let mut body = lock(&self.0);
            let Some(receiver) = &mut body.receiver else {
                return Poll::Ready(match body.end {
                    Some(End::Failed) => Some(Err(BodyError)),
                    _ => None,
                });
            };
            match Pin::new(receiver).poll_next(cx) {
                Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(chunk))),
                Poll::Ready(None) => {
                    body.end(End::Complete);
                    Poll::Ready(None)
                }
                Poll::Pending => {
                    body.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
    }

    impl Drop for BodyStream {
        fn drop(&mut self) {
            lock(&self.0).end(End::Abandoned);
        }
    }

    /// Writes a body: each write is a chunk of it.
    struct ChunkWriter(Sender<Bytes>);

    impl AsyncWrite for ChunkWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            let len = buf.len().min(CHUNK_SIZE);
            let ready = ready!(self.0.poll_ready(cx));
            let sent = ready.and_then(|()| self.0.start_send(Bytes::copy_from_slice(&buf[..len])));
            Poll::Ready(match sent {
                Ok(()) => Ok(len),
                Err(_) => Err(std::io::ErrorKind::BrokenPipe.into()),
            })
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod browser {
    use dolang::runtime::{
        AllocExt as _, Result, State, Strand, Value, call,
        io::{self, ByteHandle, IoResultExt as _, Shared},
        method,
        strand::InterruptMask,
        with_interrupt_mask, with_slots,
    };
    use futures::AsyncReadExt as _;

    use crate::http::{global::Global, module::ResultExt as _};

    /// Request bodies read into memory, since fetch can't stream them.
    pub(crate) struct Bodies;

    impl Bodies {
        pub(crate) fn new() -> Self {
            Self
        }

        /// Returns a body holding the rest of `reader`.
        pub(crate) async fn add<'v, 's>(
            &mut self,
            strand: &mut Strand<'v, 's>,
            mut reader: Box<dyn io::Read>,
        ) -> Result<'v, 's, reqwest::Body> {
            let mut body = Vec::new();
            reader.read_to_end(&mut body).await.into_do_io(strand)?;
            Ok(reqwest::Body::from(body))
        }

        /// Sends the request.
        pub(crate) async fn send<'v, 's>(
            self,
            strand: &mut Strand<'v, 's>,
            builder: reqwest::RequestBuilder,
        ) -> Result<'v, 's, reqwest::Response> {
            builder.send().await.into_http(strand)
        }
    }

    /// Sends the request with the body that `block` writes, once it has written all of it.
    pub(crate) async fn send_block<'v, 's>(
        strand: &mut Strand<'v, 's>,
        global: State<'v, Global<'v>>,
        builder: reqwest::RequestBuilder,
        block: &Value<'v>,
    ) -> Result<'v, 's, reqwest::Response> {
        let mut writer = Shared::new(Vec::new());
        with_slots!(strand, |mut stream, mut tmp| {
            strand.store(&mut stream, ByteHandle::write(writer.clone()));
            let res = call!(strand, block, &stream, &mut tmp);
            let _ = with_interrupt_mask!(strand, InterruptMask::DO, {
                method!(strand, stream, global.syms.close, &mut tmp)
            });
            res
        })?;
        let body = writer.close().await.unwrap_or_default();
        builder.body(body).send().await.into_http(strand)
    }
}
