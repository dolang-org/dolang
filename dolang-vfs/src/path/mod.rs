//! Target-syntax paths, target-path conversion, and well-known locations.
//!
//! [`Path`] and [`PathBuf`] carry the path syntax ([`Kind`]) they were written
//! in, so a path built for a Windows target keeps Windows semantics even when it
//! is manipulated on a Unix host. They are the only path types that appear in
//! this crate's public API.
//!
//! Knowing the syntax is also what lets the component accessors handle a
//! Windows alternate data stream suffix (`file.txt:zone:$DATA`) as the two
//! things it is — a file name and a [`StreamSpec`] — rather than as one opaque
//! component. On a Unix path `:` is an ordinary filename character, so the
//! stream accessors are all no-ops there.

use serde::{Deserialize, Serialize};
use typed_path::{
    Utf8TypedPath, Utf8TypedPathBuf, Utf8UnixPath, Utf8WindowsComponent, Utf8WindowsPath,
};

use crate::error::{Error, ErrorKind, Result};

mod components;
pub(crate) mod stream;

pub use components::{Component, Components, WindowsPrefix};
pub use stream::{StreamSpec, StreamSpecBuf};

/// A standard location resolved by a VFS target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum WellKnownPath {
    /// User's home directory.
    HomeDir,
    /// Per-user cache directory.
    CacheDir,
    /// Directory for temporary files.
    TempDir,
    /// Per-user roaming application data directory.
    DataDir,
    /// Per-user local application data directory.
    DataLocalDir,
    /// Per-user state directory, where supported.
    StateDir,
}

/// Path syntax used by a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    /// Unix syntax: `/` separators, no drive letters or prefixes.
    Unix,
    /// Windows syntax: `\` and `/` separators, drive letters, UNC and verbatim
    /// prefixes, and alternate data stream specifiers.
    Windows,
}

impl Kind {
    /// Returns the native host's path syntax.
    pub const fn native() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// A borrowed path in a target's syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Path<'a>(pub(crate) Utf8TypedPath<'a>);

/// Applies the same expression to whichever concrete path a [`Path`] holds.
///
/// Going through the concrete type is what ties the result to the path's own
/// `'a` rather than to the borrow of `self`, which is why these methods can
/// hand out `&'a str` at all.
macro_rules! project {
    ($self:expr, |$path:ident| $body:expr) => {
        match $self.0 {
            Utf8TypedPath::Unix($path) => $body,
            Utf8TypedPath::Windows($path) => $body,
        }
    };
}

/// An owned path in a target's syntax.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathBuf(pub(crate) Utf8TypedPathBuf);

fn has_invalid_windows_name_char(s: &str) -> bool {
    s.bytes()
        .any(|b| b < 0x20 || matches!(b, b'<' | b'>' | b'"' | b'|' | b'?' | b'*' | b':'))
}

fn has_invalid_windows_stream_char(s: &str) -> bool {
    s.bytes().any(|b| {
        b < 0x20
            || matches!(
                b,
                b'<' | b'>' | b'"' | b'|' | b'?' | b'*' | b':' | b'/' | b'\\'
            )
    })
}

fn validate_typed(path: Utf8TypedPath<'_>) -> Result<()> {
    if path.as_str().contains('\0') {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "path cannot contain NUL bytes",
        ));
    }
    if let Utf8TypedPath::Windows(win) = path {
        if win.as_str().bytes().any(|b| b < 0x20) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Windows path cannot contain control characters",
            ));
        }
        let mut components = win.components().peekable();
        while let Some(component) = components.next() {
            let is_last = components.peek().is_none();
            if let Utf8WindowsComponent::Normal(name) = component {
                if is_last {
                    let (base, spec) = stream::split_suffix(name)?;
                    if has_invalid_windows_name_char(base) {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "Windows path component contains invalid characters",
                        ));
                    }
                    if let Some(spec) = spec
                        && (has_invalid_windows_stream_char(spec.name())
                            || spec
                                .stream_type()
                                .is_some_and(has_invalid_windows_stream_char))
                    {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "Windows alternate data stream contains invalid characters",
                        ));
                    }
                } else if has_invalid_windows_name_char(name) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Windows path component contains invalid characters",
                    ));
                }
            }
        }
    }
    Ok(())
}

impl<'a> Path<'a> {
    /// Creates a path with the given syntax.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] if `path` contains characters
    /// invalid for `kind` or a malformed Windows alternate data stream suffix.
    pub fn new(path: &'a (impl AsRef<str> + ?Sized), kind: Kind) -> Result<Self> {
        match kind {
            Kind::Unix => Self::unix(path),
            Kind::Windows => Self::windows(path),
        }
    }

    /// Creates a path with Unix syntax.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] if `path` contains NUL bytes.
    pub fn unix(path: &'a (impl AsRef<str> + ?Sized)) -> Result<Self> {
        let typed = Utf8TypedPath::Unix(Utf8UnixPath::new(path.as_ref()));
        validate_typed(typed)?;
        Ok(Self(typed))
    }

