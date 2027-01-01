#![deny(warnings)]
//! Optional extensions for the Do language.

#[cfg(feature = "base64")]
pub mod base64;

#[cfg(feature = "compress")]
pub mod compress;

#[cfg(feature = "crypto")]
pub mod crypto;

#[cfg(feature = "csv")]
pub mod csv;

#[cfg(any(feature = "crypto", feature = "digest"))]
mod crypto_backend;

#[cfg(feature = "digest")]
pub mod digest;

#[cfg(feature = "filetype")]
pub mod filetype;

#[cfg(feature = "glob")]
pub mod glob;

#[cfg(feature = "http")]
pub mod http;

#[cfg(feature = "http_server")]
pub mod http_server;

#[cfg(feature = "ini")]
pub mod ini;

#[cfg(feature = "json")]
pub mod json;

#[cfg(feature = "mime")]
pub mod mime;

#[cfg(feature = "net")]
pub mod net;

#[cfg(feature = "patch")]
pub mod patch;

#[cfg(feature = "progress")]
pub mod progress;

#[cfg(feature = "rand")]
pub mod rand;

#[cfg(feature = "regex")]
pub mod regex;

#[cfg(feature = "shlex")]
pub mod shlex;

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(feature = "tar")]
pub mod tar;

#[cfg(feature = "toml")]
pub mod toml;

#[cfg(feature = "url")]
pub mod url;

#[cfg(feature = "winnet")]
pub mod winnet;

#[cfg(feature = "winreg")]
pub mod winreg;

#[cfg(feature = "winscm")]
pub mod winscm;

#[cfg(feature = "xml")]
pub mod xml;

#[cfg(feature = "yaml")]
pub mod yaml;

#[cfg(feature = "zip")]
pub mod zip;
