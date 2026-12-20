// Generated from hashbrown 0.17.1 by tools/sync_hashbrown.dol. Do not edit.

// FIXME: Replace with `core::hint::{likely, unlikely}` once they are stable.
#[cfg(any())]
pub use core::intrinsics::{likely, unlikely};

#[inline(always)]
#[cold]
fn cold_path() {}

#[inline(always)]
pub fn likely(b: bool) -> bool {
    if b {
        true
    } else {
        cold_path();
        false
    }
}

#[inline(always)]
pub fn unlikely(b: bool) -> bool {
    if b {
        cold_path();
        true
    } else {
        false
    }
}

// FIXME: use strict provenance functions once they are stable.
// Implement it with a transmute for now.
#[inline(always)]
pub fn invalid_mut<T>(addr: usize) -> *mut T {
    unsafe { core::mem::transmute(addr) }
}
