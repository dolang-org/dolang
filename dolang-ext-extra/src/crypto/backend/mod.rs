#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod js;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) use js::*;

#[cfg(target_os = "macos")]
mod cryptokit;
#[cfg(target_os = "macos")]
pub(crate) use cryptokit::*;

#[cfg(target_os = "windows")]
mod cng;
#[cfg(target_os = "windows")]
pub(crate) use cng::*;

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(target_arch = "wasm32", target_os = "unknown"),
)))]
mod openssl;
#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(target_arch = "wasm32", target_os = "unknown"),
)))]
pub(crate) use openssl::*;
