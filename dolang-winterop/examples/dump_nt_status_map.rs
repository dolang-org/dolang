//! Dumps the host Windows `RtlNtStatusToDosError` mapping for every canonical
//! `NTSTATUS` in `dolang-winterop`'s generated table as TSV on stdout.

#[cfg(windows)]
fn main() {
    use dolang_winterop::error::nt_status_codes;
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;

    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let version_status = unsafe { RtlGetVersion(&mut info) };
    if version_status == 0 {
        println!(
            "# Windows {}.{}.{} (platform {})",
            info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber, info.dwPlatformId
        );
    } else {
        println!("# Windows (RtlGetVersion returned 0x{version_status:08X})");
    }

    let mut codes: Vec<u32> = nt_status_codes().collect();
    codes.sort_unstable();
    for status in codes {
        let win_error = unsafe { RtlNtStatusToDosError(status as i32) };
        println!("0x{status:08X}\t0x{win_error:08X}");
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("dump_nt_status_map must be run on Windows");
    std::process::exit(1);
}
