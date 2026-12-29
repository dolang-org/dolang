use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
};

use crate::ini::{
    dialect::{Dialect, validate_key, validate_value},
    global::{Tag, parse_dialect, required_str},
    parse::IniValue,
};

pub(crate) struct Entry {
    pub(crate) key: String,
    pub(crate) value: IniValue,
    pub(crate) dialect: Dialect,
}

pub(crate) fn parse_entry_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    dialect: Dialect,
) -> Result<'v, 's, IniValue> {
    let rules = dialect.rules();
    match value.view(strand.vm()) {
        View::Str(s) => {
            let s = s.pin().to_string();
            validate_value(&s, rules).map_err(|msg| Error::value(strand, msg))?;
            Ok(IniValue::Str(s))
        }
        View::Bool(b) => {
            if !rules.bool_values {
                return Err(Error::value(
                    strand,
                    "this INI dialect does not support boolean values",
                ));
            }
            Ok(IniValue::Bool(b))
        }
        _ => Err(Error::type_error(
            strand,
            if rules.bool_values {
                "entry value must be a Str or Bool"
            } else {
                "entry value must be a Str"
            },
        )),
    }
}

pub(crate) fn store_entry_value<'v>(
    strand: &mut Strand<'v, '_>,
    out: Slot<'v, '_>,
    value: &IniValue,
) {
    match value {
        IniValue::Str(s) => strand.store(out, s.as_str()),
        IniValue::Bool(b) => strand.store(out, *b),
    }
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
        let dialect = match dialect {
            Some(d) if !d.is_nil() => parse_dialect(strand, &d)?,
            _ => Dialect::Windows,
        };
        validate_key(&key, dialect.rules()).map_err(|msg| Error::value(strand, msg))?;
        let value = parse_entry_value(strand, &value, dialect)?;
        this.create(
            strand,
            Self {
                key,
                value,
                dialect,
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
        match &borrow.value {
            IniValue::Str(s) => fmt!(strand, w, "<ini.Entry {:?} = {:?}>", borrow.key, s),
            IniValue::Bool(b) => fmt!(strand, w, "<ini.Entry {:?} = {:?}>", borrow.key, b),
        }
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let borrow = this.borrow(strand)?;
        match &borrow.value {
            IniValue::Str(s) => fmt!(strand, w, "{}={}", borrow.key, s),
            IniValue::Bool(b) => fmt!(strand, w, "{}={}", borrow.key, b),
        }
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
                store_entry_value(strand, out, &borrow.value);
                Ok(())
            })
            .set("value", |this, strand, value| {
                let dialect = this.borrow(strand)?.dialect;
                let value = parse_entry_value(strand, &value, dialect)?;
                this.borrow_mut(strand)?.value = value;
                Ok(())
            })
    }
}
