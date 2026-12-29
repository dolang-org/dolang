#![deny(warnings)]

use std::{hint::black_box, process};

#[cfg(any(windows, test))]
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Embedded marker so `doze install` can recognize a shim across `dolang`
/// upgrades without requiring an exact byte match against the bundled copy.
#[used]
static DOZE_SHIM_MARKER: [u8; 21] = *b"\0DOLANG_DOZE_SHIM_V1\0";

fn main() {
    black_box(&DOZE_SHIM_MARKER);
    process::exit(run());
}

#[cfg(windows)]
fn run() -> i32 {
    use std::process::Command;

    install_ctrl_handler();

    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("dolang-shim: failed to determine executable path: {err}");
            return 1;
        }
    };

    let Some(name) = package_name_from_exe(&exe) else {
        eprintln!(
            "dolang-shim: cannot derive package name from {}",
            exe.display()
        );
        return 1;
    };

    let default_bin = default_bin_dir();
    let site_dir = site_dir_for_exe(&exe, default_bin.as_deref(), same_dir);
    let args = build_args(&name, site_dir.as_deref(), std::env::args_os().skip(1));

    match Command::new("dolang").args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("{name}: failed to run dolang: {err}");
            1
        }
    }
}

#[cfg(not(windows))]
fn run() -> i32 {
    eprintln!("dolang-shim is only supported on Windows");
    1
}

/// Extracts the installed package name from the shim executable's file name,
/// stripping a trailing `.exe` extension (case-insensitively) while preserving
/// any earlier dots.
#[cfg(any(windows, test))]
fn package_name_from_exe(exe: &Path) -> Option<String> {
    let file_name = exe.file_name()?.to_str()?;
    let stem =
        if file_name.len() >= 4 && file_name[file_name.len() - 4..].eq_ignore_ascii_case(".exe") {
            &file_name[..file_name.len() - 4]
        } else {
            file_name
        };
    if stem.is_empty() {
        return None;
    }
    Some(stem.to_owned())
}

/// Returns the `--site-dir` override for a shim at `exe`, or `None` when it
/// resides in `default_bin_dir` (so `dolang` uses its default site directory).
///
/// Non-default installs use the Windows `<prefix>\bin\<name>.exe` and
/// `<prefix>\site` layout.
#[cfg(any(windows, test))]
fn site_dir_for_exe(
    exe: &Path,
    default_bin_dir: Option<&Path>,
    same_dir: impl Fn(&Path, &Path) -> bool,
) -> Option<PathBuf> {
    let bin_dir = exe.parent()?;
    if let Some(default) = default_bin_dir
        && same_dir(bin_dir, default)
    {
        return None;
    }
    bin_dir.parent().map(|prefix| prefix.join("site"))
}

/// Builds the argument list passed to `dolang`.
#[cfg(any(windows, test))]
fn build_args(
    name: &str,
    site_dir: Option<&Path>,
    forwarded: impl IntoIterator<Item = OsString>,
) -> Vec<OsString> {
    let mut args = Vec::new();
    if let Some(dir) = site_dir {
        args.push(OsString::from("--site-dir"));
        args.push(dir.as_os_str().to_owned());
    }
    args.push(OsString::from("-m"));
    args.push(OsString::from("--"));
    args.push(OsString::from(name));
    args.extend(forwarded);
    args
}

#[cfg(any(windows, test))]
fn normalize_for_compare(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_ascii_lowercase()
}

#[cfg(windows)]
fn same_dir(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return normalize_for_compare(&ca) == normalize_for_compare(&cb);
    }
    normalize_for_compare(a) == normalize_for_compare(b)
}

#[cfg(windows)]
fn default_bin_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        Foundation::S_OK,
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath},
    };

    // SAFETY: `FOLDERID_LocalAppData` is a valid static GUID; we always free
    // the returned buffer with `CoTaskMemFree`.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_DONT_VERIFY as u32,
            std::ptr::null_mut(),
            &mut ptr,
        );
        let result = if hr == S_OK && !ptr.is_null() {
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            Some(
                PathBuf::from(OsString::from_wide(slice))
                    .join("dolang")
                    .join("bin"),
            )
        } else {
            None
        };
        CoTaskMemFree(ptr.cast());
        result
    }
}

/// Ignores console control events in the shim so the child `dolang` process
/// handles Ctrl+C and the shim stays alive to forward its exit code.
#[cfg(windows)]
fn install_ctrl_handler() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    unsafe extern "system" fn ignore_ctrl(_ctrl_type: u32) -> i32 {
        1
    }

    // SAFETY: `ignore_ctrl` is a plain `extern "system"` function that touches
    // no Rust state.
    unsafe {
        SetConsoleCtrlHandler(Some(ignore_ctrl), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_name_strips_exe_extension() {
        assert_eq!(
            package_name_from_exe(Path::new("/prefix/bin/mytool.exe")).as_deref(),
            Some("mytool")
        );
        assert_eq!(
            package_name_from_exe(Path::new("/prefix/bin/my.tool.EXE")).as_deref(),
            Some("my.tool")
        );
        assert_eq!(
            package_name_from_exe(Path::new("/prefix/bin/mytool")).as_deref(),
            Some("mytool")
        );
        assert_eq!(package_name_from_exe(Path::new("/prefix/bin/.exe")), None);
        assert_eq!(package_name_from_exe(Path::new("")), None);
    }

    #[test]
    fn site_dir_omits_default_and_uses_prefix_site() {
        let default = Path::new("/local/dolang/bin");
        let default_exe = Path::new("/local/dolang/bin/app.exe");
        assert_eq!(
            site_dir_for_exe(default_exe, Some(default), |a, b| a == b),
            None
        );

        let prefix_exe = Path::new("/custom/prefix/bin/app.exe");
        assert_eq!(
            site_dir_for_exe(prefix_exe, Some(default), |a, b| a == b),
            Some(PathBuf::from("/custom/prefix/site"))
        );

        assert_eq!(
            site_dir_for_exe(prefix_exe, None, |a, b| a == b),
            Some(PathBuf::from("/custom/prefix/site"))
        );

        assert_eq!(
            site_dir_for_exe(Path::new("app.exe"), Some(default), |a, b| a == b),
            None
        );
    }

    #[test]
    fn build_args_orders_flags_and_forwarded_args() {
        let default_args = build_args("app", None, [OsString::from("--help"), OsString::from("x")]);
        assert_eq!(
            default_args,
            vec!["-m", "--", "app", "--help", "x"]
                .into_iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
        );

        let prefix_args = build_args(
            "app",
            Some(Path::new("/prefix/site")),
            [OsString::from("-v")],
        );
        assert_eq!(
            prefix_args,
            vec!["--site-dir", "/prefix/site", "-m", "--", "app", "-v"]
                .into_iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn normalize_handles_verbatim_prefix_slashes_and_case() {
        assert_eq!(
            normalize_for_compare(Path::new(r"\\?\C:\Users\Alice\AppData\Local\Dolang\Bin\")),
            r"c:\users\alice\appdata\local\dolang\bin"
        );
        assert_eq!(
            normalize_for_compare(Path::new("C:/Users/Alice/AppData/Local/dolang/bin")),
            r"c:\users\alice\appdata\local\dolang\bin"
        );
    }

    #[test]
    fn marker_is_embedded() {
        assert_eq!(DOZE_SHIM_MARKER.first(), Some(&0));
        assert_eq!(DOZE_SHIM_MARKER.last(), Some(&0));
        assert!(DOZE_SHIM_MARKER.len() == 21);
    }
}