    /// Creates a path with Windows syntax.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] if `path` contains NUL bytes,
    /// control characters, forbidden Windows filename characters, or a
    /// malformed alternate data stream suffix.
    pub fn windows(path: &'a (impl AsRef<str> + ?Sized)) -> Result<Self> {
        let typed = Utf8TypedPath::Windows(Utf8WindowsPath::new(path.as_ref()));
        validate_typed(typed)?;
        Ok(Self(typed))
    }

    /// Creates an empty path with the given syntax.
    #[must_use]
    pub fn empty(kind: Kind) -> Self {
        match kind {
            Kind::Unix => Self(Utf8TypedPath::Unix(Utf8UnixPath::new(""))),
            Kind::Windows => Self(Utf8TypedPath::Windows(Utf8WindowsPath::new(""))),
        }
    }

    /// Returns this path's syntax.
    pub fn kind(&self) -> Kind {
        match self.0 {
            Utf8TypedPath::Unix(_) => Kind::Unix,
            Utf8TypedPath::Windows(_) => Kind::Windows,
        }
    }

    /// Returns the path text.
    pub fn as_str(&self) -> &'a str {
        project!(self, |path| path.as_str())
    }

    /// Converts this path into an owned path.
    #[must_use]
    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf(self.0.to_path_buf())
    }

    /// Converts this path into a native host path.
    ///
    /// # Errors
    ///
    /// Fails if this path's syntax is not the host's syntax.
    pub fn to_native(&self) -> Result<std::path::PathBuf> {
        if self.kind() != Kind::native() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "path style does not match VFS target",
            ));
        }
        Ok(std::path::PathBuf::from(self.as_str()))
    }

    /// Converts this path into the given syntax.
    ///
    /// Returns the path unchanged when it already uses `kind`.
    ///
    /// # Errors
    ///
    /// Only relative, unrooted paths carrying no alternate data stream
    /// specifier and no characters invalid in `kind` can be converted between
    /// syntaxes.
    pub fn to_kind(&self, kind: Kind) -> Result<PathBuf> {
        if self.kind() == kind {
            return Ok(self.to_path_buf());
        }
        let convertible = match self.0 {
            Utf8TypedPath::Windows(path) => {
                !path.has_root()
                    && path.components().prefix_kind().is_none()
                    && !path.file_name().is_some_and(|name| name.contains(':'))
            }
            Utf8TypedPath::Unix(path) => !path.has_root(),
        };
        if !convertible || self.is_absolute() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "only relative, unrooted paths can be converted between path types",
            ));
        }
        if let Utf8TypedPath::Unix(path) = self.0
            && kind == Kind::Windows
            && path.as_str().contains('\\')
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Unix path containing `\\` cannot be converted to a Windows path",
            ));
        }
        let converted = match kind {
            Kind::Unix => self.0.with_unix_encoding_checked(),
            Kind::Windows => self.0.with_windows_encoding_checked(),
        };
        let converted = converted.map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                "path contains characters invalid for target path type",
            )
        })?;
        validate_typed(converted.to_path())?;
        Ok(PathBuf(converted))
    }

    /// Returns whether the path is strictly relative: not absolute, no root,
    /// and no Windows prefix.
    pub fn is_strictly_relative(&self) -> bool {
        !self.is_absolute() && !self.has_root() && self.windows_prefix().is_none()
    }

    /// Returns whether the path is absolute.
    pub fn is_absolute(&self) -> bool {
        self.0.is_absolute()
    }

    /// Returns whether the path is relative.
    pub fn is_relative(&self) -> bool {
        self.0.is_relative()
    }

    /// Returns whether the path has a root component.
    pub fn has_root(&self) -> bool {
        self.0.has_root()
    }

    /// Returns whether the path begins with `base`.
    pub fn starts_with(&self, base: impl AsRef<str>) -> bool {
        self.0.starts_with(base)
    }

    /// Returns whether the path ends with `child`.
    pub fn ends_with(&self, child: impl AsRef<str>) -> bool {
        self.0.ends_with(child)
    }

    /// Returns the path with `base` removed from its front.
    ///
    /// # Errors
    ///
    /// Fails if the path does not begin with `base`.
    pub fn strip_prefix(&self, base: impl AsRef<str>) -> Result<Path<'a>> {
        let base = base.as_ref();
        let stripped = match self.0 {
            Utf8TypedPath::Unix(path) => path
                .strip_prefix(Utf8UnixPath::new(base))
                .map(Utf8TypedPath::Unix),
            Utf8TypedPath::Windows(path) => path
                .strip_prefix(Utf8WindowsPath::new(base))
                .map(Utf8TypedPath::Windows),
        };
        stripped.map(Path).map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                "path does not start with the given prefix",
            )
        })
    }

    /// Returns the path without its final component.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        match self.0 {
            Utf8TypedPath::Unix(path) => path.parent().map(Utf8TypedPath::Unix),
            Utf8TypedPath::Windows(path) => path.parent().map(Utf8TypedPath::Windows),
        }
        .map(Self)
    }

    /// Returns the final component, excluding any alternate data stream
    /// suffix.
    pub fn file_name(&self) -> Option<&'a str> {
        self.split_stream().0
    }

    /// Returns the final component exactly as it is spelled, including any
    /// alternate data stream suffix.
    pub fn file_name_raw(&self) -> Option<&'a str> {
        project!(self, |path| path.file_name())
    }

    /// Returns the final component without its extension or its alternate data
    /// stream suffix.
    pub fn file_stem(&self) -> Option<&'a str> {
        match self.split_stream() {
            (Some(base), Some(_)) => Self(match self.kind() {
                Kind::Unix => Utf8TypedPath::Unix(Utf8UnixPath::new(base)),
                Kind::Windows => Utf8TypedPath::Windows(Utf8WindowsPath::new(base)),
            })
            .file_stem_raw(),
            _ => self.file_stem_raw(),
        }
    }

    /// Returns the extension of the final component, ignoring any alternate
    /// data stream suffix.
    pub fn extension(&self) -> Option<&'a str> {
        match self.split_stream() {
            (Some(base), Some(_)) => Self(match self.kind() {
                Kind::Unix => Utf8TypedPath::Unix(Utf8UnixPath::new(base)),
                Kind::Windows => Utf8TypedPath::Windows(Utf8WindowsPath::new(base)),
            })
            .extension_raw(),
            _ => self.extension_raw(),
        }
    }

    fn file_stem_raw(&self) -> Option<&'a str> {
        project!(self, |path| path.file_stem())
    }

    fn extension_raw(&self) -> Option<&'a str> {
        project!(self, |path| path.extension())
    }

    /// Splits the final component into its base name and alternate data stream
    /// specifier.
    ///
    /// A malformed suffix reads here as no stream at all, which is what keeps
    /// the component accessors infallible; [`Path::stream`] is the accessor
    /// that reports the difference.
    fn split_stream(&self) -> (Option<&'a str>, Option<StreamSpec<'a>>) {
        let Some(name) = self.file_name_raw() else {
            return (None, None);
        };
        if self.kind() != Kind::Windows {
            return (Some(name), None);
        }
        match stream::split_suffix(name) {
            Ok((base, spec)) => (Some(base), spec),
            Err(_) => (Some(name), None),
        }
    }

    /// Returns the alternate data stream specified by the final component.
    ///
    /// Always `None` for a Unix path.
    pub fn stream(&self) -> Option<StreamSpec<'a>> {
        self.split_stream().1
    }

    /// Returns this path with its alternate data stream specifier replaced.
    ///
    /// Has no effect on a Unix path.
    pub fn with_stream(&self, spec: Option<StreamSpec<'_>>) -> Result<PathBuf> {
        let (Some(base), _) = self.split_stream() else {
            return Ok(self.to_path_buf());
        };
        if self.kind() != Kind::Windows {
            return Ok(self.to_path_buf());
        }
        self.with_file_name_raw(stream::join_suffix(base, spec))
    }

    /// Returns this path with any alternate data stream specifier removed.
    #[must_use]
    pub fn without_stream(&self) -> PathBuf {
        let (Some(base), Some(_)) = self.split_stream() else {
            return self.to_path_buf();
        };
        PathBuf(self.0.with_file_name(base))
    }

    /// Returns an iterator over the path's components.
    pub fn components(&self) -> Components<'a> {
        Components(self.0.components())
    }

    /// Returns the Windows prefix, if this is a prefixed Windows path.
    pub fn windows_prefix(&self) -> Option<WindowsPrefix<'a>> {
        match self.0 {
            // Taking the prefix off the first component, rather than off the
            // component iterator, is what keeps the borrow tied to `'a`.
            Utf8TypedPath::Windows(path) => path
                .components()
                .next()
                .and_then(|component| component.prefix_kind())
                .map(WindowsPrefix::from),
            Utf8TypedPath::Unix(_) => None,
        }
    }

    /// Concatenates a strictly relative `other` path onto `self` (stripping
    /// any alternate data stream from `self`).
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] if `other` cannot be converted
    /// to `self`'s syntax, or if `other` is absolute, rooted, or carries a
    /// Windows prefix.
    pub fn join(&self, other: Path<'_>) -> Result<PathBuf> {
        let other = other.to_kind(self.kind())?;
        if !other.is_strictly_relative() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "cannot concatenate an absolute, rooted, or prefixed path",
            ));
        }
        let joined = self.without_stream().0.join(other.as_str());
        validate_typed(joined.to_path())?;
        Ok(PathBuf(joined))
    }

    /// Concatenates a strictly relative `other` path onto `self`, rejecting
    /// any `..` traversal that would lexically escape `self`.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] where [`Path::join`] does, or if
    /// `other` escapes `self` via `..`.
    pub fn subpath(&self, other: Path<'_>) -> Result<PathBuf> {
        let other = other.to_kind(self.kind())?;
        if !other.is_strictly_relative() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "cannot concatenate an absolute, rooted, or prefixed path",
            ));
        }
        let mut depth: usize = 0;
        for component in other.components() {
            if component.is_normal() {
                depth += 1;
            } else if component.is_parent() {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    Error::new(ErrorKind::InvalidInput, "path escapes base directory")
                })?;
            }
        }
        let joined = self.without_stream().0.join(other.as_str());
        validate_typed(joined.to_path())?;
        Ok(PathBuf(joined))
    }

    /// Resolves `other` relative to `self`: if `other` is absolute, rooted, or
    /// prefixed, it replaces `self` (or its directory) as standard OS path
    /// resolution does.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] if `other` cannot be converted
    /// to `self`'s syntax or the resulting path is invalid.
    pub fn resolve(&self, other: Path<'_>) -> Result<PathBuf> {
        let other = other.to_kind(self.kind())?;
        let resolved = self.without_stream().0.join(other.as_str());
        validate_typed(resolved.to_path())?;
        Ok(PathBuf(resolved))
    }

    /// Returns this path with its final component replaced, keeping any
    /// alternate data stream suffix.
    pub fn with_file_name(&self, file_name: impl AsRef<str>) -> Result<PathBuf> {
        match self.split_stream() {
            (_, Some(spec)) => {
                self.with_file_name_raw(stream::join_suffix(file_name.as_ref(), Some(spec)))
            }
            _ => self.with_file_name_raw(file_name),
        }
    }

    /// Returns this path with its final component replaced verbatim, dropping
    /// any alternate data stream suffix along with the name it was attached to.
    pub fn with_file_name_raw(&self, file_name: impl AsRef<str>) -> Result<PathBuf> {
        let next = self.0.with_file_name(file_name);
        validate_typed(next.to_path())?;
        Ok(PathBuf(next))
    }

    /// Returns this path with the extension of its final component replaced,
    /// keeping any alternate data stream suffix.
    pub fn with_extension(&self, extension: impl AsRef<str>) -> Result<PathBuf> {
        let (Some(base), Some(spec)) = self.split_stream() else {
            let next = self.0.with_extension(extension);
            validate_typed(next.to_path())?;
            return Ok(PathBuf(next));
        };
        let base = match self.kind() {
            Kind::Unix => Utf8TypedPath::Unix(Utf8UnixPath::new(base)).with_extension(extension),
            Kind::Windows => {
                Utf8TypedPath::Windows(Utf8WindowsPath::new(base)).with_extension(extension)
            }
        };
        self.with_file_name_raw(stream::join_suffix(base.as_str(), Some(spec)))
    }

    /// Returns this path with `.` components removed and `..` components
    /// resolved lexically.
    ///
    /// This is a purely textual operation: no symlink is resolved and the
    /// target is never consulted.
    #[must_use]
    pub fn normalize(&self) -> PathBuf {
        let has_root = self.has_root();
        let mut components = Vec::new();

        for component in self.components() {
            if component.is_current() {
                continue;
            }
            if component.is_parent() {
                if components.last().is_some_and(Component::is_normal) {
                    components.pop();
                } else if !has_root {
                    components.push(component);
                }
            } else {
                components.push(component);
            }
        }

        let mut normalized = match self.kind() {
            Kind::Unix => Utf8TypedPathBuf::from_unix(""),
            Kind::Windows => Utf8TypedPathBuf::from_windows(""),
        };
        for component in components {
            normalized.push(component.as_str());
        }
        PathBuf(normalized)
    }

    /// Returns the verbatim (`\\?\`) form of an absolute Windows path.
    ///
    /// Win32 doesn't normalize a verbatim path, so this does it lexically
    /// first, as `GetFullPathName` would: separators become `\`, `.` and `..`
    /// components are resolved, a single trailing `.` is dropped from each
    /// segment, and trailing dots and spaces are dropped from the last segment
    /// unless the path ends in a separator. A path that is already verbatim is
    /// returned unchanged.
    ///
    /// # Errors
    ///
    /// Fails for a Unix path, a relative or drive-less rooted Windows path, or
    /// a device namespace (`\\.\`) path.
    pub fn to_verbatim(&self) -> Result<PathBuf> {
        // A drive prefix keeps its root separator, since `\\?\C:` alone isn't
        // the drive's root; a UNC share is its own root.
        let mut verbatim = match self.windows_prefix() {
            Some(prefix) if prefix.is_verbatim() => return Ok(self.to_path_buf()),
            Some(WindowsPrefix::Disk(disk)) if self.has_root() => format!(r"\\?\{disk}:\"),
            Some(WindowsPrefix::UNC(server, share)) => format!(r"\\?\UNC\{server}\{share}"),
            Some(WindowsPrefix::DeviceNS(_)) => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "a device path has no verbatim form",
                ));
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "only an absolute Windows path has a verbatim form",
                ));
            }
        };

        let mut names = Vec::new();
        for component in self.components() {
            if component.is_normal() {
                names.push(component.as_str());
            } else if component.is_parent() {
                names.pop();
            }
        }

        let trailing_separator = self.as_str().ends_with(['\\', '/']);
        let last = names.len().checked_sub(1);
        let names = names.into_iter().enumerate().filter_map(|(index, name)| {
            let name = if Some(index) == last && !trailing_separator {
                name.trim_end_matches(['.', ' '])
            } else if name.ends_with('.') && !name.ends_with("..") {
                &name[..name.len() - 1]
            } else {
                name
            };
            (!name.is_empty()).then_some(name)
        });
        for name in names {
            if !verbatim.ends_with('\\') {
                verbatim.push('\\');
            }
            verbatim.push_str(name);
        }
        Ok(PathBuf(Utf8TypedPathBuf::from_windows(verbatim)))
    }
}

