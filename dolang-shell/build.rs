fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // cryptokit-rs emits cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift, which
    // Cargo does not propagate from library dependencies to downstream binaries.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && std::env::var("CARGO_FEATURE_CRYPTO").is_ok()
    {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,/usr/lib/swift");
    }
}
