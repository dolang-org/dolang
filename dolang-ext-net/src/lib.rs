#![deny(warnings)]

mod addr;
mod extension;
mod global;
mod module;
mod sock_addr;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod tcp;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "tcp_web.rs"]
mod tcp;

pub use self::addr::{cast_ip_addr, create_ip_addr};
pub use self::sock_addr::create_sock_addr;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use self::tcp::claim_accepted;

pub use extension::NetExt;
