use std::{cell::Cell, ffi::CStr};

use bitvec::{bitbox, boxed::BitBox, slice::BitSlice};
use dolang::runtime::AllocExt;
use dolang::runtime::{
    Error, Instance, Object, Result, Slot, State, Strand, Value,
    object::{Mut, Ref, Rest, Spread, TypeBuilder, Unpack, UnpackItem},
    value::Nil,
    value::TypeObject,
    with_instance, with_slots,
};
use libsqlite3_sys::{
    SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_ROW, SQLITE_TEXT,
    sqlite3_column_blob, sqlite3_column_bytes, sqlite3_column_count, sqlite3_column_double,
    sqlite3_column_int64, sqlite3_column_name, sqlite3_column_text, sqlite3_column_type,
    sqlite3_step, sqlite3_stmt,
};

use crate::sqlite::global::Global;

use super::{
    AssertSend, Epoch,
    statement::{QueryState, StatementAnnex},
};

pub(crate) struct Rows;

pub(crate) struct RowsAnnex<'v> {
    pub(super) global: State<'v, Global<'v>>,
    pub(super) epoch: Epoch,
}

impl<'v> Object<'v> for Rows {
    const NAME: &'v str = "Rows";
    const MODULE: &'v str = "sqlite";
    const SLOTS: usize = 1;
    type Annex = RowsAnnex<'v>;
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

    async fn spread<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let borrow = this.borrow(strand)?;
        let stmt = annex
            .global
            .types
            .statement
            .cast(Ref::slot::<0>(&borrow))
            .unwrap();
        with_instance!(strand, stmt, |stmt| {
            if let Ok(mut stmt_borrow) = stmt.borrow_mut(strand)
                && let QueryState::Active { ref mut owned, .. } = stmt_borrow.query
            {
                *owned = true;
            }
        });
        drop(borrow);

        with_slots!(strand, |mut item| {
            while Self::next(this, strand, Slot::reborrow(&mut item)).await? {
                sink.positional(strand, Slot::reborrow(&mut item))?;
            }
            Ok(())
        })
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let annex = this.annex();
        let borrow = this.borrow(strand)?;
        let stmt = annex
            .global
            .types
            .statement
            .cast(Ref::slot::<0>(&borrow))
            .unwrap();

        // Validate epoch
        if with_instance!(strand, stmt, |stmt| {
            stmt.annex().epoch.get() != annex.epoch
        }) {
            return Err(Error::state_error(
                strand,
                "iterator invalidated by statement reuse",
            ));
        }

        with_instance!(strand, stmt, |stmt| {
            with_slots!(strand, |mut conn| {
                let stmt_borrow = stmt.borrow(strand)?;
                let owned = matches!(&stmt_borrow.query, QueryState::Active { owned: true, .. });

                strand.store(&mut conn, Ref::slot::<0>(&stmt_borrow));
                drop(stmt_borrow);
                let conn = annex.global.types.connection.cast(&conn).unwrap();

                let raw = stmt.annex().raw.get();
                if raw.is_null() {
                    return Err(Error::state_error(strand, "statement closed"));
                }

                let row_epoch = stmt.annex().bump_row_epoch();

                // Step to next row
                let raw = AssertSend(raw);
                let has_row = with_instance!(strand, conn, |conn| {
                    conn.annex()
                        .busy_retry(strand, async move |strand| {
                            conn.annex()
                                .with_raw(strand, move |_| {
                                    let rc = unsafe { sqlite3_step(raw.into_inner()) };
                                    Ok(rc == SQLITE_ROW)
                                })
                                .await
                        })
                        .await
                })?;

                if has_row {
                    let data = if owned {
                        // Copy row data
                        let bool_columns = &stmt.annex().bool_columns;
                        let values: Vec<_> = unsafe {
                            let count = sqlite3_column_count(raw.into_inner());
                            (0..count)
                                .map(|i| column_to_value(raw.into_inner(), i, bool_columns))
                                .collect()
                        };
                        RowData::Owned(values.into_boxed_slice())
                    } else {
                        RowData::Ref(row_epoch)
                    };

                    with_slots!(strand, |mut wrapper| {
                        annex.global.types.row.create_with_annex(
                            strand,
                            Row,
                            RowAnnex {
                                global: annex.global,
                                epoch: annex.epoch,
                                data,
                            },
                            &mut wrapper,
                        );

                        with_instance!(
                            strand,
                            annex.global.types.row.cast(&wrapper).unwrap(),
                            |row| {
                                let mut row = row.borrow_mut_unwrap();
                                strand.store(Mut::slot_mut::<0>(&mut row), stmt);
                            }
                        );

                        strand.store(out, wrapper);
                        Ok(true)
                    })
                } else {
                    stmt.borrow_mut(strand)?.query = QueryState::None;
                    Ok(false)
                }
            })
        })
    }
}

