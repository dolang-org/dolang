use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    hash::Hash,
    marker::PhantomData,
    mem,
    num::NonZero,
    ops::Deref,
};

use crate::{
    gc::{BoxWeak, arena::Arena},
    object::{
        protocol::{GcObj, Header, TypeHandle},
        sym::{SymData, SymObj},
    },
    value::{self, Input, Slot, Value},
    vm::{Alloc, AllocExt, Vm},
};

pub(crate) type Tag = NonZero<u64>;

macro_rules! well_known_symbols {
    {
        $(
            ($variant:ident, $string:literal, $const:ident),
        )*
    } => {
        #[repr(u64)]
        #[derive(Clone, Copy)]
        pub(crate) enum WellKnown {
            _INVALID = 0,
            $(
                $variant,
            )*
            _COUNT,
        }

        $(
            pub(crate) const $const: Tag = NonZero::new(WellKnown::$variant as u64).unwrap();
        )*

        const WELL_KNOWN: [&str; WellKnown::_COUNT as usize] = [
            "<invalid>",
            $(
                $string,
            )*
        ];
    };
}

well_known_symbols! {
    (VerbatimMethod, "(verbatim)", VERBATIM_METHOD),
    (All, "all", ALL),
    (Any, "any", ANY),
    (Abs, "abs", ABS),
    (Add, "add", ADD),
    (Append, "append", APPEND),
    (Backtrace, "backtrace", BACKTRACE),
    (By, "by", BY),
    (Children, "children", CHILDREN),
    (Full, "full", FULL),
    (Id, "id", ID),
    (Info, "info", INFO),
    (Parent, "parent", PARENT),
    (Strand, "strand", STRAND),
    (Cancel, "cancel", CANCEL),
    (CallMethod, "(call)", CALL_METHOD),
    (Chain, "chain", CHAIN),
    (Chunks, "chunks", CHUNKS),
    (Clear, "clear", CLEAR),
    (Close, "close", CLOSE),
    (Count, "count", COUNT),
    (Contains, "contains", CONTAINS),
    (Copy, "copy", COPY),
    (DbgMethod, "(dbg)", DBG_METHOD),
    (Default, "default", DEFAULT),
    (Delete, "delete", DELETE),
    (Dict, "dict", DICT),
    (Diff, "diff", DIFF),
    (Done, "done", DONE),
    (Drain, "drain", DRAIN),
    (Else, "else", ELSE),
    (End, "end", END),
    (EndsWith, "ends_with", ENDS_WITH),
    (Enumerate, "enumerate", ENUMERATE),
    (Extend, "extend", EXTEND),
    (Find, "find", FIND),
    (Flush, "flush", FLUSH),
    (FmtMethod, "(fmt)", FMT_METHOD),
    (Freeze, "freeze", FREEZE),
    (FreezeStr, "freeze_str", FREEZE_STR),
    (Graphemes, "graphemes", GRAPHEMES),
    (Get, "get", GET),
    (Intersect, "intersect", INTERSECT),
    (Io, "io", IO),
    (Iter, "iter", ITER),
    (IterMethod, "(iter)", ITER_METHOD),
    (Insert, "insert", INSERT),
    (InitMethod, "(init)", INIT_METHOD),
    (Join, "join", JOIN),
    (Key, "key", KEY),
    (Keys, "keys", KEYS),
    (Kv, "kv", KV),
    (Len, "len", LEN),
    (Locked, "locked", LOCKED),
    (Limit, "limit", LIMIT),
    (Location, "location", LOCATION),
    (Chomp, "chomp", CHOMP),
    (Scalars, "scalars", SCALARS),
    (ScalarBounds, "scalar_bounds", SCALAR_BOUNDS),
    (GraphemeBounds, "grapheme_bounds", GRAPHEME_BOUNDS),
    (Scalar, "scalar", SCALAR),
    (Crimp, "crimp", CRIMP),
    (Map, "map", MAP),
    (Max, "max", MAX),
    (Min, "min", MIN),
    (Signum, "signum", SIGNUM),
    (Range, "range", RANGE),
    (Round, "round", ROUND),
    (Floor, "floor", FLOOR),
    (Ceil, "ceil", CEIL),
    (Trunc, "trunc", TRUNC),
    (Clamp, "clamp", CLAMP),
    (IsNan, "is_nan", IS_NAN),
    (IsFinite, "is_finite", IS_FINITE),
    (IsInfinite, "is_infinite", IS_INFINITE),
    (IsNormal, "is_normal", IS_NORMAL),
    (IsSubnormal, "is_subnormal", IS_SUBNORMAL),
    (MinConst, "MIN", MIN_CONST),
    (MaxConst, "MAX", MAX_CONST),
    (EpsilonConst, "EPSILON", EPSILON_CONST),
    (InfConst, "INF", INF_CONST),
    (NanConst, "NAN", NAN_CONST),
    (Module, "module", MODULE),
    (Next, "next", NEXT),
    (NextMethod, "(next)", NEXT_METHOD),
    (Values, "values", VALUES),
    (SinkMethod, "(sink)", SINK_METHOD),
    (Sink, "sink", SINK),
    (Pack, "pack", PACK),
    (Pairs, "pairs", PAIRS),
    (Pop, "pop", POP),
    (Premap, "premap", PREMAP),
    (Prelocked, "prelocked", PRELOCKED),
    (Prefilter, "prefilter", PREFILTER),
    (Prechomp, "prechomp", PRECHOMP),
    (Precrimp, "precrimp", PRECRIMP),
    (Put, "put", PUT),
    (PutMethod, "(put)", PUT_METHOD),
    (Push, "push", PUSH),
    (Remove, "remove", REMOVE),
    (Replace, "replace", REPLACE),
    (Read, "read", READ),
    (ReadAll, "read_all", READ_ALL),
    (ReadAllStr, "read_all_str", READ_ALL_STR),
    (ReadSome, "read_some", READ_SOME),
    (Readable, "readable", READABLE),
    (Repeat, "repeat", REPEAT),
    (Receiver, "receiver", RECEIVER),
    (Rfind, "rfind", RFIND),
    (Rsplit, "rsplit", RSPLIT),
    (Reverse, "reverse", REVERSE),
    (Seek, "seek", SEEK),
    (Seekable, "seekable", SEEKABLE),
    (Forkable, "forkable", FORKABLE),
    (Fork, "fork", FORK),
    (Set, "set", SET),
    (Skip, "skip", SKIP),
    (Split, "split", SPLIT),
    (SpreadMethod, "(spread)", SPREAD_METHOD),
    (Start, "start", START),
    (StartsWith, "starts_with", STARTS_WITH),
    (Step, "step", STEP),
    (StrMethod, "(str)", STR_METHOD),
    (Record, "record", RECORD),
    (Struct, "struct", STRUCT),
    (IsSubset, "is_subset", IS_SUBSET),
    (IsSuperset, "is_superset", IS_SUPERSET),
    (Sort, "sort", SORT),
    (Super, "super", SUPER),
    (SymDiff, "sym_diff", SYM_DIFF),
    (TrimEnd, "trim_end", TRIM_END),
    (TrimStart, "trim_start", TRIM_START),
    (Trim, "trim", TRIM),
    (Truncate, "truncate", TRUNCATE),
    (Take, "take", TAKE),
    (Buffer, "buffer", BUFFER),
    (Filter, "filter", FILTER),
    (Field, "field", FIELD),
    (FieldThunk, "field_thunk", FIELD_THUNK),
    (ClassField, "class_field", CLASS_FIELD),
    (ClassFieldThunk, "class_field_thunk", CLASS_FIELD_THUNK),
    (StaticField, "static_field", STATIC_FIELD),
    (Fold, "fold", FOLD),
    (Method, "method", METHOD),
    (Union, "union", UNION),
    (Unpack, "unpack", UNPACK),
    (UnpackMethod, "(unpack)", UNPACK_METHOD),
    (Upper, "upper", UPPER),
    (Lower, "lower", LOWER),
    (Wait, "wait", WAIT),
    (Writable, "writable", WRITABLE),
    (Write, "write", WRITE),
    (WriteSome, "write_some", WRITE_SOME),
    (With, "with", WITH),
    (Without, "without", WITHOUT),
    (WithoutPrefix, "without_prefix", WITHOUT_PREFIX),
    (WithoutSuffix, "without_suffix", WITHOUT_SUFFIX),
    (Zip, "zip", ZIP),
    (AddMethod, "(add)", ADD_METHOD),
    (RaddMethod, "(radd)", RADD_METHOD),
    (SubMethod, "(sub)", SUB_METHOD),
    (RsubMethod, "(rsub)", RSUB_METHOD),
    (MulMethod, "(mul)", MUL_METHOD),
    (RmulMethod, "(rmul)", RMUL_METHOD),
    (DivMethod, "(div)", DIV_METHOD),
    (RdivMethod, "(rdiv)", RDIV_METHOD),
    (EdivMethod, "(ediv)", EDIV_METHOD),
    (RedivMethod, "(rediv)", REDIV_METHOD),
    (ModMethod, "(mod)", MOD_METHOD),
    (RmodMethod, "(rmod)", RMOD_METHOD),
    (BandMethod, "(band)", BAND_METHOD),
    (RbandMethod, "(rband)", RBAND_METHOD),
    (BorMethod, "(bor)", BOR_METHOD),
    (RborMethod, "(rbor)", RBOR_METHOD),
    (BxorMethod, "(bxor)", BXOR_METHOD),
    (RbxorMethod, "(rbxor)", RBXOR_METHOD),
    (ShlMethod, "(shl)", SHL_METHOD),
    (RshlMethod, "(rshl)", RSHL_METHOD),
    (ShrMethod, "(shr)", SHR_METHOD),
    (RshrMethod, "(rshr)", RSHR_METHOD),
    (NegMethod, "(neg)", NEG_METHOD),
    (BnotMethod, "(bnot)", BNOT_METHOD),
    (EqMethod, "(eq)", EQ_METHOD),
    (ReqMethod, "(req)", REQ_METHOD),
    (NeMethod, "(ne)", NE_METHOD),
    (RneMethod, "(rne)", RNE_METHOD),
    (LtMethod, "(lt)", LT_METHOD),
    (BoolMethod, "(bool)", BOOL_METHOD),
    (IndexMethod, "(index)", INDEX_METHOD),
    (AssignMethod, "(assign)", ASSIGN_METHOD),
    (GetMethod, "(get)", GET_METHOD),
    (SetMethod, "(set)", SET_METHOD),
    (HashMethod, "(hash)", HASH_METHOD),
    (FlatMap, "flat_map", FLAT_MAP),
    (Flatten, "flatten", FLATTEN),
    (TakeWhile, "take_while", TAKE_WHILE),
    (SkipWhile, "skip_while", SKIP_WHILE),
    (Batches, "batches", BATCHES),
    (Tuples, "tuples", TUPLES),
    (Windows, "windows", WINDOWS),
    (GroupBy, "group_by", GROUP_BY),
}

