pub mod fmt;
pub(crate) mod prim;
pub(crate) mod repr;
pub mod view;

use std::{
    borrow::Cow,
    cell::UnsafeCell,
    convert::Into,
    hash::DefaultHasher,
    marker::{PhantomData, PhantomPinned},
    mem::{self, MaybeUninit},
    ops::{ControlFlow, Deref},
    ptr::{self, NonNull},
    result, str,
};

use dolang_util::mono::MonoVec;

use crate::{
    arg::Args,
    error::{Error, ErrorKind, Result, UnwindEntry},
    frame::Frame,
    gc::{self, Base, BaseWeak, Collect, Gc, arena},
    object::{
        self, BoundMethod, backtrace,
        bin::BinObj,
        class::{self, iter_natives},
        interface::{self, InterfaceTag, Request},
        protocol::{
            Delegated, Dispatch, GcObj, Header, Inspect, Protocol, Spread, TypeHandle, Unpack,
        },
        str::StrObj,
    },
    stdlib::fmt as fmt_obj,
    strand::{PinScope, Strand, in_native_frame},
    sym::Sym,
    vm::{Alloc, AllocExt, Vm},
    with_slots,
};

use prim::Prim;
use repr::{Decode, Repr};

enum ValueCmp {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
}

/// Run `$body` in a native frame for `$prim`'s type and `$method`, as the `Protocol` glue
/// does for an object's operation.  With `owning`, `$method` is the method's [`Sym`].
macro_rules! prim_frame {
    ($strand:ident, $prim:expr, $method:expr, $body:expr $(,)?) => {
        in_native_frame!(
            $strand,
            Cow::Borrowed("std"),
            Cow::Borrowed($prim.type_name()),
            Some(Cow::Borrowed($method)),
            $body
        )
    };
    (owning $strand:ident, $prim:expr, $method:expr, $body:expr $(,)?) => {
        in_native_frame!(
            owning $strand,
            Cow::Borrowed("std"),
            Cow::Borrowed($prim.type_name()),
            $method,
            $body
        )
    };
}

/// A binary operator's implementation for two primitives, and the method that names its
/// native frame.
struct PrimOp<'v, 's> {
    method: &'static str,
    apply: fn(&Prim, &mut Strand<'v, 's>, &Prim) -> Result<'v, 's, Prim>,
}

/// Add the backtrace entry of `prim`'s native frame for `method` to `res`'s error, if the
/// operation links.  An operation between primitives never re-enters, so it needs only
/// the entry, not a frame.
#[inline]
fn prim_frame_entry<'v, 's, R>(
    strand: &mut Strand<'v, 's>,
    prim: &Prim,
    method: &'static str,
    res: Result<'v, 's, R>,
) -> Result<'v, 's, R> {
    res.map_err(|mut err| {
        if strand.links_frame() {
            let entry = UnwindEntry::Native {
                module: Cow::Borrowed("std"),
                receiver: Cow::Borrowed(prim.type_name()),
                method: Some(Cow::Borrowed(method)),
            };
            err.push_backtrace(strand, entry);
        }
        err
    })
}
use view::{
    Array, Bin, Dict, Fmt, FmtParam, FmtValue, ObjectView, Range, Set, Str, Struct, Tuple, View,
};

use self::fmt::{Format, Spec};

/// Run a block with the bytes of a `Bin` or `Str` value pinned for its duration.
///
/// Invoke as `with_u8_slice!(strand, value, |bytes| body)`.  Evaluates to `Some` of the
/// body's value, or `None` without running the body if `value` is neither.  The body runs
/// inline, as for [`with_slots!`](crate::with_slots).
macro_rules! with_u8_slice {
    ($strand:ident, $value:expr, |$bytes:pat_param| $body:expr) => {{
        let value = &$value;
        let scope = $crate::strand::PinScope;
        // Safety: `scope` is a local of this block
        #[allow(unused_unsafe)]
        match unsafe { value.scoped_u8_slice($strand.vm(), &scope) } {
            Some($bytes) => Some($body),
            None => None,
        }
    }};
}
pub(crate) use with_u8_slice;

pub(crate) enum Case<'v, 'a> {
    Prim(Prim),
    Object(&'a gc::Base<'v, Header>),
}

/// Do value.
///
/// Represents a value in Do.  Owned instances of this type are not acquirable
/// directly in order to guarantee that all live Do values are trackable by
/// the garbage collector.  A [`Slot`] is the usual way to receive or store an
/// owned value temporarily.  For holding a value long-term, use a [`Root`]
/// or the [`Object::SLOTS`](crate::object::native::Object::SLOTS) mechanism.
///
/// A value is `!Unpin`, so a pinned value can't be moved by safe code. Moving one
/// between collector scans is otherwise fine.
#[repr(transparent)]
pub struct Value<'v>(Repr, PhantomData<(&'v mut &'v (), PhantomPinned)>);

/// Growable binary buffer that can be finalized directly into a Do `Bin` or `Str`.
///
/// This is useful when bytes arrive incrementally and an intermediate
/// allocation would otherwise be needed before constructing a Do value.
pub struct BinEmbryo<'v> {
    embryo: Option<gc::Embryo<'v, Header, BinObj>>,
}

/// Growable UTF-8 buffer that can be finalized directly into a Do `Str`.
///
/// Safe methods on this type preserve the invariant that the initialized prefix
/// is valid UTF-8. The unsafe spare-capacity/advance path may be used when the
/// caller can uphold that invariant manually.
pub struct StrEmbryo<'v> {
    embryo: Option<gc::Embryo<'v, Header, BinObj>>,
}

unsafe impl<'v> Collect for Value<'v> {
    const CYCLIC: bool = true;
    type Annex = ();

    fn accept(&self, visit: &mut dyn arena::Visit) -> ControlFlow<()> {
        match self.0.decode() {
            Decode::Prim(_) => ControlFlow::Continue(()),
            Decode::Object(raw) => visit.visit(raw.cast()),
        }
    }

    fn clear(&mut self) {
        *self = Value::NIL;
    }
}

impl<'v> Value<'v> {
    pub(crate) const NIL: Self = Self(Repr::NIL, PhantomData);
    pub(crate) const FALSE: Self = Self(Repr::FALSE, PhantomData);
    pub(crate) const TRUE: Self = Self(Repr::TRUE, PhantomData);

    /// Compare representations without invoking Do equality methods.
    pub fn repr_eq(&self, other: &Value<'v>) -> bool {
        self.0 == other.0
    }

    /// Hash the representation, consistently with [`repr_eq`](Self::repr_eq).
    pub(crate) fn repr_hash(&self, hasher: &mut impl std::hash::Hasher) {
        std::hash::Hash::hash(&self.0, hasher);
    }

    /// Compare against an object by identity, without taking a reference to it.
    pub(crate) fn repr_eq_obj<T: arena::Upcast<arena::Header>>(&self, other: NonNull<T>) -> bool {
        match self.0.decode() {
            Decode::Object(ptr) => ptr.cast::<u8>() == other.cast::<u8>(),
            Decode::Prim(_) => false,
        }
    }

    /// Duplicate the value, taking a new reference to its object if it has one.
    ///
    /// Safe code copies a value by passing `&value` as an [`Input`] instead.
    ///
    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn dup(&self) -> Self {
        match self.case() {
            // SAFETY: the handle is forgotten at once; its count backs the returned
            // value, whose looseness the caller takes over
            Case::Object(base) => mem::forget(unsafe { base.dup() }),
            Case::Prim(_) => (),
        }
        Self(self.0.clone(), PhantomData)
    }

