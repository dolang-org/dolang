#![deny(warnings)]

use std::process;

#[cfg(windows)]
use std::ffi::OsString;

mod resources;

extern crate dolang_shell_modules;

extern crate dolang_ext_compile;
extern crate dolang_ext_load;
extern crate dolang_ext_zip;

#[cfg(feature = "base64")]
extern crate dolang_ext_base64;
#[cfg(feature = "compress")]
extern crate dolang_ext_compress;
extern crate dolang_ext_digest;
#[cfg(feature = "glob")]
extern crate dolang_ext_glob;
#[cfg(feature = "http")]
extern crate dolang_ext_http;
#[cfg(feature = "http_mock")]
extern crate dolang_ext_http_mock;
#[cfg(feature = "http_server")]
extern crate dolang_ext_http_server;
#[cfg(feature = "ini")]
extern crate dolang_ext_ini;
#[cfg(feature = "json")]
extern crate dolang_ext_json;
extern crate dolang_ext_net;
#[cfg(feature = "patch")]
extern crate dolang_ext_patch;
#[cfg(feature = "progress")]
extern crate dolang_ext_progress;
#[cfg(feature = "rand")]
extern crate dolang_ext_rand;
#[cfg(feature = "regex")]
extern crate dolang_ext_regex;
#[cfg(feature = "sqlite")]
extern crate dolang_ext_sqlite;
#[cfg(feature = "tar")]
extern crate dolang_ext_tar;
#[cfg(feature = "toml")]
extern crate dolang_ext_toml;
#[cfg(feature = "winnet")]
extern crate dolang_ext_winnet;
#[cfg(feature = "winreg")]
extern crate dolang_ext_winreg;
#[cfg(feature = "winscm")]
extern crate dolang_ext_winscm;
#[cfg(feature = "xml")]
extern crate dolang_ext_xml;
#[cfg(feature = "yaml")]
extern crate dolang_ext_yaml;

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

    process::exit(dolang_shell_main::main());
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
