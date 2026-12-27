use std::collections::HashMap;

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type, Value,
    object::{ArrayLike, Mut, Ref, TypeBuilder, fmt},
    unpack,
    value::fmt::Format,
    with_instance, with_slots,
};

use crate::{
    dialect::Dialect,
    global::{Tag, parse_dialect, required_str},
    section::{ITEMS, check_item, create_section},
};

pub(crate) const PREAMBLE: usize = 0;
pub(crate) const SECTIONS: usize = 1;

pub(crate) struct Document {
    pub(crate) dialect: Dialect,
}

struct PreambleItems;
struct DocumentSections;

fn check_section<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, ()> {
    if strand.state::<Tag>().section_type.cast(value).is_some() {
        Ok(())
    } else {
        Err(Error::type_error(strand, "expected ini.Section"))
    }
}

pub(crate) fn create_document<'v, 's>(
    strand: &mut Strand<'v, 's>,
    ty: Type<'v, Document>,
    dialect: Dialect,
    preamble: &Value<'v>,
    sections: &Value<'v>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    ty.create(strand, Document { dialect }, &mut out);
    with_instance!(strand, ty.cast(&out).unwrap(), |this| {
        let mut borrow = this.borrow_mut_unwrap();
        strand.store(Mut::slot_mut::<PREAMBLE>(&mut borrow), preamble);
        strand.store(Mut::slot_mut::<SECTIONS>(&mut borrow), sections);
    });
    Ok(())
}

impl<'v> ArrayLike<'v> for PreambleItems {
    type Object = Document;
    const MODULE: &'v str = "ini";
    const NAME: &'v str = "PreambleItems";

    fn len(&self, this: Instance<'v, '_, Document>, strand: &mut Strand<'v, '_>) -> usize {
        Ref::slot::<PREAMBLE>(&this.borrow_unwrap())
            .as_array(strand)
            .unwrap()
            .len(strand)
            .expect("conflicting INI preamble array borrow")
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let found = Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .get(strand, index, out)?;
        debug_assert!(found);
        Ok(())
    }

    fn set<'a, 's>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        check_item(strand, &value)?;
        let found = Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .set(strand, index, value)?;
        debug_assert!(found);
        Ok(())
    }

    fn push<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
        values: &mut [Slot<'v, '_>],
    ) -> Result<'v, 's, ()> {
        for v in values.iter() {
            check_item(strand, v)?;
        }
        Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .push_all(strand, values)
    }

    fn insert<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
        index: usize,
        values: &mut [Slot<'v, '_>],
    ) -> Result<'v, 's, ()> {
        for v in values.iter() {
            check_item(strand, v)?;
        }
        let inserted = Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .insert(strand, index, values)?;
        debug_assert!(inserted);
        Ok(())
    }

    fn pop<'a, 's>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let popped = Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .pop_at(strand, index, out)?;
        debug_assert!(popped);
        Ok(())
    }

    fn delete<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
        index: usize,
    ) -> Result<'v, 's, ()> {
        let deleted = Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .delete(strand, index)?;
        debug_assert!(deleted);
        Ok(())
    }

    fn clear<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, ()> {
        Ref::slot::<PREAMBLE>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .clear(strand)
    }
}

impl<'v> ArrayLike<'v> for DocumentSections {
    type Object = Document;
    const MODULE: &'v str = "ini";
    const NAME: &'v str = "DocumentSections";

    fn len(&self, this: Instance<'v, '_, Document>, strand: &mut Strand<'v, '_>) -> usize {
        Ref::slot::<SECTIONS>(&this.borrow_unwrap())
            .as_array(strand)
            .unwrap()
            .len(strand)
            .expect("conflicting INI sections array borrow")
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let found = Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .get(strand, index, out)?;
        debug_assert!(found);
        Ok(())
    }

    fn set<'a, 's>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        check_section(strand, &value)?;
        let found = Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .set(strand, index, value)?;
        debug_assert!(found);
        Ok(())
    }

    fn push<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
        values: &mut [Slot<'v, '_>],
    ) -> Result<'v, 's, ()> {
        for v in values.iter() {
            check_section(strand, v)?;
        }
        Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .push_all(strand, values)
    }

    fn insert<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
        index: usize,
        values: &mut [Slot<'v, '_>],
    ) -> Result<'v, 's, ()> {
        for v in values.iter() {
            check_section(strand, v)?;
        }
        let inserted = Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .insert(strand, index, values)?;
        debug_assert!(inserted);
        Ok(())
    }

    fn pop<'a, 's>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let popped = Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .pop_at(strand, index, out)?;
        debug_assert!(popped);
        Ok(())
    }

    fn delete<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
        index: usize,
    ) -> Result<'v, 's, ()> {
        let deleted = Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .delete(strand, index)?;
        debug_assert!(deleted);
        Ok(())
    }

    fn clear<'s>(
        &self,
        this: Instance<'v, '_, Document>,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, ()> {
        Ref::slot::<SECTIONS>(&this.borrow(strand)?)
            .as_array(strand)
            .unwrap()
            .clear(strand)
    }
}

