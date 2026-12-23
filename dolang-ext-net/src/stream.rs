//! Streams over a connected socket, for every kind of socket.

use std::{
    future::poll_fn,
    io::{self, IoSlice},
    marker::PhantomData,
    mem::MaybeUninit,
    net::Shutdown,
    pin::Pin,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
};

use dolang::runtime::{
    AllocExt as _, Arg, Args, Error, Instance, Object, Result, Slot, State, Strand, Value, call,
    io::{
        ByteHandle, ByteIo, IntoByteIo, IoCaps, IoResultExt as _, Shared, conflict_error,
        state_error,
    },
    object::{Request, TypeBuilder},
    unpack,
    value::{BinEmbryo, PinBin, PinStr, TypeObject, View},
    with_slots,
};
use futures::{
    io::{AsyncRead, AsyncWrite},
    task::AtomicWaker,
};
use socket2::SockRef;
use tokio::{io::Interest, net};

use crate::{family::Family, global::Global};

/// Most bytes one receive asks for.
const CHUNK: usize = 64 * 1024;

/// A connected nonblocking socket registered with the reactor.
///
/// The `try_` operations fail with `WouldBlock` when they would wait, and then
/// clear the readiness the `poll_` ones report.
pub(crate) trait Transport: Send + Sync + 'static {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
    fn try_recv(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize>;
    fn try_write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize>;
    fn sock_ref(&self) -> SockRef<'_>;
}

/// Implements [`Transport`] for a Tokio stream.
macro_rules! tokio_transport {
    ($ty:ty) => {
        impl Transport for $ty {
            fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                self.poll_read_ready(cx)
            }

            fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                self.poll_write_ready(cx)
            }

            fn try_recv(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
                self.try_io(Interest::READABLE, || SockRef::from(self).recv(buf))
            }

            fn try_write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
                self.try_write_vectored(bufs)
            }

            fn sock_ref(&self) -> SockRef<'_> {
                SockRef::from(self)
            }
        }
    };
}

tokio_transport!(net::TcpStream);
#[cfg(unix)]
tokio_transport!(net::UnixStream);

/// A connection shared by a stream object and the handles it lends.
///
/// Every operation is a non-blocking call made under the lock, which `close`
/// takes to drop the socket, so nothing keeps a closed socket open. Each
/// direction has one operation in progress at most: [`ReadGuard`] refuses a
/// second read, and a [`Shared`] around [`WriteHalf`] queues writes. That also
/// suits the socket, which keeps one waker for each direction.
pub(crate) struct Socket<T> {
    stream: RwLock<Option<T>>,
    reading: AtomicBool,
    write_shut: AtomicBool,
    /// Wakes the read or write in progress when the socket closes.
    read_waker: AtomicWaker,
    write_waker: AtomicWaker,
}

fn closed() -> io::Error {
    state_error("stream closed")
}

impl<T: Transport> Socket<T> {
    /// Runs `op` on the socket, unless it is closed.
    pub(crate) fn with<R>(&self, op: impl FnOnce(&T) -> io::Result<R>) -> io::Result<R> {
        let stream = self.stream.read().expect("no operation panics");
        op(stream.as_ref().ok_or_else(closed)?)
    }

    fn is_open(&self) -> bool {
        self.with(|_| Ok(())).is_ok()
    }

    fn is_writable(&self) -> bool {
        self.is_open() && !self.write_shut.load(Ordering::Relaxed)
    }

    fn close(&self) {
        self.stream.write().expect("no operation panics").take();
        self.read_waker.wake();
        self.write_waker.wake();
    }

    /// Receives into `buf` for the holder of the [`ReadGuard`].
    fn poll_read(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        self.read_waker.register(cx.waker());
        let stream = self.stream.read().expect("no operation panics");
        let Some(stream) = stream.as_ref() else {
            return Poll::Ready(Err(closed()));
        };
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            ready!(stream.poll_read_ready(cx))?;
            match stream.try_recv(buf) {
                Err(error) if is_retry(&error) => {}
                res => return Poll::Ready(res),
            }
        }
    }

    /// Sends from `bufs` for the holder of the write lock.
    fn poll_write(&self, cx: &mut Context<'_>, bufs: &[IoSlice<'_>]) -> Poll<io::Result<usize>> {
        self.write_waker.register(cx.waker());
        let stream = self.stream.read().expect("no operation panics");
        let Some(stream) = stream.as_ref() else {
            return Poll::Ready(Err(closed()));
        };
        if self.write_shut.load(Ordering::Relaxed) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if bufs.iter().all(|buf| buf.is_empty()) {
            return Poll::Ready(Ok(0));
        }
        loop {
            ready!(stream.poll_write_ready(cx))?;
            match stream.try_write_vectored(bufs) {
                Err(error) if is_retry(&error) => {}
                res => return Poll::Ready(res),
            }
        }
    }

    fn shutdown_write(&self) -> io::Result<()> {
        self.with(|stream| {
            if self.write_shut.swap(true, Ordering::Relaxed) {
                return Ok(());
            }
            match stream.sock_ref().shutdown(Shutdown::Write) {
                // The connection already broke, so there is nothing to end.
                Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
                res => res,
            }
        })
    }
}

