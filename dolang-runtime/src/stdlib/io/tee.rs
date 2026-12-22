//! `io.Tee`, which copies the bytes that pass through a stream to a second one.
//!
//! When both streams have native handles, a [`TeeIo`] joins them, and the tee lends it.
//! Otherwise the tee calls a stream that is served through its `Io` methods on the calling
//! strand, so that its exceptions propagate unchanged.
//!
//! The tee defines only the primitives. `Io` provides `read` and `write` in terms of them.

use std::{
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};

use super::{check_caps, close_shared, copy, cut, one_piece, open_caps, read_spare, size_value};
use crate::{
    BYTE_STREAM_CHUNK_SIZE,
    arg::Args,
    error::{Error, ErrorKind, Result},
    io::{ByteHandle, ByteIo, IntoByteIo, IoCaps, IoResultExt as _, Prefixed, Shared, Target},
    method,
    object::{
        interface::Request,
        io::{read_bounded, write_piece, written},
        native::{Instance, Mut, Object, Type, TypeBuilder},
    },
    strand::Strand,
    sym::{self, Sym},
    unpack,
    value::{BinEmbryo, Nil, Slot, TypeObject, Value},
    vm::AllocExt,
    with_instance, with_slots,
};

/// Copies the bytes that pass through `stream` to `second`.
///
/// A read or write completes once `second` has its bytes. If `second` isn't ready for them,
/// the tee keeps its own copy, since the next poll may bring another buffer.
struct TeeIo<A, B> {
    stream: A,
    second: B,
    /// Bytes `stream` has moved, unsent to `second` from `sent`.
    queue: Vec<u8>,
    sent: usize,
    /// Bytes of a read that waited for `second`, not yet returned from `returned`.
    read: Vec<u8>,
    returned: usize,
    /// The size of a write that waited for `second`, not yet reported.
    wrote: Option<usize>,
    /// Whether the flush in progress is done with `stream`.
    flushed: bool,
}

impl<A: Unpin, B: AsyncWrite + Unpin> TeeIo<A, B> {
    fn new(stream: A, second: B) -> Self {
        Self {
            stream,
            second,
            queue: Vec::new(),
            sent: 0,
            read: Vec::new(),
            returned: 0,
            wrote: None,
            flushed: false,
        }
    }

    /// Writes some of `bytes` to `second`, failing if it takes none.
    fn poll_second(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(
            match ready!(Pin::new(&mut self.second).poll_write(cx, bytes)) {
                Ok(0) => Err(io::ErrorKind::WriteZero.into()),
                res => res,
            },
        )
    }

    /// Sends the queue to `second`. If that fails, drops it and the operation it is from.
    fn poll_settle(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.sent < self.queue.len() {
            let queue = std::mem::take(&mut self.queue);
            let res = self.poll_second(cx, &queue[self.sent..]);
            self.queue = queue;
            match ready!(res) {
                Ok(n) => self.sent += n,
                Err(err) => {
                    self.queue.clear();
                    self.sent = 0;
                    self.read.clear();
                    self.returned = 0;
                    self.wrote = None;
                    return Poll::Ready(Err(err));
                }
            }
        }
        self.queue.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }

    /// Sends `pieces` to `second`, queuing what it isn't ready for.
    fn poll_copy<'a>(
        &mut self,
        cx: &mut Context<'_>,
        mut pieces: impl Iterator<Item = &'a [u8]>,
    ) -> Poll<io::Result<()>> {
        while let Some(mut piece) = pieces.next() {
            while !piece.is_empty() {
                match self.poll_second(cx, piece) {
                    Poll::Ready(res) => piece = &piece[res?..],
                    Poll::Pending => {
                        self.queue.extend_from_slice(piece);
                        for piece in pieces {
                            self.queue.extend_from_slice(piece);
                        }
                        return Poll::Pending;
                    }
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl<A: AsyncRead + Unpin, B: AsyncWrite + Unpin> AsyncRead for TeeIo<A, B> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_settle(cx))?;
        let rest = &this.read[this.returned..];
        if !rest.is_empty() {
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            this.returned += n;
            if this.returned == this.read.len() {
                this.read.clear();
                this.returned = 0;
            }
            return Poll::Ready(Ok(n));
        }
        let n = ready!(Pin::new(&mut this.stream).poll_read(cx, buf))?;
        let bytes = &buf[..n];
        if this.poll_copy(cx, std::iter::once(bytes))?.is_pending() {
            this.read.extend_from_slice(bytes);
            return Poll::Pending;
        }
        Poll::Ready(Ok(n))
    }
}

impl<A: AsyncWrite + Unpin, B: AsyncWrite + Unpin> AsyncWrite for TeeIo<A, B> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_settle(cx))?;
        if let Some(n) = this.wrote.take() {
            // An abandoned write may be followed by one with fewer bytes.
            return Poll::Ready(Ok(n.min(bufs.iter().map(|buf| buf.len()).sum())));
        }
        let n = ready!(Pin::new(&mut this.stream).poll_write_vectored(cx, bufs))?;
        if this.poll_copy(cx, cut(bufs, n))?.is_pending() {
            this.wrote = Some(n);
            return Poll::Pending;
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_settle(cx))?;
        if !this.flushed {
            ready!(Pin::new(&mut this.stream).poll_flush(cx))?;
            this.flushed = true;
        }
        let res = ready!(Pin::new(&mut this.second).poll_flush(cx));
        this.flushed = false;
        Poll::Ready(res)
    }

    /// Only flushes, as closing either lent handle would.
    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// `io.Tee`. Slot 0 holds the stream and slot 1 the second one, if they are served through
/// their methods.
pub(crate) struct Tee {
    /// The streams, until the tee is closed.
    io: Option<Ends>,
    caps: IoCaps,
}

enum Ends {
    /// Both streams have native handles.
    Native(Shared<TeeIo<Prefixed, Prefixed>>),
    /// At least one stream is `None`: served through its methods.
    Methods {
        stream: Option<Prefixed>,
        second: Option<Prefixed>,
    },
}

/// A stream for the length of one method.
enum End<'x, 'v> {
    Native(&'x mut Prefixed),
    Methods(&'x Value<'v>),
}

impl<'x, 'v> End<'x, 'v> {
    fn new(io: &'x mut Option<Prefixed>, value: &'x Value<'v>) -> Self {
        match io {
            Some(io) => End::Native(io),
            None => End::Methods(value),
        }
    }

    /// Reads once, at most `size` bytes, into `out` as a `Bin`.
    async fn read_some<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        size: usize,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self {
            End::Native(io) => {
                let mut buf = BinEmbryo::new();
                read_spare(*io, strand, &mut buf, size.min(BYTE_STREAM_CHUNK_SIZE))
                    .await
                    .into_do_io(strand)?;
                buf.finish(strand, out);
                Ok(())
            }
            End::Methods(stream) => {
                read_bounded(strand, stream, Sym::well_known(sym::READ_SOME), size, out).await
            }
        }
    }

    /// Writes `data`, a `Str` or `Bin` with the contents `bytes`, once, and returns the
    /// count.
    async fn write_some<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        data: &Value<'v>,
        bytes: &[u8],
    ) -> Result<'v, 's, usize> {
        match self {
            End::Native(io) => io.write(bytes).await.into_do_io(strand),
            End::Methods(stream) => with_slots!(strand, |mut count| {
                let write_some = Sym::well_known(sym::WRITE_SOME);
                method!(strand, stream, write_some, data, &mut count)?;
                written(strand, write_some, &count, bytes.len())
            }),
        }
    }

    /// Writes all of `data`, a `Str` or `Bin` with the contents `bytes`.
    async fn write_all<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        data: &Value<'v>,
        bytes: &[u8],
    ) -> Result<'v, 's, ()> {
        let n = match self {
            End::Native(io) => copy::write_native(io, bytes).await.into_do_io(strand)?,
            End::Methods(stream) => write_piece(strand, stream, data, bytes.len()).await?,
        };
        if n < bytes.len() {
            return Err(super::write_zero(strand));
        }
        Ok(())
    }

    async fn flush<'s>(&mut self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
        match self {
            End::Native(io) => io.flush().await.into_do_io(strand),
            End::Methods(stream) => with_slots!(strand, |mut out| {
                method!(strand, stream, Sym::well_known(sym::FLUSH), &mut out)
            }),
        }
    }
}

