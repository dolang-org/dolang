use std::{
    fmt::{self, Display, Formatter},
    hash::{Hash, Hasher},
    path::PathBuf,
};

use dolang::runtime::{
    AllocExt as _, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{TypeBuilder, fmt as object_fmt},
    unpack,
    value::{Nil, View, fmt::Format},
    with_instance,
};

use crate::net::global::{Global, Tag};

/// What a `net.unix.Addr` holds.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Name {
    Path(PathBuf),
    /// A name in Linux's abstract namespace, without its leading NUL.
    Abstract(Box<[u8]>),
    Unnamed,
}

impl Display for Name {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Name::Path(path) => write!(f, "{}", path.display()),
            Name::Abstract(name) => write!(f, "@{}", name.escape_ascii()),
            Name::Unnamed => f.write_str("(unnamed)"),
        }
    }
}

impl Name {
    /// Checks that a socket can be opened by this name here, and makes a path
    /// absolute.
    pub(super) fn resolve<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        match self {
            Name::Path(path) if path.is_absolute() => Ok(Name::Path(path)),
            Name::Path(path) => {
                let Some(cwd) = dolang_ext_shell::host_cwd(strand) else {
                    return Err(Error::value(
                        strand,
                        "relative socket path outside the host VFS context",
                    ));
                };
                let path = cwd.join(path);
                // Windows has paths relative to another drive's directory.
                if !path.is_absolute() {
                    return Err(Error::value(strand, "socket path isn't absolute"));
                }
                Ok(Name::Path(path))
            }
            Name::Abstract(_) if !cfg!(any(target_os = "linux", target_os = "android")) => Err(
                Error::unsupported(strand, "abstract socket names outside Linux"),
            ),
            Name::Abstract(_) => Ok(self),
            Name::Unnamed => Err(Error::value(strand, "socket address has no name")),
        }
    }
}

pub(crate) struct Addr;

pub(crate) struct AddrAnnex<'v> {
    name: Name,
    global: State<'v, Global<'v>>,
}

pub(super) fn create<'v>(strand: &mut Strand<'v, '_>, name: Name, out: Slot<'v, '_>) {
    let global = strand.force_state::<Tag>();
    let ty = global.unix.addr;
    ty.create_with_annex(strand, Addr, AddrAnnex { name, global }, out);
}

fn value_to_path<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, Name> {
    let Some(path) = dolang_ext_shell::as_path(strand, value) else {
        return Err(Error::type_error(strand, "expected Str or Path"));
    };
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err(Error::value(strand, "socket path is empty"));
    }
    // The system would take the path to end there.
    if bytes.contains(&0) {
        return Err(Error::value(strand, "socket path contains a NUL"));
    }
    Ok(Name::Path(path))
}

fn value_to_abstract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Name> {
    let name: Box<[u8]> = match value.view(strand) {
        View::Str(name) => name.pin().as_bytes().into(),
        View::Bin(name) => name.pin()[..].into(),
        _ => return Err(Error::type_error(strand, "name: expected Str or Bin")),
    };
    // Binding an empty name makes the system pick one.
    if name.is_empty() {
        return Err(Error::value(strand, "socket name is empty"));
    }
    Ok(Name::Abstract(name))
}

/// Converts a path or an existing `net.unix.Addr`.
pub(super) fn coerce<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    value: &Value<'v>,
) -> Result<'v, 's, Name> {
    match global.unix.addr.cast(value) {
        Some(addr) => Ok(with_instance!(strand, addr, |addr| addr
            .annex()
            .name
            .clone())),
        None => value_to_path(strand, value),
    }
}

impl<'v> Object<'v> for Addr {
    const NAME: &'v str = "Addr";
    const MODULE: &'v str = "net.unix";
    const FINAL: bool = true;
    type Annex = AddrAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let name = strand.state::<Tag>().unix.syms.name;
        unpack!(strand, args => ?path, ?:name);
        let name = match (path, name) {
            (Some(path), None) => value_to_path(strand, &path)?,
            (None, Some(name)) => value_to_abstract(strand, &name)?,
            _ => return Err(Error::type_error(strand, "expected a path or `name:`")),
        };
        create(strand, name, out);
        Ok(())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        object_fmt!(strand, w, "<net.unix.Addr {}>", this.annex().name)
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        object_fmt!(strand, w, "{}", this.annex().name)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("path", |this, strand, out| match &this.annex().name {
                Name::Path(path) => dolang_ext_shell::path(strand, path.clone(), out),
                _ => {
                    strand.store(out, Nil);
                    Ok(())
                }
            })
            .get("name", |this, strand, out| {
                match &this.annex().name {
                    Name::Abstract(name) => strand.store(out, &**name),
                    _ => strand.store(out, Nil),
                }
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.unix.addr.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().name == other.annex().name
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().name.hash(hasher);
        Ok(())
    }
}