    #[expect(dead_code)]
    pub(crate) fn downgrade(&self) -> Weak<'v> {
        Weak::from_value(self)
    }

    pub(crate) fn from_bool(value: bool) -> Self {
        if value { Value::TRUE } else { Value::FALSE }
    }

    /// An `int` small enough to be immediate on every target, so nothing is allocated.
    #[inline]
    pub(crate) fn from_i16(value: i16) -> Self {
        const {
            assert!(
                i16::MIN as i64 >= repr::IMIN && i16::MAX as i64 <= repr::IMAX,
                "every i16 is immediate"
            )
        };
        Self(
            Repr::from_i64(value.into()).expect("immediate"),
            PhantomData,
        )
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn from_str(vm: &Vm<'v>, value: &str) -> Self {
        // SAFETY: the caller takes over the result's looseness
        unsafe {
            Self::from_object(gc::Base::upcast(gc::Base::from_str(
                vm.arena(),
                Header::new(vm.arena(), vm.builtin_types().str.vtbl),
                StrObj,
                value,
            )))
        }
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn from_u8_slice(vm: &Vm<'v>, value: &[u8]) -> Self {
        // SAFETY: the caller takes over the result's looseness
        unsafe {
            Self::from_object(gc::Base::upcast(gc::Base::from_bytes(
                vm.arena(),
                Header::new(vm.arena(), vm.builtin_types().bin.vtbl),
                BinObj,
                value,
            )))
        }
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn from_object<T: ?Sized + Protocol<'v>>(value: GcObj<'v, T>) -> Self {
        Self(Repr::from_object(value), PhantomData)
    }

    /// # Safety
    /// `header` must point to a live, pinned object in this VM. The result is a loose owned
    /// reference that must move straight into a scanned location.
    pub(crate) unsafe fn from_header(header: NonNull<crate::object::protocol::Header>) -> Self {
        unsafe { header.cast::<crate::gc::arena::Header>().as_ref().retain() };
        Self(Repr::from_header(header), PhantomData)
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    #[inline]
    pub(crate) unsafe fn from_input(alloc: &mut dyn Alloc<'v>, mut input: impl Input<'v>) -> Self {
        unsafe { Self::from_input_inner(alloc, &mut input) }
    }

    unsafe fn from_input_inner(alloc: &mut dyn Alloc<'v>, input: &mut dyn Input<'v>) -> Self {
        let mut value = Value::NIL;
        // Safety: an input allocates at most once, to produce the value it writes, so
        // nothing allocates after the write; see `Slot::new`.
        input.input_take(
            alloc,
            unsafe { Slot::new(NonNull::from(&mut value)) },
            private::Sealed,
        );
        value
    }

    /// Tests whether this value is an instance of a type, following nominal
    /// supertypes as the `isa` operator does.
    #[inline]
    pub fn is_instance_of(&self, strand: &mut Strand<'v, '_>, mut input: impl Input<'v>) -> bool {
        self.is_instance_of_inner(strand, &mut input)
    }

    fn is_instance_of_inner(&self, strand: &mut Strand<'v, '_>, input: &mut dyn Input<'v>) -> bool {
        with_slots!(strand, |mut self_ty, mut ty| {
            self.op_type(strand, Slot::reborrow(&mut self_ty));
            strand.store(&mut ty, input);
            self_ty.op_subtype(strand, &ty)
        })
    }

    /// Queries this value for the Rust interface named by `K`, lending it to `consumer`
    /// if a provider offers it.
    ///
    /// Raises an [unsupported](crate::error::ErrorKind::Unsupported) error if nothing
    /// provides the interface, so a consumer with a fallback can test for that kind and
    /// propagate any other error from the provider or `consumer`.
    pub fn query<'s, K: InterfaceTag, R>(
        &self,
        strand: &mut Strand<'v, 's>,
        consumer: impl for<'a> FnOnce(
            &mut Strand<'v, 's>,
            &mut K::Interface<'v, 'a>,
        ) -> Result<'v, 's, R>,
    ) -> Result<'v, 's, R> {
        interface::query::<K, R>(self, strand, consumer)
    }

    pub(crate) fn case(&self) -> Case<'v, '_> {
        unsafe {
            match self.0.decode() {
                Decode::Prim(prim) => Case::Prim(prim),
                // SAFETY: an object `Value` is exactly a `Base` pointer: its tag is zero
                // and both are transparent
                Decode::Object(_) => {
                    Case::Object(&*ptr::from_ref(self).cast::<gc::Base<'v, Header>>())
                }
            }
        }
    }

    pub(crate) fn take(&mut self) -> Self {
        mem::replace(self, Value::NIL)
    }

    pub(crate) fn accept(&self, visit: &mut dyn arena::Visit) -> ControlFlow<()> {
        match self.0.decode() {
            Decode::Prim(_) => ControlFlow::Continue(()),
            Decode::Object(raw) => visit.visit(raw.cast()),
        }
    }

    /// Continues the current logical operation, adding no backtrace frame of its own
    /// unless one has just started; [`Value::call`] starts one.
    #[doc(hidden)]
    pub async fn op_call<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_call(strand, args, out).await,
            Case::Prim(o) => prim_frame!(
                strand,
                o,
                "(call)",
                Err(Error::type_error(strand, "call not supported"))
            ),
        }
    }

    /// Continues the current logical operation, adding no backtrace frame of its own
    /// unless one has just started; [`Value::method`] starts one.
    #[doc(hidden)]
    pub async fn op_mcall<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_mcall(strand, method, args, out).await,
            Case::Prim(prim) => {
                prim_frame!(owning strand, prim, method, prim.op_mcall(strand, method, args, out))
            }
        }
    }

    /// Call `method` as this type's own instance implementation on the instance `args`
    /// begins with; see [`Protocol::op_tcall`]
    pub(crate) async fn op_tcall<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_tcall(strand, method, args, out).await,
            Case::Prim(_) => Err(Error::type_error(strand, "not a type")),
        }
    }

    pub(crate) fn op_fill<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_fill(strand, type_obj, native),
            _ => Err(Error::type_error(strand, "fill not supported")),
        }
    }

    /// The [`ErrorKind`] a native [`object::native::Object`] type declared for
    /// its instances, via an `std` error variant among its nominal supertypes.
    ///
    /// Such a type has its own representation and so cannot carry a boxed error
    /// the way a Do subclass of an error variant does; this is how it answers
    /// the classification half of the error interface instead.
    pub(crate) fn declared_error_kind(&self, vm: &Vm<'v>) -> Option<ErrorKind> {
        let Case::Object(o) = self.case() else {
            return None;
        };
        let vtbl: *const object::protocol::Vtbl<'v> = unsafe { o.header().vtbl() };
        vm.error_kind_vtbls
            .iter()
            .find(|candidate| ptr::eq(candidate.as_ptr().cast_const().cast(), vtbl))
            .and_then(|candidate| unsafe { candidate.as_ref() }.error_kind)
    }

    pub(crate) fn downcast_ref<T: ?Sized + Protocol<'v>>(
        &self,
        handle: TypeHandle<'v, T>,
    ) -> Option<&GcObj<'v, T>> {
        match self.case() {
            Case::Object(o) => {
                if ptr::eq(
                    unsafe { o.header().vtbl() } as *const _,
                    handle.vtbl() as *const _,
                ) {
                    // SAFETY: the vtbl identifies the object's type, and `Base` is a
                    // transparent pointer
                    Some(unsafe { &*ptr::from_ref(o).cast::<GcObj<'v, T>>() })
                } else {
                    None
                }
            }
            Case::Prim(_) => None,
        }
    }

    /// Downcast `self` to the native type `T`, looking through [`ClassInstance`](crate::object::class::ClassInstance) native
    /// slots when a direct downcast fails.
    ///
    /// Tries [`Value::downcast_ref`] on `self` directly first.  If that returns [`None`]
    /// and `self` is a [`ClassInstance`](crate::object::class::ClassInstance), tries [`Value::downcast_ref`] against each
    /// initialized native slot in turn, returning the first match.
    pub(crate) fn downcast_native<'a, T: ?Sized + Protocol<'v>>(
        &'a self,
        vm: &Vm<'v>,
        vtbl: TypeHandle<'v, T>,
    ) -> Option<&'a GcObj<'v, T>> {
        self.downcast_native_with(vm.builtin_types().class_instance, vtbl)
    }

    /// [`Value::downcast_native`] against a pre-obtained [`ClassInstance`](crate::object::class::ClassInstance) type handle.
    ///
    /// Handles are plain vtable pointers, so a caller that has one cached (such as
    /// [`Type`](crate::object::native::Type)) can look through subclass slots without holding a
    /// [`Vm`] reference — which matters in contexts where none exists, such as
    /// [`Object::finalize`](crate::object::native::Object::finalize).
    pub(crate) fn downcast_native_with<'a, T: ?Sized + Protocol<'v>>(
        &'a self,
        class_instance: TypeHandle<'v, class::ClassInstance<'v>>,
        vtbl: TypeHandle<'v, T>,
    ) -> Option<&'a GcObj<'v, T>> {
        if let Some(borrow) = self.downcast_ref(vtbl) {
            return Some(borrow);
        }
        let ci_borrow = self.downcast_ref(class_instance)?;
        for slot_val in iter_natives(ci_borrow) {
            if let Some(borrow) = slot_val.downcast_ref(vtbl) {
                return Some(borrow);
            }
        }
        None
    }

    pub(crate) fn op_verbatim<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Prim(prim) => crate::fmt!(strand, w, "{}", prim),
            Case::Object(o) => o.op_verbatim(strand, w),
        }
    }

    pub(crate) fn op_display<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Prim(prim) => crate::fmt!(strand, w, "{}", prim),
            Case::Object(o) => o.op_display(strand, w),
        }
    }

    pub(crate) fn op_type<'a, 's>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, 'a>) {
        match self.case() {
            Case::Prim(prim) => {
                let builtin = strand.singletons();
                let ty = match prim {
                    Prim::Nil => &builtin.nil,
                    Prim::Int(_) => &builtin.int,
                    Prim::F64(_) => &builtin.float,
                    Prim::Bool(_) => &builtin.bool,
                };
                strand.store(out, ty)
            }
            Case::Object(o) => o.op_type(strand, out),
        }
    }

    pub(crate) fn op_subtype<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        supertype: &Value<'v>,
    ) -> bool {
        match self.case() {
            Case::Prim(prim) => {
                // Primitives are only subtypes of themselves
                let self_type = match prim {
                    Prim::Nil => &strand.singletons().nil,
                    Prim::Int(_) => &strand.singletons().int,
                    Prim::F64(_) => &strand.singletons().float,
                    Prim::Bool(_) => &strand.singletons().bool,
                };
                self_type.eq(strand, supertype).unwrap_or(false)
            }
            Case::Object(o) => o.op_subtype(strand, supertype),
        }
    }

    pub(crate) fn op_inspect(&self, vm: &Vm<'v>) -> Option<Inspect<'v, '_>> {
        match self.case() {
            Case::Prim(_) => None,
            Case::Object(o) => o.op_inspect(vm),
        }
    }

    pub(crate) fn op_debug<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Prim(prim) => crate::fmt!(strand, w, "{}", prim),
            Case::Object(o) => o.op_debug(strand, w),
        }
    }

    pub(crate) fn op_fmt<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Prim(prim) => fmt::format_prim(prim, strand, spec, w),
            Case::Object(object) => object.op_fmt(strand, spec, w),
        }
    }

    pub(crate) fn to_prim<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, Prim> {
        match &self.case() {
            Case::Prim(p) => Ok(*p),
            Case::Object(_) => {
                let bt = strand.builtin_types();
                let vtbl_int = bt.int;
                let vtbl_f64 = bt.f64;
                let vtbl_vint = bt.verbatim_int;
                let vtbl_vf64 = bt.verbatim_f64;
                let vtbl_ci = bt.class_instance;
                // Direct downcasts for the four boxed primitive types.
                if let Some(b) = self.downcast_ref(vtbl_int) {
                    return Ok(b.read(|p| *p.get()).into());
                }
                if let Some(b) = self.downcast_ref(vtbl_f64) {
                    return Ok(b.read(|p| *p.get()).into());
                }
                if let Some(b) = self.downcast_ref(vtbl_vint) {
                    return Ok(b.read(|p| p.get().value).into());
                }
                if let Some(b) = self.downcast_ref(vtbl_vf64) {
                    return Ok(b.read(|p| p.get().value).into());
                }
                // For ClassInstance subclasses of numeric types, check each native slot.
                // int/int::Verbatim share a type object (Int), as do f64/float::Verbatim
                // (Float), so both verbatim and non-verbatim may appear in the same slot.
                if let Some(ci) = self.downcast_ref(vtbl_ci) {
                    for slot_val in iter_natives(ci) {
                        match slot_val.case() {
                            Case::Prim(p) => return Ok(p),
                            Case::Object(_) => {
                                if let Some(b) = slot_val.downcast_ref(vtbl_int) {
                                    return Ok(b.read(|p| *p.get()).into());
                                }
                                if let Some(b) = slot_val.downcast_ref(vtbl_f64) {
                                    return Ok(b.read(|p| *p.get()).into());
                                }
                                if let Some(b) = slot_val.downcast_ref(vtbl_vint) {
                                    return Ok(b.read(|p| p.get().value).into());
                                }
                                if let Some(b) = slot_val.downcast_ref(vtbl_vf64) {
                                    return Ok(b.read(|p| p.get().value).into());
                                }
                            }
                        }
                    }
                }
                Err(Error::type_error(strand, "not a primitive type"))
            }
        }
    }

    pub(crate) fn op_neg<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match &self.case() {
            Case::Prim(prim) => {
                let value = prim.op_neg(strand);
                let value = prim_frame_entry(strand, prim, "(neg)", value)?;
                strand.store(out, value);
                Ok(())
            }
            Case::Object(object) => object.op_neg(strand, out),
        }
    }

    pub(crate) fn op_not<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let value = !self.op_bool(strand)?;
        strand.store(out, value);
        Ok(())
    }

    pub(crate) fn op_bnot<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match &self.case() {
            Case::Prim(prim) => {
                let value = prim.op_bnot(strand);
                let value = prim_frame_entry(strand, prim, "(bnot)", value)?;
                strand.store(out, value);
                Ok(())
            }
            Case::Object(object) => object.op_bnot(strand, out),
        }
    }

    fn binop<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        prim: PrimOp<'v, 's>,
        lobj: for<'b, 'c> fn(
            &'b gc::Base<'v, Header>,
            &'b mut Strand<'v, 's>,
            &Value<'v>,
            Slot<'v, 'c>,
        ) -> Result<'v, 's, ()>,
        robj: for<'b, 'c> fn(
            &'a gc::Base<'v, Header>,
            &'b mut Strand<'v, 's>,
            &Value<'v>,
            Slot<'v, 'c>,
        ) -> Result<'v, 's, ()>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let res = match match (self.case(), other.case()) {
            // Both primitives: dispatch to primitive handler
            (Case::Prim(left), Case::Prim(right)) => (prim.apply)(&left, strand, &right).map(|v| {
                strand.store(out, v);
            }),
            // Object only on left: dispatch to left object handler
            (Case::Object(left), Case::Prim(_)) => lobj(left, strand, other, out),
            // Object only on right: dispatch to right object handler
            (Case::Prim(_), Case::Object(right)) => robj(right, strand, self, out),
            // Object on both sides: try left object handler, fall back to right if unsupported
            (Case::Object(left), Case::Object(right)) => {
                match lobj(left, strand, other, Slot::reborrow(&mut out)) {
                    Err(err) if err.kind() == ErrorKind::Unsupported => {
                        robj(right, strand, self, out)
                    }
                    other => other,
                }
            }
        } {
            Err(err) if err.kind() == ErrorKind::Unsupported => {
                Err(Error::type_error(strand, "no overload available"))
            }
            other => other,
        };
        match (self.case(), other.case()) {
            (Case::Prim(left), Case::Prim(_)) => prim_frame_entry(strand, &left, prim.method, res),
            _ => res,
        }
    }

    // Dispatch on this operand only. Abstract reflected defaults use these
    // methods to call the forward operation without reflecting back.
    fn binop_direct<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        op: for<'a, 'b> fn(
            &'a gc::Base<'v, Header>,
            &mut Strand<'v, 's>,
            &Value<'v>,
            Slot<'v, 'b>,
        ) -> Result<'v, 's, ()>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(this) => op(this, strand, other, out),
            Case::Prim(_) => Err(Error::unsupported(strand, "operator")),
        }
    }

    pub(crate) fn op_eq_direct<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop_direct(
            strand,
            other,
            |this, strand, other, out| this.op_eq(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_ne_direct<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop_direct(
            strand,
            other,
            |this, strand, other, out| this.op_ne(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_band<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(band)",
                apply: Prim::op_band,
            },
            |this, strand, other, out| this.op_band(strand, other, out),
            |this, strand, other, out| this.op_rband(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_bor<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(bor)",
                apply: Prim::op_bor,
            },
            |this, strand, other, out| this.op_bor(strand, other, out),
            |this, strand, other, out| this.op_rbor(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_bxor<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(bxor)",
                apply: Prim::op_bxor,
            },
            |this, strand, other, out| this.op_bxor(strand, other, out),
            |this, strand, other, out| this.op_rbxor(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_shl<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(shl)",
                apply: Prim::op_shl,
            },
            |this, strand, other, out| this.op_shl(strand, other, out),
            |this, strand, other, out| this.op_rshl(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_shr<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(shr)",
                apply: Prim::op_shr,
            },
            |this, strand, other, out| this.op_shr(strand, other, out),
            |this, strand, other, out| this.op_rshr(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_add<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(add)",
                apply: Prim::op_add,
            },
            |this, strand, other, out| this.op_add(strand, other, out),
            |this, strand, other, out| this.op_radd(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_sub<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(sub)",
                apply: Prim::op_sub,
            },
            |this, strand, other, out| this.op_sub(strand, other, out),
            |this, strand, other, out| this.op_rsub(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_mul<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(mul)",
                apply: Prim::op_mul,
            },
            |this, strand, other, out| this.op_mul(strand, other, out),
            |this, strand, other, out| this.op_rmul(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_div<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(div)",
                apply: Prim::op_div,
            },
            |this, strand, other, out| this.op_div(strand, other, out),
            |this, strand, other, out| this.op_rdiv(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_ediv<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(ediv)",
                apply: Prim::op_ediv,
            },
            |this, strand, other, out| this.op_ediv(strand, other, out),
            |this, strand, other, out| this.op_rediv(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_mod<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(mod)",
                apply: Prim::op_mod,
            },
            |this, strand, other, out| this.op_mod(strand, other, out),
            |this, strand, other, out| this.op_rmod(strand, other, out),
            out,
        )
    }

    // Reverse operations: receiver is the right operand, argument is the left operand

    pub(crate) fn op_radd<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(radd)",
                apply: Prim::op_add,
            },
            |this, strand, other, out| this.op_radd(strand, other, out),
            |this, strand, other, out| this.op_add(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rmul<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rmul)",
                apply: Prim::op_mul,
            },
            |this, strand, other, out| this.op_rmul(strand, other, out),
            |this, strand, other, out| this.op_mul(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rband<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rband)",
                apply: Prim::op_band,
            },
            |this, strand, other, out| this.op_rband(strand, other, out),
            |this, strand, other, out| this.op_band(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rbor<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rbor)",
                apply: Prim::op_bor,
            },
            |this, strand, other, out| this.op_rbor(strand, other, out),
            |this, strand, other, out| this.op_bor(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rbxor<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rbxor)",
                apply: Prim::op_bxor,
            },
            |this, strand, other, out| this.op_rbxor(strand, other, out),
            |this, strand, other, out| this.op_bxor(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rshl<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rshl)",
                apply: |left, strand, right| right.op_shl(strand, left),
            },
            |this, strand, other, out| this.op_rshl(strand, other, out),
            |this, strand, other, out| this.op_shl(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rshr<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rshr)",
                apply: |left, strand, right| right.op_shr(strand, left),
            },
            |this, strand, other, out| this.op_rshr(strand, other, out),
            |this, strand, other, out| this.op_shr(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rsub<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rsub)",
                apply: Prim::op_rsub,
            },
            |this, strand, other, out| this.op_rsub(strand, other, out),
            |this, strand, other, out| this.op_sub(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rdiv<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rdiv)",
                apply: Prim::op_rdiv,
            },
            |this, strand, other, out| this.op_rdiv(strand, other, out),
            |this, strand, other, out| this.op_div(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rediv<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rediv)",
                apply: Prim::op_rediv,
            },
            |this, strand, other, out| this.op_rediv(strand, other, out),
            |this, strand, other, out| this.op_ediv(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_rmod<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(rmod)",
                apply: Prim::op_rmod,
            },
            |this, strand, other, out| this.op_rmod(strand, other, out),
            |this, strand, other, out| this.op_mod(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_eq<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let result = match (self.case(), other.case()) {
            (Case::Prim(left), Case::Prim(right)) => {
                let flag = left.op_eq(strand, &right);
                strand.store(&mut out, flag);
                Ok(())
            }
            (Case::Object(left), Case::Prim(_)) => {
                left.op_eq(strand, other, Slot::reborrow(&mut out))
            }
            (Case::Prim(_), Case::Object(right)) => {
                right.op_req(strand, self, Slot::reborrow(&mut out))
            }
            (Case::Object(left), Case::Object(right)) => {
                match left.op_eq(strand, other, Slot::reborrow(&mut out)) {
                    Err(error) if error.kind() == ErrorKind::Unsupported => {
                        right.op_req(strand, self, Slot::reborrow(&mut out))
                    }
                    result => result,
                }
            }
        };
        match result {
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                strand.store(&mut out, Value::from_bool(self.repr_eq(other)));
                Ok(())
            }
            result => result,
        }
    }

    pub(crate) fn op_req<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let result = match (self.case(), other.case()) {
            (Case::Prim(left), Case::Prim(right)) => {
                let flag = left.op_eq(strand, &right);
                strand.store(&mut out, flag);
                Ok(())
            }
            (Case::Object(left), Case::Prim(_)) => {
                left.op_req(strand, other, Slot::reborrow(&mut out))
            }
            (Case::Prim(_), Case::Object(right)) => {
                right.op_eq(strand, self, Slot::reborrow(&mut out))
            }
            (Case::Object(left), Case::Object(right)) => {
                match left.op_req(strand, other, Slot::reborrow(&mut out)) {
                    Err(error) if error.kind() == ErrorKind::Unsupported => {
                        right.op_eq(strand, self, Slot::reborrow(&mut out))
                    }
                    result => result,
                }
            }
        };
        match result {
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                strand.store(&mut out, Value::from_bool(self.repr_eq(other)));
                Ok(())
            }
            result => result,
        }
    }

    pub(crate) fn op_ne<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let result = match (self.case(), other.case()) {
            (Case::Prim(left), Case::Prim(right)) => {
                let flag = left.op_ne(strand, &right);
                strand.store(&mut out, flag);
                Ok(())
            }
            (Case::Object(left), Case::Prim(_)) => {
                left.op_ne(strand, other, Slot::reborrow(&mut out))
            }
            (Case::Prim(_), Case::Object(right)) => {
                right.op_rne(strand, self, Slot::reborrow(&mut out))
            }
            (Case::Object(left), Case::Object(right)) => {
                match left.op_ne(strand, other, Slot::reborrow(&mut out)) {
                    Err(error) if error.kind() == ErrorKind::Unsupported => {
                        right.op_rne(strand, self, Slot::reborrow(&mut out))
                    }
                    result => result,
                }
            }
        };
        match result {
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                strand.store(&mut out, Value::from_bool(!self.repr_eq(other)));
                Ok(())
            }
            result => result,
        }
    }

    pub(crate) fn op_rne<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let result = match (self.case(), other.case()) {
            (Case::Prim(left), Case::Prim(right)) => {
                let flag = left.op_ne(strand, &right);
                strand.store(&mut out, flag);
                Ok(())
            }
            (Case::Object(left), Case::Prim(_)) => {
                left.op_rne(strand, other, Slot::reborrow(&mut out))
            }
            (Case::Prim(_), Case::Object(right)) => {
                right.op_ne(strand, self, Slot::reborrow(&mut out))
            }
            (Case::Object(left), Case::Object(right)) => {
                match left.op_rne(strand, other, Slot::reborrow(&mut out)) {
                    Err(error) if error.kind() == ErrorKind::Unsupported => {
                        right.op_ne(strand, self, Slot::reborrow(&mut out))
                    }
                    result => result,
                }
            }
        };
        match result {
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                strand.store(&mut out, Value::from_bool(!self.repr_eq(other)));
                Ok(())
            }
            result => result,
        }
    }

    // Dispatch only to this operand: reflected comparison defaults must not
    // retry the original operand when the reversed operation is unsupported.
    pub(crate) fn op_lt_direct<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(this) => this.op_lt(strand, other, out),
            Case::Prim(this) => {
                let value = other
                    .to_prim(strand)
                    .and_then(|other| this.op_lt(strand, &other));
                let value = prim_frame_entry(strand, &this, "(lt)", value)?;
                strand.store(out, value);
                Ok(())
            }
        }
    }

    pub(crate) fn op_lte_direct<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(this) => this.op_lte(strand, other, out),
            Case::Prim(this) => {
                let value = other
                    .to_prim(strand)
                    .and_then(|other| this.op_lte(strand, &other));
                let value = prim_frame_entry(strand, &this, "(lte)", value)?;
                strand.store(out, value);
                Ok(())
            }
        }
    }

    pub(crate) fn op_lt<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(lt)",
                apply: Prim::op_lt,
            },
            |this, strand, other, out| this.op_lt(strand, other, out),
            |this, strand, other, out| this.op_gt(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_gt<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(gt)",
                apply: Prim::op_gt,
            },
            |this, strand, other, out| this.op_gt(strand, other, out),
            |this, strand, other, out| this.op_lt(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_lte<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(lte)",
                apply: Prim::op_lte,
            },
            |this, strand, other, out| this.op_lte(strand, other, out),
            |this, strand, other, out| this.op_gte(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_gte<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &'a Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        self.binop(
            strand,
            other,
            PrimOp {
                method: "(gte)",
                apply: Prim::op_gte,
            },
            |this, strand, other, out| this.op_gte(strand, other, out),
            |this, strand, other, out| this.op_lte(strand, other, out),
            out,
        )
    }

    pub(crate) fn op_bool<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, bool> {
        match &self.case() {
            Case::Prim(p) => Ok(p.op_bool(strand)),
            Case::Object(o) => o.op_bool(strand),
        }
    }

    pub(crate) fn op_get<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_get(strand, field, out),
            Case::Prim(prim) => {
                prim_frame!(strand, prim, "(get)", prim.op_get(self, strand, field, out))
            }
        }
    }

    pub(crate) fn op_set<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_set(strand, field, value),
            Case::Prim(prim) => {
                prim_frame!(
                    strand,
                    prim,
                    "(set)",
                    Err(Error::type_error(strand, "field set not supported"))
                )
            }
        }
    }

    pub(crate) fn op_index<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_index(strand, index, out),
            Case::Prim(prim) => {
                prim_frame!(
                    strand,
                    prim,
                    "(index)",
                    Err(Error::type_error(strand, "indexing not supported"))
                )
            }
        }
    }

    pub(crate) fn op_assign<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_assign(strand, index, value),
            Case::Prim(prim) => {
                prim_frame!(
                    strand,
                    prim,
                    "(assign)",
                    Err(Error::type_error(strand, "index assignment not supported"))
                )
            }
        }
    }

    pub(crate) fn op_hash<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Prim(prim) => {
                prim.op_hash(strand, hasher);
                Ok(())
            }
            Case::Object(o) => o.op_hash(strand, hasher),
        }
    }

    pub(crate) async fn op_next<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, bool> {
        match self.case() {
            Case::Object(o) => o.op_next(strand, out).await,
            Case::Prim(prim) => prim_frame!(
                strand,
                prim,
                "(next)",
                Err(Error::type_error(
                    strand,
                    "iteration protocol not supported"
                ))
            ),
        }
    }

    pub(crate) async fn op_put<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_put(strand, item).await,
            Case::Prim(prim) => prim_frame!(
                strand,
                prim,
                "(put)",
                Err(Error::type_error(strand, "sink protocol not supported"))
            ),
        }
    }

    pub(crate) async fn op_iter<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_iter(strand, out).await,
            Case::Prim(prim) => prim_frame!(
                strand,
                prim,
                "(iter)",
                Err(Error::type_error(
                    strand,
                    "iteration protocol not supported"
                ))
            ),
        }
    }

    pub(crate) async fn op_sink<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_sink(strand, out).await,
            Case::Prim(prim) => prim_frame!(
                strand,
                prim,
                "(sink)",
                Err(Error::type_error(strand, "sink protocol not supported"))
            ),
        }
    }

    pub(crate) async fn op_spread<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_spread(strand, sink).await,
            Case::Prim(prim) => prim_frame!(
                strand,
                prim,
                "(spread)",
                Err(Error::type_error(
                    strand,
                    "spreading protocol not supported"
                ))
            ),
        }
    }

    pub(crate) async fn op_unpack<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.case() {
            Case::Object(o) => o.op_unpack(strand, unpack).await,
            Case::Prim(prim) => prim_frame!(
                strand,
                prim,
                "(unpack)",
                Err(Error::cannot_unpack(strand, self))
            ),
        }
    }

    pub(crate) fn to_index<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, usize> {
        self.to_prim(strand)?.to_index(strand)
    }

    /// Writes the verbatim representation of this value to `format`.
    #[inline]
    pub fn verbatim<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        format: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_verbatim(strand, format)
    }

    /// Writes the human-readable representation of this value to `format`.
    #[inline]
    pub fn display<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        format: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_display(strand, format)
    }

    /// Writes the debug representation of this value to `format`.
    #[inline]
    pub fn debug<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        format: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_debug(strand, format)
    }

    /// Feeds this value's hash to `hasher`.
    #[inline]
    pub(crate) fn hash<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_hash(strand, hasher)
    }

    /// Writes this value according to a resolved formatting specification.
    #[inline]
    pub fn fmt<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        spec: &Spec,
        format: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_fmt(strand, spec, format)
    }

    /// Converts a value to its verbatim representation.
    /// See the documentation for `std.verbatim` in the language documentation for details.
    #[inline]
    pub fn to_verbatim<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, String> {
        let mut out = String::new();
        self.verbatim(strand, &mut out)?;
        Ok(out)
    }

    /// Returns a human-readable representation of the value
    #[inline]
    pub fn to_string<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, String> {
        let mut out = String::new();
        self.display(strand, &mut out)?;
        Ok(out)
    }

    /// Returns a string representation of the value for debugging purposes
    #[inline]
    pub fn to_debug<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, String> {
        let mut out = String::new();
        self.debug(strand, &mut out)?;
        Ok(out)
    }

    /// Returns the "truth" value, propagating errors from user-defined conversion.
    /// In particular:
    /// - `nil` is false
    /// - `false` is false and `true` is true
    /// - `0` is false and all other integers are true
    /// - Empty sequences/containers are false, others are true
    /// - Empty strings are false, others are true
    /// - Other objects are usually `true` unless they have special behavior
    #[inline]
    pub fn to_bool<'a, 's>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, bool> {
        let _op = strand.start_op();
        self.op_bool(strand)
    }

    /// Tests whether two values are equal, propagating comparison and truthiness errors.
    #[inline]
    pub fn eq<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut other: impl Input<'v>,
    ) -> Result<'v, 's, bool> {
        self.cmp_input(strand, &mut other, ValueCmp::Eq)
    }

    /// Tests whether two values are unequal, propagating comparison and truthiness errors.
    #[inline]
    pub fn ne<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut other: impl Input<'v>,
    ) -> Result<'v, 's, bool> {
        self.cmp_input(strand, &mut other, ValueCmp::Ne)
    }

    /// Tests whether this value is less than `other`, propagating comparison and truthiness
    /// errors.
    #[inline]
    pub fn lt<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut other: impl Input<'v>,
    ) -> Result<'v, 's, bool> {
        self.cmp_input(strand, &mut other, ValueCmp::Lt)
    }

    /// Tests whether this value is less than or equal to `other`, propagating comparison and truthiness
    /// errors.
    #[inline]
    pub fn lte<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut other: impl Input<'v>,
    ) -> Result<'v, 's, bool> {
        self.cmp_input(strand, &mut other, ValueCmp::Lte)
    }

    /// Tests whether this value is greater than `other`, propagating comparison and truthiness
    /// errors.
    #[inline]
    pub fn gt<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut other: impl Input<'v>,
    ) -> Result<'v, 's, bool> {
        self.cmp_input(strand, &mut other, ValueCmp::Gt)
    }

    /// Tests whether this value is greater than or equal to `other`, propagating comparison and truthiness
    /// errors.
    #[inline]
    pub fn gte<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut other: impl Input<'v>,
    ) -> Result<'v, 's, bool> {
        self.cmp_input(strand, &mut other, ValueCmp::Gte)
    }

    fn cmp_input<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &mut dyn Input<'v>,
        op: ValueCmp,
    ) -> Result<'v, 's, bool> {
        let _op = strand.start_op();
        with_slots!(strand, |mut operand, mut result| {
            strand.store(&mut operand, other);
            match op {
                ValueCmp::Eq => self.op_eq(strand, &operand, Slot::reborrow(&mut result))?,
                ValueCmp::Ne => self.op_ne(strand, &operand, Slot::reborrow(&mut result))?,
                ValueCmp::Lt => self.op_lt(strand, &operand, Slot::reborrow(&mut result))?,
                ValueCmp::Lte => self.op_lte(strand, &operand, Slot::reborrow(&mut result))?,
                ValueCmp::Gt => self.op_gt(strand, &operand, Slot::reborrow(&mut result))?,
                ValueCmp::Gte => self.op_gte(strand, &operand, Slot::reborrow(&mut result))?,
            }
            result.op_bool(strand)
        })
    }

    /// Tests if the value is `nil`
    #[inline]
    pub fn is_nil(&self) -> bool {
        matches!(self.case(), Case::Prim(Prim::Nil))
    }

    /// Create a bound method object with `self` as the receiver.
    /// Note that this succeeds even if `method` isn't a valid method for the receiver;
    /// an error will be raised on invocation.
    pub fn bind_method(
        &self,
        alloc: &mut dyn Alloc<'v>,
        method: Sym<'v, '_>,
        mut out: impl Output<'v>,
    ) {
        BoundMethod::create(alloc, self, method, Slot::from_output(&mut out));
    }

    /// Invoke callable.
    ///
    /// Unless you are forwarding an existing [`Args`], use the [`call!()`](crate::call)
    /// macro to invoke a callable value with a suitable argument pack
    pub async fn call<'a, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_call(strand, args, Slot::from_output(&mut out))
            .await
    }

    /// Invoke method.
    ///
    /// Unless you are forwarding an existing [`Args`], use the [`method!()`](crate::method)
    /// macro to invoke a method with a suitable argument pack
    pub async fn method<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_mcall(strand, method, args, Slot::from_output(&mut out))
            .await
    }

    /// Get a field.
    #[inline]
    pub fn get<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        self.get_inner(strand, field, out.as_slot(private::Sealed))
    }

    fn get_inner<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_get(strand, field, out)
    }

    /// Set a field.
    #[inline]
    pub fn set<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        mut value: impl Input<'v>,
    ) -> Result<'v, 's, ()> {
        self.set_inner(strand, field, &mut value)
    }

    fn set_inner<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: &mut dyn Input<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        with_slots!(strand, |mut slot| {
            strand.store(&mut slot, value);
            self.op_set(strand, field, slot)
        })
    }

    /// Get an element at the given index.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The value doesn't support indexing
    /// - The index is out of bounds
    /// - The index operation fails
    ///
    /// # Example
    ///
    /// ```ignore
    /// value.index(strand, 0, &mut out)?;  // Get zero'th element
    /// value.index(strand, "key", &mut out)?;  // Get by key
    /// ```
    #[inline]
    pub fn index<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut index: impl Input<'v>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        self.index_inner(strand, &mut index, out.as_slot(private::Sealed))
    }

    fn index_inner<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: &mut dyn Input<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        with_slots!(strand, |mut slot| {
            strand.store(&mut slot, index);
            self.op_index(strand, &slot, out)
        })
    }

    /// Assign a value at the given index.
    ///
    /// # Example
    ///
    /// ```ignore
    /// value.assign(strand, 0, "new value")?;  // Set zero'th element
    /// ```
    #[inline]
    pub fn assign<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut index: impl Input<'v>,
        mut value: impl Input<'v>,
    ) -> Result<'v, 's, ()> {
        self.assign_inner(strand, &mut index, &mut value)
    }

    fn assign_inner<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: &mut dyn Input<'v>,
        value: &mut dyn Input<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        with_slots!(strand, |mut sloti, mut slotv| {
            strand.store(&mut sloti, index);
            strand.store(&mut slotv, value);
            self.op_assign(strand, sloti, slotv)
        })
    }

    /// Obtain iterator for value
    #[inline]
    pub async fn iter<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_iter(strand, Output::as_slot(&mut out, private::Sealed))
            .await
    }

    /// Obtain sink for value
    #[inline]
    pub async fn sink<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        self.op_sink(strand, Output::as_slot(&mut out, private::Sealed))
            .await
    }

    /// Receive from iterator
    #[inline]
    pub async fn next<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, bool> {
        let _op = strand.start_op();
        self.op_next(strand, Output::as_slot(&mut out, private::Sealed))
            .await
    }

    /// Send item to sink
    #[inline]
    pub async fn put<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut item: impl Input<'v>,
    ) -> Result<'v, 's, ()> {
        self.put_inner(strand, &mut item).await
    }

    async fn put_inner<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        item: &mut dyn Input<'v>,
    ) -> Result<'v, 's, ()> {
        let _op = strand.start_op();
        with_slots!(strand, |mut slot| {
            strand.store(&mut slot, item);
            self.op_put(strand, slot).await
        })
    }

    /// Downcast to `Int` ([`i128`]).
    ///
    /// # Errors
    /// Returns a type error if the value is not an integer.
    #[inline]
    pub fn to_int<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, i128> {
        match self.to_prim(strand)? {
            Prim::Int(v) => Ok(v),
            _ => Err(Error::type_error(strand, "expected Int")),
        }
    }

    /// Convert an integer value to [`i32`].
    ///
    /// # Errors
    /// Returns a type error if the value is not an integer, or a value error if
    /// the integer is out of range for [`i32`].
    #[inline]
    pub fn to_i32<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, i32> {
        let value = self.to_int(strand)?;
        i32::try_from(value).map_err(|_| Error::value(strand, "int out of range for i32"))
    }

    /// Convert an integer value to [`u64`].
    ///
    /// # Errors
    /// Returns a type error if the value is not an integer, or a value error if
    /// the integer is out of range for [`u64`].
    #[inline]
    pub fn to_u32<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, u32> {
        let value = self.to_int(strand)?;
        u32::try_from(value).map_err(|_| Error::value(strand, "int out of range for u32"))
    }

    /// Convert an integer value to [`i64`].
    ///
    /// # Errors
    /// Returns a type error if the value is not an integer, or a value error if
    /// the integer is out of range for [`i64`].
    #[inline]
    pub fn to_i64<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, i64> {
        let value = self.to_int(strand)?;
        i64::try_from(value).map_err(|_| Error::value(strand, "int out of range for i64"))
    }

    /// Convert an integer value to [`u64`].
    ///
    /// # Errors
    /// Returns a type error if the value is not an integer, or a value error if
    /// the integer is out of range for [`u64`].
    #[inline]
    pub fn to_u64<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, u64> {
        let value = self.to_int(strand)?;
        u64::try_from(value).map_err(|_| Error::value(strand, "int out of range for u64"))
    }

    /// Convert an integer value to [`usize`].
    ///
    /// # Errors
    /// Returns a type error if the value is not an integer, or a value error if
    /// the integer is out of range for [`usize`].
    #[inline]
    pub fn to_usize<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, usize> {
        let value = self.to_int(strand)?;
        usize::try_from(value).map_err(|_| Error::value(strand, "int out of range for usize"))
    }

    /// Downcast to `Int` ([`i128`]).
    ///
    /// # Returns
    /// - [`None`]: Not an `Int` value
    /// - [`Some(value)`](Some): The value as an [`i128`]
    #[inline]
    pub fn as_int(&self, strand: &mut Strand<'v, '_>) -> Option<i128> {
        match self.to_prim(strand) {
            Ok(Prim::Int(v)) => Some(v),
            _ => None,
        }
    }

    /// Test whether the value is an `Int`.
    #[inline]
    pub fn is_int(&self, strand: &mut Strand<'v, '_>) -> bool {
        self.as_int(strand).is_some()
    }

    /// Downcast to [`f64`]
    ///
    /// # Returns
    /// - [`None`]: Not an `f64` value
    /// - [`Some(value)`](Some): The value as an `f64`
    #[inline]
    pub fn as_f64(&self, strand: &mut Strand<'v, '_>) -> Option<f64> {
        match self.to_prim(strand) {
            Ok(Prim::F64(v)) => Some(v),
            _ => None,
        }
    }

    /// Downcast to [`Bool`](crate::object::types::Bool)
    ///
    /// If you want to convert to `Bool` based on "truthiness", use [`Value::to_bool`].
    ///
    /// # Returns
    /// - [`None`]: Not a `Bool` value
    /// - [`Some(value)`](Some): The value as a `Bool`
    #[inline]
    pub fn as_bool(&self, strand: &mut Strand<'v, '_>) -> Option<bool> {
        match self.to_prim(strand) {
            Ok(Prim::Bool(v)) => Some(v),
            _ => None,
        }
    }

    /// Downcast to a `Str` witness.
    #[inline]
    pub fn as_str<'a>(&'a self, vm: &Vm<'v>) -> Option<Str<'v, 'a>> {
        Some(Str::from_obj(
            self.downcast_native(vm, vm.builtin_types().str)?,
        ))
    }

    /// Downcast to a `Bin` witness.
    #[inline]
    pub fn as_bin<'a>(&'a self, vm: &Vm<'v>) -> Option<Bin<'v, 'a>> {
        Some(Bin::from_obj(
            self.downcast_native(vm, vm.builtin_types().bin)?,
        ))
    }

    /// The bytes of a `Bin` or `Str`, pinned for the borrow of `scope`, or `None` for any
    /// other value.
    ///
    /// This backs [`with_u8_slice!`].
    ///
    /// # Safety
    ///
    /// `scope` must be a local of the block that uses the slice.
    // FIXME: there should probably be a "buffer" protocol to make this generic
    #[inline]
    pub(crate) unsafe fn scoped_u8_slice<'p>(
        &'p self,
        vm: &Vm<'v>,
        scope: &'p PinScope,
    ) -> Option<&'p [u8]> {
        if let Some(bin) = self.as_bin(vm) {
            // Safety: the caller's contract
            Some(unsafe { bin.scoped_slice(scope) })
        } else {
            // Safety: as above
            Some(unsafe { self.as_str(vm)?.scoped_str(scope) }.as_bytes())
        }
    }

    /// Downcast to symbol
    ///
    /// # Returns
    /// - [`None`]: Not a [`Sym`] value
    /// - [`Some(value)`](Some): The value as a [`Sym`]
    #[inline]
    pub fn as_sym<'a>(&self, vm: &Vm<'v>) -> Option<Sym<'v, 'a>> {
        self.downcast_ref(vm.builtin_types().sym)
            .map(|s| unsafe { Sym::from_tag(s.tag()) })
    }

    /// Downcast value to array
    #[inline]
    pub fn as_array(&self, vm: &Vm<'v>) -> Option<Array<'v, '_>> {
        Some(Array(self.downcast_ref(vm.builtin_types().array)?))
    }

    /// Downcast value to tuple
    #[inline]
    pub fn as_tuple(&self, vm: &Vm<'v>) -> Option<Tuple<'v, '_>> {
        Some(Tuple(self.downcast_ref(vm.builtin_types().tuple)?))
    }

    /// Downcast value to dict
    #[inline]
    pub fn as_dict(&self, vm: &Vm<'v>) -> Option<Dict<'v, '_>> {
        Some(Dict(self.downcast_ref(vm.builtin_types().dict)?))
    }

    /// Downcast value to set
    #[inline]
    pub fn as_set(&self, vm: &Vm<'v>) -> Option<Set<'v, '_>> {
        Some(Set(self.downcast_ref(vm.builtin_types().set)?))
    }

    /// Downcast value to a formatted sequence
    #[inline]
    pub fn as_fmt(&self, vm: &Vm<'v>) -> Option<Fmt<'v, '_>> {
        let global = vm.state::<fmt_obj::Tag>();
        Some(Fmt::from_cast(global.types.fmt.cast(self)?))
    }

    /// Downcast value to a bound interpolation
    #[inline]
    pub fn as_fmt_value(&self, vm: &Vm<'v>) -> Option<FmtValue<'v, '_>> {
        let global = vm.state::<fmt_obj::Tag>();
        Some(FmtValue::from_cast(global.types.value.cast(self)?))
    }

    /// Downcast value to an unbound parameter
    #[inline]
    pub fn as_fmt_param(&self, vm: &Vm<'v>) -> Option<FmtParam<'v, '_>> {
        let global = vm.state::<fmt_obj::Tag>();
        Some(FmtParam::from_cast(global.types.param.cast(self)?))
    }

    /// Downcast value to a formatting specification.
    ///
    /// A specification is plain data, so it needs no view of its own.
    #[inline]
    pub fn as_fmt_spec(&self, vm: &Vm<'v>) -> Option<Spec> {
        let global = vm.state::<fmt_obj::Tag>();
        Some(
            global
                .types
                .spec
                .cast(self)?
                .enter_finalize(fmt_obj::view_spec),
        )
    }

    /// Downcast value to a read-only `range` view.
    #[inline]
    pub fn as_range(&self, vm: &Vm<'v>) -> Option<Range<'v, '_>> {
        Some(Range(self.downcast_ref(vm.builtin_types().range)?))
    }

    /// Downcast value to `inspect.Backtrace`.
    #[inline]
    pub fn as_backtrace<'a>(
        &'a self,
        vm: &'a Vm<'v>,
    ) -> Option<impl ExactSizeIterator<Item = impl Frame> + 'a> {
        backtrace::iter_from_value(vm, self)
    }

    /// Downcast value to `inspect.Frame`.
    #[inline]
    pub fn as_backtrace_frame<'a>(&'a self, vm: &'a Vm<'v>) -> Option<impl Frame + 'a> {
        backtrace::frame_from_value(vm, self)
    }

    /// Inspect typed view of value
    pub fn view<'a>(&'a self, vm: &Vm<'v>) -> View<'v, 'a> {
        match self.case() {
            Case::Prim(Prim::Nil) => View::Nil,
            Case::Prim(Prim::Bool(b)) => View::Bool(b),
            Case::Prim(Prim::Int(i)) => View::Int(i),
            Case::Prim(Prim::F64(f)) => View::Float(f),
            Case::Object(obj) => {
                let bt = vm.builtin_types();
                // Boxed int
                if let Some(v) = self.downcast_native(vm, bt.int) {
                    return View::Int(v.read(|p| *p.get()));
                }
                // Verbatim int
                if let Some(v) = self.downcast_native(vm, bt.verbatim_int) {
                    return View::Int(v.read(|p| p.get().value));
                }
                // Boxed f64
                if let Some(v) = self.downcast_native(vm, bt.f64) {
                    return View::Float(v.read(|p| *p.get()));
                }
                // Verbatim f64
                if let Some(v) = self.downcast_native(vm, bt.verbatim_f64) {
                    return View::Float(v.read(|p| p.get().value));
                }
                // String
                if let Some(s) = self.as_str(vm) {
                    return View::Str(s);
                }
                // Binary
                if let Some(b) = self.as_bin(vm) {
                    return View::Bin(b);
                }
                // Symbol (no native subclassing)
                if let Some(sym) = self.as_sym(vm) {
                    return View::Sym(sym);
                }
                // Array
                if let Some(arr) = self.downcast_native(vm, bt.array) {
                    return View::Array(Array::from_borrow(arr));
                }
                // Dict
                if let Some(dict) = self.downcast_native(vm, bt.dict) {
                    return View::Dict(Dict::from_borrow(dict));
                }
                // Set
                if let Some(set) = self.downcast_native(vm, bt.set) {
                    return View::Set(Set::from_borrow(set));
                }
                // Pack
                if let Some(args) = self.downcast_native(vm, bt.pack) {
                    return View::Pack(view::Pack::from_borrow(args));
                }
                // Record
                if let Some(record) = self.downcast_native(vm, bt.record) {
                    return View::Record(view::Record::from_borrow(record));
                }
                // Struct
                if let Some(structure) = self.downcast_native(vm, bt.structure) {
                    return View::Struct(Struct::from_borrow(structure));
                }
                // Tuple
                if let Some(tuple) = self.downcast_native(vm, bt.tuple) {
                    return View::Tuple(Tuple::from_borrow(tuple));
                }
                // Format types. These live in stdlib state rather than the
                // builtin table, so they come last: one lookup covers the
                // four, and only a value that is none of the above pays it.
                let fmt = vm.state::<fmt_obj::Tag>();
                if let Some(seq) = fmt.types.fmt.cast(self) {
                    return View::Fmt(Fmt::from_cast(seq));
                }
                if let Some(value) = fmt.types.value.cast(self) {
                    return View::FmtValue(FmtValue::from_cast(value));
                }
                if let Some(param) = fmt.types.param.cast(self) {
                    return View::FmtParam(FmtParam::from_cast(param));
                }
                if let Some(spec) = fmt.types.spec.cast(self) {
                    return View::FmtSpec(spec.enter_finalize(fmt_obj::view_spec));
                }
                // Fallback: unknown GC object
                View::Object(unsafe { ObjectView::from_ptr(gc::Base::as_ptr(obj)) })
            }
        }
    }
}