impl PathBuf {
    /// Creates a path with the given syntax.
    ///
    /// # Errors
    ///
    /// See [`Path::new`].
    pub fn new(path: impl AsRef<str>, kind: Kind) -> Result<Self> {
        match kind {
            Kind::Unix => Self::from_unix(path),
            Kind::Windows => Self::from_windows(path),
        }
    }

    /// Creates a path with Unix syntax.
    ///
    /// # Errors
    ///
    /// See [`Path::unix`].
    pub fn from_unix(path: impl AsRef<str>) -> Result<Self> {
        Ok(Path::unix(path.as_ref())?.to_path_buf())
    }

    /// Creates a path with Windows syntax.
    ///
    /// # Errors
    ///
    /// See [`Path::windows`].
    pub fn from_windows(path: impl AsRef<str>) -> Result<Self> {
        Ok(Path::windows(path.as_ref())?.to_path_buf())
    }

    /// Creates an empty path with the given syntax.
    #[must_use]
    pub fn empty(kind: Kind) -> Self {
        Path::empty(kind).to_path_buf()
    }

    /// Creates a path from a native host path.
    ///
    /// # Errors
    ///
    /// Fails if the path is not valid UTF-8 or fails validation for the host
    /// path syntax.
    pub fn from_native(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path
            .as_ref()
            .to_str()
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "path is not valid UTF-8"))?;
        Self::new(path, Kind::native())
    }

    /// Borrows this path.
    #[must_use]
    pub fn to_path(&self) -> Path<'_> {
        Path(self.0.to_path())
    }

    /// Concatenates a strictly relative `other` path onto `self`.
    ///
    /// # Errors
    ///
    /// See [`Path::join`].
    pub fn push(&mut self, other: Path<'_>) -> Result<()> {
        let next = self.to_path().join(other)?;
        *self = next;
        Ok(())
    }

    /// Removes the final component, returning whether one was removed.
    pub fn pop(&mut self) -> bool {
        self.0.pop()
    }

    /// Replaces the final component, keeping any alternate data stream suffix.
    pub fn set_file_name(&mut self, file_name: impl AsRef<str>) -> Result<()> {
        let next = self.to_path().with_file_name(file_name)?;
        *self = next;
        Ok(())
    }

    /// Replaces the extension of the final component, keeping any alternate
    /// data stream suffix, and returns whether the path had a final component
    /// to modify.
    pub fn set_extension(&mut self, extension: impl AsRef<str>) -> Result<bool> {
        if self.to_path().file_name_raw().is_none() {
            return Ok(false);
        }
        let next = self.to_path().with_extension(extension)?;
        *self = next;
        Ok(true)
    }

    /// Replaces the alternate data stream specifier of the final component.
    ///
    /// Has no effect on a Unix path.
    pub fn set_stream(&mut self, spec: Option<StreamSpec<'_>>) -> Result<()> {
        let next = self.to_path().with_stream(spec)?;
        *self = next;
        Ok(())
    }
}