pub(crate) struct Row;

enum RowData {
    Ref(Epoch),
    Owned(Box<[SqliteValue]>),
}

pub(crate) struct RowAnnex<'v> {
    global: State<'v, Global<'v>>,
    epoch: Epoch,
    data: RowData,
}

/// How a row or one of its rests presents its columns.
#[derive(Clone, Copy, PartialEq)]
enum View {
    /// A row, or a `...` rest: unpacks by position and by name. The rest
    /// spreads values and iterates as name/value pairs.
    Mixed,
    /// A `*` rest: values by position only.
    Pos,
    /// A `**` rest: columns by name only.
    Key,
}

/// Helper function to unpack row columns
///
/// The source's columns are those not in `consumed` (all of them if `None`).
/// Positional item `i` binds the source's column `i`, and a keyed item the
/// first of its columns with that name, as far as `view` allows. A column may
/// be matched both ways.
///
/// Returns the source's columns with those matched added, and the rests to
/// create over what is left.
///
/// # Safety
///
/// The raw pointer must be a valid sqlite3_stmt pointer.
unsafe fn unpack_row<'v, 's, 'a>(
    strand: &mut Strand<'v, 's>,
    annex: &RowAnnex<'v>,
    stmt_annex: &StatementAnnex<'v>,
    raw: *mut sqlite3_stmt,
    unpack: Unpack<'v, 'a>,
    consumed: Option<&BitSlice>,
    view: View,
) -> Result<'v, 's, (BitBox, Vec<(Slot<'v, 'a>, View)>)> {
    unsafe {
        let count = sqlite3_column_count(raw) as usize;
        let mut matched = match consumed {
            Some(consumed) => BitBox::from_bitslice(consumed),
            None => bitbox![0; count],
        };
        // The source's column at a position
        let nth = |n: usize| match consumed {
            Some(consumed) => consumed.iter_zeros().nth(n),
            None => (n < count).then_some(n),
        };
        // Stores a column, or failing that a default
        let mut bind = |strand: &mut Strand<'v, 's>,
                        index: Option<usize>,
                        slot: Slot<'v, '_>,
                        default: Option<&Value<'v>>|
         -> Result<'v, 's, bool> {
            match (index, default) {
                (Some(index), _) => {
                    matched.set(index, true);
                    let found = get(strand, annex, stmt_annex, raw, index as i32, slot)?;
                    debug_assert!(found);
                }
                (None, Some(default)) => strand.store(slot, default),
                (None, None) => return Ok(false),
            }
            Ok(true)
        };

        let open = match view {
            View::Mixed => unpack.pos_rest() != Rest::None || unpack.key_rest() != Rest::None,
            View::Pos => unpack.pos_rest() != Rest::None,
            View::Key => unpack.key_rest() != Rest::None,
        };
        let keys = unpack.required_keys() + unpack.optional_keys();
        let mut position = 0;
        let mut rests = Vec::new();

        for item in unpack {
            match item {
                UnpackItem::Pos { slot, default } => {
                    let index = (view != View::Key).then(|| nth(position)).flatten();
                    if !bind(strand, index, slot, default)? {
                        return Err(Error::missing_positional(strand, position));
                    }
                    position += 1;
                }
                UnpackItem::SymKey { key, slot, default } => {
                    let index = (view != View::Pos)
                        .then(|| find_column(raw, key.as_str(strand), consumed))
                        .flatten();
                    if !bind(strand, index, slot, default)? {
                        return Err(Error::missing_key(strand, key));
                    }
                }
                UnpackItem::ConstKey { key, slot, default } => {
                    let index = if let Ok(n) = key.to_i64(strand) {
                        (view != View::Key)
                            .then(|| usize::try_from(n).ok().and_then(nth))
                            .flatten()
                    } else if let Some(name) = key.as_str(strand) {
                        (view != View::Pos)
                            .then(|| strand.access(|x| find_column(raw, name.as_str(x), consumed)))
                            .flatten()
                    } else if let Some(name) = key.as_sym(strand) {
                        (view != View::Pos)
                            .then(|| find_column(raw, name.as_str(strand), consumed))
                            .flatten()
                    } else {
                        return Err(Error::type_error(
                            strand,
                            "expected Int, Str or Sym for column key",
                        ));
                    };
                    if !bind(strand, index, slot, default)? {
                        return Err(Error::missing_key(strand, key));
                    }
                }
                UnpackItem::Rest { slot } => rests.push((slot, view)),
                UnpackItem::PosRest { slot } if view == View::Key => {
                    Unpack::empty_pos_rest(strand, slot)
                }
                UnpackItem::PosRest { slot } => rests.push((slot, View::Pos)),
                UnpackItem::KeyRest { slot } if view == View::Pos => {
                    Unpack::empty_key_rest(strand, slot)
                }
                UnpackItem::KeyRest { slot } => rests.push((slot, View::Key)),
            }
        }

        // Without a rest, every column must have been matched
        if !open && let Some(index) = matched.first_zero() {
            if view == View::Pos || (view == View::Mixed && keys == 0) {
                let position = consumed.map_or(index, |consumed| consumed[..index].count_zeros());
                return Err(Error::unexpected_positional(strand, position));
            }
            let name = column_name(raw, index);
            return Err(Error::unexpected_key(strand, name.as_str()));
        }
        Ok((matched, rests))
    }
}

