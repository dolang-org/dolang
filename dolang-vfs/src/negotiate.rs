//! One-shot acceptance for [`Listener`](crate::server::Listener).
//!
//! The listener binds a socket that something other than the intended peer may
//! reach, and wants exactly one authenticated session from it.

use std::{os::unix::net::UnixStream, time::Duration};

use tokio::{net::UnixListener, task::JoinSet, time::timeout};

use crate::error::Result;

/// How long a single connection may take to complete negotiation before it is
/// dropped. Generous by handshake standards: the point is only to keep a peer
/// that never speaks from occupying a slot indefinitely, not to police slow
/// networks.
pub(crate) const NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(30);

/// How many connections may be negotiating at once. Bounds what a peer that
/// opens connections without finishing them can tie up; accepting resumes as
/// attempts drain.
pub(crate) const MAX_PENDING_CONNECTIONS: usize = 8;

/// Accepts connections on `listener` until one completes `negotiate`, and
/// returns its result. It waits indefinitely: nothing a peer does ends it.
///
/// Connections that fail to negotiate (including failing authentication), or
/// that say nothing until [`NEGOTIATE_TIMEOUT`], are dropped and do *not* end
/// the wait, so an impostor that reaches the socket first cannot deny the
/// intended peer its session; it can only waste an attempt. Neither is
/// reported: the caller's error is whatever its own peer does, and that
/// surfaces through whatever launched it. A connection that fails to be
/// accepted at all is skipped the same way.
///
/// Attempts still in flight when one succeeds are abandoned. Dropping the
/// returned future abandons all of them, leaving `listener` as it was.
pub(crate) async fn first_negotiated<T, F, Fut>(listener: &UnixListener, negotiate: F) -> T
where
    T: Send + 'static,
    F: Fn(UnixStream) -> Fut,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    // Dropped on every exit, which aborts whatever is still negotiating.
    let mut attempts = JoinSet::new();
    loop {
        tokio::select! {
            res = listener.accept(), if attempts.len() < MAX_PENDING_CONNECTIONS => {
                if let Ok(stream) = res.and_then(|(stream, _)| stream.into_std()) {
                    let attempt = negotiate(stream);
                    attempts.spawn(async move {
                        timeout(NEGOTIATE_TIMEOUT, attempt).await.ok().and_then(Result::ok)
                    });
                }
            }
            Some(result) = attempts.join_next(), if !attempts.is_empty() => {
                match result {
                    Ok(Some(session)) => return session,
                    Ok(None) => {}
                    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                    Err(_) => {}
                }
            }
        }
    }
}