/// Methods shared with [`Path`], forwarded for convenience.
impl PathBuf {
    /// Returns this path's syntax.
    pub fn kind(&self) -> Kind {
        self.to_path().kind()
    }

    /// Returns the path text.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Converts this path into a native host path.
    ///
    /// # Errors
    ///
    /// Fails if this path's syntax is not the host's syntax.
    pub fn to_native(&self) -> Result<std::path::PathBuf> {
        self.to_path().to_native()
    }

    /// Converts this path into the given syntax.
    ///
    /// # Errors
    ///
    /// See [`Path::to_kind`].
    pub fn to_kind(&self, kind: Kind) -> Result<Self> {
        self.to_path().to_kind(kind)
    }

    /// Returns whether the path is strictly relative: not absolute, no root,
    /// and no Windows prefix.
    pub fn is_strictly_relative(&self) -> bool {
        self.to_path().is_strictly_relative()
    }

    /// Returns whether the path is absolute.
    pub fn is_absolute(&self) -> bool {
        self.0.is_absolute()
    }

    /// Returns whether the path is relative.
    pub fn is_relative(&self) -> bool {
        self.0.is_relative()
    }

    /// Returns whether the path has a root component.
    pub fn has_root(&self) -> bool {
        self.0.has_root()
    }

    /// Returns whether the path begins with `base`.
    pub fn starts_with(&self, base: impl AsRef<str>) -> bool {
        self.0.starts_with(base)
    }