macro_rules! delegated_binop {
    ($self:expr, $strand:expr, $other:expr, $op:ident, $reverse:ident, $out:expr) => {{
        let mut out = $out;
        let result = match ($self.receiver.case(), $other.case()) {
            (Case::Prim(_), _) => $self.receiver.$op($strand, $other, out),
            (Case::Object(receiver), Case::Prim(_)) => {
                Delegated::new(receiver, $self.delegator).$op($strand, $other, out)
            }
            (Case::Object(receiver), Case::Object(reverse)) => {
                match Delegated::new(receiver, $self.delegator).$op(
                    $strand,
                    $other,
                    Slot::reborrow(&mut out),
                ) {
                    Err(error) if error.kind() == ErrorKind::Unsupported => {
                        reverse.$reverse($strand, $self.receiver, out)
                    }
                    result => result,
                }
            }
        };
        match result {
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                Err(Error::type_error($strand, "no overload available"))
            }
            result => result,
        }
    }};
}

impl<'v, 'a> Dispatch<'v, 'a> for Delegated<'v, 'a, &'a Value<'v>> {
    async fn op_call<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_call(strand, args, out)
                    .await
            }
            Case::Prim(_) => self.receiver.op_call(strand, args, out).await,
        }
    }

    async fn op_mcall<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_mcall(strand, method, args, out)
                    .await
            }
            Case::Prim(_) => self.receiver.op_mcall(strand, method, args, out).await,
        }
    }

    async fn op_tcall<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_tcall(strand, method, args, out)
                    .await
            }
            Case::Prim(_) => self.receiver.op_tcall(strand, method, args, out).await,
        }
    }

    fn op_fill<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_fill(strand, type_obj, native)
            }
            Case::Prim(_) => self.receiver.op_fill(strand, type_obj, native),
        }
    }

    fn op_provide<'s>(&self, request: &mut Request<'v, 's, '_>) -> Result<'v, 's, ()>
    where
        'v: 'a,
    {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_provide(request),
            Case::Prim(_) => Ok(()),
        }
    }

    fn op_type<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, 'a>) {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_type(strand, out),
            Case::Prim(_) => self.receiver.op_type(strand, out),
        }
    }

    fn op_subtype<'s>(&self, strand: &'a mut Strand<'v, 's>, supertype: &Value<'v>) -> bool {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_subtype(strand, supertype)
            }
            Case::Prim(_) => self.receiver.op_subtype(strand, supertype),
        }
    }

    fn op_inspect(&self, vm: &Vm<'v>) -> Option<Inspect<'v, 'a>> {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_inspect(vm),
            Case::Prim(_) => None,
        }
    }

    fn op_verbatim<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_verbatim(strand, w)
            }
            Case::Prim(_) => self.receiver.op_verbatim(strand, w),
        }
    }

    fn op_display<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_display(strand, w)
            }
            Case::Prim(_) => self.receiver.op_display(strand, w),
        }
    }

    fn op_debug<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_debug(strand, w),
            Case::Prim(_) => self.receiver.op_debug(strand, w),
        }
    }

    fn op_fmt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_fmt(strand, spec, w)
            }
            Case::Prim(_) => self.receiver.op_fmt(strand, spec, w),
        }
    }

    fn op_bool<'s>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, bool> {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_bool(strand),
            Case::Prim(_) => self.receiver.op_bool(strand),
        }
    }

    fn op_bnot<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, '_>) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_bnot(strand, out),
            Case::Prim(_) => self.receiver.op_bnot(strand, out),
        }
    }

    fn op_neg<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, '_>) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => Delegated::new(receiver, self.delegator).op_neg(strand, out),
            Case::Prim(_) => self.receiver.op_neg(strand, out),
        }
    }

    fn op_band<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_band, op_rband, out)
    }
    fn op_rband<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rband, op_band, out)
    }
    fn op_bor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_bor, op_rbor, out)
    }
    fn op_rbor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rbor, op_bor, out)
    }
    fn op_bxor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_bxor, op_rbxor, out)
    }
    fn op_rbxor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rbxor, op_bxor, out)
    }
    fn op_shl<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_shl, op_rshl, out)
    }
    fn op_rshl<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rshl, op_shl, out)
    }
    fn op_shr<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_shr, op_rshr, out)
    }
    fn op_rshr<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rshr, op_shr, out)
    }
    fn op_add<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_add, op_radd, out)
    }
    fn op_radd<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_radd, op_add, out)
    }
    fn op_sub<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_sub, op_rsub, out)
    }
    fn op_rsub<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rsub, op_sub, out)
    }
    fn op_mul<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_mul, op_rmul, out)
    }
    fn op_rmul<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rmul, op_mul, out)
    }
    fn op_div<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_div, op_rdiv, out)
    }
    fn op_rdiv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rdiv, op_div, out)
    }
    fn op_ediv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_ediv, op_rediv, out)
    }
    fn op_rediv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rediv, op_ediv, out)
    }
    fn op_mod<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_mod, op_rmod, out)
    }
    fn op_rmod<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_rmod, op_mod, out)
    }
    fn op_eq<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_eq(strand, other, out)
            }
            Case::Prim(_) => self.receiver.op_eq(strand, other, out),
        }
    }
    fn op_req<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_req(strand, other, out)
            }
            Case::Prim(_) => self.receiver.op_req(strand, other, out),
        }
    }
    fn op_ne<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_ne(strand, other, out)
            }
            Case::Prim(_) => self.receiver.op_ne(strand, other, out),
        }
    }
    fn op_rne<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_rne(strand, other, out)
            }
            Case::Prim(_) => self.receiver.op_rne(strand, other, out),
        }
    }
    fn op_lt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_lt, op_gt, out)
    }
    fn op_lte<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_lte, op_gte, out)
    }
    fn op_gt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_gt, op_lt, out)
    }
    fn op_gte<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        delegated_binop!(self, strand, other, op_gte, op_lte, out)
    }

    fn op_get<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_get(strand, field, out)
            }
            Case::Prim(_) => self.receiver.op_get(strand, field, out),
        }
    }

    fn op_set<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_set(strand, field, value)
            }
            Case::Prim(_) => self.receiver.op_set(strand, field, value),
        }
    }

    fn op_index<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_index(strand, index, out)
            }
            Case::Prim(_) => self.receiver.op_index(strand, index, out),
        }
    }

    fn op_assign<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_assign(strand, index, value)
            }
            Case::Prim(_) => self.receiver.op_assign(strand, index, value),
        }
    }

    fn op_hash<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator).op_hash(strand, hasher)
            }
            Case::Prim(_) => self.receiver.op_hash(strand, hasher),
        }
    }

    async fn op_next<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, bool> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_next(strand, out)
                    .await
            }
            Case::Prim(_) => self.receiver.op_next(strand, out).await,
        }
    }

    async fn op_put<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_put(strand, item)
                    .await
            }
            Case::Prim(_) => self.receiver.op_put(strand, item).await,
        }
    }

    async fn op_iter<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_iter(strand, out)
                    .await
            }
            Case::Prim(_) => self.receiver.op_iter(strand, out).await,
        }
    }

    async fn op_sink<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_sink(strand, out)
                    .await
            }
            Case::Prim(_) => self.receiver.op_sink(strand, out).await,
        }
    }

    async fn op_spread<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_spread(strand, sink)
                    .await
            }
            Case::Prim(_) => self.receiver.op_spread(strand, sink).await,
        }
    }

    async fn op_unpack<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match self.receiver.case() {
            Case::Object(receiver) => {
                Delegated::new(receiver, self.delegator)
                    .op_unpack(strand, unpack)
                    .await
            }
            Case::Prim(_) => self.receiver.op_unpack(strand, unpack).await,
        }
    }
}

