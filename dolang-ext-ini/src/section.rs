use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type, Value,
    object::{ArrayLike, ArrayView, Mut, Ref, Spread, TypeBuilder, fmt},
    unpack,
    value::fmt::Format,
    with_instance, with_slots,
};

use crate::{
    dialect::{Dialect, validate_key, validate_section_name, validate_subsection_name, validate_value},
    entry::Entry,
    global::{Tag, parse_dialect, required_str},
};

pub(crate) const ITEMS: usize = 0;

pub(crate) struct Section {
    pub(crate) name: String,
    pub(crate) subsection: Option<String>,
    pub(crate) dialect: Dialect,
}

struct SectionItems;

pub(crate) fn optional_str<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    what: &str,
) -> Result<'v, 's, Option<String>> {
    if value.is_nil() {
        Ok(None)
    } else {
        required_str(strand, value, what).map(Some)
    }
}

pub(crate) fn check_item<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, ()> {
    let global = strand.state::<Tag>();
    if global.entry_type.cast(value).is_some() || global.comment_type.cast(value).is_some() {
        Ok(())
    } else {
        Err(Error::type_error(
            strand,
            "expected ini.Entry or ini.Comment",
        ))
    }
}

pub(crate) fn create_section<'v, 's>(
    strand: &mut Strand<'v, 's>,
    ty: Type<'v, Section>,
    name: String,
    subsection: Option<String>,
    dialect: Dialect,
    items: &Value<'v>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let rules = dialect.rules();
    validate_section_name(&name, rules).map_err(|msg| Error::value(strand, msg))?;
    if let Some(ref sub) = subsection {
        validate_subsection_name(sub, rules).map_err(|msg| Error::value(strand, msg))?;
    }
    ty.create(
        strand,
        Section {
            name,
            subsection,
            dialect,
        },
        &mut out,
    );
    with_instance!(strand, ty.cast(&out).unwrap(), |this| {
        strand.store(Mut::slot_mut::<ITEMS>(&mut this.borrow_mut_unwrap()), items);
    });
    Ok(())
}

impl<'v> ArrayLike<'v> for SectionItems {
    type Object = Section;
    const MODULE: &'v str = "ini";
    const NAME: &'v str = "SectionItems";

    fn len(&self, this: Instance<'v, '_, Section>, strand: &mut Strand<'v, '_>) -> usize {
        Ref::slot::<ITEMS>(&this.borrow_unwrap())
            .as_array(strand)
            .unwrap()
            .len(strand)
            .expect("conflicting INI items array borrow")
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let found = Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .get(strand, index, out)?;
        debug_assert!(found);
        Ok(())
    }

    fn set<'a, 's>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        check_item(strand, &value)?;
        let found = Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .set(strand, index, value)?;
        debug_assert!(found);
        Ok(())
    }

    fn push<'s>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &mut Strand<'v, 's>,
        values: &mut [Slot<'v, '_>],
    ) -> Result<'v, 's, ()> {
        for v in values.iter() {
            check_item(strand, v)?;
        }
        Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .push_all(strand, values)
    }

    fn insert<'s>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &mut Strand<'v, 's>,
        index: usize,
        values: &mut [Slot<'v, '_>],
    ) -> Result<'v, 's, ()> {
        for v in values.iter() {
            check_item(strand, v)?;
        }
        let inserted = Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .insert(strand, index, values)?;
        debug_assert!(inserted);
        Ok(())
    }

    fn pop<'a, 's>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let popped = Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .pop_at(strand, index, out)?;
        debug_assert!(popped);
        Ok(())
    }

    fn delete<'s>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &mut Strand<'v, 's>,
        index: usize,
    ) -> Result<'v, 's, ()> {
        let deleted = Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .delete(strand, index)?;
        debug_assert!(deleted);
        Ok(())
    }

    fn clear<'s>(
        &self,
        this: Instance<'v, '_, Section>,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, ()> {
        Ref::slot::<ITEMS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .clear(strand)
    }
}

fn find_last_entry<'v, 's>(
    this: Instance<'v, '_, Section>,
    strand: &mut Strand<'v, 's>,
    key: &str,
) -> Result<'v, 's, Option<String>> {
    let global = strand.state::<Tag>();
    let borrow = this.borrow(strand)?;
    let dialect = borrow.dialect;
    let items = Ref::slot::<ITEMS>(&borrow).as_array(strand).unwrap();
    let len = items.len(strand)?;
    let mut found = None;
    with_slots!(strand, |mut item| {
        for i in (0..len).rev() {
            items.get(strand, i, &mut item)?;
            if let Some(entry) = global.entry_type.cast(&item) {
                let matches = with_instance!(strand, entry, |e| {
                    let eb = e.borrow(strand)?;
                    if dialect.keys_equal(&eb.key, key) {
                        Ok::<Option<String>, Error<'v, 's>>(Some(eb.value.clone()))
                    } else {
                        Ok(None)
                    }
                })?;
                if matches.is_some() {
                    found = matches;
                    break;
                }
            }
        }
        Ok(found)
    })
}