    /// Returns whether the path ends with `child`.
    pub fn ends_with(&self, child: impl AsRef<str>) -> bool {
        self.0.ends_with(child)
    }

    /// Returns the path with `base` removed from its front.
    ///
    /// # Errors
    ///
    /// Fails if the path does not begin with `base`.
    pub fn strip_prefix(&self, base: impl AsRef<str>) -> Result<Path<'_>> {
        self.to_path().strip_prefix(base)
    }

    /// Returns the path without its final component.
    #[must_use]
    pub fn parent(&self) -> Option<Path<'_>> {
        self.0.parent().map(Path)
    }

    /// Returns the final component, excluding any alternate data stream
    /// suffix.
    pub fn file_name(&self) -> Option<&str> {
        self.to_path().file_name()
    }

    /// Returns the final component exactly as it is spelled, including any
    /// alternate data stream suffix.
    pub fn file_name_raw(&self) -> Option<&str> {
        self.0.file_name()
    }

    /// Returns the final component without its extension or its alternate data
    /// stream suffix.
    pub fn file_stem(&self) -> Option<&str> {
        self.to_path().file_stem()
    }

    /// Returns the extension of the final component, ignoring any alternate
    /// data stream suffix.
    pub fn extension(&self) -> Option<&str> {
        self.to_path().extension()
    }

    /// Returns the alternate data stream specified by the final component.
    pub fn stream(&self) -> Option<StreamSpec<'_>> {
        self.to_path().stream()
    }

    /// Returns this path with its alternate data stream specifier replaced.
    ///
    /// Has no effect on a Unix path.
    pub fn with_stream(&self, spec: Option<StreamSpec<'_>>) -> Result<Self> {
        self.to_path().with_stream(spec)
    }

    /// Returns this path with any alternate data stream specifier removed.
    #[must_use]
    pub fn without_stream(&self) -> Self {
        self.to_path().without_stream()
    }

    /// Returns an iterator over the path's components.
    pub fn components(&self) -> Components<'_> {
        Components(self.0.components())
    }

    /// Concatenates a strictly relative `other` path onto `self`.
    ///
    /// # Errors
    ///
    /// See [`Path::join`].
    pub fn join(&self, other: Path<'_>) -> Result<Self> {
        self.to_path().join(other)
    }

    /// Concatenates a strictly relative `other` path onto `self`, rejecting
    /// any `..` escape past `self`.
    ///
    /// # Errors
    ///
    /// See [`Path::subpath`].
    pub fn subpath(&self, other: Path<'_>) -> Result<Self> {
        self.to_path().subpath(other)
    }

    /// Resolves `other` relative to `self`.
    ///
    /// # Errors
    ///
    /// See [`Path::resolve`].
    pub fn resolve(&self, other: Path<'_>) -> Result<Self> {
        self.to_path().resolve(other)
    }

    /// Returns this path with its final component replaced, keeping any
    /// alternate data stream suffix.
    pub fn with_file_name(&self, file_name: impl AsRef<str>) -> Result<Self> {
        self.to_path().with_file_name(file_name)
    }

    /// Returns this path with its final component replaced verbatim, dropping
    /// any alternate data stream suffix along with the name it was attached to.
    pub fn with_file_name_raw(&self, file_name: impl AsRef<str>) -> Result<Self> {
        self.to_path().with_file_name_raw(file_name)
    }

    /// Returns this path with the extension of its final component replaced,
    /// keeping any alternate data stream suffix.
    pub fn with_extension(&self, extension: impl AsRef<str>) -> Result<Self> {
        self.to_path().with_extension(extension)
    }

    /// Returns this path with `.` components removed and `..` components
    /// resolved lexically.
    #[must_use]
    pub fn normalize(&self) -> Self {
        self.to_path().normalize()
    }

    /// Returns the verbatim (`\\?\`) form of an absolute Windows path.
    ///
    /// See [`Path::to_verbatim`].
    ///
    /// # Errors
    ///
    /// Fails where [`Path::to_verbatim`] does.
    pub fn to_verbatim(&self) -> Result<Self> {
        self.to_path().to_verbatim()
    }

    /// Returns the Windows prefix, if this is a prefixed Windows path.
    pub fn windows_prefix(&self) -> Option<WindowsPrefix<'_>> {
        self.to_path().windows_prefix()
    }
}