impl<'v> BinEmbryo<'v> {
    /// Creates an empty embryo without allocating.
    pub fn new() -> Self {
        Self { embryo: None }
    }

    /// Creates an empty embryo with space reserved for at least `capacity` bytes.
    pub fn new_with_capacity(alloc: &mut dyn Alloc<'v>, capacity: usize) -> Self {
        let mut this = Self::new();
        this.reserve(alloc, capacity);
        this
    }

    /// Returns the number of initialized bytes currently in the embryo.
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns the total byte capacity currently available without reallocating.
    pub fn capacity(&self) -> usize {
        self.embryo.as_ref().map_or(0, gc::Embryo::capacity)
    }

    /// Returns `true` if the embryo contains no initialized bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the uninitialized spare capacity of the embryo.
    ///
    /// If the embryo has not allocated yet, this returns an empty slice.
    pub fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        self.embryo
            .as_mut()
            .map_or(&mut [], gc::Embryo::spare_capacity_mut)
    }

    /// Ensures the embryo can accept at least `additional` more bytes
    /// without reallocating.
    pub fn reserve(&mut self, alloc: &mut dyn Alloc<'v>, additional: usize) {
        if additional == 0 {
            return;
        }
        if let Some(embryo) = self.embryo.as_mut() {
            embryo.reserve(additional);
        } else {
            self.embryo = Some(Self::allocate(alloc, additional));
        }
    }

    /// Shrinks the initialized length to `len`.
    ///
    /// If `len` is greater than the current length, this is a no-op.
    pub fn truncate(&mut self, len: usize) {
        if let Some(embryo) = self.embryo.as_mut() {
            embryo.truncate(len);
        }
    }

    /// # Safety
    /// The caller must ensure the next `initialized` bytes in spare capacity were written.
    pub unsafe fn advance(&mut self, initialized: usize) {
        if initialized == 0 {
            return;
        }
        unsafe { self.embryo.as_mut().unwrap_unchecked().advance(initialized) }
    }

    /// Returns the initialized bytes currently stored in the embryo.
    pub fn as_slice(&self) -> &[u8] {
        self.embryo.as_ref().map_or(&[], gc::Embryo::as_slice)
    }

    /// Appends `slice` to the embryo.
    pub fn extend(&mut self, alloc: &mut dyn Alloc<'v>, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        self.reserve(alloc, slice.len());
        unsafe { self.embryo.as_mut().unwrap_unchecked().extend(slice) }
    }

    /// Replaces `self[start..end]` with `replacement`, shifting the tail in place.
    ///
    /// This does not build a separate staging buffer: existing bytes are shifted within the
    /// embryo's own allocation, growing first only if `replacement` is longer than the range
    /// it replaces.
    ///
    /// # Panics
    /// Panics if `start > end` or `end > self.len()`.
    pub(crate) fn splice(
        &mut self,
        alloc: &mut dyn Alloc<'v>,
        start: usize,
        end: usize,
        replacement: &[u8],
    ) {
        assert!(start <= end && end <= self.len());
        let growth = replacement.len().saturating_sub(end - start);
        self.reserve(alloc, growth);
        unsafe {
            self.embryo
                .as_mut()
                .unwrap_unchecked()
                .splice(start, end, replacement)
        }
    }

    /// Like [`Self::splice`], but does not reserve capacity — the caller must have already
    /// ensured enough spare capacity exists. Useful when the replacement bytes are borrowed
    /// from a source that must not be interleaved with an allocating call (e.g. bytes
    /// obtained under [`Strand::access`](crate::strand::Strand::access), which cannot
    /// itself perform an allocating `Strand` call while the access token is live).
    ///
    /// # Panics
    /// Panics if `start > end` or `end > self.len()`.
    ///
    /// # Safety
    /// Spare capacity must be at least `replacement.len().saturating_sub(end - start)`.
    pub(crate) unsafe fn splice_unchecked(&mut self, start: usize, end: usize, replacement: &[u8]) {
        if start == end && replacement.is_empty() {
            return;
        }
        assert!(start <= end && end <= self.len());
        unsafe {
            self.embryo
                .as_mut()
                .unwrap_unchecked()
                .splice(start, end, replacement)
        }
    }

    /// Finalizes the embryo into a Do `Bin`, writes it to `out`, and resets `self` to an
    /// empty, unallocated embryo, leaving it usable afterward.
    pub(crate) fn freeze_reset(&mut self, alloc: &mut dyn Alloc<'v>, mut out: impl Output<'v>) {
        mem::take(self).finish_inner(alloc, Slot::from_output(&mut out));
    }

    /// Finalizes the embryo into a Do `Bin` and writes it to `out`.
    #[inline]
    pub fn finish(self, alloc: &mut dyn Alloc<'v>, mut out: impl Output<'v>) {
        self.finish_inner(alloc, Slot::from_output(&mut out));
    }

    fn finish_inner(self, alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: the new value is stored into `out` right after, with no allocation
        // in between
        let value = unsafe {
            let header = Header::new(vm.arena(), vm.builtin_types().bin.vtbl);
            match self.embryo {
                Some(embryo) => {
                    Value::from_object(gc::Base::upcast(embryo.finalize(header, BinObj)))
                }
                None => Value::from_object(gc::Base::upcast(gc::Base::from_bytes(
                    vm.arena(),
                    header,
                    BinObj,
                    &[],
                ))),
            }
        };
        alloc.store(out, value);
    }

    /// Finalizes the embryo into a Do `Str` after validating it as UTF-8.
    #[inline]
    pub fn finish_str(
        self,
        alloc: &mut dyn Alloc<'v>,
        mut out: impl Output<'v>,
    ) -> result::Result<(), str::Utf8Error> {
        str::from_utf8(self.as_slice())?;
        unsafe { self.finish_str_unchecked_inner(alloc, Slot::from_output(&mut out)) };
        Ok(())
    }

    /// Finalizes the embryo into a Do `Str` *without validation*
    /// # Safety
    /// The initialized bytes must be valid UTF-8.
    #[inline]
    pub unsafe fn finish_str_unchecked(self, alloc: &mut dyn Alloc<'v>, mut out: impl Output<'v>) {
        unsafe { self.finish_str_unchecked_inner(alloc, Slot::from_output(&mut out)) }
    }

    unsafe fn finish_str_unchecked_inner(self, alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        let header = unsafe { Header::new(vm.arena(), vm.builtin_types().str.vtbl) };
        // SAFETY: the new value is stored into `out` right after, with no allocation
        // in between
        let value = unsafe {
            match self.embryo {
                Some(embryo) => Value::from_object(embryo.finalize_str_unchecked(header, StrObj)),
                None => Value::from_object(gc::Base::from_str(vm.arena(), header, StrObj, "")),
            }
        };
        alloc.store(out, value);
    }

    fn allocate(alloc: &mut dyn Alloc<'v>, capacity: usize) -> gc::Embryo<'v, Header, BinObj> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        unsafe { gc::Embryo::<Header, BinObj>::from_arena_capacity(vm.arena(), capacity) }
    }
}

