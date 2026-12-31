use dolang::runtime::{
    AllocExt, Error, Object, Output, Result, Slot, State, Strand, Value, object::TypeBuilder,
    with_instance,
};
use dolang_vfs::file::StreamEntry as VfsStreamEntry;
use dolang_vfs::metadata::Resolve;
use dolang_vfs::path as vfs_path;

use crate::{error::ResultExt as _, global::FsGlobal};

pub(crate) struct StreamEntry;

pub(crate) struct StreamEntryAnnex {
    pub(crate) inner: VfsStreamEntry,
}

pub(crate) fn create_stream_entry<'v>(
    strand: &mut Strand<'v, '_>,
    global: State<'v, FsGlobal<'v>>,
    entry: VfsStreamEntry,
    out: impl Output<'v>,
) {
    global.types.stream_entry.create_with_annex(
        strand,
        StreamEntry,
        StreamEntryAnnex { inner: entry },
        out,
    );
}

pub(crate) fn create_stream_entries<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    entries: Vec<VfsStreamEntry>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let len = entries.len();
    let mut entries = entries.into_iter();
    strand.tuple_with(
        len,
        |strand, _, slot| {
            let entry = entries
                .next()
                .expect("stream entries fewer than their length");
            create_stream_entry(strand, global, entry, slot);
            Ok(())
        },
        out,
    )
}

pub(crate) fn stream_path(
    base_path: vfs_path::Path<'_>,
    entry: &VfsStreamEntry,
) -> dolang_vfs::error::Result<vfs_path::PathBuf> {
    let spec = vfs_path::StreamSpecBuf::from(entry);
    base_path.with_stream(Some(spec.to_spec()))
}

pub(crate) fn path_with_stream<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    stream: &Value<'v>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    let stream = global
        .types
        .stream_entry
        .cast(stream)
        .ok_or_else(|| Error::unsupported(strand, "joining a path with a non-stream value"))?;
    with_instance!(strand, stream, |stream| {
        stream_path(path, &stream.annex().inner)
    })
    .into_sys(strand)
}

pub(crate) async fn path_list<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    resolve: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let resolve = super::resolve_sym(strand, global, resolve, Resolve::Target)?;
    let path = super::absolute_path(strand, global, path)?;
    let local = global.local.get(strand);
    let entries = local
        .vfs()
        .streams(path.to_path(), resolve)
        .await
        .into_sys(strand)?;
    create_stream_entries(strand, global, entries, out)
}

impl<'v> Object<'v> for StreamEntry {
    const NAME: &'v str = "StreamEntry";
    const MODULE: &'v str = "fs.windows";
    type Annex = StreamEntryAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("name", |this, strand, out| {
                strand.store(out, this.annex().inner.name());
                Ok(())
            })
            .get("type", |this, strand, out| {
                strand.store(out, this.annex().inner.stream_type());
                Ok(())
            })
            .get("size", |this, strand, out| {
                strand.store(out, i128::from(this.annex().inner.size()));
                Ok(())
            })
            .get("alloc_size", |this, strand, out| {
                strand.store(out, i128::from(this.annex().inner.alloc_size()));
                Ok(())
            })
    }
}
