use dolang::runtime::{Object, object::TypeBuilder, value::TypeObject};

/// `net.Stream`, which every kind of connection inherits. It has no
/// representation or members of its own; its stub gives the common interface.
pub(crate) struct BaseStream;

impl<'v> Object<'v> for BaseStream {
    const NAME: &'v str = "Stream";
    const MODULE: &'v str = "net";
    const ABSTRACT: bool = true;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Io)
    }
}