impl<'v> StrEmbryo<'v> {
    /// Creates an empty embryo without allocating.
    pub fn new() -> Self {
        Self { embryo: None }
    }

    /// Creates an empty embryo with space reserved for at least `capacity` bytes.
    pub fn new_with_capacity(alloc: &mut dyn Alloc<'v>, capacity: usize) -> Self {
        let mut this = Self::new();
        this.reserve(alloc, capacity);
        this
    }

    /// Returns the number of initialized bytes currently in the embryo.
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    /// Returns `true` if the embryo contains no initialized bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total byte capacity currently available without reallocating.
    pub fn capacity(&self) -> usize {
        self.embryo.as_ref().map_or(0, gc::Embryo::capacity)
    }

    /// Shrinks the initialized length to `len`.
    ///
    /// If `len` is greater than the current length, this is a no-op.
    ///
    /// # Safety
    /// `len` must fall on a UTF-8 character boundary.
    pub(crate) unsafe fn truncate(&mut self, len: usize) {
        if let Some(embryo) = self.embryo.as_mut() {
            embryo.truncate(len);
        }
    }

    /// # Safety
    /// Bytes written into the returned spare capacity and later exposed via
    /// `advance` must keep the full initialized prefix valid UTF-8.
    pub unsafe fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        self.embryo
            .as_mut()
            .map_or(&mut [], gc::Embryo::spare_capacity_mut)
    }

    /// Ensures the embryo can accept at least `additional` more bytes
    /// without reallocating.
    pub fn reserve(&mut self, alloc: &mut dyn Alloc<'v>, additional: usize) {
        if additional == 0 {
            return;
        }
        if let Some(embryo) = self.embryo.as_mut() {
            embryo.reserve(additional);
        } else {
            self.embryo = Some(BinEmbryo::allocate(alloc, additional));
        }
    }

    /// # Safety
    /// The caller must ensure the next `initialized` bytes in spare capacity were written
    /// and that advancing over them keeps the full initialized prefix valid UTF-8.
    pub unsafe fn advance(&mut self, initialized: usize) {
        if initialized == 0 {
            return;
        }
        unsafe { self.embryo.as_mut().unwrap_unchecked().advance(initialized) }
    }

    /// Returns the initialized contents as `&str`.
    pub fn as_str(&self) -> &str {
        unsafe { str::from_utf8_unchecked(self.as_bytes()) }
    }

    /// Returns the initialized contents as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.embryo.as_ref().map_or(b"", gc::Embryo::as_slice)
    }

    /// Appends `slice` to the embryo.
    pub fn extend(&mut self, alloc: &mut dyn Alloc<'v>, slice: &str) {
        if slice.is_empty() {
            return;
        }
        self.reserve(alloc, slice.len());
        unsafe {
            self.embryo
                .as_mut()
                .unwrap_unchecked()
                .extend(slice.as_bytes())
        }
    }

    /// Replaces `self[start..end]` with `replacement`, shifting the tail in place.
    ///
    /// This does not build a separate staging buffer: existing bytes are shifted within the
    /// embryo's own allocation, growing first only if `replacement` is longer than the range
    /// it replaces.
    ///
    /// # Safety
    /// `start` and `end` must fall on UTF-8 character boundaries, and `replacement` must be
    /// valid UTF-8 (so that the full initialized prefix remains valid UTF-8 afterward).
    ///
    /// # Panics
    /// Panics if `start > end` or `end > self.len()`.
    pub(crate) unsafe fn splice(
        &mut self,
        alloc: &mut dyn Alloc<'v>,
        start: usize,
        end: usize,
        replacement: &[u8],
    ) {
        assert!(start <= end && end <= self.len());
        let growth = replacement.len().saturating_sub(end - start);
        self.reserve(alloc, growth);
        unsafe {
            self.embryo
                .as_mut()
                .unwrap_unchecked()
                .splice(start, end, replacement)
        }
    }

    /// Like [`Self::splice`], but does not reserve capacity — the caller must have already
    /// ensured enough spare capacity exists (see [`BinEmbryo::splice_unchecked`] for when
    /// this is needed).
    ///
    /// # Safety
    /// Same requirements as [`Self::splice`], plus: spare capacity must be at least
    /// `replacement.len().saturating_sub(end - start)`.
    pub(crate) unsafe fn splice_unchecked(&mut self, start: usize, end: usize, replacement: &[u8]) {
        if start == end && replacement.is_empty() {
            return;
        }
        assert!(start <= end && end <= self.len());
        unsafe {
            self.embryo
                .as_mut()
                .unwrap_unchecked()
                .splice(start, end, replacement)
        }
    }

    /// Finalizes the embryo into a Do `Str`, writes it to `out`, and resets `self` to an
    /// empty, unallocated embryo, leaving it usable afterward.
    pub(crate) fn freeze_reset(&mut self, alloc: &mut dyn Alloc<'v>, mut out: impl Output<'v>) {
        mem::take(self).finish_inner(alloc, Slot::from_output(&mut out));
    }

    /// Finalizes the embryo into a Do `Str` and writes it to `out`.
    #[inline]
    pub fn finish(self, alloc: &mut dyn Alloc<'v>, mut out: impl Output<'v>) {
        self.finish_inner(alloc, Slot::from_output(&mut out));
    }

    fn finish_inner(self, alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: the new value is stored into `out` right after, with no allocation
        // in between
        let value = unsafe {
            let header = Header::new(vm.arena(), vm.builtin_types().str.vtbl);
            match self.embryo {
                Some(embryo) => Value::from_object(embryo.finalize_str_unchecked(header, StrObj)),
                None => Value::from_object(gc::Base::from_str(vm.arena(), header, StrObj, "")),
            }
        };
        alloc.store(out, value)
    }
}

