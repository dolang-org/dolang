//! Holding JavaScript values where `Send` and `Sync` are required.

use std::{
    future::Future,
    ops::Deref,
    pin::Pin,
    task::{Context, Poll},
};

#[cfg(target_feature = "atomics")]
compile_error!("the OPFS backend assumes single-threaded WebAssembly");

/// A value only ever touched by the one thread a WebAssembly module without
/// `atomics` has.
///
/// `dolang-vfs`'s file types and the futures over them must be `Send` and
/// `Sync`, which JavaScript handles are not, because they belong to the
/// thread that made them. Without `atomics` no other thread exists, so
/// nothing can cross one.
#[derive(Debug, Clone)]
pub(super) struct Local<T>(pub(super) T);

// SAFETY: without `atomics` (enforced above) the module runs on one thread,
// so the value is never sent to or shared with another.
unsafe impl<T> Send for Local<T> {}
// SAFETY: as for `Send`.
unsafe impl<T> Sync for Local<T> {}

impl<T> Deref for Local<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<F: Future + Unpin> Future for Local<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}
