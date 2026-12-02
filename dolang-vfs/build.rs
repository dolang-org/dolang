//! Emits `cfg(web)` for the browser target, where the direct backend is
//! `direct/web` and the remote client is a stub.

fn main() {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if arch == "wasm32" && os == "unknown" {
        println!("cargo::rustc-cfg=web");
    }
}