impl AsRef<str> for Path<'_> {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for PathBuf {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Display for PathBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'a> From<Path<'a>> for PathBuf {
    fn from(path: Path<'a>) -> Self {
        path.to_path_buf()
    }
}

impl<'a> From<&'a PathBuf> for Path<'a> {
    fn from(path: &'a PathBuf) -> Self {
        path.to_path()
    }
}

impl TryFrom<std::path::PathBuf> for PathBuf {
    type Error = Error;

    fn try_from(path: std::path::PathBuf) -> Result<Self> {
        Self::from_native(path)
    }
}

impl TryFrom<PathBuf> for std::path::PathBuf {
    type Error = Error;

    fn try_from(path: PathBuf) -> Result<Self> {
        path.to_native()
    }
}

/// Wire representation: the syntax tag plus the literal path text.
///
/// Serializing through this shape keeps a path's syntax and its exact spelling
/// intact across targets, which a plain string cannot do.
#[derive(Serialize, Deserialize)]
#[serde(rename = "PathBuf")]
struct Wire {
    kind: Kind,
    path: String,
}

impl Serialize for PathBuf {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        Wire {
            kind: self.kind(),
            path: self.as_str().to_owned(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PathBuf {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let wire = Wire::deserialize(deserializer)?;
        Self::new(wire.path, wire.kind).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Path, PathBuf};

    #[test]
    fn round_trip_preserves_unix_kind_and_literal_form() {
        let path = PathBuf::from_unix(r"foo\bar/baz").unwrap();
        let bytes = postcard::to_stdvec(&path).unwrap();
        let decoded: PathBuf = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.kind(), Kind::Unix);
        assert_eq!(decoded.as_str(), r"foo\bar/baz");
    }

