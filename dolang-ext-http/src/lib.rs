#![deny(warnings)]

// Needed so we can programmatically import the `json` module
#[cfg(feature = "json")]
extern crate dolang_ext_json;

mod body;
mod body_io;
mod error;
mod extension;
mod global;
mod http;
#[cfg(windows)]
mod named_pipe;
mod sse;

pub use extension::HttpExt;