/// A symbol
///
/// A per-VM globally unique identifier with an associated
/// name (a string).  Symbols are used to represent:
///
/// - Keys in key/value arguments
/// - Field names in struct-like objects, including exported items in modules
///
/// # Lifetimes
/// - `'v`: VM brand, binding this object to a particular VM
/// - `'a`: scope for which the symbol is valid, which may be shorter than the
///   lifetime of the VM (e.g. until the last code module referencing it is unloaded)
///
/// # Symbol objects
///
/// Allocated symbols are backed by an object which is sometimes exposed as a
/// [`Value`], such as when iterating the contents of a module, or instantiating
/// a symbol dynamically with the `Sym` prelude function.  Such an object can
/// be downcast to this type with [`Value::as_sym`].  This type also implements
/// [`Input`], which implicitly converts it into the underlying object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sym<'v, 'a>(Tag, PhantomData<(&'v mut &'v (), &'a ())>);

impl<'v, 'a> Sym<'v, 'a> {
    pub(crate) unsafe fn into_static_scope_unchecked(self) -> Sym<'v, 'static> {
        Sym(self.0, PhantomData)
    }

    pub(crate) unsafe fn from_tag(tag: Tag) -> Self {
        Self(tag, PhantomData)
    }

    pub(crate) unsafe fn from_obj(obj: &GcObj<'v, SymObj>) -> Self {
        Self(obj.tag(), PhantomData)
    }

