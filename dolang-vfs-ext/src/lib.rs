#![deny(warnings)]
//! Optional VFS extensions for `dolang-vfs`.

#[cfg(feature = "winnet")]
pub mod winnet;

#[cfg(feature = "winreg")]
pub mod winreg;

#[cfg(feature = "winscm")]
pub mod winscm;
