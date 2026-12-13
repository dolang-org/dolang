//! A synchronous writer over an async one, for work that writes on a blocking thread.
//!
//! [`SpillWriter`] hands each write to the async writer until that writer would block.
//! From then on, writes collect in memory, and [`finish`](SpillWriter::finish) writes
//! them out once the blocking work is done. A writer that keeps up costs no copy, and a
//! slow one costs no more than collecting everything in a `Vec`.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use futures::io::{AsyncWrite, AsyncWriteExt as _};

/// A synchronous writer that spills to memory once its async writer would block.
pub struct SpillWriter<W> {
    inner: W,
    spill: Vec<u8>,
    /// The async writer's first error, kept whole for the caller
    error: Option<io::Error>,
}

impl<W: AsyncWrite + Unpin> SpillWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            spill: Vec::new(),
            error: None,
        }
    }

    /// Takes the async writer's error, if a write failed.
    ///
    /// A failed write returns an error of the same kind, which the synchronous caller
    /// may wrap or drop, so this keeps the original.
    pub fn take_error(&mut self) -> Option<io::Error> {
        self.error.take()
    }

    /// Writes out what spilled, flushes, and returns the async writer.
    pub async fn finish(mut self) -> io::Result<W> {
        if let Some(error) = self.error {
            return Err(error);
        }
        self.inner.write_all(&self.spill).await?;
        self.inner.flush().await?;
        Ok(self.inner)
    }
}

impl<W: AsyncWrite + Unpin> io::Write for SpillWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(error) = &self.error {
            return Err(error.kind().into());
        }
        if self.spill.is_empty() {
            let mut cx = Context::from_waker(Waker::noop());
            match Pin::new(&mut self.inner).poll_write(&mut cx, buf) {
                Poll::Ready(Ok(n)) => return Ok(n),
                Poll::Ready(Err(error)) => {
                    let kind = error.kind();
                    self.error = Some(error);
                    return Err(kind.into());
                }
                // A pending write took nothing, so the bytes spill in order, and every
                // later write spills behind them.
                Poll::Pending => {}
            }
        }
        self.spill.extend_from_slice(buf);
        Ok(buf.len())
    }

    /// Does nothing: [`finish`](SpillWriter::finish) flushes.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        io::{self, Write as _},
        pin::{Pin, pin},
        task::{Context, Poll, Waker},
    };

    use futures::io::AsyncWrite;

    use super::SpillWriter;

    /// What a scripted write does
    enum Step {
        Pending,
        Accept(usize),
        Fail,
    }

    /// A writer that follows a script, then accepts everything.
    #[derive(Default)]
    struct Scripted {
        steps: VecDeque<Step>,
        data: Vec<u8>,
        flushed: bool,
    }

    impl Scripted {
        fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
                ..Self::default()
            }
        }
    }

    impl AsyncWrite for Scripted {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let n = match self.steps.pop_front() {
                Some(Step::Pending) => return Poll::Pending,
                Some(Step::Fail) => return Poll::Ready(Err(io::Error::other("broken"))),
                Some(Step::Accept(n)) => n.min(buf.len()),
                None => buf.len(),
            };
            self.data.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushed = true;
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    /// Runs `future` to completion; the scripted writer never stays pending.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
        }
    }

    #[test]
    fn ready_writer_gets_writes_directly() {
        let mut writer = SpillWriter::new(Scripted::new([]));
        writer.write_all(b"hello").unwrap();
        assert!(writer.spill.is_empty());
        let inner = block_on(writer.finish()).unwrap();
        assert_eq!(inner.data, b"hello");
        assert!(inner.flushed);
    }

    #[test]
    fn pending_first_write_spills_in_order() {
        let mut writer = SpillWriter::new(Scripted::new([Step::Pending]));
        writer.write_all(b"one").unwrap();
        writer.write_all(b"two").unwrap();
        assert!(writer.inner.data.is_empty());
        let inner = block_on(writer.finish()).unwrap();
        assert_eq!(inner.data, b"onetwo");
        assert!(inner.flushed);
    }

    #[test]
    fn partial_write_then_pending_spills_the_rest() {
        let mut writer = SpillWriter::new(Scripted::new([Step::Accept(2), Step::Pending]));
        writer.write_all(b"abcdef").unwrap();
        writer.write_all(b"gh").unwrap();
        assert_eq!(writer.inner.data, b"ab");
        let inner = block_on(writer.finish()).unwrap();
        assert_eq!(inner.data, b"abcdefgh");
    }

    #[test]
    fn failed_write_keeps_the_error() {
        let mut writer = SpillWriter::new(Scripted::new([Step::Fail]));
        let error = writer.write_all(b"data").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(writer.write_all(b"more").is_err());
        let error = writer.take_error().unwrap();
        assert_eq!(error.to_string(), "broken");
        assert!(writer.take_error().is_none());
    }

    #[test]
    fn finish_returns_an_untaken_error() {
        let mut writer = SpillWriter::new(Scripted::new([Step::Fail]));
        writer.write_all(b"data").unwrap_err();
        let Err(error) = block_on(writer.finish()) else {
            panic!("finish succeeded");
        };
        assert_eq!(error.to_string(), "broken");
    }
}
