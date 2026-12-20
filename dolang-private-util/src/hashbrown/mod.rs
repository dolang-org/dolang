//! The raw table of [hashbrown], a Rust port of Google's [SwissTable] hash map.
//!
//! Only the low-level raw API is general enough for the Do `dict` type, and
//! upstream no longer exports it. Every other file in this module is generated
//! from a pinned release by `tools/sync_hashbrown.dol`; this one stands in for
//! upstream's `lib.rs` and is maintained by hand.
//!
//! [hashbrown]: https://github.com/rust-lang/hashbrown
//! [SwissTable]: https://abseil.io/blog/20180927-swisstables

#![allow(
    dead_code,
    unsafe_op_in_unsafe_fn,
    clippy::all,
    clippy::pedantic,
    clippy::missing_safety_doc
)]

#[macro_use]
mod macros;

mod alloc;
mod control;
pub mod raw;
mod scopeguard;
mod util;

/// The error type for `try_reserve` methods.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TryReserveError {
    /// Error due to the computed capacity exceeding the collection's maximum
    /// (usually `isize::MAX` bytes).
    CapacityOverflow,

    /// The memory allocator returned an error
    AllocError {
        /// The layout of the allocation request that failed.
        layout: std::alloc::Layout,
    },
}

// matches std::collections::TryReserveError
impl core::fmt::Display for TryReserveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("memory allocation failed")?;
        let reason = match self {
            TryReserveError::CapacityOverflow => {
                " because the computed capacity exceeded the collection's maximum"
            }
            TryReserveError::AllocError { .. } => " because the memory allocator returned an error",
        };
        f.write_str(reason)
    }
}

impl core::error::Error for TryReserveError {}
