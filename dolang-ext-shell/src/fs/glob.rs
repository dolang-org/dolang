use dolang::runtime::{
    AllocExt, Error, Instance, Object, Result, Slot, State, Strand, object::TypeBuilder,
    value::TypeObject,
};
use dolang_vfs::{glob::Stream, path as vfs_path};

use crate::error::{ErrorExt as _, ResultExt as _};
use crate::fs::path::{PathAnnex, create_path_annex};
use crate::global::FsGlobal;

/// The iterator a scoped `glob` call passes to its block.
pub(crate) struct GlobIter {
    /// `None` once the block has exited.
    pub(crate) stream: Option<Stream>,
}

pub(crate) struct GlobIterAnnex<'v> {
    pub(crate) global: State<'v, FsGlobal<'v>>,
    /// What each match is joined to.
    pub(crate) root: vfs_path::PathBuf,
}

impl<'v> Object<'v> for GlobIter {
    const NAME: &'v str = "GlobIter";
    const MODULE: &'v str = "fs";
    type Annex = GlobIterAnnex<'v>;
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

        let Some(stream) = borrow.stream.as_mut() else {
            return Err(Error::state_error(strand, "glob iterator closed"));
        };
        match stream.next().await {
            Ok(Some(path)) => {
                let path = annex
                    .root
                    .to_path()
                    .resolve(path.to_path())
                    .into_sys(strand)?;
                let path = PathAnnex::try_new(strand, path, annex.global)?;
                create_path_annex(strand, path, out);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(e) => Err(e.into_sys(strand)),
        }
    }
}