/// Runs `f` against the statement behind `row`, once the row is known to be
/// current.
fn with_stmt<'v, 's, R>(
    strand: &mut Strand<'v, 's>,
    row: Instance<'v, '_, Row>,
    f: impl FnOnce(
        &mut Strand<'v, 's>,
        &RowAnnex<'v>,
        &StatementAnnex<'v>,
        *mut sqlite3_stmt,
    ) -> Result<'v, 's, R>,
) -> Result<'v, 's, R> {
    let annex = row.annex();
    let borrow = row.borrow(strand)?;
    let stmt = annex
        .global
        .types
        .statement
        .cast(Ref::slot::<0>(&borrow))
        .unwrap();
    with_instance!(strand, stmt, |stmt| {
        let stmt_annex = stmt.annex();
        if stmt_annex.epoch.get() != annex.epoch {
            return Err(Error::state_error(
                strand,
                "iterator invalidated by statement reuse",
            ));
        }
        let raw = stmt_annex.raw.get();
        if raw.is_null() {
            return Err(Error::state_error(strand, "statement closed"));
        }
        f(strand, &annex, &stmt_annex, raw)
    })
}

/// Unpacks the columns of `row` not in `consumed` (all of them if `None`) as
/// `view` presents them, creating a [`RowRest`] for each rest captured.
fn unpack_columns<'v, 's>(
    strand: &mut Strand<'v, 's>,
    row: Instance<'v, '_, Row>,
    consumed: Option<&BitSlice>,
    view: View,
    unpack: Unpack<'v, '_>,
) -> Result<'v, 's, ()> {
    let (consumed, rests) = with_stmt(strand, row, |strand, annex, stmt_annex, raw| unsafe {
        unpack_row(strand, annex, stmt_annex, raw, unpack, consumed, view)
    })?;
    let global = row.annex().global;
    for (mut slot, view) in rests {
        global.types.row_rest.create_with_annex(
            strand,
            RowRest,
            RowRestAnnex {
                global,
                consumed: consumed.clone(),
                view,
            },
            Slot::reborrow(&mut slot),
        );
        let rest = global.types.row_rest.cast(&slot).unwrap();
        with_instance!(strand, rest, |rest| {
            let mut rest = rest.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<0>(&mut rest), row);
        });
    }
    Ok(())
}