    pub(crate) fn tag(self) -> Tag {
        self.0
    }

    pub(crate) const fn well_known(tag: Tag) -> Self {
        if tag.get() >= WellKnown::_COUNT as u64 {
            panic!("invalid well_known")
        }
        Self(tag, PhantomData)
    }

    /// Get name of symbol
    #[inline]
    pub fn as_str(self, vm: &Vm<'v>) -> &'a str {
        vm.name_for_sym(self)
    }
}

impl<'v, 'a> Input<'v> for Sym<'v, 'a> {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: value::private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: stored into the scanned `out` at once
        alloc.store(&mut out, unsafe { Value::from_object(vm.sym_obj(*self)) });
        None
    }
}

pub(crate) struct Table<'v> {
    next: Cell<Tag>,
    by_name: RefCell<HashMap<String, BoxWeak<'v, Header, SymObj>>>,
    by_id: RefCell<HashMap<Tag, BoxWeak<'v, Header, SymObj>>>,
}

impl<'v> Table<'v> {
    pub(crate) fn new(arena: &'v Arena<'v>, vtbl: TypeHandle<'v, SymObj>) -> Self {
        let this = Self {
            next: Cell::new(const { NonZero::new(1).unwrap() }),
            by_name: RefCell::new(HashMap::with_capacity(WELL_KNOWN.len())),
            by_id: RefCell::new(HashMap::with_capacity(WELL_KNOWN.len())),
        };

        for name in WELL_KNOWN[1..].iter() {
            // SAFETY: the well-known symbols are leaked, so they are permanent
            mem::forget(unsafe { this.register(arena, vtbl, name) });
        }

        this
    }