impl Tee {
    /// Capabilities while open; a closed tee has none.
    fn caps(&self) -> IoCaps {
        open_caps(&self.io, self.caps)
    }

    /// Raises unless the tee is open and has `need`.
    fn check<'v, 's>(&self, strand: &mut Strand<'v, 's>, need: IoCaps) -> Result<'v, 's, ()> {
        check_caps(strand, "stream", self.io.is_some(), self.caps, need)
    }
}

impl<'v> IntoByteIo<'v> for Tee {
    fn caps<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, IoCaps> {
        Ok(Tee::caps(self))
    }

    fn get<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, ByteHandle> {
        let Some(Ends::Native(io)) = &self.io else {
            unreachable!("only a native tee lends a handle");
        };
        let io = io.clone();
        let (read, write) = (
            self.caps.contains(IoCaps::READ),
            self.caps.contains(IoCaps::WRITE),
        );
        Ok(match (read, write) {
            (true, true) => ByteHandle::read_write(io),
            (true, false) => ByteHandle::read(io),
            _ => ByteHandle::write(io),
        })
    }
}

impl<'v> Object<'v> for Tee {
    const NAME: &'v str = "Tee";
    const MODULE: &'v str = "io";
    const SLOTS: usize = 2;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => stream, second);
        let taken = crate::io::target(strand, &stream, |strand, caps| {
            if caps.intersects(IoCaps::READ | IoCaps::WRITE) {
                Ok(())
            } else {
                Err(Error::value(strand, "stream must be readable or writable"))
            }
        })
        .map_err(|err| {
            if err.kind() == ErrorKind::Unsupported {
                Error::type_error(strand, "expected `io.Io` for `stream`")
            } else {
                err
            }
        })?;
        let (stream_io, caps) = match taken {
            Target::Handle(handle) => {
                let (io, caps) = handle.into_prefixed();
                (Some(io), caps)
            }
            Target::Methods(caps) => (None, caps),
        };
        let ends = match (
            stream_io,
            copy::take(strand, &second, "second", IoCaps::WRITE)?,
        ) {
            (Some(stream), Some(second)) => Ends::Native(Shared::new(TeeIo::new(stream, second))),
            (stream, second) => Ends::Methods { stream, second },
        };
        let tee = Tee {
            io: Some(ends),
            caps: caps & (IoCaps::READ | IoCaps::WRITE),
        };
        this.create(strand, tee, &mut out);
        with_instance!(strand, this.cast(&out).unwrap(), |inst| {
            let mut borrow = inst.borrow_mut_unwrap();
            let (keep_stream, keep_second) = match &borrow.io {
                Some(Ends::Methods { stream, second }) => (stream.is_none(), second.is_none()),
                _ => (false, false),
            };
            if keep_stream {
                strand.store(Mut::slot_mut::<0>(&mut borrow), &stream);
            }
            if keep_second {
                strand.store(Mut::slot_mut::<1>(&mut borrow), &second);
            }
        });
        Ok(())
    }

    /// Only a tee of two native handles lends one. Another leaves the request to `Io`,
    /// which serves it through the tee's own methods.
    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let mut borrow = this.borrow_mut(request)?;
            borrow.check(request, IoCaps::empty())?;
            if let Some(Ends::Native(_)) = borrow.io {
                request.provide::<ByteIo>(&mut *borrow)?;
            }
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Io)
            .get("readable", |this, strand, out| {
                let caps = this.borrow(strand)?.caps();
                strand.store(out, caps.contains(IoCaps::READ));
                Ok(())
            })
            .get("writable", |this, strand, out| {
                let caps = this.borrow(strand)?.caps();
                strand.store(out, caps.contains(IoCaps::WRITE));
                Ok(())
            })
            .method("read_some", async move |this, strand, args, mut out| {
                unpack!(strand, args => size);
                let size = size_value(strand, size)?;
                let mut borrow = this.borrow_mut(strand)?;
                borrow.check(strand, IoCaps::READ)?;
                with_slots!(strand, |mut target, mut copy| {
                    strand.store(&mut target, Mut::slot::<0>(&borrow));
                    strand.store(&mut copy, Mut::slot::<1>(&borrow));
                    match borrow.io.as_mut().expect("tee is closed") {
                        Ends::Native(io) => {
                            let mut io = io.lock().await.into_do_io(strand)?;
                            let mut buf = BinEmbryo::new();
                            let chunk = size.min(BYTE_STREAM_CHUNK_SIZE);
                            read_spare(&mut *io, strand, &mut buf, chunk)
                                .await
                                .into_do_io(strand)?;
                            buf.finish(strand, out);
                            Ok(())
                        }
                        Ends::Methods { stream, second } => {
                            End::new(stream, &target)
                                .read_some(strand, size, Slot::reborrow(&mut out))
                                .await?;
                            let bytes = out.as_bin(strand.vm()).expect("a read gives a `Bin`");
                            let bytes = bytes.pin();
                            End::new(second, &copy)
                                .write_all(strand, &out, &bytes)
                                .await
                        }
                    }
                })
            })
            .method("write_some", async move |this, strand, mut args, out| {
                let piece = one_piece(strand, args.reborrow())?;
                unpack!(strand, args => data);
                let mut borrow = this.borrow_mut(strand)?;
                borrow.check(strand, IoCaps::WRITE)?;
                let n = with_slots!(strand, |mut target, mut copy, mut part| {
                    strand.store(&mut target, Mut::slot::<0>(&borrow));
                    strand.store(&mut copy, Mut::slot::<1>(&borrow));
                    match borrow.io.as_mut().expect("tee is closed") {
                        Ends::Native(io) => {
                            let mut io = io.lock().await.into_do_io(strand)?;
                            io.write(&piece).await.into_do_io(strand)
                        }
                        Ends::Methods { stream, second } => {
                            let n = End::new(stream, &target)
                                .write_some(strand, &data, &piece)
                                .await?;
                            let mut second = End::new(second, &copy);
                            if n == piece.len() {
                                second.write_all(strand, &data, &piece).await?;
                            } else {
                                strand.store(&mut part, &piece[..n]);
                                second.write_all(strand, &part, &piece[..n]).await?;
                            }
                            Ok(n)
                        }
                    }
                })?;
                strand.store(out, n);
                Ok(())
            })
            .method("flush", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                let mut borrow = this.borrow_mut(strand)?;
                borrow.check(strand, IoCaps::empty())?;
                with_slots!(strand, |mut target, mut copy| {
                    strand.store(&mut target, Mut::slot::<0>(&borrow));
                    strand.store(&mut copy, Mut::slot::<1>(&borrow));
                    match borrow.io.as_mut().expect("tee is closed") {
                        Ends::Native(io) => io.flush().await.into_do_io(strand),
                        Ends::Methods { stream, second } => {
                            End::new(stream, &target).flush(strand).await?;
                            End::new(second, &copy).flush(strand).await
                        }
                    }
                })
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                let mut borrow = this.borrow_mut(strand)?;
                match borrow.io.take() {
                    None => Ok(()),
                    Some(Ends::Native(io)) => close_shared(&mut Some(io)).await.into_do_io(strand),
                    Some(Ends::Methods {
                        mut stream,
                        mut second,
                    }) => with_slots!(strand, |mut target, mut copy| {
                        strand.store(&mut target, Mut::slot::<0>(&borrow));
                        strand.store(&mut copy, Mut::slot::<1>(&borrow));
                        strand.store(Mut::slot_mut::<0>(&mut borrow), Nil);
                        strand.store(Mut::slot_mut::<1>(&mut borrow), Nil);
                        End::new(&mut stream, &target).flush(strand).await?;
                        End::new(&mut second, &copy).flush(strand).await
                    }),
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use futures::{
        io::{AsyncRead, AsyncWrite, Cursor},
        task::noop_waker_ref,
    };

    use super::TeeIo;

    /// A writer that is ready, for at most `most` bytes, on every other poll.
    struct Slow {
        data: Vec<u8>,
        most: usize,
        ready: bool,
        flushes: usize,
    }

    impl Slow {
        fn new(most: usize) -> Self {
            Self {
                data: Vec::new(),
                most,
                ready: false,
                flushes: 0,
            }
        }

        fn turn(&mut self) -> bool {
            self.ready = !self.ready;
            !self.ready
        }
    }

    impl AsyncWrite for Slow {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if !self.turn() {
                return Poll::Pending;
            }
            let n = buf.len().min(self.most);
            self.data.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if !self.turn() {
                return Poll::Pending;
            }
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    fn read(tee: &mut (impl AsyncRead + Unpin), len: usize) -> Option<io::Result<Vec<u8>>> {
        let mut cx = Context::from_waker(noop_waker_ref());
        let mut buf = vec![0; len];
        match Pin::new(tee).poll_read(&mut cx, &mut buf) {
            Poll::Ready(res) => Some(res.map(|n| buf[..n].to_vec())),
            Poll::Pending => None,
        }
    }

    fn write(tee: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Poll<io::Result<usize>> {
        let mut cx = Context::from_waker(noop_waker_ref());
        Pin::new(tee).poll_write(&mut cx, data)
    }

    #[test]
    fn waiting_read_survives_a_smaller_buffer() {
        let mut tee = TeeIo::new(Cursor::new(b"abcdefgh".to_vec()), Slow::new(4));
        assert!(read(&mut tee, 6).is_none());
        // The second stream takes `abcd`, then isn't ready for `ef`.
        assert!(read(&mut tee, 2).is_none());
        assert_eq!(tee.second.data, b"abcd");
        assert_eq!(read(&mut tee, 4).unwrap().unwrap(), b"abcd");
        assert_eq!(tee.second.data, b"abcdef");
        assert_eq!(read(&mut tee, 4).unwrap().unwrap(), b"ef");
        assert!(read(&mut tee, 4).is_none());
        assert_eq!(read(&mut tee, 4).unwrap().unwrap(), b"gh");
        assert_eq!(read(&mut tee, 4).unwrap().unwrap(), b"");
        assert_eq!(tee.second.data, b"abcdefgh");
    }

    #[test]
    fn waiting_write_is_made_once() {
        let mut tee = TeeIo::new(Cursor::new(Vec::new()), Slow::new(4));
        assert!(write(&mut tee, b"abcdef").is_pending());
        assert!(write(&mut tee, b"abcdef").is_pending());
        assert!(matches!(write(&mut tee, b"abcdef"), Poll::Ready(Ok(6))));
        assert_eq!(tee.stream.get_ref(), b"abcdef");
        assert_eq!(tee.second.data, b"abcdef");
    }

    #[test]
    fn full_second_fails_and_is_forgotten() {
        let mut tee = TeeIo::new(Cursor::new(b"abcd".to_vec()), Slow::new(0));
        assert!(read(&mut tee, 2).is_none());
        let err = read(&mut tee, 2).unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        tee.second.most = 4;
        assert!(read(&mut tee, 2).is_none());
        assert_eq!(read(&mut tee, 2).unwrap().unwrap(), b"cd");
        assert_eq!(tee.second.data, b"cd");
    }

    #[test]
    fn flush_reaches_each_stream_once() {
        let mut cx = Context::from_waker(noop_waker_ref());
        let mut tee = TeeIo::new(Slow::new(4), Slow::new(4));
        assert!(Pin::new(&mut tee).poll_flush(&mut cx).is_pending());
        assert!(Pin::new(&mut tee).poll_flush(&mut cx).is_pending());
        assert!(Pin::new(&mut tee).poll_flush(&mut cx).is_ready());
        assert_eq!((tee.stream.flushes, tee.second.flushes), (1, 1));
    }
}