/// Spreads the columns of `row` not in `consumed`: values positionally, or if
/// `keyed`, keyed by column name.
fn spread_columns<'v, 's>(
    strand: &mut Strand<'v, 's>,
    row: Instance<'v, '_, Row>,
    consumed: &BitSlice,
    keyed: bool,
    sink: &mut dyn Spread<'v, 's>,
) -> Result<'v, 's, ()> {
    with_stmt(strand, row, |strand, annex, stmt_annex, raw| {
        with_slots!(strand, |mut key, mut value| {
            let count = unsafe { sqlite3_column_count(raw) } as usize;
            for index in 0..count {
                if consumed[index] {
                    continue;
                }
                let found = unsafe {
                    get(
                        strand,
                        annex,
                        stmt_annex,
                        raw,
                        index as i32,
                        Slot::reborrow(&mut value),
                    )?
                };
                debug_assert!(found);
                if !keyed {
                    sink.positional(strand, Slot::reborrow(&mut value))?;
                    continue;
                }
                let name = unsafe { column_name(raw, index) };
                strand.intern_sym(&name, Slot::reborrow(&mut key));
                sink.keyed(strand, Slot::reborrow(&mut key), Slot::reborrow(&mut value))?;
            }
            Ok(())
        })
    })
}

impl<'v> Object<'v> for Row {
    const NAME: &'v str = "Row";
    const MODULE: &'v str = "sqlite";
    const SLOTS: usize = 1;
    type Annex = RowAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn unpack<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack_columns(strand, this, None, View::Mixed, unpack)
    }

    fn index<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        with_stmt(strand, this, |strand, annex, stmt_annex, raw| unsafe {
            let idx = if let Ok(i) = index.to_i64(strand) {
                i as i32
            } else if let Some(name) = index.as_str(strand) {
                strand
                    .access(|x| find_column(raw, name.as_str(x), None))
                    .map_or(-1, |index| index as i32)
            } else if let Some(name) = index.as_sym(strand) {
                find_column(raw, name.as_str(strand), None).map_or(-1, |index| index as i32)
            } else {
                return Err(Error::type_error(
                    strand,
                    "expected Int, Str or Sym for column key",
                ));
            };

            if idx < 0 {
                return Err(Error::index(strand));
            }

            if !get(strand, annex, stmt_annex, raw, idx, out)? {
                return Err(Error::index(strand));
            }
            Ok(())
        })
    }
}

