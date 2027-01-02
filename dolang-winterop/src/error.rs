//! Win32 and `NTSTATUS` error code lookup and mapping, generated from MS-ERREF.
//!
//! Covers bidirectional name/code lookup for both Win32 error codes and
//! `NTSTATUS` values, as well as `NTSTATUS`→Win32 mapping matching
//! `RtlNtStatusToDosError`. All codes are represented as unsigned `u32` values
//! (including `NTSTATUS` values, rather than signed `i32`).
//!
//! The lookup tables are static and work on non-Windows targets as well, which
//! is useful when decoding an error returned by a remote Windows peer.

macro_rules! error_codes {
    (
        $by_code:ident,
        $by_name:ident,
        $ty:ty,
        { $($value:literal => $name:literal,)* },
        { $($alias:literal => $alias_value:literal,)* }
    ) => {
        pub(crate) static $by_code: phf::Map<$ty, &'static str> = phf::phf_map! {
            $($value => $name,)*
        };
        pub(crate) static $by_name: phf::Map<&'static str, $ty> = phf::phf_map! {
            $($name => $value,)*
            $($alias => $alias_value,)*
        };
    };
}

mod generated;

/// Looks up the symbolic name of a Win32 error code (e.g.
/// `ERROR_FILE_NOT_FOUND` for `2`).
///
/// The name is the Win32 symbolic constant, not a localized system message.
#[must_use]
pub fn win_error_name(code: u32) -> Option<&'static str> {
    generated::WIN_ERROR_BY_CODE.get(&code).copied()
}

/// Looks up the numeric value of a Win32 error code by its symbolic name
/// (e.g. `2` for `ERROR_FILE_NOT_FOUND`), including known aliases.
///
/// Matching is exact and case-sensitive.
#[must_use]
pub fn win_error_code(name: &str) -> Option<u32> {
    generated::WIN_ERROR_BY_NAME.get(name).copied()
}

/// Looks up the symbolic name of an `NTSTATUS` code (e.g.
/// `STATUS_AUTH_TAG_MISMATCH` for `0xC000_A002`).
///
/// The name is the NT symbolic constant, not a localized system message.
#[must_use]
pub fn nt_status_name(status: u32) -> Option<&'static str> {
    generated::NT_STATUS_BY_CODE.get(&status).copied()
}

/// Looks up the numeric value of an `NTSTATUS` code by its symbolic name
/// (e.g. `0xC000_A002` for `STATUS_AUTH_TAG_MISMATCH`), including known aliases.
///
/// Matching is exact and case-sensitive.
#[must_use]
pub fn nt_status_code(name: &str) -> Option<u32> {
    generated::NT_STATUS_BY_NAME.get(name).copied()
}

/// Maps an `NTSTATUS` to the Win32 error code Windows reports for it
/// (`RtlNtStatusToDosError`), on any host.
#[must_use]
pub fn nt_status_win_error(status: u32) -> Option<u32> {
    // FACILITY_NTWIN32 (0x7) statuses wrap a Win32 code in their low word.
    if status & 0x0FFF_0000 == 0x0007_0000 {
        return Some(status & 0xFFFF);
    }
    generated::NT_STATUS_WIN_ERROR.get(&status).copied()
}

/// Iterates over every canonical Win32 error code in the generated table.
pub fn win_error_codes() -> impl Iterator<Item = u32> {
    generated::WIN_ERROR_BY_CODE.keys().copied()
}

/// Iterates over every canonical `NTSTATUS` value in the generated table.
pub fn nt_status_codes() -> impl Iterator<Item = u32> {
    generated::NT_STATUS_BY_CODE.keys().copied()
}

#[cfg(test)]
mod tests {
    use super::{
        nt_status_code, nt_status_codes, nt_status_name, nt_status_win_error, win_error_code,
        win_error_codes, win_error_name,
    };

    #[test]
    fn known_codes_round_trip() {
        assert_eq!(win_error_name(2), Some("ERROR_FILE_NOT_FOUND"));
        assert_eq!(win_error_code("ERROR_FILE_NOT_FOUND"), Some(2));
        assert!(win_error_codes().any(|code| code == 2));
        assert_eq!(
            nt_status_name(0xC000_A002),
            Some("STATUS_AUTH_TAG_MISMATCH")
        );
        assert_eq!(
            nt_status_code("STATUS_AUTH_TAG_MISMATCH"),
            Some(0xC000_A002)
        );
        assert_eq!(nt_status_code("STATUS_WAIT_0"), Some(0));
        assert!(nt_status_codes().any(|code| code == 0xC000_A002));
    }

    #[test]
    fn unknown_code_returns_none() {
        assert_eq!(win_error_name(u32::MAX), None);
        assert_eq!(win_error_code("NOT_A_REAL_ERROR_CODE"), None);
        assert_eq!(nt_status_name(0xFFFF_FFFF), None);
        assert_eq!(nt_status_code("NOT_A_REAL_NT_STATUS"), None);
    }

    #[test]
    fn facility_ntwin32_maps_without_table() {
        assert_eq!(nt_status_win_error(0xC007_0005), Some(5));
        assert_eq!(nt_status_win_error(0x8007_0002), Some(2));
    }

    #[test]
    fn table_maps_known_statuses_and_omits_unmapped() {
        assert_eq!(nt_status_win_error(0xC000_0022), Some(5));
        assert_eq!(nt_status_win_error(0xC000_A002), Some(23));
        assert_eq!(nt_status_win_error(0xC000_0109), Some(317));
        assert_eq!(nt_status_win_error(0xC000_042E), None);
    }
}
