use super::{FS_BASE, FS_UNIX, FS_WINDOWS};

use dolang::runtime::object::fmt;
use dolang::runtime::value::fmt::Format;

use dolang::runtime::{
    AllocExt, Error, Instance, Object, Result, Slot, State, Strand, Value, object::TypeBuilder,
    value::TypeObject, with_instance,
};
use dolang_vfs::path as vfs_path;
use dolang_vfs::{
    directory::{DirEntry as VfsDirEntry, ReadDir},
    metadata::FileType,
    target::OperatingSystemFamily,
};

use crate::error::ErrorExt as ShellErrorExt;
use crate::{error::ResultExt as _, global::FsGlobal};

use crate::fs::metadata::file_type_to_sym;

pub(crate) struct DirEntry<const FAMILY: u8 = FS_BASE>;

pub(crate) struct DirEntryAnnex<'v> {
    pub(crate) global: State<'v, FsGlobal<'v>>,
    pub(crate) name: String,
    pub(crate) file_type: FileType,
    pub(crate) ino: Option<u64>,
    pub(crate) reparse_tag: Option<u32>,
}

/// The iterator a scoped `entries` call passes to its block.
pub(crate) struct DirEntryIter {
    /// `None` once the block has exited.
    pub(crate) read_dir: Option<ReadDir>,
}

pub(crate) struct DirEntryIterAnnex<'v> {
    pub(crate) global: State<'v, FsGlobal<'v>>,
}

pub(crate) fn create_dir_entry<'v, 's>(
    strand: &mut Strand<'v, 's>,
    entry: &VfsDirEntry,
    global: State<'v, FsGlobal<'v>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let name = entry.file_name().to_owned();
    let annex = DirEntryAnnex {
        global,
        name,
        file_type: entry.file_type(),
        ino: entry.ino(),
        reparse_tag: entry.reparse_tag(),
    };
    match entry.family() {
        OperatingSystemFamily::Unix => {
            global
                .types
                .unix_dir_entry
                .create_with_annex(strand, DirEntry::<FS_UNIX>, annex, out);
        }
        OperatingSystemFamily::Windows => {
            global.types.windows_dir_entry.create_with_annex(
                strand,
                DirEntry::<FS_WINDOWS>,
                annex,
                out,
            );
        }
        OperatingSystemFamily::Web => {
            global
                .types
                .dir_entry
                .create_with_annex(strand, DirEntry, annex, out);
        }
        _ => {
            global
                .types
                .dir_entry
                .create_with_annex(strand, DirEntry, annex, out);
        }
    }
    Ok(())
}

impl<'v, const FAMILY: u8> Object<'v> for DirEntry<FAMILY> {
    const NAME: &'v str = "DirEntry";
    const MODULE: &'v str = match FAMILY {
        FS_UNIX => "fs.unix",
        FS_WINDOWS => "fs.windows",
        _ => "fs",
    };
    type Annex = DirEntryAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<fs.DirEntry {:?}>", this.annex().name)
    }

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let ino = builder.sym("ino");
        let builder = builder
            .get("name", |this, strand, out| {
                strand.store(out, this.annex().name.as_str());
                Ok(())
            })
            .get("type", |this, strand, out| {
                strand.store(
                    out,
                    file_type_to_sym(this.annex().file_type, this.annex().global),
                );
                Ok(())
            });
        match FAMILY {
            FS_UNIX => builder.get("ino", move |this, strand, out| {
                crate::util::option_field(strand, this.annex().ino, ino, out)
            }),
            FS_WINDOWS => builder.get("reparse_tag", |this, strand, out| {
                let annex = this.annex();
                let tag = annex
                    .reparse_tag
                    .map(|tag| crate::fs::metadata::reparse_tag_to_sym(tag, annex.global));
                crate::util::nullable_field(strand, tag, out)
            }),
            _ => builder,
        }
    }
}

impl<'v> Object<'v> for DirEntryIter {
    const NAME: &'v str = "DirEntryIter";
    const MODULE: &'v str = "fs";
    type Annex = DirEntryIterAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iter)
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let mut borrow = this.borrow_mut(strand)?;
        let annex = this.annex();
        let global = annex.global;

        let Some(read_dir) = borrow.read_dir.as_mut() else {
            return Err(Error::state_error(strand, "directory iterator closed"));
        };
        match read_dir.next_entry().await {
            Ok(Some(entry)) => {
                create_dir_entry(strand, &entry, global, out)?;
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(e) => Err(e.into_sys(strand)),
        }
    }
}

pub(crate) fn path_with_entry<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, FsGlobal<'v>>,
    path: vfs_path::Path<'_>,
    entry: &Value<'v>,
) -> Result<'v, 's, vfs_path::PathBuf> {
    if let Some(entry) = global.types.unix_dir_entry.cast(entry) {
        let name = with_instance!(strand, entry, |entry| entry.annex().name.clone());
        let child = vfs_path::Path::unix(name.as_str()).into_sys(strand)?;
        return path.join(child).into_sys(strand);
    }
    if let Some(entry) = global.types.windows_dir_entry.cast(entry) {
        let name = with_instance!(strand, entry, |entry| entry.annex().name.clone());
        let child = vfs_path::Path::windows(name.as_str()).into_sys(strand)?;
        return path.join(child).into_sys(strand);
    }
    if let Some(entry) = global.types.dir_entry.cast(entry) {
        let name = with_instance!(strand, entry, |entry| entry.annex().name.clone());
        let child = vfs_path::Path::new(name.as_str(), path.kind()).into_sys(strand)?;
        return path.join(child).into_sys(strand);
    }
    Err(Error::unsupported(
        strand,
        "joining a path with a non-directory-entry value",
    ))
}
