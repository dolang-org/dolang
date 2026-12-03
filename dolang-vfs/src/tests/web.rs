//! The stubbed browser backend: it describes the target and refuses the rest.

use wasm_bindgen_test::wasm_bindgen_test;

use crate::{
    Vfs,
    error::ErrorKind,
    path::Path,
    target::{Architecture, OperatingSystem, OperatingSystemFamily},
};

#[wasm_bindgen_test]
fn direct_describes_the_browser() {
    let vfs = Vfs::direct().unwrap();
    assert!(vfs.is_direct());
    assert_eq!(vfs.target().os(), OperatingSystem::Web);
    assert_eq!(vfs.target().os().family(), OperatingSystemFamily::Web);
    assert_eq!(vfs.target().arch(), Architecture::Wasm32);
    assert_eq!(vfs.cwd(), Path::unix("/"));
    assert_eq!(vfs.pid(), 0);
    assert_eq!(vfs.env().count(), 0);
    assert!(vfs.security().unix().is_none());
    assert!(vfs.security().windows().is_none());
}

#[wasm_bindgen_test]
async fn operations_are_unsupported() {
    let vfs = Vfs::direct().unwrap();
    let path = Path::unix("/file");

    let opened = vfs.open_options().read(true).open(path).await;
    assert_eq!(
        opened.err().map(|error| error.kind()),
        Some(ErrorKind::Unsupported)
    );

    let metadata = vfs.metadata(path).await;
    assert_eq!(
        metadata.err().map(|error| error.kind()),
        Some(ErrorKind::Unsupported)
    );

    let spawned = vfs.command(Path::unix("/bin/true")).spawn().await;
    assert_eq!(
        spawned.err().map(|error| error.kind()),
        Some(ErrorKind::Unsupported)
    );
}
