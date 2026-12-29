#![deny(warnings)]

mod addr;
mod base;
mod extension;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod family;
mod global;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod listener;
mod module;
mod sock_addr;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod socket;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod stream;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod tcp;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "tcp_web.rs"]
mod tcp;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod unix;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "unix_web.rs"]
mod unix;
#[cfg(not(windows))]
mod unsupported;
#[cfg(windows)]
mod windows;
#[cfg(not(windows))]
#[path = "windows_unsupported.rs"]
mod windows;

pub use self::addr::{cast_ip_addr, create_ip_addr};
pub use self::sock_addr::create_sock_addr;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use self::tcp::{claim_accepted, open_tcp_stream};
#[cfg(windows)]
pub use self::windows::resolve_pipe_name;

pub use extension::NetExt;

/// Refuses to open a socket where none can be: outside the host's network, or
/// without the reactor that drives it.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn require_network<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
) -> dolang::runtime::Result<'v, 's, ()> {
    if tokio::runtime::Handle::try_current().is_err() {
        return Err(dolang::runtime::Error::runtime(
            strand,
            "net requires a tokio runtime",
        ));
    }
    dolang_ext_shell::require_host_network(strand)
}