fn is_retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// Holds the receiving side of a [`Socket`] for one read.
struct ReadGuard<T: Transport>(Arc<Socket<T>>);

impl<T: Transport> ReadGuard<T> {
    fn new(socket: &Arc<Socket<T>>) -> io::Result<Self> {
        if socket.reading.swap(true, Ordering::Acquire) {
            return Err(conflict_error("another read is in progress"));
        }
        Ok(Self(socket.clone()))
    }
}

impl<T: Transport> Drop for ReadGuard<T> {
    fn drop(&mut self) {
        self.0.reading.store(false, Ordering::Release);
    }
}

/// The sending side of a [`Socket`], for the holder of its lock.
struct WriteHalf<T>(Arc<Socket<T>>);

impl<T: Transport> WriteHalf<T> {
    /// Sends all of `bufs`.
    async fn write_all(&mut self, mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
        // Drops leading empty pieces.
        IoSlice::advance_slices(&mut bufs, 0);
        while !bufs.is_empty() {
            let sent = poll_fn(|cx| self.0.poll_write(cx, bufs)).await?;
            IoSlice::advance_slices(&mut bufs, sent);
        }
        Ok(())
    }
}

impl<T: Transport> AsyncWrite for WriteHalf<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.poll_write(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.0.poll_write(cx, bufs)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The handle a stream lends to native code.
struct Lent<T: Transport> {
    socket: Arc<Socket<T>>,
    /// Held from the first poll of a read until it completes.
    reading: Option<ReadGuard<T>>,
    writer: Shared<WriteHalf<T>>,
}

impl<T: Transport> AsyncRead for Lent<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.reading.is_none() {
            this.reading = Some(ReadGuard::new(&this.socket)?);
        }
        // SAFETY: `u8` and `MaybeUninit<u8>` have one layout, and `poll_read`
        // stores only initialized bytes.
        let buf = unsafe { &mut *(std::ptr::from_mut(buf) as *mut [MaybeUninit<u8>]) };
        let res = ready!(this.socket.poll_read(cx, buf));
        this.reading = None;
        Poll::Ready(res)
    }
}

impl<T: Transport> AsyncWrite for Lent<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Closing a lent handle leaves the stream open.
        self.poll_flush(cx)
    }
}

/// The native type of a family's streams, such as `net.TcpStream`.
pub(crate) struct Stream<F>(PhantomData<F>);

pub(crate) struct StreamAnnex<F: Family> {
    pub(crate) socket: Arc<Socket<F::Stream>>,
    writer: Shared<WriteHalf<F::Stream>>,
    local: F::Addr,
    peer: F::Addr,
    pub(crate) extra: F::Extra,
}

impl<F: Family> StreamAnnex<F> {
    fn new(stream: F::Stream, peer: F::Addr) -> io::Result<Self> {
        let local = F::local_addr(&stream)?;
        let socket = Arc::new(Socket {
            stream: RwLock::new(Some(stream)),
            reading: AtomicBool::new(false),
            write_shut: AtomicBool::new(false),
            read_waker: AtomicWaker::new(),
            write_waker: AtomicWaker::new(),
        });
        Ok(Self {
            writer: Shared::new(WriteHalf(socket.clone())),
            socket,
            local,
            peer,
            extra: F::Extra::default(),
        })
    }
}

/// Lends a stream as [`ByteIo`].
struct StreamIo<'a, F: Family>(&'a StreamAnnex<F>);

impl<'v, F: Family> IntoByteIo<'v> for StreamIo<'_, F> {
    fn caps<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, IoCaps> {
        Ok(if self.0.socket.is_writable() {
            IoCaps::READ | IoCaps::WRITE
        } else {
            IoCaps::READ
        })
    }

    fn get<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, ByteHandle> {
        let lent = Lent {
            socket: self.0.socket.clone(),
            reading: None,
            writer: self.0.writer.clone(),
        };
        Ok(if self.0.socket.is_writable() {
            ByteHandle::read_write(lent)
        } else {
            ByteHandle::read(lent)
        })
    }
}

/// A piece of a write, pinned while the socket borrows it.
enum Piece<'v> {
    Str(PinStr<'v>),
    Bin(PinBin<'v>),
}

impl<'v> Piece<'v> {
    fn new<'s>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, Self> {
        match value.view(strand) {
            View::Str(value) => Ok(Self::Str(value.pin())),
            View::Bin(value) => Ok(Self::Bin(value.pin())),
            _ => Err(Error::type_error(strand, "expected `Str` or `Bin`")),
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Str(value) => value.as_bytes(),
            Self::Bin(value) => value,
        }
    }
}

