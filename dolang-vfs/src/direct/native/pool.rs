//! Blocking work spread over tokio's blocking threads, a bounded number of
//! pieces at a time.
//!
//! One task owns a [`Pool`]: it gives out work while there is room and
//! takes back what each piece returns. A walk that reads many directories
//! is waiting on system calls, so it is worth more threads than there are
//! cores to compute on, but not so many that it crowds out the other users
//! of the blocking threads.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::task::JoinSet;

use crate::error::{Error, ErrorKind, Result};

/// Says whether the work a [`Pool`] was given is still wanted. Work that
/// takes long checks it between steps.
#[derive(Clone, Default)]
pub(super) struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub(super) fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Runs work that returns a `T`.
pub(super) struct Pool<T> {
    tasks: JoinSet<T>,
    /// The most pieces of work to run at once.
    limit: usize,
    cancel: Cancel,
}

/// How many pieces of work a pool runs at once, unless told otherwise.
pub(super) fn default_limit() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    cores.clamp(2, 16)
}

impl<T: Send + 'static> Pool<T> {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            tasks: JoinSet::new(),
            limit,
            cancel: Cancel::default(),
        }
    }

    pub(super) fn limit(&self) -> usize {
        self.limit
    }

    /// Whether work given now starts without waiting for other work to end.
    pub(super) fn has_room(&self) -> bool {
        self.tasks.len() < self.limit
    }

    /// Whether no work is running.
    pub(super) fn is_idle(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Starts `work` on a blocking thread.
    pub(super) fn spawn(&mut self, work: impl FnOnce(&Cancel) -> T + Send + 'static) {
        let cancel = self.cancel.clone();
        self.tasks.spawn_blocking(move || work(&cancel));
    }

    /// Waits for a piece of work to end and returns what it returned, or
    /// `None` if none is running.
    pub(super) async fn recv(&mut self) -> Option<Result<T>> {
        let joined = self.tasks.join_next().await?;
        Some(joined.map_err(|error| Error::new(ErrorKind::Other, error.to_string())))
    }

    /// Tells running work that it is no longer wanted, and drops what
    /// hasn't started.
    pub(super) fn cancel(&mut self) {
        self.cancel.0.store(true, Ordering::Relaxed);
        self.tasks.abort_all();
    }
}

impl<T> Drop for Pool<T> {
    fn drop(&mut self) {
        // The set aborts what hasn't started
        self.cancel.0.store(true, Ordering::Relaxed);
    }
}
