use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type,
    object::{TypeBuilder, fmt},
    unpack,
    value::fmt::Format,
};

use crate::{
    dialect::{Dialect, validate_key, validate_value},
    global::{Tag, parse_dialect, required_str},
};

pub(crate) struct Entry {
    pub(crate) key: String,
    pub(crate) value: String,
    pub(crate) dialect: Dialect,
    pub(crate) is_bool: bool,
}

impl<'v> Object<'v> for Entry {
    const MODULE: &'static str = "ini";
    const NAME: &'static str = "Entry";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<Tag>();
        unpack!(strand, args => key, value, ?(global.syms.dialect): dialect);
        let key = required_str(strand, &key, "entry key")?;
        let value = required_str(strand, &value, "entry value")?;
        let dialect = match dialect {
            Some(d) if !d.is_nil() => parse_dialect(strand, &d)?,
            _ => Dialect::Windows,
        };
        let rules = dialect.rules();
        validate_key(&key, rules).map_err(|msg| Error::value(strand, msg))?;
        validate_value(&value, rules).map_err(|msg| Error::value(strand, msg))?;
        this.create(
            strand,
            Self {
                key,
                value,
                dialect,
                is_bool: false,
            },
            out,
        );
        Ok(())
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let borrow = this.borrow(strand)?;
        fmt!(
            strand,
            w,
            "<ini.Entry {:?} = {:?}>",
            borrow.key,
            borrow.value
        )
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let borrow = this.borrow(strand)?;
        fmt!(strand, w, "{}={}", borrow.key, borrow.value)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("key", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, borrow.key.as_str());
                Ok(())
            })
            .set("key", |this, strand, value| {
                let key = required_str(strand, &value, "entry key")?;
                let dialect = this.borrow(strand)?.dialect;
                validate_key(&key, dialect.rules()).map_err(|msg| Error::value(strand, msg))?;
                this.borrow_mut(strand)?.key = key;
                Ok(())
            })
            .get("value", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, borrow.value.as_str());
                Ok(())
            })
            .set("value", |this, strand, value| {
                let value = required_str(strand, &value, "entry value")?;
                let dialect = this.borrow(strand)?.dialect;
                validate_value(&value, dialect.rules()).map_err(|msg| Error::value(strand, msg))?;
                let mut borrow = this.borrow_mut(strand)?;
                borrow.value = value;
                borrow.is_bool = false;
                Ok(())
            })
    }
}