    pub(crate) fn clear(&mut self) {
        if !self.by_id.get_mut().is_empty() {
            for i in 1..WELL_KNOWN.len() {
                unsafe {
                    self.unregister(NonZero::new_unchecked(i as u64));
                }
            }
        }
        self.by_name.get_mut().clear();
        self.by_id.get_mut().clear();
    }

    /// # Safety
    /// The result is loose, as for [`Vm::sym_register_obj`](crate::vm::Vm::sym_register_obj).
    pub(crate) unsafe fn register(
        &self,
        arena: &Arena<'v>,
        vtbl: TypeHandle<'v, SymObj>,
        name: &str,
    ) -> GcObj<'v, SymObj> {
        if let Some(wr) = self.by_name.borrow().get(name)
            && let Some(sr) = wr.upgrade()
        {
            return sr;
        }
        let next = self.next.get();
        self.next
            .set(next.checked_add(1).expect("are you kidding?"));
        // SAFETY: the caller's contract
        let obj = unsafe {
            GcObj::new_imm(
                arena,
                vtbl,
                SymData {
                    tag: next,
                    name: name.to_owned(),
                    private: false,
                },
            )
        };
        self.by_name
            .borrow_mut()
            .insert(name.to_owned(), GcObj::downgrade(&obj));
        self.by_id.borrow_mut().insert(next, GcObj::downgrade(&obj));
        obj
    }

    unsafe fn unregister(&self, tag: Tag) {
        let obj = unsafe { GcObj::from_weak(self.by_id.borrow().get(&tag).unwrap()) };
        mem::drop(obj)
    }

    pub(crate) fn name<'a>(&self, sym: Sym<'v, 'a>) -> &'a str {
        let borrow = self.by_id.borrow();
        let weak = borrow.get(&sym.0).unwrap();
        unsafe {
            let inner = weak.get_unchecked();
            mem::transmute(inner.name.deref())
        }
    }

    /// Whether `sym` is a private-field symbol.
    pub(crate) fn private(&self, sym: Sym<'v, '_>) -> bool {
        let borrow = self.by_id.borrow();
        let weak = borrow.get(&sym.0).unwrap();
        // SAFETY: the `Sym` borrow keeps the symbol alive
        unsafe { weak.get_unchecked().private }
    }

    /// # Safety
    /// The result is a loose owned reference, as for [`Vm::sym_obj`](crate::vm::Vm::sym_obj).
    pub(crate) unsafe fn obj(&self, sym: Sym<'v, '_>) -> GcObj<'v, SymObj> {
        BoxWeak::upgrade(&self.by_id.borrow()[&sym.0]).unwrap()
    }

    /// Register a symbol without inserting into `by_name`, ensuring
    /// it remains globally unique even if another module uses the same name.
    /// Used for private-field symbols loaded from bytecode (`#`-prefixed names).
    /// # Safety
    /// The result is loose, as for [`Vm::sym_register_obj`](crate::vm::Vm::sym_register_obj).
    pub(crate) unsafe fn register_unique(
        &self,
        arena: &Arena<'v>,
        vtbl: TypeHandle<'v, SymObj>,
        name: &str,
    ) -> GcObj<'v, SymObj> {
        let next = self.next.get();
        self.next
            .set(next.checked_add(1).expect("are you kidding?"));
        // SAFETY: the caller's contract
        let obj = unsafe {
            GcObj::new_imm(
                arena,
                vtbl,
                SymData {
                    tag: next,
                    name: name.to_owned(),
                    private: true,
                },
            )
        };
        // Insert into by_id only — NOT by_name — to preserve uniqueness across modules
        self.by_id.borrow_mut().insert(next, GcObj::downgrade(&obj));
        obj
    }

    pub(crate) fn gc(&self) {
        self.by_name
            .borrow_mut()
            .retain(|_, v| v.strong_count() != 0);
        self.by_id.borrow_mut().retain(|_, v| v.strong_count() != 0);
    }
}

impl<'v> Drop for Table<'v> {
    fn drop(&mut self) {
        self.clear()
    }
}
