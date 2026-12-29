//! Windows named pipe waiting and retry support for `http.Client`.

use std::{
    error::Error as StdError,
    future::Future,
    io, mem,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{task::spawn_blocking, time::sleep};
use tower_layer::Layer;
use tower_service::Service;
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT},
    System::Pipes::WaitNamedPipeW,
};

use crate::http::error;

/// Maximum wait per `WaitNamedPipeW` call so cancellation stays responsive.
const WAIT_TIMEOUT_MS: u32 = 50;

/// Delay when `WaitNamedPipeW` reports `ERROR_PIPE_BUSY` without waiting.
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

fn is_error(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

/// Whether `ERROR_PIPE_BUSY` is the innermost `io::Error` in `err`'s source chain.
fn is_pipe_busy(err: &(dyn StdError + 'static)) -> bool {
    error::bottom_io(err).is_some_and(|io| is_error(io, ERROR_PIPE_BUSY))
}

/// Waits for a free instance of `pipe` before delegating to reqwest's connector.
///
/// reqwest's `Unnameable` connector request is not `Clone`, so a connector
/// layer cannot call the inner service again after `ERROR_PIPE_BUSY`. Waiting
/// here handles busy pipes without spinning; [`retry_policy`] covers the race
/// where another client grabs the instance between `WaitNamedPipeW` and `open`.
#[derive(Clone)]
pub(crate) struct WaitNamedPipeLayer {
    pipe: Arc<[u16]>,
}

impl WaitNamedPipeLayer {
    pub(crate) fn new(pipe: &str) -> Self {
        Self {
            pipe: pipe.encode_utf16().chain([0]).collect(),
        }
    }
}

impl<S> Layer<S> for WaitNamedPipeLayer {
    type Service = WaitNamedPipeService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        WaitNamedPipeService {
            inner,
            pipe: self.pipe.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct WaitNamedPipeService<S> {
    inner: S,
    pipe: Arc<[u16]>,
}

impl<S, Req> Service<Req> for WaitNamedPipeService<S>
where
    S: Service<Req> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
    Req: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Req) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = mem::replace(&mut self.inner, clone);
        let pipe = self.pipe.clone();
        Box::pin(async move {
            wait_for_pipe(pipe).await;
            inner.call(req).await
        })
    }
}

async fn wait_for_pipe(pipe: Arc<[u16]>) {
    loop {
        let name = pipe.clone();
        // Reaching another machine may block, so keep each wait short to stay
        // responsive to cancellation.
        let res = spawn_blocking(move || {
            // SAFETY: `name` is NUL-terminated and outlives the call.
            if unsafe { WaitNamedPipeW(name.as_ptr(), WAIT_TIMEOUT_MS) } != 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        })
        .await;
        match res {
            Ok(Ok(())) => return,
            Ok(Err(error)) if is_error(&error, ERROR_SEM_TIMEOUT) => continue,
            Ok(Err(error)) if is_error(&error, ERROR_PIPE_BUSY) => sleep(RETRY_INTERVAL).await,
            // Leave other errors (missing pipe, bad name, access denied) to
            // reqwest's `open` so it reports the real failure.
            Ok(Err(_)) | Err(_) => return,
        }
    }
}

/// Matches every request host so the retry policy applies to any URL sent
/// through the named pipe.
struct AnyHost;

impl PartialEq<&str> for AnyHost {
    fn eq(&self, _: &&str) -> bool {
        true
    }
}

/// Retries requests that lost the race between `WaitNamedPipeW` and `open`.
///
/// Each retry re-enters [`WaitNamedPipeService`], so it waits instead of
/// spinning. Streaming request bodies cannot be cloned by reqwest and still
/// rely on the pre-wait alone.
pub(crate) fn retry_policy() -> reqwest::retry::Builder {
    reqwest::retry::for_host(AnyHost)
        .no_budget()
        .max_retries_per_request(u32::MAX)
        .classify_fn(|req_rep| {
            if req_rep.error().is_some_and(is_pipe_busy) {
                req_rep.retryable()
            } else {
                req_rep.success()
            }
        })
}
