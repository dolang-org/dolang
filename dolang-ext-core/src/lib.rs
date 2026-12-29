#![deny(warnings)]
//! Core non-shell extensions for the Do language.

#[cfg(feature = "compile")]
pub mod compile;

#[cfg(feature = "load")]
pub mod load;

#[cfg(feature = "time")]
pub mod time;

#[cfg(feature = "uuid")]
pub mod uuid;
