//! One-shot acceptance shared by the agent's `--accept` mode and
//! [`Listener`](crate::Listener).
//!
//! Both bind a socket that something other than the intended peer may reach,
//! and both want exactly one authenticated session from it. Which end of the
//! RPC handshake the listening side plays differs (the agent is the server,
//! a listening client is the client), so the handshake is a parameter.

use std::{os::unix::net::UnixStream, time::Duration};

use tokio::{net::UnixListener, task::JoinSet, time::timeout};

use crate::error::{Error, Result};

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
/// returns its result.
///
/// Connections that fail to negotiate (including failing authentication) are
/// passed to `on_failure` and do *not* end the wait, so an impostor that
/// reaches the socket first cannot deny the intended peer its session; it can
/// only waste an attempt. A connection that says nothing until
/// [`NEGOTIATE_TIMEOUT`] is dropped silently: that is exactly what the timeout
/// is for. Failing to accept a connection at all is also reported to
/// `on_failure`.
///
/// Attempts still in flight when one succeeds are abandoned. Dropping the
/// returned future abandons all of them, leaving `listener` as it was.
pub(crate) async fn first_negotiated<T, F, Fut>(
    listener: &UnixListener,
    negotiate: F,
    mut on_failure: impl FnMut(Error),
) -> Result<T>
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
                match res.and_then(|(stream, _)| stream.into_std()) {
                    Ok(stream) => {
                        let attempt = negotiate(stream);
                        attempts.spawn(async move {
                            timeout(NEGOTIATE_TIMEOUT, attempt).await.ok().transpose()
                        });
                    }
                    Err(error) => on_failure(error.into()),
                }
            }
            Some(result) = attempts.join_next(), if !attempts.is_empty() => {
                match result {
                    Ok(Ok(Some(session))) => return Ok(session),
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => on_failure(error),
                    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                    Err(_) => {}
                }
            }
        }
    }
}