/// Reads `size` bytes, or with `some`, only until there are any.
async fn read<'v, 's, F: Family>(
    this: Instance<'v, '_, Stream<F>>,
    strand: &mut Strand<'v, 's>,
    args: Args<'v, '_>,
    some: bool,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    unpack!(strand, args => size);
    let size = size
        .to_i64(strand)
        .ok()
        .and_then(|size| usize::try_from(size).ok())
        .ok_or_else(|| Error::type_error(strand, "size must be a non-negative integer"))?;
    let socket = this.annex().socket.clone();
    let _guard = ReadGuard::new(&socket).into_do_io(strand)?;
    if !socket.is_open() {
        return Err(Error::state_error(strand, "stream closed"));
    }
    let mut buf = BinEmbryo::new();
    while buf.len() < size {
        let want = (size - buf.len()).min(CHUNK);
        buf.reserve(strand, want);
        let spare = &mut buf.spare_capacity_mut()[..want];
        let read = poll_fn(|cx| socket.poll_read(cx, spare))
            .await
            .into_do_io(strand)?;
        // SAFETY: the socket stored that many bytes at the front.
        unsafe { buf.advance(read) };
        if read == 0 || some {
            break;
        }
    }
    buf.finish(strand, out);
    Ok(())
}

/// Writes every argument under one hold of the sending side.
async fn write<'v, 's, F: Family>(
    this: Instance<'v, '_, Stream<F>>,
    strand: &mut Strand<'v, 's>,
    args: Args<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let mut pieces = Vec::with_capacity(args.len());
    for arg in args {
        match arg {
            Arg::Pos(value) => pieces.push(Piece::new(strand, &value)?),
            Arg::Key(key, _) => return Err(Error::unexpected_key(strand, key)),
        }
    }
    let mut bufs: Vec<_> = pieces
        .iter()
        .map(|piece| IoSlice::new(piece.as_slice()))
        .collect();
    let total: usize = bufs.iter().map(|buf| buf.len()).sum();
    let mut writer = this.annex().writer.clone();
    async { writer.lock().await?.write_all(&mut bufs).await }
        .await
        .into_do_io(strand)?;
    strand.store(out, total);
    Ok(())
}

impl<'v, F: Family> Object<'v> for Stream<F> {
    const NAME: &'v str = F::STREAM;
    const MODULE: &'v str = F::MODULE;
    type Annex = StreamAnnex<F>;
    type Type = ();
    type TypeAnnex = ();

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let annex = this.annex();
            if !annex.socket.is_open() {
                return Err(Error::state_error(request, "stream closed"));
            }
            request.provide::<ByteIo>(&mut StreamIo(&annex))?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder = builder
            .supertype(TypeObject::Io)
            .get("readable", |this, strand, out| {
                strand.store(out, this.annex().socket.is_open());
                Ok(())
            })
            .get("writable", |this, strand, out| {
                strand.store(out, this.annex().socket.is_writable());
                Ok(())
            })
            .get("local", |this, strand, out| {
                F::create_addr(strand, &this.annex().local, out)
            })
            .get("peer", |this, strand, out| {
                F::create_addr(strand, &this.annex().peer, out)
            })
            .method("read", async move |this, strand, args, out| {
                read(this, strand, args, false, out).await
            })
            .method("read_some", async move |this, strand, args, out| {
                read(this, strand, args, true, out).await
            })
            .method("write", async move |this, strand, args, out| {
                write(this, strand, args, out).await
            })
            .method("write_some", async move |this, strand, args, out| {
                unpack!(strand, args => data);
                let piece = Piece::new(strand, &data)?;
                let mut writer = this.annex().writer.clone();
                let sent = async {
                    let writer = writer.lock().await?;
                    let bufs = [IoSlice::new(piece.as_slice())];
                    poll_fn(|cx| writer.0.poll_write(cx, &bufs)).await
                };
                let sent = sent.await.into_do_io(strand)?;
                strand.store(out, sent);
                Ok(())
            })
            .method("shutdown_write", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                let mut writer = this.annex().writer.clone();
                async { writer.lock().await?.0.shutdown_write() }
                    .await
                    .into_do_io(strand)
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                this.annex().socket.close();
                Ok(())
            });
        F::stream_members(builder)
    }
}

/// Stores a stream object over `stream`, or, with a block, runs the block with it
/// and closes it afterward.
pub(crate) async fn open<'v, 's, F: Family>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    stream: F::Stream,
    peer: F::Addr,
    block: Option<&Value<'v>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let annex = StreamAnnex::<F>::new(stream, peer).into_do_io(strand)?;
    let ty = F::types(&global).stream;
    let Some(block) = block else {
        ty.create_with_annex(strand, Stream(PhantomData), annex, out);
        return Ok(());
    };
    let socket = annex.socket.clone();
    // Closes the socket even if the strand is dropped inside the block.
    let _close = CloseOnDrop(&socket);
    with_slots!(strand, |mut handle| {
        ty.create_with_annex(strand, Stream(PhantomData), annex, &mut handle);
        call!(strand, block, &handle, out)
    })
}

struct CloseOnDrop<'a, T: Transport>(&'a Socket<T>);

impl<T: Transport> Drop for CloseOnDrop<'_, T> {
    fn drop(&mut self) {
        self.0.close();
    }
}
