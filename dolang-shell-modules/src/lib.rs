#![deny(warnings)]

use dolang::resource::Resource;

/// Stock module bytecode and typelibs, as the enabled features select them.
pub static RESOURCES: &[Resource] = include!(concat!(env!("OUT_DIR"), "/resources.rs"));

dolang::resources!(RESOURCES);

/// Stock CLI entrypoints (including `boot`), enabled by the `entrypoints` feature.
#[cfg(feature = "entrypoints")]
pub static ENTRYPOINTS: &[Resource] = include!(concat!(env!("OUT_DIR"), "/entrypoints.rs"));

#[cfg(feature = "entrypoints")]
dolang::resources!(ENTRYPOINTS);

/// The guest script `libvirt` provisions Windows VMs with, bundled with it.
#[cfg(provision)]
static PROVISION: &[Resource] = &[Resource {
    namespace: "dolang-shell-modules",
    name: "windows-libvirt-provision.dol",
    payload: dolang::resource::Payload::Text(include_str!(
        "../resource/windows-libvirt-provision.dol"
    )),
}];

#[cfg(provision)]
dolang::resources!(PROVISION);

/// Trusted Ed25519 public key for verifying signed release manifests.
#[cfg(not(feature = "wasm"))]
static RELEASE_KEYS: &[Resource] = &[Resource {
    namespace: "dolang-shell-modules",
    name: "verify-key-1",
    payload: dolang::resource::Payload::Text(include_str!("../resource/verify-key-1")),
}];

#[cfg(not(feature = "wasm"))]
dolang::resources!(RELEASE_KEYS);