    #[test]
    fn round_trip_preserves_windows_kind_and_literal_form() {
        let path = PathBuf::from_windows(r"C:\foo/bar").unwrap();
        let bytes = postcard::to_stdvec(&path).unwrap();
        let decoded: PathBuf = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.kind(), Kind::Windows);
        assert_eq!(decoded.as_str(), r"C:\foo/bar");
    }

    #[test]
    fn native_conversion_rejects_the_other_path_kind() {
        let path = if cfg!(windows) {
            PathBuf::from_unix("foo").unwrap()
        } else {
            PathBuf::from_windows("foo").unwrap()
        };
        assert!(path.to_native().is_err());
    }

    #[test]
    fn validation_rejects_invalid_characters() {
        assert!(Path::unix("foo\0bar").is_err());
        assert!(Path::windows("foo\0bar").is_err());
        assert!(Path::windows("foo\x01bar").is_err());
        for bad in [
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            r"dir:ads\file.txt",
            "file.txt:zone:DATA",
            "file.txt:a:b:c",
        ] {
            assert!(Path::windows(bad).is_err(), "{bad}");
        }
        for good in [
            r"C:\work\file.txt",
            r"\\server\share\file.txt",
            r"\\?\C:\work\file.txt",
            r"\\.\COM42",
            r"file.txt:zone:$DATA",
        ] {
            assert!(Path::windows(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn to_kind_rejects_rooted_stream_and_invalid_char_paths() {
        assert!(
            Path::windows(r"C:\foo")
                .unwrap()
                .to_kind(Kind::Unix)
                .is_err()
        );
        assert!(Path::windows(r"\foo").unwrap().to_kind(Kind::Unix).is_err());
        assert!(
            Path::windows("file.txt:zone")
                .unwrap()
                .to_kind(Kind::Unix)
                .is_err()
        );
        assert!(Path::unix("/foo").unwrap().to_kind(Kind::Windows).is_err());
        assert!(Path::unix(r"a\b").unwrap().to_kind(Kind::Windows).is_err());
        assert!(Path::unix("a:b").unwrap().to_kind(Kind::Windows).is_err());
        assert!(Path::unix("a?b").unwrap().to_kind(Kind::Windows).is_err());

        let converted = Path::windows(r"foo\bar")
            .unwrap()
            .to_kind(Kind::Unix)
            .unwrap();
        assert_eq!(converted.kind(), Kind::Unix);
        assert_eq!(converted.as_str(), "foo/bar");
    }

    #[test]
    fn to_kind_is_identity_for_the_same_kind() {
        let path = Path::windows(r"C:\foo").unwrap();
        assert_eq!(path.to_kind(Kind::Windows).unwrap().as_str(), r"C:\foo");
    }

    #[test]
    fn normalize_resolves_dot_and_dotdot() {
        assert_eq!(
            Path::unix("a/./b/../c").unwrap().normalize().as_str(),
            "a/c"
        );
        assert_eq!(
            Path::unix("../a/../b").unwrap().normalize().as_str(),
            "../b"
        );
        assert_eq!(Path::unix("/../a").unwrap().normalize().as_str(), "/a");
    }

    fn verbatim(path: &str) -> String {
        Path::windows(path)
            .unwrap()
            .to_verbatim()
            .unwrap()
            .as_str()
            .to_owned()
    }

    #[test]
    fn to_verbatim_prefixes_drive_and_unc_paths() {
        assert_eq!(verbatim("C:/work/../file.txt"), r"\\?\C:\file.txt");
        assert_eq!(verbatim(r"C:\"), r"\\?\C:\");
        assert_eq!(verbatim(r"\\server\share\dir"), r"\\?\UNC\server\share\dir");
        assert_eq!(verbatim("//server/share/dir/"), r"\\?\UNC\server\share\dir");
        assert_eq!(verbatim(r"\\server\share"), r"\\?\UNC\server\share");
    }

    #[test]
    fn to_verbatim_normalizes_separators_and_dots() {
        assert_eq!(verbatim(r"C:/a\b/./c"), r"\\?\C:\a\b\c");
        assert_eq!(verbatim(r"C:\a\..\..\..\b"), r"\\?\C:\b");
        assert_eq!(
            verbatim(r"\\server\share\..\dir"),
            r"\\?\UNC\server\share\dir"
        );
        assert_eq!(verbatim(r"C:\a\.."), r"\\?\C:\");
    }

    #[test]
    fn to_verbatim_trims_segments_like_win32() {
        assert_eq!(verbatim(r"C:\dir.\file. . "), r"\\?\C:\dir\file");
        assert_eq!(verbatim(r"C:\dir..\file"), r"\\?\C:\dir..\file");
        assert_eq!(verbatim(r"C:\...\file"), r"\\?\C:\...\file");
        assert_eq!(verbatim(r"C:\dir\name. \"), r"\\?\C:\dir\name. ");
        assert_eq!(verbatim(r"C:\dir\name.\"), r"\\?\C:\dir\name");
    }

    #[test]
    fn to_verbatim_keeps_verbatim_paths() {
        for path in [
            r"\\?\C:\a\..\b.",
            r"\\?\UNC\server\share\x",
            r"\\?\cat_pics",
        ] {
            assert_eq!(verbatim(path), path);
        }
    }

    #[test]
    fn to_verbatim_rejects_relative_device_and_unix_paths() {
        for path in [r"dir\file", "C:file", r"\file", r"\\.\COM1"] {
            assert!(
                Path::windows(path).unwrap().to_verbatim().is_err(),
                "{path}"
            );
        }
        assert!(Path::unix("/tmp").unwrap().to_verbatim().is_err());
    }

    #[test]
    fn join_rejects_absolute_rooted_and_prefixed_paths() {
        let unix = Path::unix("/work").unwrap();
        assert_eq!(
            unix.join(Path::unix("a/b").unwrap()).unwrap().as_str(),
            "/work/a/b"
        );
        assert_eq!(
            unix.join(Path::unix("../a").unwrap()).unwrap().as_str(),
            "/work/../a"
        );
        assert!(unix.join(Path::unix("/etc").unwrap()).is_err());

        let win = Path::windows(r"C:\work").unwrap();
        assert_eq!(
            win.join(Path::windows(r"foo\bar").unwrap())
                .unwrap()
                .as_str(),
            r"C:\work\foo\bar"
        );
        for bad in ["C:foo", "D:foo", r"\foo", r"C:\foo", r"\\server\share"] {
            assert!(win.join(Path::windows(bad).unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn subpath_rejects_parent_escapes() {
        let base = Path::unix("/root").unwrap();
        assert_eq!(
            base.subpath(Path::unix("a/b/../c").unwrap())
                .unwrap()
                .as_str(),
            "/root/a/b/../c"
        );
        assert!(base.subpath(Path::unix("..").unwrap()).is_err());
        assert!(base.subpath(Path::unix("a/../../b").unwrap()).is_err());
        assert!(base.subpath(Path::unix("/abs").unwrap()).is_err());

        let win = Path::windows(r"C:\root").unwrap();
        assert_eq!(
            win.subpath(Path::unix("a/b").unwrap()).unwrap().as_str(),
            r"C:\root\a\b"
        );
        assert!(win.subpath(Path::windows(r"..\escape").unwrap()).is_err());
        assert!(win.subpath(Path::windows("C:foo").unwrap()).is_err());
    }

    /// Drive-relative resolution in `dolang-ext-shell` relies on `resolve`
    /// replacing the base with a drive-relative path, even on the same drive,
    /// and on other relative forms joining as `std` does.
    #[test]
    fn resolve_replaces_base_with_drive_relative_path() {
        let base = Path::windows(r"C:\work").unwrap();
        for (path, joined) in [
            ("C:foo", "C:foo"),
            ("D:foo", "D:foo"),
            (r"\foo", r"C:\foo"),
            (r"foo\bar", r"C:\work\foo\bar"),
        ] {
            let result = base.resolve(Path::windows(path).unwrap()).unwrap();
            assert_eq!(result.as_str(), joined, "{path}");
        }
        assert!(
            !base
                .resolve(Path::windows("C:foo").unwrap())
                .unwrap()
                .is_absolute()
        );
    }
}
