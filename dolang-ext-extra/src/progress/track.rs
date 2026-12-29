//! Streams that advance an indicator as bytes move.
//!
//! `Indicator.track` wraps a stream's byte handle in a [`Tracked`] and returns
//! that as a stream, so a native consumer moves and counts bytes without
//! entering the VM. Such a consumer may poll the handle off the VM's thread, so
//! the handle reaches the indicator only through its [`Tally`].
//!
//! In a plain scope, a status line has to be written by a strand. The handle
//! only wakes the indicator's reporter strand, which waits for the
//! [`Activity`] and writes the rate-limited line.

use std::{
    future::poll_fn,
    io::{self, IoSlice, SeekFrom},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
};

use dolang::runtime::io::{ByteHandle, IoCaps};
use futures::{
    io::{AsyncRead, AsyncSeek, AsyncWrite},
    task::AtomicWaker,
};

use crate::progress::{module::SharedBar, plain};

/// The position of an indicator, which a [`Tally`] advances.
pub(crate) enum Position {
    Plain(Arc<AtomicU64>),
    Interactive(SharedBar),
}

/// The part of an indicator that its streams share.
pub(crate) struct Tally {
    position: Position,
    /// Whether the indicator's block has ended.
    closed: AtomicBool,
    /// Whether the indicator has been given any progress yet.
    progressed: AtomicBool,
    /// Whether a stream moved bytes since the reporter last looked.
    moved: AtomicBool,
    /// Wakes the reporter when a stream moves bytes. It is registered only
    /// while the reporter has nothing to write, so that the other moves cost
    /// no wakeup.
    moved_waker: AtomicWaker,
    /// Wakes the reporter when the indicator closes.
    closed_waker: AtomicWaker,
}

/// What a reporter waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    Moved,
    Closed,
}

impl Tally {
    pub(crate) fn new(position: Position) -> Self {
        Self {
            position,
            closed: AtomicBool::new(false),
            progressed: AtomicBool::new(false),
            moved: AtomicBool::new(false),
            moved_waker: AtomicWaker::new(),
            closed_waker: AtomicWaker::new(),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Stops counting, and ends the reporter.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.closed_waker.wake();
    }

    /// Records that the indicator has progress, and returns whether it had
    /// any.
    pub(crate) fn progress(&self) -> bool {
        self.progressed.swap(true, Ordering::Relaxed)
    }

    /// Counts `n` bytes a stream moved.
    fn count(&self, n: usize) {
        if n == 0 || self.is_closed() {
            return;
        }
        let n = n as u64;
        match &self.position {
            Position::Plain(position) => plain::advance(position, n),
            Position::Interactive(bar) => bar.inc(n),
        }
        self.progress();
        self.moved.store(true, Ordering::Release);
        self.moved_waker.wake();
    }

    /// Waits until a stream has moved bytes or the indicator closes.
    pub(crate) async fn activity(&self) -> Activity {
        poll_fn(|cx| {
            self.closed_waker.register(cx.waker());
            self.moved_waker.register(cx.waker());
            if self.is_closed() {
                Poll::Ready(Activity::Closed)
            } else if self.moved.swap(false, Ordering::Acquire) {
                Poll::Ready(Activity::Moved)
            } else {
                Poll::Pending
            }
        })
        .await
    }

    /// Waits until the indicator closes.
    pub(crate) async fn closed(&self) {
        poll_fn(|cx| {
            self.closed_waker.register(cx.waker());
            if self.is_closed() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

/// A stream that counts the bytes each read or write moves.
struct Tracked<T> {
    io: T,
    tally: Arc<Tally>,
    /// Whether to flush each write before reporting it, because `io`
    /// [holds writes](ByteHandle::holds_writes) that a consumer unaware of the
    /// wrapper, such as `io.copy`, wouldn't flush.
    flush_writes: bool,
    /// The size of a write being flushed.
    flushing: Option<usize>,
}

impl<T: AsyncWrite + Unpin> Tracked<T> {
    /// Writes `bufs`, and flushes and counts what was written.
    fn poll_send(&mut self, cx: &mut Context<'_>, bufs: &[IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let n = match self.flushing {
            // An abandoned write may be followed by one with fewer bytes.
            Some(n) => n.min(bufs.iter().map(|buf| buf.len()).sum()),
            None => ready!(Pin::new(&mut self.io).poll_write_vectored(cx, bufs))?,
        };
        if self.flush_writes && n > 0 {
            self.flushing = Some(n);
            let res = ready!(Pin::new(&mut self.io).poll_flush(cx));
            self.flushing = None;
            res?;
        }
        self.tally.count(n);
        Poll::Ready(Ok(n))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Tracked<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let n = ready!(Pin::new(&mut this.io).poll_read(cx, buf))?;
        this.tally.count(n);
        Poll::Ready(Ok(n))
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Tracked<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_send(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_send(cx, bufs)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    /// A lent handle's close only flushes, so the source stays open.
    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_close(cx)
    }
}

/// Seeking moves no bytes, so it counts nothing.
impl<T: AsyncSeek + Unpin> AsyncSeek for Tracked<T> {
    fn poll_seek(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        pos: SeekFrom,
    ) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.get_mut().io).poll_seek(cx, pos)
    }
}

/// Wraps `handle` in one with its capabilities, except for forking, that counts
/// in `tally`. A handle that neither reads nor writes is handed back.
pub(crate) fn track(handle: ByteHandle, tally: Arc<Tally>) -> Result<ByteHandle, ByteHandle> {
    let caps = handle.caps();
    let flush_writes = handle.holds_writes();
    // Narrows `handle` with one conversion and wraps the result with another.
    macro_rules! wrap {
        ($into:ident, $from:ident) => {
            ByteHandle::$from(Tracked {
                io: handle.$into()?,
                tally,
                flush_writes,
                flushing: None,
            })
        };
    }
    let seek = caps.contains(IoCaps::SEEK);
    let (read, write) = (caps.contains(IoCaps::READ), caps.contains(IoCaps::WRITE));
    Ok(match (read, write, seek) {
        (true, true, true) => wrap!(into_read_write_seek, read_write_seek),
        (true, true, false) => wrap!(into_read_write, read_write),
        (true, false, true) => wrap!(into_read_seek, read_seek),
        (true, false, false) => wrap!(into_read, read),
        (false, true, true) => wrap!(into_write_seek, write_seek),
        (false, true, false) => wrap!(into_write, write),
        (false, false, _) => return Err(handle),
    })
}