impl<'v> Object<'v> for Section {
    const MODULE: &'static str = "ini";
    const NAME: &'static str = "Section";
    const SLOTS: usize = 1;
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
        unpack!(
            strand,
            args => name,
            ?(global.syms.subsection): subsection,
            ?(global.syms.dialect): dialect,
            *items
        );
        let name = required_str(strand, &name, "section name")?;
        let subsection = match subsection {
            Some(s) => optional_str(strand, &s, "subsection name")?,
            None => None,
        };
        let dialect = match dialect {
            Some(d) if !d.is_nil() => parse_dialect(strand, &d)?,
            _ => Dialect::Windows,
        };
        with_slots!(strand, |mut arr| {
            strand.new_array(&mut arr);
            let array = arr.as_array(strand).unwrap();
            for item in items {
                check_item(strand, &item)?;
                array.push(strand, item)?;
            }
            create_section(strand, this, name, subsection, dialect, &arr, out)
        })
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let borrow = this.borrow(strand)?;
        if let Some(ref sub) = borrow.subsection {
            fmt!(strand, w, "<ini.Section {:?} {:?}>", borrow.name, sub)
        } else {
            fmt!(strand, w, "<ini.Section {:?}>", borrow.name)
        }
    }

    fn index<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let key = required_str(strand, index, "section key")?;
        match find_last_entry(this, strand, &key)? {
            Some(val) => {
                strand.store(out, val.as_str());
                Ok(())
            }
            None => Err(Error::index(strand)),
        }
    }

    fn assign<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let key = required_str(strand, &index, "section key")?;
        let val = required_str(strand, &value, "entry value")?;
        let global = strand.state::<Tag>();
        let dialect = this.borrow(strand)?.dialect;
        validate_key(&key, dialect.rules()).map_err(|msg| Error::value(strand, msg))?;
        validate_value(&val, dialect.rules()).map_err(|msg| Error::value(strand, msg))?;

        let borrow = this.borrow(strand)?;
        let items = Ref::slot::<ITEMS>(&borrow).as_array(strand).unwrap();
        let len = items.len(strand)?;

        let mut matching = Vec::new();
        with_slots!(strand, |mut item| {
            for i in 0..len {
                items.get(strand, i, &mut item)?;
                if let Some(entry) = global.entry_type.cast(&item) {
                    let eq = with_instance!(strand, entry, |e| {
                        Ok::<bool, Error<'v, 's>>(dialect.keys_equal(&e.borrow(strand)?.key, &key))
                    })?;
                    if eq {
                        matching.push(i);
                    }
                }
            }

            if let Some(&first) = matching.first() {
                // Update first matching entry in place (preserving original key spelling and position).
                items.get(strand, first, &mut item)?;
                let entry = global.entry_type.cast(&item).unwrap();
                with_instance!(strand, entry, |e| {
                    let mut eb = e.borrow_mut(strand)?;
                    eb.value = val;
                    eb.is_bool = false;
                    Ok::<(), Error<'v, 's>>(())
                })?;
                // Remove any extra duplicate entries in reverse order.
                for &idx in matching[1..].iter().rev() {
                    items.delete(strand, idx)?;
                }
            } else {
                global.entry_type.create(
                    strand,
                    Entry {
                        key,
                        value: val,
                        dialect,
                        is_bool: false,
                    },
                    &mut item,
                );
                items.push(strand, &item)?;
            }
            Ok(())
        })
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        ArrayView::iter(this, SectionItems, strand, out)
    }

    async fn spread<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        ArrayView::spread(this, SectionItems, strand, sink)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("name", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                strand.store(out, borrow.name.as_str());
                Ok(())
            })
            .set("name", |this, strand, value| {
                let name = required_str(strand, &value, "section name")?;
                let dialect = this.borrow(strand)?.dialect;
                validate_section_name(&name, dialect.rules())
                    .map_err(|msg| Error::value(strand, msg))?;
                this.borrow_mut(strand)?.name = name;
                Ok(())
            })
            .get("subsection", |this, strand, out| {
                let borrow = this.borrow(strand)?;
                if let Some(ref sub) = borrow.subsection {
                    strand.store(out, sub.as_str());
                } else {
                    strand.store(out, dolang::runtime::value::Nil);
                }
                Ok(())
            })
            .set("subsection", |this, strand, value| {
                let subsection = optional_str(strand, &value, "subsection name")?;
                let dialect = this.borrow(strand)?.dialect;
                if let Some(ref sub) = subsection {
                    validate_subsection_name(sub, dialect.rules())
                        .map_err(|msg| Error::value(strand, msg))?;
                }
                this.borrow_mut(strand)?.subsection = subsection;
                Ok(())
            })
            .get("items", |this, strand, out| {
                strand.array_view(this, SectionItems, out);
                Ok(())
            })
            .method("get", async |this, strand, args, out| {
                let global = strand.state::<Tag>();
                unpack!(strand, args => key, ?(global.syms.default): default);
                let key = required_str(strand, &key, "section key")?;
                match find_last_entry(this, strand, &key)? {
                    Some(val) => strand.store(out, val.as_str()),
                    None => {
                        if let Some(d) = default {
                            strand.store(out, &d);
                        }
                    }
                }
                Ok(())
            })
            .method("get_all", async |this, strand, args, mut out| {
                unpack!(strand, args => key);
                let key = required_str(strand, &key, "section key")?;
                let global = strand.state::<Tag>();
                let borrow = this.borrow(strand)?;
                let dialect = borrow.dialect;
                let items = Ref::slot::<ITEMS>(&borrow).as_array(strand).unwrap();
                let len = items.len(strand)?;
                strand.new_array(&mut out);
                let result = out.as_array(strand).unwrap();
                with_slots!(strand, |mut item| {
                    for i in 0..len {
                        items.get(strand, i, &mut item)?;
                        if let Some(entry) = global.entry_type.cast(&item) {
                            let val = with_instance!(strand, entry, |e| {
                                let eb = e.borrow(strand)?;
                                if dialect.keys_equal(&eb.key, &key) {
                                    Ok::<Option<String>, Error<'_, '_>>(Some(eb.value.clone()))
                                } else {
                                    Ok(None)
                                }
                            })?;
                            if let Some(v) = val {
                                result.push(strand, v.as_str())?;
                            }
                        }
                    }
                    Ok(())
                })
            })
            .method("insert", async |this, strand, args, _out| {
                unpack!(strand, args => key, value);
                let key = required_str(strand, &key, "entry key")?;
                let value = required_str(strand, &value, "entry value")?;
                let global = strand.state::<Tag>();
                let borrow = this.borrow(strand)?;
                let dialect = borrow.dialect;
                let rules = dialect.rules();
                validate_key(&key, rules).map_err(|msg| Error::value(strand, msg))?;
                validate_value(&value, rules).map_err(|msg| Error::value(strand, msg))?;
                let items = Ref::slot::<ITEMS>(&borrow).as_array(strand).unwrap();
                with_slots!(strand, |mut slot| {
                    global.entry_type.create(
                        strand,
                        Entry {
                            key,
                            value,
                            dialect,
                            is_bool: false,
                        },
                        &mut slot,
                    );
                    items.push(strand, &slot)
                })
            })
            .method("delete", async |this, strand, args, out| {
                unpack!(strand, args => key);
                let key = required_str(strand, &key, "section key")?;
                let global = strand.state::<Tag>();
                let borrow = this.borrow(strand)?;
                let dialect = borrow.dialect;
                let items = Ref::slot::<ITEMS>(&borrow).as_array(strand).unwrap();
                let len = items.len(strand)?;
                let mut to_delete = Vec::new();
                with_slots!(strand, |mut item| {
                    for i in 0..len {
                        items.get(strand, i, &mut item)?;
                        if let Some(entry) = global.entry_type.cast(&item) {
                            let eq = with_instance!(strand, entry, |e| {
                                Ok::<bool, Error<'_, '_>>(
                                    dialect.keys_equal(&e.borrow(strand)?.key, &key),
                                )
                            })?;
                            if eq {
                                to_delete.push(i);
                            }
                        }
                    }
                    let removed = !to_delete.is_empty();
                    for idx in to_delete.into_iter().rev() {
                        items.delete(strand, idx)?;
                    }
                    strand.store(out, removed);
                    Ok(())
                })
            })
            .method("push", async |this, strand, args, _out| {
                unpack!(strand, args => item);
                check_item(strand, &item)?;
                Ref::slot::<ITEMS>(&this.borrow(strand)?)
                    .as_array(strand)
                    .unwrap()
                    .push(strand, &item)
            })
    }
}