fn find_last_section<'v, 's>(
    this: Instance<'v, '_, Document>,
    strand: &mut Strand<'v, 's>,
    name: &str,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, bool> {
    let global = strand.state::<Tag>();
    let borrow = this.borrow(strand)?;
    let dialect = borrow.dialect;
    let sections = Ref::slot::<SECTIONS>(&borrow).as_array(strand).unwrap();
    let len = sections.len(strand)?;
    with_slots!(strand, |mut item| {
        for i in (0..len).rev() {
            sections.get(strand, i, &mut item)?;
            let sec = global.section_type.cast(&item).unwrap();
            let matches = with_instance!(strand, sec, |s| {
                Ok::<bool, Error<'v, 's>>(dialect.sections_equal(&s.borrow(strand)?.name, name))
            })?;
            if matches {
                strand.store(&mut out, &item);
                return Ok(true);
            }
        }
        Ok(false)
    })
}

pub(crate) fn document_to_dict<'v, 's>(
    this: Instance<'v, '_, Document>,
    strand: &mut Strand<'v, 's>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let global = strand.state::<Tag>();
    let borrow = this.borrow(strand)?;
    let dialect = borrow.dialect;
    let preamble = Ref::slot::<PREAMBLE>(&borrow).as_array(strand).unwrap();
    let sections = Ref::slot::<SECTIONS>(&borrow).as_array(strand).unwrap();

    strand.new_dict(&mut out);
    let root_dict = out.as_dict(strand).unwrap();

    with_slots!(strand, |mut item,
                         mut sec_slot,
                         mut sec_dicts,
                         mut sec_dict_slot| {
        // Preamble entries -> root dict
        for i in 0..preamble.len(strand)? {
            preamble.get(strand, i, &mut item)?;
            if let Some(entry) = global.entry_type.cast(&item) {
                let (k, v) = with_instance!(strand, entry, |e| {
                    let eb = e.borrow(strand)?;
                    Ok::<(String, String), Error<'v, 's>>((
                        dialect.fold_key(&eb.key).into_owned(),
                        eb.value.clone(),
                    ))
                })?;
                root_dict.insert(strand, k.as_str(), v.as_str(), false)?;
            }
        }

        // Sections -> merged by folded name into root dict
        strand.new_array(&mut sec_dicts);
        let sec_dicts_arr = sec_dicts.as_array(strand).unwrap();
        let mut seen_sections: HashMap<String, usize> = HashMap::new();

        for i in 0..sections.len(strand)? {
            sections.get(strand, i, &mut sec_slot)?;
            let sec = global.section_type.cast(&sec_slot).unwrap();
            with_instance!(strand, sec, |s| {
                let sb = s.borrow(strand)?;
                let folded_sec = dialect.fold_section(&sb.name).into_owned();
                let sec_dict = if let Some(&idx) = seen_sections.get(&folded_sec) {
                    sec_dicts_arr.get(strand, idx, &mut sec_dict_slot)?;
                    sec_dict_slot.as_dict(strand).unwrap()
                } else {
                    strand.new_dict(&mut sec_dict_slot);
                    let idx = sec_dicts_arr.len(strand)?;
                    sec_dicts_arr.push(strand, &sec_dict_slot)?;
                    root_dict.insert(strand, folded_sec.as_str(), &sec_dict_slot, false)?;
                    seen_sections.insert(folded_sec, idx);
                    sec_dict_slot.as_dict(strand).unwrap()
                };

                let sec_items = Ref::slot::<ITEMS>(&sb).as_array(strand).unwrap();
                for j in 0..sec_items.len(strand)? {
                    sec_items.get(strand, j, &mut item)?;
                    if let Some(entry) = global.entry_type.cast(&item) {
                        let (k, v) = with_instance!(strand, entry, |e| {
                            let eb = e.borrow(strand)?;
                            Ok::<(String, String), Error<'v, 's>>((
                                dialect.fold_key(&eb.key).into_owned(),
                                eb.value.clone(),
                            ))
                        })?;
                        sec_dict.insert(strand, k.as_str(), v.as_str(), false)?;
                    }
                }
                Ok::<(), Error<'v, 's>>(())
            })?;
        }
        Ok(())
    })
}

impl<'v> Object<'v> for Document {
    const MODULE: &'static str = "ini";
    const NAME: &'static str = "Document";
    const SLOTS: usize = 2;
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
        unpack!(strand, args => (global.syms.dialect): dialect, *items);
        let dialect = parse_dialect(strand, &dialect)?;
        with_slots!(strand, |mut preamble, mut sections| {
            strand.new_array(&mut preamble);
            strand.new_array(&mut sections);
            let preamble_arr = preamble.as_array(strand).unwrap();
            let sections_arr = sections.as_array(strand).unwrap();
            let mut seen_section = false;
            for item in items {
                if global.section_type.cast(&item).is_some() {
                    seen_section = true;
                    sections_arr.push(strand, item)?;
                } else if global.entry_type.cast(&item).is_some()
                    || global.comment_type.cast(&item).is_some()
                {
                    if seen_section {
                        return Err(Error::value(
                            strand,
                            "preamble Entry/Comment items must appear before any Section",
                        ));
                    }
                    preamble_arr.push(strand, item)?;
                } else {
                    return Err(Error::type_error(
                        strand,
                        "expected ini.Entry, ini.Comment, or ini.Section",
                    ));
                }
            }
            create_document(strand, this, dialect, &preamble, &sections, out)
        })
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let borrow = this.borrow(strand)?;
        fmt!(strand, w, "<ini.Document :{}:>", borrow.dialect.sym_name())
    }

    fn index<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let name = required_str(strand, index, "section name")?;
        if find_last_section(this, strand, &name, out)? {
            Ok(())
        } else {
            Err(Error::index(strand))
        }
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("dialect", |this, strand, out| {
                let dialect = this.borrow(strand)?.dialect;
                let sym = strand.state::<Tag>().dialect_sym(dialect);
                strand.store(out, sym);
                Ok(())
            })
            .set("dialect", |this, strand, value| {
                let dialect = parse_dialect(strand, &value)?;
                this.borrow_mut(strand)?.dialect = dialect;
                Ok(())
            })
            .get("preamble", |this, strand, out| {
                strand.array_view(this, PreambleItems, out);
                Ok(())
            })
            .get("sections", |this, strand, out| {
                strand.array_view(this, DocumentSections, out);
                Ok(())
            })
            .method("get_section", async |this, strand, args, mut out| {
                unpack!(strand, args => name);
                let name = required_str(strand, &name, "section name")?;
                let _ = find_last_section(this, strand, &name, Slot::reborrow(&mut out))?;
                Ok(())
            })
            .method("get_sections", async |this, strand, args, mut out| {
                unpack!(strand, args => name);
                let name = required_str(strand, &name, "section name")?;
                let global = strand.state::<Tag>();
                let borrow = this.borrow(strand)?;
                let dialect = borrow.dialect;
                let sections = Ref::slot::<SECTIONS>(&borrow).as_array(strand).unwrap();
                let len = sections.len(strand)?;
                strand.new_array(&mut out);
                let result = out.as_array(strand).unwrap();
                with_slots!(strand, |mut item| {
                    for i in 0..len {
                        sections.get(strand, i, &mut item)?;
                        let sec = global.section_type.cast(&item).unwrap();
                        let matches = with_instance!(strand, sec, |s| {
                            Ok::<bool, Error<'_, '_>>(
                                dialect.sections_equal(&s.borrow(strand)?.name, &name),
                            )
                        })?;
                        if matches {
                            result.push(strand, &item)?;
                        }
                    }
                    Ok(())
                })
            })
            .method("ensure_section", async |this, strand, args, mut out| {
                unpack!(strand, args => name);
                let name = required_str(strand, &name, "section name")?;
                if find_last_section(this, strand, &name, Slot::reborrow(&mut out))? {
                    return Ok(());
                }
                let global = strand.state::<Tag>();
                let dialect = this.borrow(strand)?.dialect;
                with_slots!(strand, |mut empty_items| {
                    strand.new_array(&mut empty_items);
                    create_section(
                        strand,
                        global.section_type,
                        name,
                        dialect,
                        &empty_items,
                        Slot::reborrow(&mut out),
                    )?;
                    Ref::slot::<SECTIONS>(&this.borrow(strand)?)
                        .as_array(strand)
                        .unwrap()
                        .push(strand, &out)?;
                    Ok(())
                })
            })
            .method("delete_section", async |this, strand, args, out| {
                unpack!(strand, args => name);
                let name = required_str(strand, &name, "section name")?;
                let global = strand.state::<Tag>();
                let borrow = this.borrow(strand)?;
                let dialect = borrow.dialect;
                let sections = Ref::slot::<SECTIONS>(&borrow).as_array(strand).unwrap();
                let len = sections.len(strand)?;
                let mut to_delete = Vec::new();
                with_slots!(strand, |mut item| {
                    for i in 0..len {
                        sections.get(strand, i, &mut item)?;
                        let sec = global.section_type.cast(&item).unwrap();
                        let matches = with_instance!(strand, sec, |s| {
                            Ok::<bool, Error<'_, '_>>(
                                dialect.sections_equal(&s.borrow(strand)?.name, &name),
                            )
                        })?;
                        if matches {
                            to_delete.push(i);
                        }
                    }
                    let removed = !to_delete.is_empty();
                    for idx in to_delete.into_iter().rev() {
                        sections.delete(strand, idx)?;
                    }
                    strand.store(out, removed);
                    Ok(())
                })
            })
            .method("to_dict", async |this, strand, args, out| {
                unpack!(strand, args =>);
                document_to_dict(this, strand, out)
            })
    }
}
