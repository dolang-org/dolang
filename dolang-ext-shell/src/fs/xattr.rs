use dolang::runtime::{
    AllocExt, Error, Object, Output, Result, Slot, State, Strand, Value, object::TypeBuilder,
    with_instance,
};
use dolang_vfs::file::{XattrEntry as VfsXattrEntry, XattrNamespace};
use dolang_vfs::metadata::Resolve;

use crate::{error::ResultExt as _, global::FsGlobal, util};
use dolang_vfs::path as vfs_path;

pub(crate) struct XattrEntry;

pub(crate) struct XattrEntryAnnex {
    pub(crate) inner: VfsXattrEntry,
}

pub(crate) fn create_xattr_entry<'v>(
    strand: &mut Strand<'v, '_>,
    global: State<'v, FsGlobal<'v>>,
    entry: VfsXattrEntry,
    out: impl Output<'v>,
) {
    global.types.xattr_entry.create_with_annex(
        strand,
        XattrEntry,
        XattrEntryAnnex { inner: entry },
        out,
    );
}

pub(crate) fn create_xattr_entries<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    entries: Vec<VfsXattrEntry>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let len = entries.len();
    let mut entries = entries.into_iter();
    strand.tuple_with(
        len,
        |strand, _, slot| {
            let entry = entries
                .next()
                .expect("xattr entries fewer than their length");
            create_xattr_entry(strand, global, entry, slot);
            Ok(())
        },
        out,
    )
}

pub(crate) fn parse_name<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    value: &Value<'v>,
    namespace: Option<Slot<'v, '_>>,
) -> Result<'v, 's, (String, Option<String>)> {
    if let Some(entry) = global.types.xattr_entry.cast(value) {
        if namespace.is_some() {
            return Err(Error::unexpected_key(strand, global.syms.namespace));
        }
        let (name, namespace) = with_instance!(strand, entry, |entry| {
            let entry = &entry.annex().inner;
            (
                entry.name().to_owned(),
                entry.namespace().map(str::to_owned),
            )
        });
        return Ok((name, namespace));
    }

    let name = util::string(strand, value, "name")?;
    let namespace = namespace
        .map(|namespace| parse_named_namespace(strand, global, &namespace))
        .transpose()?;
    Ok((name, namespace))
}

pub(crate) fn parse_named_namespace<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    namespace: &Value<'v>,
) -> Result<'v, 's, String> {
    if let Some(sym) = namespace.as_sym(strand) {
        if sym == global.syms.namespace_user {
            Ok("user".to_owned())
        } else if sym == global.syms.namespace_system {
            Ok("system".to_owned())
        } else {
            Err(Error::value(
                strand,
                "namespace: expected Str, :USER:, or :SYSTEM:",
            ))
        }
    } else {
        util::string(strand, namespace, "namespace")
    }
}

pub(crate) async fn path_list<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    namespace: Option<Slot<'v, '_>>,
    resolve: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let resolve = super::resolve_sym(strand, global, resolve, Resolve::Target)?;
    let namespace_buf;
    let namespace = match namespace {
        None => XattrNamespace::Default,
        Some(namespace) => {
            if let Some(sym) = namespace.as_sym(strand) {
                if sym == global.syms.any {
                    XattrNamespace::Any
                } else if sym == global.syms.namespace_user {
                    XattrNamespace::Named("user")
                } else if sym == global.syms.namespace_system {
                    XattrNamespace::Named("system")
                } else {
                    return Err(Error::value(
                        strand,
                        "namespace: expected Str, :ANY:, :USER:, or :SYSTEM:",
                    ));
                }
            } else if let Some(namespace) = namespace.as_str(strand) {
                namespace_buf = namespace.to_string();
                XattrNamespace::Named(&namespace_buf)
            } else {
                return Err(Error::type_error(strand, "namespace: expected Str or Sym"));
            }
        }
    };
    let path = super::absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let entries = local
        .vfs()
        .xattrs(path.to_path(), namespace, resolve)
        .await
        .into_sys(strand)?;
    create_xattr_entries(strand, global, entries, out)
}

pub(crate) async fn path_get<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    name: &Value<'v>,
    namespace: Option<Slot<'v, '_>>,
    resolve: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let (name, namespace) = parse_name(strand, global, name, namespace)?;
    let resolve = super::resolve_sym(strand, global, resolve, Resolve::Target)?;
    let path = super::absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let value = local
        .vfs()
        .xattr(path.to_path(), &name, namespace.as_deref(), resolve)
        .await
        .into_sys(strand)?;
    strand.store(out, value.as_slice());
    Ok(())
}

pub(crate) async fn path_set<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    name: &Value<'v>,
    namespace: Option<Slot<'v, '_>>,
    value: &Value<'v>,
    resolve: Option<Slot<'v, '_>>,
) -> Result<'v, 's, ()> {
    let (name, namespace) = parse_name(strand, global, name, namespace)?;
    let value = util::bytes(strand, value, "value")?;
    let resolve = super::resolve_sym(strand, global, resolve, Resolve::Target)?;
    let path = super::absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    local
        .vfs()
        .set_xattr(path.to_path(), &name, namespace.as_deref(), &value, resolve)
        .await
        .into_sys(strand)
}

pub(crate) async fn path_remove<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    name: &Value<'v>,
    namespace: Option<Slot<'v, '_>>,
    resolve: Option<Slot<'v, '_>>,
) -> Result<'v, 's, ()> {
    let (name, namespace) = parse_name(strand, global, name, namespace)?;
    let resolve = super::resolve_sym(strand, global, resolve, Resolve::Target)?;
    let path = super::absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    local
        .vfs()
        .remove_xattr(path.to_path(), &name, namespace.as_deref(), resolve)
        .await
        .into_sys(strand)
}

impl<'v> Object<'v> for XattrEntry {
    const NAME: &'v str = "XattrEntry";
    const MODULE: &'v str = "fs";
    type Annex = XattrEntryAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let size = builder.sym("size");
        let flags = builder.sym("flags");

        builder
            .get("name", |this, strand, out| {
                strand.store(out, this.annex().inner.name());
                Ok(())
            })
            .get("namespace", move |this, strand, out| {
                util::nullable_field(strand, this.annex().inner.namespace(), out)
            })
            .get("size", move |this, strand, out| {
                util::option_field(strand, this.annex().inner.size(), size, out)
            })
            .get("flags", move |this, strand, out| {
                util::option_field(strand, this.annex().inner.flags(), flags, out)
            })
    }
}
