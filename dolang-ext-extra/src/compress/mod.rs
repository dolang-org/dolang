#[cfg(not(any(feature = "gzip", feature = "zstd", feature = "xz")))]
compile_error!("enable at least one of the `gzip`, `zstd`, and `xz` features");

mod extension;
mod global;
mod module;

pub use extension::CompressExt;
