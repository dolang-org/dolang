#![deny(warnings)]

#[cfg(all(
    windows,
    any(feature = "winnet", feature = "winreg", feature = "winscm")
))]
extern crate dolang_vfs_ext;

#[cfg(not(asan))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // SAFETY: nothing has started another thread yet.
    unsafe { dolang_vfs::init_umask() };

    if let Err(error) = dolang_shell_vfs::main(std::env::args_os().skip(1)) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}
