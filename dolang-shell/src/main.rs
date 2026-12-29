#![deny(warnings)]

use std::process;

#[cfg(windows)]
use std::ffi::OsString;

extern crate dolang_ext_core;
extern crate dolang_ext_extra;
extern crate dolang_shell_modules;

#[cfg(not(asan))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // SAFETY: nothing has started another thread yet.
    unsafe { dolang_vfs::init_umask() };

    #[cfg(windows)]
    if let Some(code) = run_vfs_mode(std::env::args_os().skip(1)) {
        process::exit(code);
    }

    process::exit(dolang_shell::main());
}

#[cfg(windows)]
fn run_vfs_mode(args: impl IntoIterator<Item = OsString>) -> Option<i32> {
    let args: Vec<OsString> = args.into_iter().collect();
    let vfs_pos = args.iter().position(|a| a == "--vfs")?;
    let code = match dolang_shell_vfs::main(args[vfs_pos + 1..].iter()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    Some(code)
}