impl<'v> Format<'v> for StrEmbryo<'v> {
    fn write_str<'s>(&mut self, strand: &mut Strand<'v, 's>, s: &str) -> Result<'v, 's, ()> {
        self.extend(strand, s);
        Ok(())
    }
}

impl<'v> Format<'v> for BinEmbryo<'v> {
    fn write_str<'s>(&mut self, strand: &mut Strand<'v, 's>, s: &str) -> Result<'v, 's, ()> {
        self.extend(strand, s.as_bytes());
        Ok(())
    }
}

impl<'v> Default for BinEmbryo<'v> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'v> Default for StrEmbryo<'v> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'v> Drop for Value<'v> {
    fn drop(&mut self) {
        unsafe {
            match self.0.decode() {
                Decode::Object(ptr) => mem::drop(Base::from_raw(ptr)),
                Decode::Prim(_) => (),
            }
        }
    }
}

pub struct Weak<'v>(Repr, PhantomData<&'v mut &'v ()>);

impl<'v> Weak<'v> {
    pub(crate) const NIL: Self = Self(Repr::NIL, PhantomData);

    #[expect(dead_code)]
    pub(crate) fn dup(&self) -> Self {
        unsafe {
            match self.0.decode() {
                Decode::Object(base) => base.cast::<arena::Header>().as_ref().retain_weak(),
                Decode::Prim(_) => (),
            }
        }
        Self(self.0.clone(), PhantomData)
    }

