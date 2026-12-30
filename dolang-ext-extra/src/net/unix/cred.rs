use dolang::runtime::{
    AllocExt as _, Instance, Object, Result, Slot, Strand, object::TypeBuilder, value::Nil,
};

use crate::net::global::Tag;

/// `net.unix.Cred`: who is at the other end of a connection, as far as the
/// system says.
pub(crate) struct Cred;

#[derive(Default)]
pub(crate) struct CredAnnex {
    pub(super) uid: Option<u32>,
    pub(super) gid: Option<u32>,
    pub(super) pid: Option<u32>,
}

pub(super) fn create<'v>(strand: &mut Strand<'v, '_>, cred: CredAnnex, out: Slot<'v, '_>) {
    let ty = strand.force_state::<Tag>().unix.cred;
    ty.create_with_annex(strand, Cred, cred, out);
}

fn get<'v, 's>(
    this: Instance<'v, '_, Cred>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
    field: fn(&CredAnnex) -> Option<u32>,
) -> Result<'v, 's, ()> {
    match field(&this.annex()) {
        Some(id) => strand.store(out, i64::from(id)),
        None => strand.store(out, Nil),
    }
    Ok(())
}

impl<'v> Object<'v> for Cred {
    const NAME: &'v str = "Cred";
    const MODULE: &'v str = "net.unix";
    const FINAL: bool = true;
    type Annex = CredAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("uid", |this, strand, out| {
                get(this, strand, out, |cred| cred.uid)
            })
            .get("gid", |this, strand, out| {
                get(this, strand, out, |cred| cred.gid)
            })
            .get("pid", |this, strand, out| {
                get(this, strand, out, |cred| cred.pid)
            })
    }
}
