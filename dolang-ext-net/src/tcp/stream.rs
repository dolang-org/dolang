//! Connections: opening them, and the `TcpStream` a script uses them through.

use std::{
    cell::Cell,
    future::poll_fn,
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::{Shutdown, SocketAddr},
    pin::{Pin, pin},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use dolang::runtime::{
    AllocExt as _, Arg, Args, Error, Instance, Object, Result, Slot, State, Strand, Value, call,
    io::{
        ByteHandle, ByteIo, IntoByteIo, IoCaps, IoResultExt as _, Shared, conflict_error,
        state_error,
    },
    object::{Request, TypeBuilder},
    unpack,
    value::{BinEmbryo, Nil, PinBin, PinStr, TypeObject, View},
    vm::ModuleBuilder,
    with_slots,
};
use dolang_ext_time::{coerce_duration, duration};
use futures::{
    StreamExt as _,
    io::{AsyncRead, AsyncWrite},
    stream::FuturesUnordered,
    task::AtomicWaker,
};
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::Interest,
    net,
    time::{sleep, timeout},
};

use super::{
    require_network,
    resolve::{Endpoint, resolve_error},
};
use crate::{global::Global, sock_addr::create_sock_addr};

/// How long a connection attempt runs alone before the next address is tried
/// beside it, as RFC 8305 recommends.
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// How long `wait_port` leaves one round of attempts unanswered.
const WAIT_ATTEMPT: Duration = Duration::from_secs(5);

/// Time between `wait_port`'s rounds by default.
const WAIT_INTERVAL: Duration = Duration::from_secs(1);

/// Most bytes one receive asks for.
const CHUNK: usize = 64 * 1024;

/// Orders addresses so that families alternate, starting with the first
/// address's own.
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_v4 = addrs.first().is_some_and(SocketAddr::is_ipv4);
    let (first, second): (Vec<_>, Vec<_>) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv4() == first_v4);
    let mut second = second.into_iter();
    let mut ordered = Vec::new();
    for addr in first {
        ordered.push(addr);
        ordered.extend(second.next());
    }
    ordered.extend(second);
    ordered
}

/// Connects to whichever address answers first. A failure carries each
/// attempt's error, in the order they failed.
async fn connect_any(
    addrs: Vec<SocketAddr>,
) -> std::result::Result<net::TcpStream, Vec<io::Error>> {
    let mut addrs = interleave(addrs).into_iter().peekable();
    let mut attempts = FuturesUnordered::new();
    let mut errors = Vec::new();
    loop {
        if let Some(addr) = addrs.next() {
            attempts.push(net::TcpStream::connect(addr));
        } else if attempts.is_empty() {
            return Err(errors);
        }
        let more = addrs.peek().is_some();
        tokio::select! {
            Some(res) = attempts.next() => match res {
                Ok(stream) => return Ok(stream),
                Err(error) => errors.push(error),
            },
            () = sleep(ATTEMPT_DELAY), if more => {}
        }
    }
}

/// Whether a failed attempt may succeed once the host or its service is up.
fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::TimedOut
    )
}

/// A connection shared by a `TcpStream` and the handles it lends.
///
/// Every operation is a non-blocking call made under the lock, which `close`
/// takes to drop the socket, so nothing keeps a closed socket open. Each
/// direction has one operation in progress at most: [`ReadGuard`] refuses a
/// second read, and a [`Shared`] around [`WriteHalf`] queues writes. That also
/// suits the socket, which keeps one waker for each direction.
struct Socket {
    stream: RwLock<Option<net::TcpStream>>,
    reading: AtomicBool,
    write_shut: AtomicBool,
    /// Wakes the read or write in progress when the socket closes.
    read_waker: AtomicWaker,
    write_waker: AtomicWaker,
}

fn closed() -> io::Error {
    state_error("stream closed")
}