    /// Store the referent into `out` if it is still alive. False if it was released.
    #[expect(dead_code)]
    pub(crate) fn upgrade(&self, alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) -> bool {
        let live = unsafe {
            match self.0.decode() {
                Decode::Object(base) => base.cast::<arena::Header>().as_ref().try_retain(),
                Decode::Prim(_) => true,
            }
        };
        if live {
            // The retained reference moves straight into `out`
            alloc.store(out, Value(self.0.clone(), PhantomData));
        }
        live
    }

    #[expect(dead_code)]
    pub(crate) fn is_released(&self) -> bool {
        unsafe {
            match self.0.decode() {
                Decode::Object(base) => base.cast::<arena::Header>().as_ref().strong_count() == 0,
                Decode::Prim(_) => false,
            }
        }
    }

    pub(crate) fn from_value(value: &Value<'v>) -> Self {
        match value.case() {
            Case::Object(base) => mem::forget(gc::Base::downgrade(base)),
            Case::Prim(_) => (),
        }
        Self(value.0.clone(), PhantomData)
    }

    #[expect(dead_code)]
    pub(crate) fn take(&mut self) -> Self {
        mem::replace(self, Weak::NIL)
    }
}

impl<'v> Drop for Weak<'v> {
    fn drop(&mut self) {
        unsafe {
            match self.0.decode() {
                Decode::Object(ptr) => mem::drop(BaseWeak::from_raw(ptr)),
                Decode::Prim(_) => (),
            }
        }
    }
}

pub(crate) mod private {
    pub struct Sealed;
}

/// Call input parameter.
///
/// This trait abstracts over types that may be passed where a [`Value`] is expected:
/// Rust values with a direct Do counterpart (numbers, strings, symbols), references to
/// values that are already rooted ([`&Value`](Value), [`Slot`], [`Root`], object
/// handles), and fixed singletons ([`Nil`], [`TypeObject`], [`Singleton`]). New compound
/// objects are built with [`AllocExt`] or [`Strand`] methods
/// instead.
pub trait Input<'v> {
    /// Store the value into `out`.
    ///
    /// An implementation allocates at most once, for the value it stores, and holds no
    /// other unrooted reference across that allocation. If the value was moved out of a
    /// rooted location, that location is returned so the caller can restore it.
    #[doc(hidden)]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>>;
}

/// Call output parameter.
///
/// This trait abstracts over types that may be passed to receive a [`Value`]. Write
/// to an output with [`AllocExt::store`] or
/// [`AllocExt::swap`].
pub trait Output<'v> {
    #[doc(hidden)]
    fn as_slot(&mut self, _: private::Sealed) -> Slot<'v, '_>;
}

/// Value slot.
///
/// This type is spiritually [`&mut Value`](Value), but guarantees:
/// - It's reachable by the garbage collector
/// - Assigning to it passes through any required write barriers
///
/// # Lifetimes
/// - `'v`: VM brand, binding this object to a particular VM
/// - `'a`: scope for which the slot is valid
pub struct Slot<'v, 'a>(NonNull<Value<'v>>, PhantomData<&'a mut Value<'v>>);

impl<'v, 'a> Slot<'v, 'a> {
    /// Creates a slot over a location.
    ///
    /// The slot never holds a `&mut` to the location, except for the duration of a
    /// write, so the garbage collector can scan the location while the slot lives.
    ///
    /// # Safety
    /// - The location stays scannable by the garbage collector and address-stable for
    ///   `'a`.
    /// - The slot has exclusive access to the location for `'a`, as a `&mut` would.
    ///   Only the collector's scans, which never coincide with a write through the slot,
    ///   may read it meanwhile.
    ///
    /// A location the collector does not scan, such as a local on the Rust stack,
    /// satisfies the first condition only while no collection can happen at all. Count
    /// every GC allocation, and any code reached with a [`Strand`], as a possible
    /// collection: in practice the location must be written by the last allocation of
    /// the span, such as a `create` into the slot, and then moved somewhere the
    /// collector scans.
    #[inline]
    pub(crate) unsafe fn new(inner: NonNull<Value<'v>>) -> Self {
        Self(inner, PhantomData)
    }

    /// Gives up the slot for a shared reference to its value, for as long as the slot was
    /// valid.
    ///
    /// The value can then be viewed or pinned for that whole scope, such as the pieces of
    /// a call's arguments.
    pub fn into_ref(self) -> &'a Value<'v> {
        // Safety: the slot's exclusive access for `'a` becomes a shared borrow; nothing
        // can write the location through it anymore.
        unsafe { self.0.as_ref() }
    }

    /// Replaces the value with no [`Alloc`] witness, returning the old one.
    #[inline]
    fn replace_raw(&mut self, value: Value<'v>) -> Value<'v> {
        // Safety: the slot has exclusive access; the `&mut` lives only for the write.
        unsafe { mem::replace(self.0.as_mut(), value) }
    }

    /// Stores `value` with no [`Alloc`] witness, for the [`Input`] impls, which
    /// receive one.
    fn write(&mut self, value: Value<'v>) {
        // Drop the old value only after the write: a drop can run native code that
        // reaches this slot.
        let old = self.replace_raw(value);
        drop(old);
    }

    /// Swaps the values of two slots.
    ///
    /// Only for [`AllocExt::swap`], which holds the
    /// [`Alloc`] witness every write requires.
    pub(crate) fn swap_raw(this: &mut Self, other: &mut Slot<'v, '_>) {
        // Safety: each slot has exclusive access to its location, so the two cannot
        // overlap, and no reference outlives the swap.
        unsafe { ptr::swap(this.0.as_ptr(), other.0.as_ptr()) }
    }

    /// Moves the value out, leaving nil.
    ///
    /// # Safety
    /// The result is loose, as for [`Value::dup`].
    #[inline]
    pub(crate) unsafe fn take(&mut self, _alloc: &mut dyn Alloc<'v>) -> Value<'v> {
        self.replace_raw(Value::NIL)
    }

    #[doc(hidden)]
    pub fn from_output(this: &'a mut (impl Output<'v> + ?Sized)) -> Self {
        this.as_slot(private::Sealed)
    }

    /// Reborrows the slot with a (possibly) smaller lifetime, something that happens
    /// automatically with Rust mutable references but sometimes needs
    /// to be done manually here.  Methods that take `impl Output<'v>` will do this
    /// automatically.
    #[inline]
    pub fn reborrow(this: &mut Self) -> Slot<'v, '_> {
        Slot(this.0, PhantomData)
    }
}

impl<'v> Output<'v> for Slot<'v, '_> {
    #[inline]
    fn as_slot(&mut self, _: private::Sealed) -> Slot<'v, '_> {
        Slot::reborrow(self)
    }
}

impl<'v, O: Output<'v> + ?Sized> Output<'v> for &mut O {
    #[inline]
    fn as_slot(&mut self, sealed: private::Sealed) -> Slot<'v, '_> {
        (**self).as_slot(sealed)
    }
}

impl<'v> Input<'v> for &mut dyn Input<'v> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        sealed: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        (**self).input_take(alloc, out, sealed)
    }
}

/// A slot's value moves in; the slot is returned so it can be restored.
impl<'v, 'a> Input<'v> for Slot<'v, 'a> {
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        out.write(self.replace_raw(Value::NIL));
        Some(Slot::reborrow(self))
    }
}

impl<'v, 'a> Input<'v> for &Slot<'v, 'a> {
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the copy is stored into the scanned `out` at once
        out.write(unsafe { self.dup() });
        None
    }
}

/// A slot's value moves in; the slot is returned so it can be restored.
impl<'v, 'a> Input<'v> for &mut Slot<'v, 'a> {
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        out.write(self.replace_raw(Value::NIL));
        Some(Slot::reborrow(self))
    }
}

/// An owned value moves in.  Only the runtime itself holds owned values.
impl<'v> Input<'v> for Value<'v> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        out.write(mem::replace(self, Value::NIL));
        None
    }
}

impl<'v> Input<'v> for &Value<'v> {
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the copy is stored into the scanned `out` at once
        out.write(unsafe { self.dup() });
        None
    }
}

/// Stores an `int`, immediate when it fits.
fn int_into<'v>(mut alloc: &mut dyn Alloc<'v>, value: i128, mut out: Slot<'v, '_>) {
    match i64::try_from(value).ok().and_then(Repr::from_i64) {
        Some(repr) => out.write(Value(repr, PhantomData)),
        None => {
            let vm = alloc.alloc_vm(crate::vm::private::Sealed);
            vm.builtin_types().int.create_imm(&mut alloc, value, out);
        }
    }
}

/// Stores a `float`, immediate when it fits.
fn f64_into<'v>(mut alloc: &mut dyn Alloc<'v>, value: f64, mut out: Slot<'v, '_>) {
    match Repr::from_f64(value) {
        Some(repr) => out.write(Value(repr, PhantomData)),
        None => {
            let vm = alloc.alloc_vm(crate::vm::private::Sealed);
            vm.builtin_types().f64.create_imm(&mut alloc, value, out);
        }
    }
}

impl<'v> Input<'v> for i128 {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        int_into(alloc, *self, out);
        None
    }
}

macro_rules! int_input {
    ($($ty:ty),*) => {$(
        impl<'v> Input<'v> for $ty {
            fn input_take<'b>(
                &'b mut self,
                alloc: &mut dyn Alloc<'v>,
                out: Slot<'v, '_>,
                _: private::Sealed,
            ) -> Option<Slot<'v, 'b>> {
                int_into(alloc, *self as i128, out);
                None
            }
        }
    )*};
}

int_input!(isize, i64, i32, i16, i8, usize, u64, u32, u16, u8);

impl<'v> Input<'v> for f64 {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        f64_into(alloc, *self, out);
        None
    }
}

impl<'v> Input<'v> for f32 {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        f64_into(alloc, *self as f64, out);
        None
    }
}

impl<'v> Input<'v> for Prim {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        match *self {
            Prim::Nil => out.write(Value::NIL),
            Prim::Int(v) => int_into(alloc, v, out),
            Prim::F64(v) => f64_into(alloc, v, out),
            Prim::Bool(v) => out.write(Value::from_bool(v)),
        }
        None
    }
}

impl<'v> Input<'v> for bool {
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        out.write(Value::from_bool(*self));
        None
    }
}

impl<'v> Input<'v> for &str {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: stored into the scanned `out` at once
        out.write(unsafe { Value::from_str(vm, self) });
        None
    }
}

impl<'v> Input<'v> for &[u8] {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: stored into the scanned `out` at once
        out.write(unsafe { Value::from_u8_slice(vm, self) });
        None
    }
}

impl<'v, 'a> Deref for Slot<'v, 'a> {
    type Target = Value<'v>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        unsafe { self.0.as_ref() }
    }
}

impl<'v, 'a> AsRef<Value<'v>> for Slot<'v, 'a> {
    #[inline]
    fn as_ref(&self) -> &Value<'v> {
        self
    }
}

struct RootInner<'v>(Value<'v>);

unsafe impl<'v> Collect for RootInner<'v> {
    const CYCLIC: bool = true;
    type Annex = ();

    fn accept(&self, visit: &mut dyn arena::Visit) -> ControlFlow<()> {
        self.0.accept(visit)
    }

    fn clear(&mut self) {
        self.0 = Value::NIL
    }
}

/// Garbage collector root.
///
/// This is spiritually a [`Value`], except that it's guaranteed to
/// be reachable by the garbage collector by virtue of being registered
/// as a root.  This makes it potentially more expensive than a [`Slot`].
pub struct Root<'v>(Gc<'v, RootInner<'v>>);

impl<'v> Root<'v> {
    /// Create new root.
    #[inline]
    pub fn new(alloc: &mut dyn Alloc<'v>) -> Self {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        Self(Gc::new(vm.arena(), RootInner(Value::NIL)))
    }
}

impl<'v> Output<'v> for &mut Root<'v> {
    #[inline]
    fn as_slot(&mut self, _: private::Sealed) -> Slot<'v, '_> {
        let inner = self.0.try_get_mut().unwrap();
        // Safety: `try_get_mut` only works if the RootInner has exactly 1 strong reference
        // and 1 weak reference, meaning we own it, which should always be the case as we never
        // clone/duplicate the underlying GC smart pointer.
        // The garbage collector can still obtain an mutable/immutable references during cycle walking,
        // which is why `Slot` stores a pointer rather than an `&mut` and never gives out an
        // `&mut`; it only permits reading (either stealing or `dup`ing the `Value`) or overwriting.
        // This means when the world is stopped for GC, no mutable references should be
        // outstanding.  Furthermore, the GC only obtains a mutable reference on objects that
        // need to be cleared to break cycles, but a root guarantees non-cyclic liveness, so it
        // will only obtain immutable references for child visiting.
        unsafe { Slot::new(NonNull::from(&mut (*inner).0)) }
    }
}

impl<'v> Deref for Root<'v> {
    type Target = Value<'v>;