/// Returns the name of column `index`.
///
/// # Safety
///
/// The raw pointer must be a valid sqlite3_stmt pointer.
unsafe fn column_name(raw: *mut sqlite3_stmt, index: usize) -> String {
    unsafe {
        let ptr = sqlite3_column_name(raw, index as i32);
        if ptr.is_null() {
            index.to_string()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Returns the first column named `name` that is not in `consumed`.
///
/// # Safety
///
/// The raw pointer must be a valid sqlite3_stmt pointer.
unsafe fn find_column(
    raw: *mut sqlite3_stmt,
    name: &str,
    consumed: Option<&BitSlice>,
) -> Option<usize> {
    let count = unsafe { sqlite3_column_count(raw) } as usize;
    (0..count).find(|&index| {
        if consumed.is_some_and(|consumed| consumed[index]) {
            return false;
        }
        let ptr = unsafe { sqlite3_column_name(raw, index as i32) };
        !ptr.is_null() && unsafe { CStr::from_ptr(ptr) }.to_string_lossy() == name
    })
}

unsafe fn get<'v, 's>(
    strand: &mut Strand<'v, 's>,
    annex: &RowAnnex<'v>,
    stmt_annex: &StatementAnnex<'v>,
    raw: *mut sqlite3_stmt,
    idx: i32,
    out: Slot<'v, '_>,
) -> Result<'v, 's, bool> {
    match &annex.data {
        RowData::Ref(row_epoch) => {
            if *row_epoch != stmt_annex.row_epoch.get() {
                return Err(Error::state_error(
                    strand,
                    "row data invalidated by iterator advancing",
                ));
            }
            unsafe {
                match sqlite3_column_type(raw, idx) {
                    SQLITE_NULL => strand.store(out, Nil),
                    SQLITE_INTEGER => {
                        let val = sqlite3_column_int64(raw, idx);
                        if stmt_annex
                            .bool_columns
                            .get(idx as usize)
                            .is_some_and(|flag| *flag)
                        {
                            strand.store(out, val != 0);
                        } else {
                            strand.store(out, val);
                        }
                    }
                    SQLITE_FLOAT => strand.store(out, sqlite3_column_double(raw, idx)),
                    SQLITE_TEXT => {
                        let ptr = sqlite3_column_text(raw, idx);
                        let len = sqlite3_column_bytes(raw, idx);
                        let bytes = std::slice::from_raw_parts(ptr, len as usize);
                        strand.store(out, String::from_utf8_lossy(bytes).as_ref())
                    }
                    SQLITE_BLOB => {
                        let ptr = sqlite3_column_blob(raw, idx) as *const u8;
                        let len = sqlite3_column_bytes(raw, idx);
                        let bytes = std::slice::from_raw_parts(ptr, len as usize);
                        strand.store(out, bytes);
                    }
                    _ => return Err(Error::runtime(strand, "unsupported sqlite type")),
                }
            };
            Ok(true)
        }
        RowData::Owned(values) => {
            if let Some(value) = values.get(idx as usize) {
                match value {
                    SqliteValue::Null => strand.store(out, Nil),
                    SqliteValue::Bool(b) => strand.store(out, *b),
                    SqliteValue::Integer(i) => strand.store(out, *i),
                    SqliteValue::Real(f) => strand.store(out, *f),
                    SqliteValue::Text(s) => strand.store(out, s.as_str()),
                    SqliteValue::Blob(b) => strand.store(out, b.as_slice()),
                };
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

#[derive(Clone)]
enum SqliteValue {
    Null,
    Bool(bool),
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

unsafe fn column_to_value(
    raw: *mut sqlite3_stmt,
    idx: i32,
    bool_columns: &BitSlice,
) -> SqliteValue {
    unsafe {
        match sqlite3_column_type(raw, idx) {
            SQLITE_NULL => SqliteValue::Null,
            SQLITE_INTEGER => {
                let val = sqlite3_column_int64(raw, idx);
                if bool_columns.get(idx as usize).is_some_and(|flag| *flag) {
                    SqliteValue::Bool(val != 0)
                } else {
                    SqliteValue::Integer(val)
                }
            }
            SQLITE_FLOAT => SqliteValue::Real(sqlite3_column_double(raw, idx)),
            SQLITE_TEXT => {
                let ptr = sqlite3_column_text(raw, idx);
                let len = sqlite3_column_bytes(raw, idx);
                let bytes = std::slice::from_raw_parts(ptr, len as usize);
                SqliteValue::Text(String::from_utf8_lossy(bytes).into_owned())
            }
            SQLITE_BLOB => {
                let ptr = sqlite3_column_blob(raw, idx) as *const u8;
                let len = sqlite3_column_bytes(raw, idx);
                let bytes = std::slice::from_raw_parts(ptr, len as usize);
                SqliteValue::Blob(bytes.to_vec())
            }
            _ => SqliteValue::Null,
        }
    }
}

/// The leftover columns of a row, captured by a rest.
pub(crate) struct RowRest;

pub(crate) struct RowRestAnnex<'v> {
    global: State<'v, Global<'v>>,
    consumed: BitBox,
    view: View,
}

impl<'v> Object<'v> for RowRest {
    const NAME: &'v str = "RowRest";
    const MODULE: &'v str = "sqlite";
    // Slot 0: the row
    const SLOTS: usize = 1;
    type Annex = RowRestAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iterable)
    }

    async fn unpack<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let borrow = this.borrow(strand)?;
        let row = annex
            .global
            .types
            .row
            .cast(Ref::slot::<0>(&borrow))
            .unwrap();
        with_instance!(strand, row, |row| {
            unpack_columns(strand, row, Some(&annex.consumed), annex.view, unpack)
        })
    }

    async fn spread<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let keyed = annex.view == View::Key;
        let borrow = this.borrow(strand)?;
        let row = annex
            .global
            .types
            .row
            .cast(Ref::slot::<0>(&borrow))
            .unwrap();
        with_instance!(strand, row, |row| {
            spread_columns(strand, row, &annex.consumed, keyed, sink)
        })
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let global = annex.global;
        global.types.row_rest_iter.create_with_annex(
            strand,
            RowRestIter,
            RowRestIterAnnex {
                global,
                consumed: annex.consumed.clone(),
                view: annex.view,
                index: Cell::new(0),
            },
            Slot::reborrow(&mut out),
        );
        let borrow = this.borrow(strand)?;
        let iter = global.types.row_rest_iter.cast(&out).unwrap();
        with_instance!(strand, iter, |iter| {
            let mut iter = iter.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<0>(&mut iter), Ref::slot::<0>(&borrow));
        });
        Ok(())
    }
}

/// Iterator over the leftover columns of a [`RowRest`]: name/value pairs, or
/// for a [`View::Pos`] rest, values.
pub(crate) struct RowRestIter;

pub(crate) struct RowRestIterAnnex<'v> {
    global: State<'v, Global<'v>>,
    consumed: BitBox,
    view: View,
    /// The next column to consider
    index: Cell<usize>,
}

impl<'v> Object<'v> for RowRestIter {
    const NAME: &'v str = "RowRestIter";
    const MODULE: &'v str = "sqlite";
    // Slot 0: the row
    const SLOTS: usize = 1;
    type Annex = RowRestIterAnnex<'v>;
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

    async fn spread<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        with_slots!(strand, |mut item| {
            while Self::next(this, strand, Slot::reborrow(&mut item)).await? {
                sink.positional(strand, Slot::reborrow(&mut item))?;
            }
            Ok(())
        })
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let annex = this.annex();
        let borrow = this.borrow(strand)?;
        let row = annex
            .global
            .types
            .row
            .cast(Ref::slot::<0>(&borrow))
            .unwrap();
        with_instance!(strand, row, |row| {
            with_stmt(strand, row, |strand, row_annex, stmt_annex, raw| {
                let count = unsafe { sqlite3_column_count(raw) } as usize;
                let mut index = annex.index.get();
                while index < count && annex.consumed[index] {
                    index += 1;
                }
                if index >= count {
                    annex.index.set(index);
                    return Ok(false);
                }
                with_slots!(strand, |mut key, mut value| {
                    let found = unsafe {
                        get(
                            strand,
                            row_annex,
                            stmt_annex,
                            raw,
                            index as i32,
                            Slot::reborrow(&mut value),
                        )?
                    };
                    debug_assert!(found);
                    if annex.view != View::Pos {
                        let name = unsafe { column_name(raw, index) };
                        strand.intern_sym(&name, Slot::reborrow(&mut key));
                        strand.tuple([&key, &value], out);
                    } else {
                        strand.store(out, &value);
                    }
                    annex.index.set(index + 1);
                    Ok(true)
                })
            })
        })
    }
}