impl Socket {
    /// Runs `op` on the socket, unless it is closed.
    fn with<R>(&self, op: impl FnOnce(&net::TcpStream) -> io::Result<R>) -> io::Result<R> {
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
            match stream.try_io(Interest::READABLE, || SockRef::from(stream).recv(buf)) {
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
            match SockRef::from(stream).shutdown(Shutdown::Write) {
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
struct ReadGuard(Arc<Socket>);

impl ReadGuard {
    fn new(socket: &Arc<Socket>) -> io::Result<Self> {
        if socket.reading.swap(true, Ordering::Acquire) {
            return Err(conflict_error("another read is in progress"));
        }
        Ok(Self(socket.clone()))
    }
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.0.reading.store(false, Ordering::Release);
    }
}

/// The sending side of a [`Socket`], for the holder of its lock.
struct WriteHalf(Arc<Socket>);

impl WriteHalf {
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

impl AsyncWrite for WriteHalf {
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

/// The handle a `TcpStream` lends to native code.
struct Lent {
    socket: Arc<Socket>,
    /// Held from the first poll of a read until it completes.
    reading: Option<ReadGuard>,
    writer: Shared<WriteHalf>,
}

impl AsyncRead for Lent {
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

impl AsyncWrite for Lent {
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

pub(crate) struct TcpStream;

pub(crate) struct TcpStreamAnnex {
    socket: Arc<Socket>,
    writer: Shared<WriteHalf>,
    local: SocketAddr,
    peer: SocketAddr,
    /// The idle time last set, since not every system reports it.
    keepalive: Cell<Option<Duration>>,
}

impl TcpStreamAnnex {
    fn new(stream: net::TcpStream, peer: SocketAddr) -> io::Result<Self> {
        let local = stream.local_addr()?;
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
            keepalive: Cell::new(None),
        })
    }
}

/// Lends a stream as [`ByteIo`].
struct StreamIo<'a>(&'a TcpStreamAnnex);

impl<'v> IntoByteIo<'v> for StreamIo<'_> {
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
async fn read<'v, 's>(
    this: Instance<'v, '_, TcpStream>,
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
async fn write<'v, 's>(
    this: Instance<'v, '_, TcpStream>,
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

impl<'v> Object<'v> for TcpStream {
    const NAME: &'v str = "TcpStream";
    const MODULE: &'v str = "net";
    type Annex = TcpStreamAnnex;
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
        builder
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
                create_sock_addr(strand, this.annex().local, out);
                Ok(())
            })
            .get("peer", |this, strand, out| {
                create_sock_addr(strand, this.annex().peer, out);
                Ok(())
            })
            .get("nodelay", |this, strand, out| {
                let nodelay = this.annex().socket.with(net::TcpStream::nodelay);
                let nodelay = nodelay.into_do_io(strand)?;
                strand.store(out, nodelay);
                Ok(())
            })
            .set("nodelay", |this, strand, value| {
                let Some(nodelay) = value.as_bool(strand) else {
                    return Err(Error::type_error(strand, "expected Bool"));
                };
                let set = this
                    .annex()
                    .socket
                    .with(|stream| stream.set_nodelay(nodelay));
                set.into_do_io(strand)
            })
            .get("keepalive", |this, strand, out| {
                match this.annex().keepalive.get() {
                    Some(idle) => duration(strand, idle, out),
                    None => {
                        strand.store(out, Nil);
                        Ok(())
                    }
                }
            })
            .set("keepalive", |this, strand, value| {
                let idle = if value.is_nil() {
                    None
                } else {
                    let idle = coerce_duration(strand, &value, "keepalive")?;
                    if idle < Duration::from_secs(1) {
                        return Err(Error::value(strand, "keepalive is under one second"));
                    }
                    Some(idle)
                };
                let annex = this.annex();
                let set = annex.socket.with(|stream| {
                    let socket = SockRef::from(stream);
                    match idle {
                        Some(idle) => {
                            socket.set_tcp_keepalive(&TcpKeepalive::new().with_time(idle))
                        }
                        None => socket.set_keepalive(false),
                    }
                });
                set.into_do_io(strand)?;
                annex.keepalive.set(idle);
                Ok(())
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
            })
    }
}

/// Stores a `TcpStream` over `stream`, or, with a block, runs the block with it
/// and closes it afterward.
pub(super) async fn open<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    stream: net::TcpStream,
    peer: SocketAddr,
    block: Option<&Value<'v>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let annex = TcpStreamAnnex::new(stream, peer).into_do_io(strand)?;
    let Some(block) = block else {
        global
            .tcp
            .stream
            .create_with_annex(strand, TcpStream, annex, out);
        return Ok(());
    };
    let socket = annex.socket.clone();
    // Closes the socket even if the strand is dropped inside the block.
    let _close = CloseOnDrop(&socket);
    with_slots!(strand, |mut handle| {
        global
            .tcp
            .stream
            .create_with_annex(strand, TcpStream, annex, &mut handle);
        call!(strand, block, &handle, out)
    })
}

struct CloseOnDrop<'a>(&'a Socket);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// One round of `wait_port`: whether the port accepted a connection. An error
/// is one that waiting won't fix.
async fn probe(endpoint: &Endpoint) -> io::Result<bool> {
    let Ok(addrs) = endpoint.resolve().await else {
        return Ok(false);
    };
    match connect_any(addrs).await {
        Ok(_) => Ok(true),
        Err(errors) if errors.iter().any(is_transient) => Ok(false),
        Err(mut errors) => Err(errors.swap_remove(0)),
    }
}

pub(super) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let interval = global.tcp.syms.interval;
    module
        .function("connect", async move |strand, args, out| {
            unpack!(strand, args => host, ?port, ?block);
            let (endpoint, rest) = Endpoint::from_args(strand, global, &host, port)?;
            let block = match (rest, block) {
                (Some(_), Some(_)) => return Err(Error::unexpected_positional(strand, 2)),
                (rest, block) => rest.or(block),
            };
            require_network(strand)?;
            let addrs = match endpoint.resolve().await {
                Ok(addrs) => addrs,
                Err(error) => return Err(resolve_error(strand, global, error)),
            };
            let connected = connect_any(addrs)
                .await
                .map_err(|mut errors| errors.swap_remove(0));
            let stream = connected.into_do_io(strand)?;
            let peer = stream.peer_addr().into_do_io(strand)?;
            open(strand, global, stream, peer, block.as_deref(), out).await
        })
        .function("wait_port", async move |strand, args, _out| {
            unpack!(strand, args => host, ?port, ?:interval);
            let (endpoint, rest) = Endpoint::from_args(strand, global, &host, port)?;
            if rest.is_some() {
                return Err(Error::unexpected_positional(strand, 1));
            }
            let interval = match interval {
                Some(interval) => coerce_duration(strand, &interval, "interval")?,
                None => WAIT_INTERVAL,
            };
            require_network(strand)?;
            loop {
                let probe = pin!(probe(&endpoint));
                if let Ok(res) = timeout(WAIT_ATTEMPT, probe).await
                    && res.into_do_io(strand)?
                {
                    return Ok(());
                }
                sleep(interval).await;
            }
        })
}