    fn deref(&self) -> &Self::Target {
        let inner = self.0.try_get().unwrap();
        // Safety: `try_get` only works if the RootInner has exactly 1 strong reference
        // and 1 weak reference, meaning we own it, which should always be the case as we never
        // clone/duplicate the underlying GC smart pointer.  Because the GC only obtains mutable
        // references on trash objects during cycle collection, and a root guarantees liveness,
        // it will only obtain immutable references which do not conflict with the one we return
        // here.
        unsafe { &(*inner).0 }
    }
}

impl<'v> AsRef<Value<'v>> for Root<'v> {
    fn as_ref(&self) -> &Value<'v> {
        self
    }
}

impl<'v> Input<'v> for &Root<'v> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the copy is stored into the scanned `out` at once
        out.write(unsafe { self.dup() });
        None
    }
}

/// The root's value moves in; the root is returned so it can be restored.
impl<'v> Input<'v> for &mut Root<'v> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let inner = self.0.try_get_mut().unwrap();
        // Safety: as for the `Output` impl above, the root's cell is scanned and stable.
        unsafe {
            out.write((*inner).0.take());
            Some(Slot::new(NonNull::from(&mut (*inner).0)))
        }
    }
}

/// Interior-mutable [`Value`] holder.
///
/// A holder that is reachable while other code runs (frame slots, strand state, object
/// slots) keeps its value here. Reading is by [`dup`](Value::dup) through [`Input`], or
/// by borrowing with [`as_ref`](Self::as_ref). Writing goes through a [`Slot`] from
/// [`slot`](Self::slot), which replaces the old value and drops it only after the
/// write: a drop can run native code that reaches the same cell.
#[repr(transparent)]
pub(crate) struct ValueCell<'v>(UnsafeCell<Value<'v>>);

/// An owned value moves in, with no allocation.
impl<'v> ValueCell<'v> {
    /// Wrap an owned value in a cell.
    ///
    /// # Safety
    /// The cell is loose until it lands in a scanned location, so `value` must reach
    /// one with no allocation or strand access in between.
    #[inline]
    pub(crate) unsafe fn from_value(value: Value<'v>) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// Unwrap the cell into its owned value.
    ///
    /// # Safety
    /// The value is loose, so it must reach a scanned location with no allocation or
    /// strand access in between.
    #[inline]
    pub(crate) unsafe fn into_value(self) -> Value<'v> {
        self.0.into_inner()
    }

    #[inline]
    /// # Safety
    /// The cell is loose until it lands in a scanned location; as for
    /// [`Value::from_input`].
    pub(crate) unsafe fn new(alloc: &mut dyn Alloc<'v>, input: impl Input<'v>) -> Self {
        // SAFETY: the caller takes over the result's looseness
        Self(UnsafeCell::new(unsafe { Value::from_input(alloc, input) }))
    }

    /// Visit the stored value for the garbage collector.
    #[inline]
    pub(crate) fn accept(&self, visit: &mut dyn arena::Visit) -> ControlFlow<()> {
        // Safety: a `Slot` into the cell never keeps a `&mut` alive, and no write is
        // in progress while the collector runs.
        unsafe { (*self.0.get()).accept(visit) }
    }

    /// Borrow the stored value.
    ///
    /// # Safety
    /// Nothing may write the cell while the borrow is alive.
    #[inline]
    pub(crate) unsafe fn as_ref(&self) -> &Value<'v> {
        unsafe { &*self.0.get() }
    }

    /// Clear the cell to nil with no [`Alloc`] witness.
    ///
    /// # Safety
    /// The cell belongs to an object the collector is clearing as unreachable, or no
    /// strand can run, and no other access to the cell is alive.
    #[inline]
    pub(crate) unsafe fn clear(&self) {
        // SAFETY: as for `slot`; the caller excludes collections
        unsafe { self.slot() }.write(Value::NIL)
    }

    /// Obtain a [`Slot`] for writing the cell.
    ///
    /// # Safety
    /// No other access to the cell may happen while the slot is alive, except reads
    /// that do not borrow across a write.
    #[inline]
    pub(crate) unsafe fn slot(&self) -> Slot<'v, '_> {
        // Safety: `UnsafeCell::get` is never null.
        Slot(unsafe { NonNull::new_unchecked(self.0.get()) }, PhantomData)
    }

    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut Value<'v> {
        self.0.get()
    }
}

impl<'v> Default for ValueCell<'v> {
    #[inline]
    fn default() -> Self {
        Self(UnsafeCell::new(Value::NIL))
    }
}

impl<'v> Input<'v> for &ValueCell<'v> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // Dup rather than peek: the same cell may be written through a `Slot` while
        // the input is in use.
        // Safety: a `Slot` into the cell never keeps a `&mut` alive across this read
        out.write(unsafe { (*self.0.get()).dup() });
        None
    }
}

/// The rooted cells of a [`with_slots_dynamic!`](crate::strand::with_slots_dynamic) frame.
///
/// The frame starts with a fixed number of cells and grows by [`Self::push`]. Its cells
/// never move, so a pushed slot stays valid while later pushes add more.
pub(crate) struct Slots<'v, 'a>(&'a MonoVec<ValueCell<'v>>);

impl<'v, 'a> Slots<'v, 'a> {
    /// # Safety
    /// The frame roots `cells` for `'a`, and nothing else forms a slot into them.
    pub(crate) unsafe fn new(cells: &'a MonoVec<ValueCell<'v>>) -> Self {
        Self(cells)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn at(&mut self, index: usize) -> Slot<'v, '_> {
        // SAFETY: `self` is borrowed exclusively for as long as the slot lives
        unsafe { self.0[index].slot() }
    }

    /// Adds a nil cell to the frame, returning a slot into it.
    ///
    /// Pushed slots borrow `self` shared, so several can be live at once; [`Self::at`]
    /// and [`Self::iter_mut`] wait until none is. Pushing allocates no GC memory.
    pub(crate) fn push(&self) -> Slot<'v, '_> {
        // SAFETY: the cell is new and never moves, and this is the only slot into it
        // until `self` can be borrowed exclusively again
        unsafe { self.0.push_ref(ValueCell::default()).slot() }
    }

    /// The slots in order, each borrowed from `self`.
    pub(crate) fn iter_mut(&mut self) -> impl ExactSizeIterator<Item = Slot<'v, '_>> {
        let cells = self.0;
        // SAFETY: the cells are distinct, and `self` is borrowed for as long as any
        // of the slots lives
        (0..cells.len()).map(move |index| unsafe { cells[index].slot() })
    }
}

impl<'v, 'a> IntoIterator for Slots<'v, 'a> {
    type Item = Slot<'v, 'a>;
    type IntoIter = SlotsIntoIter<'v, 'a>;

    /// The slots in order, each for the rest of the frame.
    fn into_iter(self) -> Self::IntoIter {
        SlotsIntoIter {
            cells: self.0,
            range: 0..self.0.len(),
        }
    }
}

/// The iterator [`Slots::into_iter`] returns.
pub(crate) struct SlotsIntoIter<'v, 'a> {
    cells: &'a MonoVec<ValueCell<'v>>,
    range: std::ops::Range<usize>,
}

impl<'v, 'a> Iterator for SlotsIntoIter<'v, 'a> {
    type Item = Slot<'v, 'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.range.next()?;
        // SAFETY: consuming the `Slots` ended every other way to reach the cells, and
        // each is yielded once
        Some(unsafe { self.cells[index].slot() })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}

impl ExactSizeIterator for SlotsIntoIter<'_, '_> {}

/// [`Input`] which becomes a well-known type object
#[non_exhaustive]
pub enum TypeObject {
    /// `std.Value`, the universal supertype
    Value,
    /// `std.Type`, the type of types
    Type,
    /// `std.Error`, the supertype of every error type
    Error,
    /// `std.UnsupportedError`
    UnsupportedError,
    /// `std.ImmutableError`
    ImmutableError,
    /// `std.ConcurrencyError`
    ConcurrencyError,
    /// `std.ConflictError`
    ConflictError,
    /// `std.DeadlockError`
    DeadlockError,
    /// `std.TypeError`
    TypeError,
    /// `std.ValueError`
    ValueError,
    /// `std.DataError`
    DataError,
    /// `std.ShapeError`
    ShapeError,
    /// `std.ShapelessError`
    ShapelessError,
    /// `std.MissingItemError`
    MissingItemError,
    /// `std.UnexpectedItemError`
    UnexpectedItemError,
    /// `std.StateError`
    StateError,
    /// `std.IndexError`
    IndexError,
    /// `std.FieldError`
    FieldError,
    /// `std.UnexpectedPosError`
    UnexpectedPosError,
    /// `std.UnexpectedKeyError`
    UnexpectedKeyError,
    /// `std.MissingPosError`
    MissingPosError,
    /// `std.MissingKeyError`
    MissingKeyError,
    /// `std.OverflowError`
    OverflowError,
    /// `std.ZeroDivError`
    ZeroDivError,
    /// `std.SinkStop`
    SinkStop,
    /// `std.IterStop`
    IterStop,
    /// `std.CyclicImportError`
    CyclicImportError,
    /// `std.ImportError`
    ImportError,
    /// `std.CompileError`
    CompileError,
    /// `std.RuntimeError`
    RuntimeError,
    /// `std.CanceledError`
    CanceledError,
    /// `std.TimedOutError`
    TimedOutError,
    /// `std.Iter`
    Iter,
    /// `std.Iterable`
    Iterable,
    /// `std.Sink`
    Sink,
    /// `io.Io`, the abstract supertype of byte streams
    Io,
    /// `std.Func`, the abstract supertype of callables
    Func,
    /// `std.FmtValue`, a value bound to a format specification
    FmtValue,
    /// `std.FmtParam`, an unbound position in a sequence
    FmtParam,
    /// `std.Fmt`, a sequence of literal text, bound interpolations, and
    /// unbound parameters
    Fmt,
}

impl TypeObject {
    pub(crate) fn value<'v>(&self, vm: &'v Vm<'v>) -> &'v Value<'v> {
        let builtins = vm.singletons();
        match self {
            TypeObject::Value => &builtins.value,
            TypeObject::Type => &builtins.type_obj,
            TypeObject::Error => &builtins.error,
            TypeObject::UnsupportedError => &builtins.error_unsupported,
            TypeObject::ImmutableError => &builtins.error_immutable,
            TypeObject::ConcurrencyError => &builtins.error_concurrency,
            TypeObject::ConflictError => &builtins.error_conflict,
            TypeObject::DeadlockError => &builtins.error_deadlock,
            TypeObject::TypeError => &builtins.error_type,
            TypeObject::ValueError => &builtins.error_value,
            TypeObject::DataError => &builtins.error_data,
            TypeObject::ShapeError => &builtins.error_shape,
            TypeObject::ShapelessError => &builtins.error_shapeless,
            TypeObject::MissingItemError => &builtins.error_missing_item,
            TypeObject::UnexpectedItemError => &builtins.error_unexpected_item,
            TypeObject::StateError => &builtins.error_state,
            TypeObject::IndexError => &builtins.error_index,
            TypeObject::FieldError => &builtins.error_field,
            TypeObject::UnexpectedPosError => &builtins.error_unexpected_pos,
            TypeObject::UnexpectedKeyError => &builtins.error_unexpected_key,
            TypeObject::MissingPosError => &builtins.error_missing_pos,
            TypeObject::MissingKeyError => &builtins.error_missing_key,
            TypeObject::OverflowError => &builtins.error_overflow,
            TypeObject::ZeroDivError => &builtins.error_zerodiv,
            TypeObject::SinkStop => &builtins.error_sink_stop,
            TypeObject::IterStop => &builtins.error_iter_stop,
            TypeObject::CyclicImportError => &builtins.error_cyclic_import,
            TypeObject::ImportError => &builtins.error_import,
            TypeObject::CompileError => &builtins.error_compile,
            TypeObject::RuntimeError => &builtins.error_runtime,
            TypeObject::CanceledError => &builtins.error_canceled,
            TypeObject::TimedOutError => &builtins.error_timed_out,
            TypeObject::Iter => &builtins.input_iter,
            TypeObject::Iterable => &builtins.iterable,
            TypeObject::Sink => &builtins.output_iter,
            TypeObject::Io => &builtins.io,
            TypeObject::Func => &builtins.func,
            TypeObject::FmtValue => crate::stdlib::fmt::fmt_value_singleton(vm),
            TypeObject::FmtParam => crate::stdlib::fmt::fmt_param_singleton(vm),
            TypeObject::Fmt => crate::stdlib::fmt::fmt_singleton(vm),
        }
    }
}

impl<'v> Input<'v> for TypeObject {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: the copy is stored into the scanned `out` at once
        out.write(unsafe { self.value(vm).dup() });
        None
    }
}

/// [`Input`] which becomes the `nil` value
pub struct Nil;

impl<'v> Input<'v> for Nil {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        _alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        out.write(Value::NIL);
        None
    }
}

/// [`Input`] which becomes a well-known singleton object
#[non_exhaustive]
pub enum Singleton {
    /// `std.null`
    Null,
}

impl Singleton {
    fn value<'v>(&self, vm: &'v Vm<'v>) -> &'v Value<'v> {
        match self {
            Singleton::Null => &vm.singletons().null,
        }
    }
}

impl<'v> Input<'v> for Singleton {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        mut out: Slot<'v, '_>,
        _: private::Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        // SAFETY: the copy is stored into the scanned `out` at once
        out.write(unsafe { self.value(vm).dup() });
        None
    }
}
