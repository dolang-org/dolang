//! Names of pipes.

/// Where this machine's pipes are.
const LOCAL: &str = r"\\.\pipe\";

/// Returns a pipe's full name, `\\host\pipe\name`, given that or only the last
/// part for a pipe on this machine. Refuses any other path, as opening one
/// could open an ordinary file.
pub(super) fn resolve(name: &str) -> Result<String, &'static str> {
    if name.contains('\0') {
        return Err("pipe name contains a NUL");
    }
    let full = name.replace('/', r"\");
    if name.is_empty() {
        return Err("empty pipe name");
    }
    let full = if full.contains('\\') {
        full
    } else {
        format!("{LOCAL}{full}")
    };
    let mut parts = full
        .strip_prefix(r"\\")
        .ok_or("not a pipe name")?
        .split('\\');
    let host = parts.next().unwrap_or_default();
    let pipe = parts.next().unwrap_or_default();
    if host.is_empty() || host == ".." || !pipe.eq_ignore_ascii_case("pipe") {
        return Err("not a pipe name");
    }
    // Windows resolves `..`, which could lead out of the pipes, and drops dots
    // and spaces from the ends of names.
    let mut parts = parts.peekable();
    if parts.peek().is_none() || parts.any(|part| part.trim_end_matches(['.', ' ']).is_empty()) {
        return Err("not a pipe name");
    }
    Ok(full)
}

/// Whether a full name is of a pipe on this machine.
pub(super) fn is_local(name: &str) -> bool {
    name.starts_with(r"\\.\") || name.starts_with(r"\\?\")
}
