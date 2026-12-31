use std::{
    borrow::Cow,
    hash::{DefaultHasher, Hasher},
    marker::PhantomData,
    ptr::{self, NonNull},
};

use crate::value::fmt::{Format, Spec};
use dolang_bytecode::{Rest, Variadic};

use crate::{
    arg::Args,
    error::{Error, ErrorKind, Result},
    gc::{
        self, Boxable, Boxed, Collect,
        arena::{self, Arena, Upcast},
    },
    object::{BoundMethod, class::get_native_slot, interface::Request, tuple},
    sig,
    strand::{PinScope, Pinned, Strand},
    sym::{self, Sym},
    unpack,
    value::{Input, Output, Slot, StrEmbryo, TypeObject, Value, ValueCell, private::Sealed},
    vm::{Alloc, AllocExt, Vm},
    with_slots,
};

bitflags::bitflags! {
    /// Properties of a type that bear on instantiating it and inheriting from it.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct TypeFlags: u8 {
        /// The type can't be instantiated, though its subclasses can.
        const ABSTRACT = 1 << 0;
        /// The type refuses subclasses.
        const FINAL = 1 << 1;
        /// The type combines with unrelated disjoint types. A mixable built-in's
        /// nearest disjoint ancestor is `Value`, except for error kinds; see
        /// `class::disjoint_ancestor`.
        const MIXABLE = 1 << 2;
        /// The type's other flags are settled. Tracked only for classes written in Do;
        /// see `class::freeze`.
        const FROZEN = 1 << 3;
        /// A native type without a representation, so an instance of a subclass has no
        /// native slot for it.
        const STATELESS = 1 << 4;
        /// Any module may inherit from the type. Without it, only the declaring module
        /// may, and those a class written in Do names.
        const UNSEALED = 1 << 5;
        /// The type's direct subclasses are the only kinds of it, for the type checker.
        const EXHAUSTIVE = 1 << 6;
    }
}

pub(crate) struct Inspect<'v, 'a> {
    pub(crate) flags: TypeFlags,
    pub(crate) members: &'a [Member<'v, 'a>],
    pub(crate) type_members: &'a [Member<'v, 'a>],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MemberKind {
    Method,
    Getter,
    Setter,
    Property,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Member<'v, 'a> {
    pub(crate) sym: Sym<'v, 'a>,
    pub(crate) kind: MemberKind,
}

impl<'v, 'a> Member<'v, 'a> {
    pub(crate) const fn new(sym: Sym<'v, 'a>, kind: MemberKind) -> Self {
        Self { sym, kind }
    }

    pub(crate) const fn method(sym: Sym<'v, 'a>) -> Self {
        Self::new(sym, MemberKind::Method)
    }

    pub(crate) const fn coerce_static_slice<'b>(
        slice: &'b [Member<'static, 'static>],
    ) -> &'b [Self] {
        // SAFETY: a static symbol must be well-known, and well-known symbols
        // have the same identity in every VM.
        unsafe { std::mem::transmute(slice) }
    }
}

/// A static member list. A leading `..Value` includes the members every value has,
/// which a concrete type implements itself.
macro_rules! members {
    (..Value $(, $($rest:tt)*)?) => {
        $crate::object::protocol::members![
            Method($crate::sym::HASH_METHOD),
            Method($crate::sym::EQ_METHOD),
            Method($crate::sym::REQ_METHOD),
            Method($crate::sym::NE_METHOD),
            Method($crate::sym::RNE_METHOD),
            Method($crate::sym::STR_METHOD),
            Method($crate::sym::DBG_METHOD),
            Method($crate::sym::VERBATIM_METHOD),
            Method($crate::sym::GET_METHOD),
            Method($crate::sym::SET_METHOD),
            $($($rest)*)?
        ]
    };
    ($($kind:ident($tag:expr)),* $(,)?) => {{
        const MEMBERS: &[$crate::object::protocol::Member<'static, 'static>] = &[
            $($crate::object::protocol::Member::new(
                $crate::sym::Sym::well_known($tag),
                $crate::object::protocol::MemberKind::$kind,
            )),*
        ];
        $crate::object::protocol::Member::coerce_static_slice(MEMBERS)
    }};
}

pub(crate) use members;

pub trait Spread<'v, 's> {
    fn positional(
        &mut self,
        strand: &mut Strand<'v, 's>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn symbol(
        &mut self,
        strand: &mut Strand<'v, 's>,
        key: Sym<'v, '_>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn keyed(
        &mut self,
        strand: &mut Strand<'v, 's>,
        key: Slot<'v, '_>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
}

pub(crate) trait Protocol<'v>: Boxable<Header> + Collect + 'v {
    /// Module of the type named by [`NAME`](Self::NAME).
    const MODULE: &'v str = "";
    /// Name of the type the default [`op_display`](Self::op_display) and
    /// [`op_debug`](Self::op_debug) print. A type object's impl names the type itself,
    /// as `std.Int`; an instance's impl names the type it prints as, which may differ
    /// from its [`op_type`](Self::op_type). It also names the impl's native frames, so
    /// an impl leaves it empty only if it overrides both and turns
    /// [`NATIVE_FRAMES`](Self::NATIVE_FRAMES) off.
    const NAME: &'v str = "";
    /// Whether the vtbl glue pushes a native frame named `MODULE.NAME` around an
    /// operation that is the first native step of a logical operation, delegated or
    /// not (see [`Strand::start_op`]). An impl whose operations run Do code, which the
    /// interpreter frames, or that frames itself turns it off. An impl with frames on
    /// must set [`NAME`](Self::NAME).
    const NATIVE_FRAMES: bool = true;
    /// Whether this impl is a type object, whose [`op_tcall`](Self::op_tcall) runs
    /// its instances' methods. It also selects the type-object forms of the default [`op_display`](Self::op_display)
    /// and [`op_debug`](Self::op_debug).
    const TYPE_OBJECT: bool = false;
    /// Whether the vtbl glue dispatches a special method called by name, such as
    /// `x.(get) :f:`, straight to the matching operation without calling
    /// [`op_mcall`](Self::op_mcall), and binds a member every value has without
    /// calling [`op_get`](Self::op_get). An impl that resolves some special names
    /// itself turns it off and calls [`recv_special_mcall`] for the rest.
    const SPECIAL_MCALL: bool = !Self::TYPE_OBJECT;

    async fn op_call<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _args: Args<'v, 'a>,
        _out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "call not supported"))
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        recv_mcall(strand, this, method, args, out).await
    }

    /// Call `method` as this type's own instance implementation, on the instance that
    /// `args` begins with, without dispatching on that instance: what `impl(T).m x ...`
    /// runs. Only a type object implements it; the default treats it as a concrete
    /// type (see [`concrete_tcall`]).
    async fn op_tcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if !Self::TYPE_OBJECT {
            return Err(Error::type_error(strand, "not a type"));
        }
        with_slots!(strand, |mut ty| {
            strand.store(Slot::reborrow(&mut ty), &this);
            concrete_tcall(strand, &ty, method, args, out).await
        })
    }

    fn op_type<'a, 's>(this: Recv<'v, 'a, Self>, strand: &'a mut Strand<'v, 's>, out: Slot<'v, 'a>);

    fn op_subtype<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        supertype: &Value<'v>,
    ) -> bool {
        supertype.eq(strand, &this).unwrap_or(false)
            || supertype.eq(strand, TypeObject::Value).unwrap_or(false)
    }

    #[allow(unused_variables)]
    fn op_inspect<'a>(this: Recv<'v, 'a, Self>, vm: &Vm<'v>) -> Option<Inspect<'v, 'a>> {
        None
    }

    /// Fill a native slot on this object identified by `type_obj` with `native`.
    ///
    /// Called during class-instance construction to register a native super object in the
    /// appropriate slot.  The default implementation returns a type error; only
    /// [`ClassInstance`](crate::object::class::ClassInstance) provides a meaningful
    /// implementation.
    #[allow(unused_variables)]
    fn op_fill<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "fill not supported"))
    }

    /// Offer Rust interfaces to an interface query; see [`Request`].
    #[allow(unused_variables)]
    fn op_provide<'a, 's>(
        this: Recv<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        Ok(())
    }

    fn op_verbatim<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::op_display(this, strand, w)
    }

    /// A type object displays as its qualified name, and anything else as its debug
    /// form.
    fn op_display<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        if displays_as_type(strand, &this) {
            let vtbl = unsafe { this.as_erased().vtbl() };
            debug_assert!(!vtbl.name.is_empty(), "type object without a name");
            crate::fmt!(strand, w, "{}.{}", vtbl.module, vtbl.name)
        } else {
            Self::op_debug(this, strand, w)
        }
    }

    /// A type object debugs as its display form in `<type …>`, and anything else as
    /// `<MODULE.NAME>`.
    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        if displays_as_type(strand, &this) {
            w.write_str(strand, "<type ")?;
            Self::op_display(this, strand, w)?;
            w.write_str(strand, ">")
        } else {
            let vtbl = unsafe { this.as_erased().vtbl() };
            debug_assert!(!vtbl.name.is_empty(), "object without a debug form");
            crate::fmt!(strand, w, "<{}.{}>", vtbl.module, vtbl.name)
        }
    }

    fn op_fmt<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        default_fmt(this.as_erased(), strand, spec, w)
    }

    fn op_bool<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        _strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, bool> {
        Ok(true)
    }

    fn op_eq<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`==`"))
    }
    fn op_req<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_eq(this, strand, other, out)
    }

    fn op_ne<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut out = out;
        Self::op_eq(this, strand, other, Slot::reborrow(&mut out))?;
        let equal = out.op_bool(strand)?;
        strand.store(&mut out, Value::from_bool(!equal));
        Ok(())
    }
    fn op_rne<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_ne(this, strand, other, out)
    }

    fn op_neg<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "negation not supported"))
    }

    fn op_bnot<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "bitwise inverse not supported"))
    }

    fn op_band<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`&`"))
    }
    fn op_rband<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_band(this, strand, other, out)
    }

    fn op_bor<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`|`"))
    }
    fn op_rbor<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_bor(this, strand, other, out)
    }

    fn op_bxor<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`^`"))
    }
    fn op_rbxor<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_bxor(this, strand, other, out)
    }

    fn op_shl<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`<<`"))
    }
    fn op_rshl<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "reflected `<<`"))
    }

    fn op_shr<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`>>`"))
    }
    fn op_rshr<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "reflected `>>`"))
    }

    fn op_add<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`+`"))
    }
    fn op_radd<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_add(this, strand, other, out)
    }

    fn op_sub<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`-`"))
    }

    fn op_rsub<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "reflected `-`"))
    }

    fn op_mul<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`*`"))
    }
    fn op_rmul<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Self::op_mul(this, strand, other, out)
    }

    fn op_div<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`/`"))
    }

    fn op_rdiv<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "reflected `/`"))
    }

    fn op_ediv<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`//`"))
    }

    fn op_rediv<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "reflected `//`"))
    }

    fn op_mod<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`%`"))
    }

    fn op_rmod<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "reflected `%`"))
    }

    fn op_lt<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _other: &Value<'v>,
        _out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Err(Error::unsupported(strand, "`<`"))
    }

    fn op_lte<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut out = out;
        Self::op_lt(this.clone(), strand, other, Slot::reborrow(&mut out))?;
        let mut result = out.op_bool(strand)?;
        if !result {
            Self::op_eq(this, strand, other, Slot::reborrow(&mut out))?;
            result = out.op_bool(strand)?;
        }
        strand.store(&mut out, Value::from_bool(result));
        Ok(())
    }

    fn op_gt<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        with_slots!(strand, |mut receiver| {
            strand.store(&mut receiver, this);
            other.op_lt_direct(strand, &receiver, out)
        })
    }

    fn op_gte<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        with_slots!(strand, |mut receiver| {
            strand.store(&mut receiver, this);
            other.op_lte_direct(strand, &receiver, out)
        })
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if is_universal_member(field) {
            BoundMethod::create(strand, &this, field, out);
            Ok(())
        } else {
            Err(Error::type_error(strand, "field get not supported"))
        }
    }

    fn op_set<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _field: Sym<'v, 'a>,
        _value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "field set not supported"))
    }

    fn op_index<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _index: &Value<'v>,
        _out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "indexing not supported"))
    }

    fn op_assign<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        _index: Slot<'v, 'a>,
        _value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "index assignment not supported"))
    }

    /// The default hash is of identity: the delegator's, if there is one.
    fn op_hash<'a, 's>(
        this: Recv<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        match this.delegator() {
            Some(delegator) => delegator.repr_hash(hasher),
            None => ptr::hash(gc::Pin::into_raw(this.receiver).as_ptr(), hasher),
        }
        Ok(())
    }

    async fn op_next<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        Err(Error::type_error(
            strand,
            "iteration protocol not supported",
        ))
    }

    async fn op_put<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _item: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "sink protocol not supported"))
    }

    async fn op_iter<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(
            strand,
            "iteration protocol not supported",
        ))
    }

    async fn op_sink<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::type_error(strand, "sink protocol not supported"))
    }

    async fn op_spread<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        let _ = (this, sink);
        Err(Error::type_error(
            strand,
            "spreading protocol not supported",
        ))
    }

    #[allow(unused_variables)]
    async fn op_unpack<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(Error::cannot_unpack(strand, &this))
    }
}

/// Unpack operation specification and output slots.
///
/// This type is passed to [`Object::unpack`](crate::object::native::Object::unpack)
/// implementations to describe what values should be extracted from the object and
/// where they should be stored. It supports:
///
/// - **Positional parameters**: Required and optional positional values
/// - **Keyed parameters**: Named values accessed by symbol or constant key
/// - **Rest capture**: Capturing remaining values, of either kind or of one kind
///
/// # Usage Pattern
///
/// Implementations should iterate over the unpack specification using [`iter()`](Self::iter),
/// which yields [`UnpackItem`] variants describing each parameter. For each item:
///
/// 1. Extract or compute the corresponding value from the object
/// 2. Store it in the provided [`Slot`]
/// 3. If the value is missing and required, return an error
/// 4. If the value is missing and optional, use the provided default
///
/// # Read-only contract
///
/// Unpacking must not change the receiver, on success or failure. Captured rests
/// must be separate values that can be unpacked and spread without consuming them.
pub struct Unpack<'v, 'a> {
    inner: &'a sig::Unpack<'v, 'a>,
    cells: &'a [ValueCell<'v>],
}

impl<'v, 'a> Unpack<'v, 'a> {
    /// Pairs a signature with the cells its items are stored in, in layout order.
    ///
    /// # Safety
    ///
    /// `cells` must be rooted for `'a`, and nothing else may access them while the
    /// result lives.
    pub(crate) unsafe fn new(inner: &'a sig::Unpack<'v, 'a>, cells: &'a [ValueCell<'v>]) -> Self {
        debug_assert_eq!(cells.len(), inner.len());
        Self { inner, cells }
    }

    /// Returns the number of required positional parameters.
    ///
    /// These must be provided or the unpack operation should fail.
    #[inline]
    pub fn required(&self) -> usize {
        self.inner.required
    }

    /// Returns the number of optional positional parameters.
    ///
    /// These have default values provided in the unpack specification.
    #[inline]
    pub fn optional(&self) -> usize {
        self.inner.optional.len()
    }

    /// Returns the number of required keyed parameters.
    ///
    /// These must be provided or the unpack operation should fail.
    #[inline]
    pub fn required_keys(&self) -> usize {
        self.inner
            .keys
            .iter()
            .map(|k| k.default.is_none() as usize)
            .sum()
    }

    /// Returns the first required key parameter, if present.
    #[inline]
    pub fn first_required_key(&self) -> Option<impl Input<'v> + '_> {
        self.inner.keys.iter().find_map(|k| {
            if k.default.is_none() {
                Some(&k.kind)
            } else {
                None
            }
        })
    }

    /// Returns the number of optional keyed parameters.
    ///
    /// These have default values provided in the unpack specification.
    #[inline]
    pub fn optional_keys(&self) -> usize {
        self.inner
            .keys
            .iter()
            .map(|k| k.default.is_some() as usize)
            .sum()
    }

    /// Returns how positional items left over after the positional parameters are
    /// handled.
    ///
    /// - [`Rest::None`]: the unpack operation should fail if any remain.
    /// - [`Rest::Discard`]: they are ignored.
    /// - [`Rest::Capture`]: iteration yields an [`UnpackItem::Rest`] or
    ///   [`UnpackItem::PosRest`] to receive them.
    ///
    /// A `...name` rest takes leftovers of both kinds, so this and
    /// [`key_rest`](Self::key_rest) agree for it; see [`mixed_rest`](Self::mixed_rest).
    #[inline]
    pub fn pos_rest(&self) -> Rest {
        self.inner.variadic.positional()
    }

    /// Returns how keyed items not matched by a key parameter are handled.
    ///
    /// As for [`pos_rest`](Self::pos_rest), except that a capture is an
    /// [`UnpackItem::Rest`] or [`UnpackItem::KeyRest`].
    #[inline]
    pub fn key_rest(&self) -> Rest {
        self.inner.variadic.keyed()
    }

    /// Returns if leftovers of both kinds go to a single `...` rest, which keeps
    /// their order.
    #[inline]
    pub fn mixed_rest(&self) -> bool {
        matches!(self.inner.variadic, Variadic::Discard | Variadic::Capture)
    }

    /// Stores an empty tuple in `out`.
    ///
    /// A source without positional items uses this to fill an [`UnpackItem::PosRest`].
    pub fn empty_pos_rest<'s>(strand: &mut Strand<'v, 's>, mut out: impl Output<'v>) {
        tuple::create(strand, [], Slot::from_output(&mut out));
    }

    /// Stores `std.null`, the empty iterator, in `out`.
    ///
    /// A source without keyed items uses this to fill an [`UnpackItem::KeyRest`].
    pub fn empty_key_rest<'s>(strand: &mut Strand<'v, 's>, out: impl Output<'v>) {
        strand.store(out, &strand.singletons().null);
    }

    /// Returns an iterator over the unpack specification.
    ///
    /// The iterator yields [`UnpackItem`] variants in order:
    /// 1. Required positional items
    /// 2. Optional positional items
    /// 3. Key items (both required and optional)
    /// 4. Captured rests, if any: a [`Rest`](UnpackItem::Rest), or a
    ///    [`PosRest`](UnpackItem::PosRest) and/or [`KeyRest`](UnpackItem::KeyRest)
    ///
    /// The items borrow `self`, so their slots can't outlive it or alias another
    /// iteration's.
    pub fn iter(&mut self) -> UnpackIter<'v, '_> {
        UnpackIter {
            inner: self.inner,
            cells: self.cells,
            i: 0,
        }
    }
}

impl<'v> Unpack<'v, '_> {
    /// Unpacks a source of `len` positional items and no keyed ones.
    ///
    /// `item` stores item `i` in its slot. `rest` stores the items left after the first
    /// `consumed` in a `...name` or `*name` rest. A `**name` rest is empty, as for
    /// [`empty_key_rest`](Self::empty_key_rest).
    pub(crate) fn sequence<'s>(
        mut self,
        strand: &mut Strand<'v, 's>,
        len: usize,
        mut item: impl FnMut(&mut Strand<'v, 's>, usize, Slot<'v, '_>) -> Result<'v, 's, ()>,
        rest: impl FnOnce(&mut Strand<'v, 's>, usize, Slot<'v, '_>) -> Result<'v, 's, ()>,
    ) -> Result<'v, 's, ()> {
        let pos_rest = self.pos_rest();
        let mut position = 0;
        let mut rest = Some(rest);
        for entry in self.iter() {
            match entry {
                UnpackItem::Pos { slot, default } => {
                    if position < len {
                        item(strand, position, slot)?;
                    } else if let Some(default) = default {
                        strand.store(slot, default);
                    } else {
                        return Err(Error::missing_positional(strand, position));
                    }
                    position += 1;
                }
                UnpackItem::SymKey { key, slot, default } => match default {
                    Some(default) => strand.store(slot, default),
                    None => return Err(Error::missing_key(strand, key)),
                },
                UnpackItem::ConstKey { key, slot, default } => match default {
                    Some(default) => strand.store(slot, default),
                    None => return Err(Error::missing_key(strand, key)),
                },
                UnpackItem::Rest { slot } | UnpackItem::PosRest { slot } => {
                    if let Some(rest) = rest.take() {
                        rest(strand, position.min(len), slot)?;
                    }
                }
                UnpackItem::KeyRest { slot } => Self::empty_key_rest(strand, slot),
            }
        }
        if position < len && pos_rest == Rest::None {
            return Err(Error::unexpected_positional(strand, position));
        }
        Ok(())
    }
}

impl<'v> Unpack<'v, '_> {
    /// Unpacks positional items read from a cursor, for a source without keyed
    /// items.
    ///
    /// `next` stores the item at `cursor` and advances it, or returns `false` at the
    /// end. `rest` stores the items from `cursor` on in a `...name` or `*name` rest. A
    /// `**name` rest is empty, as for [`empty_key_rest`](Self::empty_key_rest).
    pub(crate) fn cursor<'s, C>(
        mut self,
        strand: &mut Strand<'v, 's>,
        cursor: C,
        mut next: impl FnMut(&mut Strand<'v, 's>, &mut C, Slot<'v, '_>) -> bool,
        rest: impl FnOnce(&mut Strand<'v, 's>, C, Slot<'v, '_>) -> Result<'v, 's, ()>,
    ) -> Result<'v, 's, ()> {
        let pos_rest = self.pos_rest();
        let mut position = 0;
        let mut cursor = Some(cursor);
        let mut rest = Some(rest);
        for entry in self.iter() {
            match entry {
                UnpackItem::Pos { mut slot, default } => {
                    let found = match &mut cursor {
                        Some(c) => next(strand, c, Slot::reborrow(&mut slot)),
                        None => false,
                    };
                    if !found {
                        match default {
                            Some(default) => strand.store(slot, default),
                            None => return Err(Error::missing_positional(strand, position)),
                        }
                    }
                    position += 1;
                }
                UnpackItem::SymKey { key, slot, default } => match default {
                    Some(default) => strand.store(slot, default),
                    None => return Err(Error::missing_key(strand, key)),
                },
                UnpackItem::ConstKey { key, slot, default } => match default {
                    Some(default) => strand.store(slot, default),
                    None => return Err(Error::missing_key(strand, key)),
                },
                UnpackItem::Rest { slot } | UnpackItem::PosRest { slot } => {
                    if let (Some(rest), Some(cursor)) = (rest.take(), cursor.take()) {
                        rest(strand, cursor, slot)?;
                    }
                }
                UnpackItem::KeyRest { slot } => Self::empty_key_rest(strand, slot),
            }
        }
        if pos_rest == Rest::None
            && let Some(mut cursor) = cursor
            && with_slots!(strand, |extra| next(strand, &mut cursor, extra))
        {
            return Err(Error::unexpected_positional(strand, position));
        }
        Ok(())
    }
}

/// Iterator over unpack specification items.
///
/// Created by [`Unpack::iter()`]. Yields [`UnpackItem`] variants describing
/// each parameter that should be extracted from the object.
pub struct UnpackIter<'v, 'a> {
    inner: &'a sig::Unpack<'v, 'a>,
    cells: &'a [ValueCell<'v>],
    i: usize,
}

/// A single parameter in an unpack operation.
///
/// Each variant describes what value to extract and where to store it:
///
/// - [`Pos`](Self::Pos): Positional parameter accessed by index
/// - [`SymKey`](Self::SymKey): Keyed parameter accessed by symbol
/// - [`ConstKey`](Self::ConstKey): Keyed parameter accessed by constant value
/// - [`Rest`](Self::Rest): Variadic capture of remaining values
/// - [`PosRest`](Self::PosRest): Capture of remaining positional values
/// - [`KeyRest`](Self::KeyRest): Capture of remaining keyed values
///
/// All variants except the rests include an optional default value. If the value
/// cannot be extracted and a default is provided, store the default. If no
/// default is provided, the parameter is required and its absence should
/// result in an error.
pub enum UnpackItem<'v, 'a> {
    /// Positional parameter accessed by sequential index.
    ///
    /// Extract the value at the current position (tracked by implementation)
    /// and store it in `slot`. If the value is missing:
    /// - If `default` is `Some`, store the default value
    /// - If `default` is `None`, this is a required parameter and an error should be returned
    Pos {
        /// Output slot where the value should be stored.
        slot: Slot<'v, 'a>,
        /// Default value if the parameter is optional (None means required).
        default: Option<&'a Value<'v>>,
    },
    /// Keyed parameter accessed by symbol.
    ///
    /// Look up the value associated with `key` and store it in `slot`.
    /// The symbol should be compared by tag (identity), not by name.
    /// If the key is not found:
    /// - If `default` is `Some`, store the default value
    /// - If `default` is `None`, this is a required parameter and an error should be returned
    SymKey {
        /// Symbol key to look up.
        key: Sym<'v, 'a>,
        /// Output slot where the value should be stored.
        slot: Slot<'v, 'a>,
        /// Default value if the parameter is optional (None means required).
        default: Option<&'a Value<'v>>,
    },
    /// Keyed parameter accessed by constant value.
    ///
    /// Look up the value associated with `key` and store it in `slot`.
    /// The key should be compared by hash and equality, similar to dict/`Pack` lookup.
    /// If the key is not found:
    /// - If `default` is `Some`, store the default value
    /// - If `default` is `None`, this is a required parameter and an error should be returned
    ConstKey {
        /// Constant key to look up.
        key: &'a Value<'v>,
        /// Output slot where the value should be stored.
        slot: Slot<'v, 'a>,
        /// Default value if the parameter is optional (None means required).
        default: Option<&'a Value<'v>>,
    },
    /// Variadic capture of remaining values, for a `...name` rest.
    ///
    /// Store an iterator (or other iterable value) in `slot` that will yield
    /// any values not consumed by earlier parameters. This is always the last
    /// item yielded by the iterator.
    ///
    /// For containers (dicts, packs), this typically captures key-value pairs
    /// not matched by earlier keyed parameters. For sequential iterators, this
    /// captures remaining unconsumed values.
    Rest {
        /// Output slot where the iterator should be stored.
        slot: Slot<'v, 'a>,
    },
    /// Capture of remaining positional values, for a `*name` rest.
    ///
    /// Store a value in `slot` that yields or spreads only the positional
    /// values not consumed by earlier parameters, such as an iterator over
    /// them. A source without positional values stores an empty tuple with
    /// [`Unpack::empty_pos_rest`]. It follows any key items.
    PosRest {
        /// Output slot where the value should be stored.
        slot: Slot<'v, 'a>,
    },
    /// Capture of remaining keyed values, for a `**name` rest.
    ///
    /// Store a value in `slot` that spreads only the keyed values not matched
    /// by earlier key parameters, such as a `Pack`. A source without keyed
    /// values stores `std.null` with [`Unpack::empty_key_rest`]. This is
    /// always the last item yielded by the iterator.
    KeyRest {
        /// Output slot where the value should be stored.
        slot: Slot<'v, 'a>,
    },
}

impl<'v, 'a> IntoIterator for Unpack<'v, 'a> {
    type Item = UnpackItem<'v, 'a>;
    type IntoIter = UnpackIter<'v, 'a>;

    /// Iterates as [`iter`](Unpack::iter), but the items' slots last as long as the
    /// cells, since the `Unpack` is used up.
    fn into_iter(self) -> Self::IntoIter {
        UnpackIter {
            inner: self.inner,
            cells: self.cells,
            i: 0,
        }
    }
}

impl<'v, 'a> Iterator for UnpackIter<'v, 'a> {
    type Item = UnpackItem<'v, 'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let inner = self.inner;
        let i = self.i;
        let cell = self.cells.get(i)?;
        self.i += 1;
        // SAFETY: the cells are rooted and exclusive to the `Unpack` this borrows, and
        // each is yielded once
        let slot = unsafe { cell.slot() };
        let positional = inner.required + inner.optional.len();
        Some(if i < inner.required {
            UnpackItem::Pos {
                slot,
                default: None,
            }
        } else if i < positional {
            UnpackItem::Pos {
                slot,
                default: Some(&inner.optional[i - inner.required]),
            }
        } else if let Some(key) = inner.keys.get(i - positional) {
            match &key.kind {
                sig::UnpackKeyKind::Sym(sym) => UnpackItem::SymKey {
                    key: *sym,
                    slot,
                    default: key.default.as_ref(),
                },
                sig::UnpackKeyKind::Const(value) => UnpackItem::ConstKey {
                    key: value,
                    slot,
                    default: key.default.as_ref(),
                },
            }
        } else if inner.variadic == Variadic::Capture {
            UnpackItem::Rest { slot }
        } else if inner.pos_rest_slot() == Some(i) {
            UnpackItem::PosRest { slot }
        } else {
            UnpackItem::KeyRest { slot }
        })
    }
}

pub(crate) fn default_fmt<'v, 's>(
    this: ErasedRecv<'v, '_>,
    strand: &mut Strand<'v, 's>,
    spec: &Spec,
    w: &mut dyn Format<'v>,
) -> Result<'v, 's, ()> {
    use crate::value::fmt::{Fill, Kind, Pad};

    let kind = spec
        .kind
        .ok_or_else(|| crate::value::fmt::unresolved_kind(strand))?;
    if !kind.is_text() {
        return Err(Error::type_error(
            strand,
            format!("unsupported format kind `:{}`", kind.symbol()),
        ));
    }
    if spec.sign.is_some() || spec.alt || spec.fill == Fill::Zero {
        return Err(Error::type_error(strand, "unsupported format option"));
    }
    let vtbl = unsafe { this.header.as_ref().vtbl() };
    let fmt_op = match kind {
        Kind::Str => FmtOp::Display,
        Kind::Dbg => FmtOp::Debug,
        Kind::Verbatim => FmtOp::Verbatim,
        _ => unreachable!(),
    };
    let mut pad = Pad::new(*spec, w);
    (vtbl.op_convert)(this, strand, fmt_op, &mut pad, &&())?;
    pad.finish(strand)
}

#[derive(Clone, Copy)]
enum BinOp {
    Eq,
    Req,
    Ne,
    Rne,
    Band,
    Rband,
    Bor,
    Rbor,
    Bxor,
    Rbxor,
    Shl,
    Rshl,
    Shr,
    Rshr,
    Add,
    Radd,
    Sub,
    Rsub,
    Mul,
    Rmul,
    Div,
    Rdiv,
    Ediv,
    Rediv,
    Mod,
    Rmod,
}

#[derive(Clone, Copy)]
enum FmtOp {
    Verbatim,
    Display,
    Debug,
}

#[derive(Clone, Copy)]
enum UnaryOp {
    Neg,
    Bnot,
}

#[derive(Clone, Copy)]
enum CmpOp {
    Lt,
    Lte,
    Gt,
    Gte,
}

/// Virtual method table for object protocol dispatch.
///
/// ## Vtable Structure
///
/// Each object type has a vtable containing function pointers for all protocol operations. This
/// enables polymorphic dispatch without (fat) dynamic trait objects.  A series of glue functions
/// bridges each entry to a method in the `Protocol` trait.  The `Dispatch` trait and its blanket
/// impl provides a safe wrapper to invoke the operations.
///
/// The vtable is split into two parts:
/// - `base`: GC-related operations (drop, trace, etc.) from `arena::Vtbl`
/// - Protocol methods: Type-specific operations (call, get, set, etc.)
///
/// ## Lifetime Management
///
/// The `'v` lifetime parameter ensures that values returned by methods are tied
/// to the VM's lifetime. The `&'a &'v ()` parameter in each function creates an
/// implied `'v: 'a` bound that can't be expressed explicitly in the type system.
///
/// ## Invariance
///
/// The `PhantomData` field ensures `'v` is treated as invariant.
/// This is necessary for soundness with the GC - we can't allow covariance
/// that would permit unsound lifetime extensions.
///
/// ## Type Safety
///
/// `Vtbl` is not parameterized by the concrete type `T` it was created for. Instead,
/// [`TypeHandle<'v, T>`] wraps a `&'v Vtbl<'v>` with a phantom `T` to witness the erased
/// type, enabling safe downcasts via pointer identity checks.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Vtbl<'v> {
    /// Base vtable for GC operations
    base: arena::Vtbl,
    /// Ensure 'v is invariant.
    /// This prevents "mixing" of objects from different GC arenas.
    phantom: PhantomData<&'v mut &'v ()>,
    pub(crate) module: &'v str,
    pub(crate) name: &'v str,
    pub(crate) native_frames: bool,
    pub(crate) special_mcall: bool,
    op_type: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
        // This introduces an implied 'v: 'a bound which can't be expressed explicitly
        _: &'a &'v (),
    ),
    op_subtype: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        supertype: &Value<'v>,
        _: &'a &'v (),
    ) -> bool,
    op_inspect:
        for<'a> fn(this: ErasedRecv<'v, 'a>, vm: &Vm<'v>, _: &'a &'v ()) -> Option<Inspect<'v, 'a>>,
    op_fill: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_provide: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        request: &mut Request<'v, 's, '_>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_call: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_mcall: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_tcall: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_convert: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        op: FmtOp,
        w: &mut dyn Format<'v>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_fmt: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_bool: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        _: &'a &'v (),
    ) -> Result<'v, 's, bool>,
    op_unary: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        op: UnaryOp,
        out: Slot<'v, '_>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_bin: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        op: BinOp,
        other: &Value<'v>,
        out: Slot<'v, '_>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_cmp: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        op: CmpOp,
        other: &Value<'v>,
        out: Slot<'v, '_>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_get: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_set: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_index: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_assign: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_hash: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
        _: &'a &'v (),
    ) -> Result<'v, 's, ()>,
    op_next: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, bool>,
    op_put: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_iter: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_sink: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_spread: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
    op_unpack: for<'a, 's> fn(
        this: ErasedRecv<'v, 'a>,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
        _: &'a &'v (),
    ) -> Pinned<'v, 's, 'a, ()>,
}

impl<'v> Vtbl<'v> {
    pub(crate) fn new<T: ?Sized + Boxable<Header> + Protocol<'v>>() -> Self {
        const {
            assert!(
                !T::NATIVE_FRAMES || !T::NAME.is_empty(),
                "a `Protocol` impl with native frames on must set `NAME`"
            )
        };
        Self {
            base: *Boxed::<Header, T>::vtbl(),
            phantom: PhantomData,
            module: T::MODULE,
            name: T::NAME,
            native_frames: T::NATIVE_FRAMES,
            special_mcall: T::SPECIAL_MCALL,
            op_type: op_type_glue::<T>,
            op_subtype: op_subtype_glue::<T>,
            op_inspect: op_inspect_glue::<T>,
            op_fill: op_fill_glue::<T>,
            op_provide: op_provide_glue::<T>,
            op_call: op_call_glue::<T>,
            op_mcall: op_mcall_glue::<T>,
            op_tcall: op_tcall_glue::<T>,
            op_convert: op_convert_glue::<T>,
            op_fmt: op_fmt_glue::<T>,
            op_bool: to_bool_glue::<T>,
            op_unary: op_unary_glue::<T>,
            op_bin: op_bin_glue::<T>,
            op_cmp: op_cmp_glue::<T>,
            op_get: op_get_glue::<T>,
            op_set: op_set_glue::<T>,
            op_index: op_index_glue::<T>,
            op_assign: op_assign_glue::<T>,
            op_hash: op_hash_glue::<T>,
            op_next: op_next_glue::<T>,
            op_put: op_put_glue::<T>,
            op_iter: op_iter_glue::<T>,
            op_sink: op_sink_glue::<T>,
            op_spread: op_spread_glue::<T>,
            op_unpack: op_unpack_glue::<T>,
        }
    }
}

unsafe impl<'v> Upcast<arena::Vtbl> for Vtbl<'v> {}

/// Type-safe handle to a registered [`Vtbl`].
///
/// The phantom `T` witnesses which concrete type the vtbl was created for,
/// enabling safe downcasts via pointer identity checks. This replaces the
/// former type parameter on `Vtbl` itself, keeping the vtbl struct concrete
/// while maintaining type safety at API boundaries.
pub(crate) struct TypeHandle<'v, T: ?Sized + 'v> {
    pub(crate) vtbl: NonNull<Vtbl<'v>>,
    _phantom: PhantomData<(&'v Vtbl<'v>, T)>,
}

impl<'v, T: ?Sized + 'v> Copy for TypeHandle<'v, T> {}

impl<'v, T: ?Sized + 'v> Clone for TypeHandle<'v, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'v, T: ?Sized + 'v> TypeHandle<'v, T> {
    /// Create a new type handle from a vtbl reference.
    ///
    /// # Safety
    ///
    /// The vtbl must have been created via `Vtbl::new::<T>()`.
    pub(crate) unsafe fn new(vtbl: NonNull<Vtbl<'v>>) -> Self {
        Self {
            vtbl,
            _phantom: PhantomData,
        }
    }

    pub(crate) fn vtbl(self) -> &'v Vtbl<'v> {
        unsafe { self.vtbl.as_ref() }
    }
}

impl<'v, T: Protocol<'v, Annex: Sized>> TypeHandle<'v, T> {
    #[inline]
    pub(crate) fn create(&self, alloc: &mut dyn Alloc<'v>, value: T, mut out: impl Output<'v>)
    where
        T::Annex: Default,
    {
        self.embryo(alloc).finish_with_annex(
            alloc,
            value,
            Default::default(),
            Slot::from_output(&mut out),
        )
    }

    #[inline]
    pub(crate) fn create_with_annex(
        &self,
        alloc: &mut dyn Alloc<'v>,
        value: T,
        annex: T::Annex,
        mut out: impl Output<'v>,
    ) {
        self.embryo(alloc)
            .finish_with_annex(alloc, value, annex, Slot::from_output(&mut out))
    }

    /// Allocates an object of this type without initializing it; see
    /// [`ObjEmbryo`].
    pub(crate) fn embryo(&self, alloc: &mut dyn Alloc<'v>) -> ObjEmbryo<'v, T> {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        ObjEmbryo {
            embryo: unsafe { gc::Embryo::new_sized(vm.arena()) },
            handle: *self,
        }
    }
}

impl<'v, T, P, E> TypeHandle<'v, T>
where
    T: Protocol<'v, Annex = gc::Tail<P, [E]>>,
{
    /// Creates an object whose annex holds the prefix `prefix` returns and the elements
    /// of `iter`, and places it into `out`.
    ///
    /// The object is allocated before `prefix` is called or `iter` is advanced, so both
    /// can move references from rooted locations straight into the annex.
    pub(crate) fn create_tail(
        &self,
        alloc: &mut dyn Alloc<'v>,
        value: T,
        prefix: impl FnOnce() -> P,
        iter: impl IntoIterator<Item = E, IntoIter: ExactSizeIterator>,
        out: Slot<'v, '_>,
    ) {
        let iter = iter.into_iter();
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        let arena = vm.arena();
        let embryo = unsafe { gc::Embryo::new_tail(arena, iter.len()) };
        // SAFETY: the object is stored into `out` at once
        let obj = unsafe {
            Value::from_object::<T>(embryo.finish_tail(
                Header::new(arena, self.vtbl),
                value,
                prefix(),
                iter,
            ))
        };
        alloc.store(out, obj);
    }
}

impl<'v, T: gc::ImmState> TypeHandle<'v, gc::Imm<T>>
where
    gc::Imm<T>: Protocol<'v, Annex = T>,
{
    /// Creates an immutable object with state `state` and places it into `out`.
    #[inline]
    pub(crate) fn create_imm(&self, alloc: &mut dyn Alloc<'v>, state: T, mut out: impl Output<'v>) {
        self.create_with_annex(alloc, gc::Imm::UNIT, state, Slot::from_output(&mut out))
    }
}

/// An allocated but uninitialized object of type `T`.
///
/// Allocating the embryo counts as a possible collection; finishing it does
/// not allocate. Move GC references out of their rooted location only once the
/// embryo exists, preferably in the arguments of the `finish*` call, where the
/// borrow of `alloc` keeps the strand from allocating in between.
pub(crate) struct ObjEmbryo<'v, T: Protocol<'v>> {
    embryo: gc::Embryo<'v, Header, T>,
    handle: TypeHandle<'v, T>,
}

impl<'v, T: gc::ImmState> ObjEmbryo<'v, gc::Imm<T>>
where
    gc::Imm<T>: Protocol<'v, Annex = T>,
{
    #[inline]
    pub(crate) fn finish_imm(self, alloc: &mut dyn Alloc<'v>, state: T, mut out: impl Output<'v>) {
        self.finish_with_annex(alloc, gc::Imm::UNIT, state, Slot::from_output(&mut out))
    }
}

impl<'v, T: Protocol<'v, Annex: Sized>> ObjEmbryo<'v, T> {
    #[inline]
    pub(crate) fn finish(self, alloc: &mut dyn Alloc<'v>, value: T, mut out: impl Output<'v>)
    where
        T::Annex: Default,
    {
        self.finish_with_annex(
            alloc,
            value,
            Default::default(),
            Slot::from_output(&mut out),
        )
    }

    pub(crate) fn finish_with_annex(
        self,
        alloc: &mut dyn Alloc<'v>,
        value: T,
        annex: T::Annex,
        out: Slot<'v, '_>,
    ) {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        let arena = vm.arena();
        // SAFETY: the finished object is stored into `out` at once
        let obj = unsafe {
            Value::from_object::<T>(self.embryo.finish_sized(
                Header::new(arena, self.handle.vtbl),
                value,
                annex,
            ))
        };
        alloc.store(out, obj);
    }
}

impl<'v, T: ?Sized + Protocol<'v>> TypeHandle<'v, T> {
    /// Downcast `value` to this type, returning a [`RecvCast`] that must be entered via
    /// [`with_instance!`](crate::with_instance) to obtain a
    /// [`Recv`]. This scopes the resulting borrow to a block or closure rather than handing
    /// back an indefinitely-long-lived one, mirroring [`Type::cast`](super::native::Type::cast)
    /// in the public extension API.
    // Only exercised by in-crate unit tests so far (see `object::dict::tests` and
    // `object::array_view::tests`); not yet adopted by any production call site, hence
    // the dead-code allowance outside test builds.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cast<'a>(&self, value: &'a Value<'v>) -> Option<RecvCast<'v, 'a, T>> {
        value.downcast_ref(*self).map(|obj| RecvCast { obj })
    }
}

/// Scoped downcast of a [`Value`] to a [`Recv`], obtained via [`TypeHandle::cast`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct RecvCast<'v, 'a, T: ?Sized + Protocol<'v>> {
    obj: &'a GcObj<'v, T>,
}

impl<'v, 'a, T: ?Sized + Protocol<'v>> RecvCast<'v, 'a, T> {
    /// Obtain a [`Recv`] for the borrow of `scope`, for [`with_instance!`](crate::with_instance).
    ///
    /// # Safety
    ///
    /// `scope` must be a local of the block that uses the `Recv`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) unsafe fn scoped_instance<'p>(self, _scope: &'p PinScope) -> Recv<'v, 'p, T>
    where
        'a: 'p,
    {
        // SAFETY: scoped to the caller's block, as for `GcObj::scoped_pin`
        Recv::new(unsafe { self.obj.pin_unchecked() })
    }
}

#[repr(C)]
pub(crate) struct Header {
    base: arena::Header,
}

unsafe impl Upcast<Header> for Header {}
unsafe impl<T: Upcast<Header>> Upcast<arena::Header> for T {}

impl Header {
    pub(crate) unsafe fn vtbl<'v>(&self) -> &Vtbl<'v> {
        unsafe { self.base.vtbl_downcast_unchecked::<Vtbl<'v>>() }
    }
    pub(crate) unsafe fn vtbl_downcast_unchecked<V: Upcast<arena::Vtbl>>(&self) -> &V {
        unsafe { self.base.vtbl_downcast_unchecked::<V>() }
    }
    /// # Safety
    ///
    /// The vtbl must have been created for the type that will be stored behind this header.
    pub(crate) unsafe fn new<'v>(arena: &Arena<'v>, vtbl: NonNull<Vtbl<'v>>) -> Self {
        Self {
            base: unsafe { arena::Header::new(arena, vtbl) },
        }
    }
}

pub(crate) type Ref<'v, 'a, T> = gc::Ref<'v, 'a, Header, T>;

pub(crate) type Mut<'v, 'a, T> = gc::Mut<'v, 'a, Header, T>;

/// `this` type received by object protocol methods.
/// Allows borrowing the underlying `T` or obtaining a strong reference.
///
/// Built on a [`gc::Pin`], so the receiver's contents stay put for `'a`.  Dispatch
/// mints that pin unchecked: the caller of a protocol method holds the receiver
/// in place for the call.
pub(crate) struct Recv<'v, 'a, T: ?Sized + Boxable<Header>> {
    pub(crate) receiver: GcObjPin<'v, 'a, T>,
    delegator: Option<&'a Value<'v>>,
}

impl<'v, 'a, T: ?Sized + Boxable<Header>> Clone for Recv<'v, 'a, T> {
    fn clone(&self) -> Self {
        Self {
            receiver: self.receiver,
            delegator: self.delegator,
        }
    }
}

impl<'v, 'a, T: ?Sized + Boxable<Header>> Recv<'v, 'a, T> {
    pub(crate) fn new(receiver: gc::Pin<'v, 'a, Header, T>) -> Self {
        Self {
            receiver,
            delegator: None,
        }
    }

    pub(crate) unsafe fn from_erased(receiver: ErasedRecv<'v, 'a>) -> Self {
        unsafe {
            Self {
                receiver: gc::Pin::from_raw(receiver.header.cast()),
                delegator: receiver.delegator,
            }
        }
    }

    pub(crate) fn delegator(&self) -> Option<&'a Value<'v>> {
        self.delegator
    }

    /// Whether `value` is this receiver: its delegator if it has one, else the object.
    pub(crate) fn is(&self, value: &Value<'v>) -> bool {
        match self.delegator {
            Some(delegator) => value.repr_eq(delegator),
            None => value.repr_eq_obj(self.receiver.into_raw()),
        }
    }

    pub(crate) fn with_delegator(mut self, delegator: &'a Value<'v>) -> Self {
        self.delegator = Some(delegator);
        self
    }

    pub(crate) fn as_erased(&self) -> ErasedRecv<'v, 'a> {
        ErasedRecv {
            header: self.receiver.as_header(),
            delegator: self.delegator,
        }
    }

    pub(crate) fn as_header(&self) -> NonNull<Header> {
        self.receiver.as_header()
    }

    pub(crate) unsafe fn vtbl_downcast_unchecked<V: Upcast<arena::Vtbl>>(&self) -> &'a V {
        unsafe {
            self.receiver
                .as_header()
                .as_ref()
                .vtbl_downcast_unchecked::<V>()
        }
    }

    pub(crate) fn borrow<'s>(
        &'a self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, Ref<'v, 'a, T>> {
        self.receiver
            .borrow()
            .ok_or_else(|| Error::conflict(strand))
    }

    pub(crate) fn borrow_mut<'s>(
        &'a self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, Mut<'v, 'a, T>> {
        self.receiver
            .borrow_mut()
            .ok_or_else(|| Error::conflict(strand))
    }

    /// A new reference to the receiver.
    ///
    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn to_strong(&self) -> GcObj<'v, T>
    where
        <T as Boxable<Header>>::Inner: Upcast<Header>,
    {
        // SAFETY: the caller's contract
        unsafe { self.receiver.to_strong() }
    }
}

impl<'v, 'a, T: gc::ImmState> Recv<'v, 'a, gc::Imm<T>>
where
    gc::Imm<T>: Protocol<'v, Annex = T>,
{
    /// The receiver's state.
    pub(crate) fn get(&self) -> &'a T {
        self.receiver.get()
    }
}

impl<'v, 'a, T: Protocol<'v> + Boxable<Header, Inner = gc::BoxedSized<Header, T>>> Recv<'v, 'a, T> {
    pub(crate) fn annex(&self) -> &'a T::Annex {
        self.receiver.annex()
    }
}

impl<'v, 'a, T: ?Sized + Protocol<'v>> Input<'v> for Recv<'v, 'a, T> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the copy is stored into the scanned `out` at once
        alloc.store(out, unsafe {
            match self.delegator {
                Some(delegator) => delegator.dup(),
                None => Value::from_object(self.receiver.to_strong()),
            }
        });
        None
    }
}

impl<'v, 'a> Input<'v> for ErasedRecv<'v, 'a> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the copy is stored into the scanned `out` at once
        alloc.store(out, unsafe {
            match self.delegator {
                Some(delegator) => delegator.dup(),
                None => Value::from_header(self.header),
            }
        });
        None
    }
}

impl<'v, 'a, T: ?Sized + Protocol<'v>> Input<'v> for &Recv<'v, 'a, T> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        sealed: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        self.as_erased().input_take(alloc, out, sealed);
        None
    }
}

impl<'v, T: ?Sized + Protocol<'v>> Input<'v> for &GcObj<'v, T> {
    #[inline]
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the duplicate moves straight into the output slot
        alloc.store(out, unsafe { Value::from_object(self.dup()) });
        None
    }
}

/// Run `$body` with `$strand` rebound to `$vtbl`'s native frame for `$method`, if the frame
/// links: `$vtbl.native_frames` is on and the operation is the first native step of a logical
/// operation (see [`Strand::start_op`]).  Otherwise `$body` runs in the caller's frame, one
/// call level deeper for a type with frames.  `owning` copies the method name into an error's
/// backtrace, for a name that lives only as long as the call.
macro_rules! vtbl_frame {
    (owning $vtbl:expr, $strand:ident, $method:expr, $body:expr $(,)?) => {
        vtbl_frame!(@finish finish_owning_method, $vtbl, $strand, $method, $body)
    };
    ($vtbl:expr, $strand:ident, $method:expr, $body:expr $(,)?) => {
        vtbl_frame!(@finish finish, $vtbl, $strand, $method, $body)
    };
    (@finish $finish:ident, $vtbl:expr, $strand:ident, $method:expr, $body:expr) => {{
        let vtbl: &$crate::object::protocol::Vtbl<'_> = $vtbl;
        if vtbl.native_frames && $strand.links_frame() {
            let frame = $crate::frame::Native {
                module: ::std::borrow::Cow::Borrowed(vtbl.module),
                receiver: ::std::borrow::Cow::Borrowed(vtbl.name),
                method: $method,
                parent: Some($strand.fp),
            };
            // SAFETY: the scope is a local of this block that nothing can move or forget
            #[allow(unused_unsafe)]
            let mut scope = unsafe { $strand.enter_native_frame(&frame) }?;
            let $strand = &mut *scope;
            let res = $body;
            scope.$finish(res)
        } else if vtbl.native_frames {
            let _depth = $strand.inner.push_call_depth()?;
            $body
        } else {
            $body
        }
    }};
}
pub(crate) use vtbl_frame;

/// The name of `method` as a frame's method, for `vtbl_frame!` with `owning`.
///
/// # Safety
///
/// The name must not outlive the call that holds `method`.
pub(crate) unsafe fn frame_method<'v>(method: Sym<'v, '_>, vm: &Vm<'v>) -> &'v str {
    // SAFETY: the caller keeps the name within the call, which holds `method`
    unsafe { &*ptr::from_ref(method.as_str(vm)) }
}

#[derive(Clone, Copy)]
pub(crate) struct ErasedRecv<'v, 'a> {
    header: NonNull<Header>,
    delegator: Option<&'a Value<'v>>,
}

impl<'v, 'a> ErasedRecv<'v, 'a> {
    pub(crate) fn from_parts(header: NonNull<Header>, delegator: Option<&'a Value<'v>>) -> Self {
        Self { header, delegator }
    }

    fn is(&self, value: &Value<'v>) -> bool {
        match self.delegator {
            Some(delegator) => value.repr_eq(delegator),
            None => value.repr_eq_obj(self.header),
        }
    }

    #[inline]
    unsafe fn vtbl(&self) -> &'v Vtbl<'v> {
        unsafe { self.header.as_ref().vtbl() }
    }
}

impl FmtOp {
    fn method_name(self) -> &'static str {
        match self {
            FmtOp::Verbatim => "(verbatim)",
            FmtOp::Display => "(str)",
            FmtOp::Debug => "(dbg)",
        }
    }
}

impl UnaryOp {
    fn method_name(self) -> &'static str {
        match self {
            UnaryOp::Neg => "(neg)",
            UnaryOp::Bnot => "(bnot)",
        }
    }
}

impl BinOp {
    fn method_name(self) -> &'static str {
        match self {
            BinOp::Eq => "(eq)",
            BinOp::Req => "(req)",
            BinOp::Ne => "(ne)",
            BinOp::Rne => "(rne)",
            BinOp::Band => "(band)",
            BinOp::Rband => "(rband)",
            BinOp::Bor => "(bor)",
            BinOp::Rbor => "(rbor)",
            BinOp::Bxor => "(bxor)",
            BinOp::Rbxor => "(rbxor)",
            BinOp::Shl => "(shl)",
            BinOp::Rshl => "(rshl)",
            BinOp::Shr => "(shr)",
            BinOp::Rshr => "(rshr)",
            BinOp::Add => "(add)",
            BinOp::Radd => "(radd)",
            BinOp::Sub => "(sub)",
            BinOp::Rsub => "(rsub)",
            BinOp::Mul => "(mul)",
            BinOp::Rmul => "(rmul)",
            BinOp::Div => "(div)",
            BinOp::Rdiv => "(rdiv)",
            BinOp::Ediv => "(ediv)",
            BinOp::Rediv => "(rediv)",
            BinOp::Mod => "(mod)",
            BinOp::Rmod => "(rmod)",
        }
    }
}

impl CmpOp {
    fn method_name(self) -> &'static str {
        match self {
            CmpOp::Lt => "(lt)",
            CmpOp::Lte => "(lte)",
            CmpOp::Gt => "(gt)",
            CmpOp::Gte => "(gte)",
        }
    }
}

fn op_type_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) {
    unsafe { T::op_type(Recv::from_erased(this), strand, out) }
}

fn op_subtype_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    supertype: &Value<'v>,
    _: &'a &'v (),
) -> bool {
    unsafe { T::op_subtype(Recv::from_erased(this), strand, supertype) }
}

fn op_inspect_glue<'v, 'a, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    vm: &Vm<'v>,
    _: &'a &'v (),
) -> Option<Inspect<'v, 'a>> {
    unsafe { T::op_inspect(Recv::from_erased(this), vm) }
}

fn op_fill_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    type_obj: &Value<'v>,
    native: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_fill(Recv::from_erased(this), strand, type_obj, native) }
}

fn op_provide_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    request: &mut Request<'v, 's, '_>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_provide(Recv::from_erased(this), request) }
}

fn op_call_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_call(Recv::from_erased(this), strand, args, out).await
        })
    }
}

fn op_mcall_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_mcall(Recv::from_erased(this), strand, method, args, out).await
        })
    }
}

fn op_tcall_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_tcall(Recv::from_erased(this), strand, method, args, out).await
        })
    }
}

fn op_convert_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    op: FmtOp,
    w: &mut dyn Format<'v>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe {
        let this = Recv::from_erased(this);
        match op {
            FmtOp::Verbatim => T::op_verbatim(this, strand, w),
            FmtOp::Display => T::op_display(this, strand, w),
            FmtOp::Debug => T::op_debug(this, strand, w),
        }
    }
}

fn op_fmt_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    spec: &Spec,
    w: &mut dyn Format<'v>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_fmt(Recv::from_erased(this), strand, spec, w) }
}

fn to_bool_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    _: &'a &'v (),
) -> Result<'v, 's, bool> {
    unsafe { T::op_bool(Recv::from_erased(this), strand) }
}

fn op_unary_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    op: UnaryOp,
    out: Slot<'v, '_>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe {
        let this = Recv::from_erased(this);
        match op {
            UnaryOp::Neg => T::op_neg(this, strand, out),
            UnaryOp::Bnot => T::op_bnot(this, strand, out),
        }
    }
}

fn op_bin_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    op: BinOp,
    other: &'a Value<'v>,
    out: Slot<'v, '_>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe {
        let this = Recv::from_erased(this);
        match op {
            BinOp::Eq => T::op_eq(this, strand, other, out),
            BinOp::Req => T::op_req(this, strand, other, out),
            BinOp::Ne => T::op_ne(this, strand, other, out),
            BinOp::Rne => T::op_rne(this, strand, other, out),
            BinOp::Band => T::op_band(this, strand, other, out),
            BinOp::Rband => T::op_rband(this, strand, other, out),
            BinOp::Bor => T::op_bor(this, strand, other, out),
            BinOp::Rbor => T::op_rbor(this, strand, other, out),
            BinOp::Bxor => T::op_bxor(this, strand, other, out),
            BinOp::Rbxor => T::op_rbxor(this, strand, other, out),
            BinOp::Shl => T::op_shl(this, strand, other, out),
            BinOp::Rshl => T::op_rshl(this, strand, other, out),
            BinOp::Shr => T::op_shr(this, strand, other, out),
            BinOp::Rshr => T::op_rshr(this, strand, other, out),
            BinOp::Add => T::op_add(this, strand, other, out),
            BinOp::Radd => T::op_radd(this, strand, other, out),
            BinOp::Sub => T::op_sub(this, strand, other, out),
            BinOp::Rsub => T::op_rsub(this, strand, other, out),
            BinOp::Mul => T::op_mul(this, strand, other, out),
            BinOp::Rmul => T::op_rmul(this, strand, other, out),
            BinOp::Div => T::op_div(this, strand, other, out),
            BinOp::Rdiv => T::op_rdiv(this, strand, other, out),
            BinOp::Ediv => T::op_ediv(this, strand, other, out),
            BinOp::Rediv => T::op_rediv(this, strand, other, out),
            BinOp::Mod => T::op_mod(this, strand, other, out),
            BinOp::Rmod => T::op_rmod(this, strand, other, out),
        }
    }
}

fn op_cmp_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    op: CmpOp,
    other: &'a Value<'v>,
    out: Slot<'v, '_>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe {
        let this = Recv::from_erased(this);
        match op {
            CmpOp::Lt => T::op_lt(this, strand, other, out),
            CmpOp::Lte => T::op_lte(this, strand, other, out),
            CmpOp::Gt => T::op_gt(this, strand, other, out),
            CmpOp::Gte => T::op_gte(this, strand, other, out),
        }
    }
}

fn op_get_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    field: Sym<'v, 'a>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_get(Recv::from_erased(this), strand, field, out) }
}

fn op_set_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    field: Sym<'v, 'a>,
    value: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_set(Recv::from_erased(this), strand, field, value) }
}

fn op_index_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    index: &Value<'v>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_index(Recv::from_erased(this), strand, index, out) }
}

fn op_assign_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    index: Slot<'v, 'a>,
    value: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_assign(Recv::from_erased(this), strand, index, value) }
}

fn op_hash_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    hasher: &mut DefaultHasher,
    _: &'a &'v (),
) -> Result<'v, 's, ()> {
    unsafe { T::op_hash(Recv::from_erased(this), strand, hasher) }
}

fn op_next_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, bool> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_next(Recv::from_erased(this), strand, out).await
        })
    }
}

fn op_put_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    item: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_put(Recv::from_erased(this), strand, item).await
        })
    }
}

fn op_iter_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_iter(Recv::from_erased(this), strand, out).await
        })
    }
}

fn op_sink_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    out: Slot<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_sink(Recv::from_erased(this), strand, out).await
        })
    }
}

fn op_spread_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    sink: &'a mut dyn Spread<'v, 's>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_spread(Recv::from_erased(this), strand, sink).await
        })
    }
}

fn op_unpack_glue<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    unpack: Unpack<'v, 'a>,
    _: &'a &'v (),
) -> Pinned<'v, 's, 'a, ()> {
    unsafe {
        strand.pin_future_call(async move |strand| {
            T::op_unpack(Recv::from_erased(this), strand, unpack).await
        })
    }
}

pub(crate) type GcObj<'v, T> = gc::Box<'v, Header, T>;
pub(crate) type GcObjPin<'v, 'p, T> = gc::Pin<'v, 'p, Header, T>;
pub(crate) type WeakObj<'v, T> = gc::BoxWeak<'v, Header, T>;

impl<'v, T: Upcast<Header>> gc::Base<'v, T> {
    /// The object's header.  Reading it needs no pin: header reads are transient.
    pub(crate) fn header(&self) -> &Header {
        unsafe { gc::Base::as_ptr(self).cast::<Header>().as_ref() }
    }
}

impl<'v, 'p, T: ?Sized + Boxable<Header>> AsHeader for GcObjPin<'v, 'p, T> {
    unsafe fn as_header(&self) -> NonNull<Header> {
        self.into_raw().cast()
    }
}

impl<T: ?Sized + AsHeader> AsHeader for &T {
    unsafe fn as_header(&self) -> NonNull<Header> {
        unsafe { (**self).as_header() }
    }
}

impl<'v, T: Upcast<Header>> AsHeader for gc::Base<'v, T> {
    unsafe fn as_header(&self) -> NonNull<Header> {
        gc::Base::as_ptr(self).cast()
    }
}

impl<'v, T: Protocol<'v, Annex: Sized>> GcObj<'v, T> {
    /// # Safety
    /// The new object is loose: it must move straight into a scanned location, with no
    /// allocation or strand access in between.
    pub(crate) unsafe fn new(arena: &Arena<'v>, handle: TypeHandle<'v, T>, value: T) -> Self
    where
        T::Annex: Default,
    {
        // SAFETY: the caller's contract
        unsafe { gc::Base::from_parts(arena, Header::new(arena, handle.vtbl), value) }
    }

    /// # Safety
    /// The new object is loose: it must move straight into a scanned location, with no
    /// allocation or strand access in between.
    pub(crate) unsafe fn new_annex(
        arena: &Arena<'v>,
        handle: TypeHandle<'v, T>,
        value: T,
        annex: T::Annex,
    ) -> Self {
        // SAFETY: the caller's contract
        unsafe { gc::Base::from_parts_annex(arena, Header::new(arena, handle.vtbl), value, annex) }
    }
}

impl<'v, T: gc::ImmState> GcObj<'v, gc::Imm<T>>
where
    gc::Imm<T>: Protocol<'v, Annex = T>,
{
    /// # Safety
    /// The new object is loose: it must move straight into a scanned location, with no
    /// allocation or strand access in between.
    pub(crate) unsafe fn new_imm(
        arena: &Arena<'v>,
        handle: TypeHandle<'v, gc::Imm<T>>,
        state: T,
    ) -> Self {
        // SAFETY: the caller's contract
        unsafe { Self::new_annex(arena, handle, gc::Imm::UNIT, state) }
    }
}

/// Macro for invoking vtable methods on GC objects.
///
/// ## Dispatch Process
///
/// This macro performs vtable dispatch in three steps:
/// 1. Get the header pointer: `$obj.as_inner()`
/// 2. Extract the vtable: `this.as_ref().vtbl::<()>`
/// 3. Call the method: `(vtbl.$meth)(this, $strand, ...args, &&())`
///
/// ## The `&&()` Parameter
///
/// Each vtable method takes a final `&&()` parameter. This is a hack to express the lifetime bound
/// `'v: 'a` (the VM outlives all other references) which cannot be written explicitly for raw `fn`
/// types in Rust.
///
/// # Safety
///
/// This macro must be invoked within an `unsafe` block because it calls unsafe functions
/// from the vtable which cast and dereference object header pointers.
macro_rules! invoke {
    ($obj: expr, $meth: ident, $strand: expr) => {
        {
            let this = $obj.as_recv();
            let vtbl = this.header.as_ref().vtbl();
            (vtbl.$meth)(this, $strand, &&())
        }
    };
    ($obj: expr, $meth: ident, $strand: expr, $($params: expr),+) => {
        {
            let this = $obj.as_recv();
            let vtbl = this.header.as_ref().vtbl();
            (vtbl.$meth)(this, $strand, $($params),*, &&())
        }
    };
}

pub(crate) trait AsHeader {
    unsafe fn as_header(&self) -> NonNull<Header>;
}

trait AsRecv<'v, 'a> {
    unsafe fn as_recv(&self) -> ErasedRecv<'v, 'a>;
}

impl<'v, 'a, T: AsHeader> AsRecv<'v, 'a> for T {
    unsafe fn as_recv(&self) -> ErasedRecv<'v, 'a> {
        ErasedRecv {
            header: unsafe { self.as_header() },
            delegator: None,
        }
    }
}

pub(crate) struct Delegated<'v, 'a, T> {
    pub(crate) receiver: T,
    pub(crate) delegator: &'a Value<'v>,
}

impl<'v, 'a, T> Delegated<'v, 'a, T> {
    pub(crate) fn new(receiver: T, delegator: &'a Value<'v>) -> Self {
        Self {
            receiver,
            delegator,
        }
    }
}

impl<'v, 'a, T: AsHeader> AsRecv<'v, 'a> for Delegated<'v, 'a, T> {
    unsafe fn as_recv(&self) -> ErasedRecv<'v, 'a> {
        ErasedRecv {
            header: unsafe { self.receiver.as_header() },
            delegator: Some(self.delegator),
        }
    }
}

/// Trait for dispatching protocol operations on objects.
///
/// ## Dispatch Mechanism
///
/// This trait provides a uniform interface for calling object protocol methods
/// regardless of the object's concrete type. It's implemented for any type that
/// wraps an object header (via `AsHeader`).
///
/// The implementation uses vtable dispatch through the `invoke!` macro:
/// 1. Get the object's header pointer via `as_header()`
/// 2. Extract the vtable from the header
/// 3. Call the appropriate vtable method
pub(crate) trait Dispatch<'v, 'a> {
    async fn op_call<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()>;

    async fn op_mcall<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()>;

    async fn op_tcall<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()>;

    fn op_fill<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()>;

    fn op_provide<'s>(&self, request: &mut Request<'v, 's, '_>) -> Result<'v, 's, ()>
    where
        'v: 'a;

    fn op_type<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, 'a>);

    fn op_subtype<'s>(&self, strand: &'a mut Strand<'v, 's>, supertype: &Value<'v>) -> bool;

    fn op_inspect(&self, vm: &Vm<'v>) -> Option<Inspect<'v, 'a>>;

    fn op_verbatim<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()>;

    fn op_display<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()>;

    fn op_debug<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()>;

    fn op_fmt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()>;

    fn op_bool<'s>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, bool>;

    fn op_bnot<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, '_>) -> Result<'v, 's, ()>;

    fn op_neg<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, '_>) -> Result<'v, 's, ()>;

    fn op_band<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rband<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_bor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rbor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_bxor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rbxor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_shl<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rshl<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_shr<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rshr<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_add<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_radd<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_sub<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_rsub<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_mul<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rmul<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_div<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_rdiv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_ediv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_rediv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_mod<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_rmod<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_eq<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_req<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_ne<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
    fn op_rne<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_lt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_lte<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_gt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_gte<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_get<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()>;

    fn op_set<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_index<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()>;

    fn op_assign<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    fn op_hash<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()>;

    async fn op_next<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, bool>;

    async fn op_put<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    async fn op_iter<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    async fn op_sink<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;

    async fn op_spread<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()>;

    async fn op_unpack<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()>;
}

impl<'v, 'a> ErasedRecv<'v, 'a> {
    async fn dispatch_call<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            None,
            (vtbl.op_call)(self, strand, args, out, &&()).await
        )
    }

    async fn dispatch_mcall<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        // SAFETY: the frame lives within the call, and `owning` copies the name out
        let name = unsafe { frame_method(method, strand.vm()) };
        vtbl_frame!(owning vtbl, strand, Some(Cow::Borrowed(name)), {
            if vtbl.special_mcall && is_special_mcall(method.tag()) {
                special_mcall_direct(self, strand, method, args, out).await
            } else {
                (vtbl.op_mcall)(self, strand, method, args, out, &&()).await
            }
        })
    }

    async fn dispatch_tcall<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        // SAFETY: the frame lives within the call, and `owning` copies the name out
        let name = unsafe { frame_method(method, strand.vm()) };
        vtbl_frame!(
            owning vtbl,
            strand,
            Some(Cow::Borrowed(name)),
            (vtbl.op_tcall)(self, strand, method, args, out, &&()).await
        )
    }

    fn dispatch_fill<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(fill)")),
            (vtbl.op_fill)(self, strand, type_obj, native, &&())
        )
    }

    fn dispatch_provide<'s>(self, request: &mut Request<'v, 's, '_>) -> Result<'v, 's, ()>
    where
        'v: 'a,
    {
        let vtbl = unsafe { self.vtbl() };
        let (strand, answer) = request.parts();
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(provide)")),
            (vtbl.op_provide)(self, &mut Request::new(strand, &mut *answer), &&())
        )
    }

    fn dispatch_convert<'s>(
        self,
        strand: &mut Strand<'v, 's>,
        op: FmtOp,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed(op.method_name())),
            (vtbl.op_convert)(self, strand, op, w, &&())
        )
    }

    fn dispatch_fmt<'s>(
        self,
        strand: &mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(fmt)")),
            (vtbl.op_fmt)(self, strand, spec, w, &&())
        )
    }

    fn dispatch_bool<'s>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, bool> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(bool)")),
            (vtbl.op_bool)(self, strand, &&())
        )
    }

    fn dispatch_unary<'s>(
        self,
        strand: &mut Strand<'v, 's>,
        op: UnaryOp,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed(op.method_name())),
            (vtbl.op_unary)(self, strand, op, out, &&())
        )
    }

    fn dispatch_bin<'s>(
        self,
        strand: &mut Strand<'v, 's>,
        op: BinOp,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed(op.method_name())),
            (vtbl.op_bin)(self, strand, op, other, out, &&())
        )
    }

    fn dispatch_cmp<'s>(
        self,
        strand: &mut Strand<'v, 's>,
        op: CmpOp,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed(op.method_name())),
            (vtbl.op_cmp)(self, strand, op, other, out, &&())
        )
    }

    fn dispatch_get<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        if vtbl.special_mcall && is_universal_member(field) {
            BoundMethod::create(strand, self, field, out);
            return Ok(());
        }
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(get)")),
            (vtbl.op_get)(self, strand, field, out, &&())
        )
    }

    fn dispatch_set<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(set)")),
            (vtbl.op_set)(self, strand, field, value, &&())
        )
    }

    fn dispatch_index<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(index)")),
            (vtbl.op_index)(self, strand, index, out, &&())
        )
    }

    fn dispatch_assign<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(assign)")),
            (vtbl.op_assign)(self, strand, index, value, &&())
        )
    }

    fn dispatch_hash<'s>(
        self,
        strand: &mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(hash)")),
            (vtbl.op_hash)(self, strand, hasher, &&())
        )
    }

    async fn dispatch_next<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, bool> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(next)")),
            (vtbl.op_next)(self, strand, out, &&()).await
        )
    }

    async fn dispatch_put<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(put)")),
            (vtbl.op_put)(self, strand, item, &&()).await
        )
    }

    async fn dispatch_iter<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(iter)")),
            (vtbl.op_iter)(self, strand, out, &&()).await
        )
    }

    async fn dispatch_sink<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(sink)")),
            (vtbl.op_sink)(self, strand, out, &&()).await
        )
    }

    async fn dispatch_spread<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(spread)")),
            (vtbl.op_spread)(self, strand, sink, &&()).await
        )
    }

    async fn dispatch_unpack<'s>(
        self,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let vtbl = unsafe { self.vtbl() };
        vtbl_frame!(
            vtbl,
            strand,
            Some(Cow::Borrowed("(unpack)")),
            (vtbl.op_unpack)(self, strand, unpack, &&()).await
        )
    }
}

impl<'v, 'a, T: AsRecv<'v, 'a>> Dispatch<'v, 'a> for T {
    async fn op_call<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }
            .dispatch_call(strand, args, out)
            .await
    }

    async fn op_mcall<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }
            .dispatch_mcall(strand, method, args, out)
            .await
    }

    async fn op_tcall<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }
            .dispatch_tcall(strand, method, args, out)
            .await
    }

    fn op_fill<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        type_obj: &Value<'v>,
        native: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_fill(strand, type_obj, native)
    }

    fn op_provide<'s>(&self, request: &mut Request<'v, 's, '_>) -> Result<'v, 's, ()>
    where
        'v: 'a,
    {
        unsafe { self.as_recv() }.dispatch_provide(request)
    }

    fn op_type<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, 'a>) {
        unsafe { invoke!(self, op_type, strand, out) }
    }

    fn op_subtype<'s>(&self, strand: &'a mut Strand<'v, 's>, supertype: &Value<'v>) -> bool {
        unsafe { invoke!(self, op_subtype, strand, supertype) }
    }

    fn op_inspect(&self, vm: &Vm<'v>) -> Option<Inspect<'v, 'a>> {
        unsafe { invoke!(self, op_inspect, vm) }
    }

    fn op_verbatim<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_convert(strand, FmtOp::Verbatim, w)
    }

    fn op_display<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_convert(strand, FmtOp::Display, w)
    }

    fn op_debug<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_convert(strand, FmtOp::Debug, w)
    }

    fn op_fmt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        spec: &Spec,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_fmt(strand, spec, w)
    }

    fn op_bool<'s>(&self, strand: &'a mut Strand<'v, 's>) -> Result<'v, 's, bool> {
        unsafe { self.as_recv() }.dispatch_bool(strand)
    }

    fn op_eq<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Eq, other, out)
    }
    fn op_req<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Req, other, out)
    }

    fn op_ne<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Ne, other, out)
    }
    fn op_rne<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rne, other, out)
    }

    fn op_neg<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, '_>) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_unary(strand, UnaryOp::Neg, out)
    }

    fn op_bnot<'s>(&self, strand: &'a mut Strand<'v, 's>, out: Slot<'v, '_>) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_unary(strand, UnaryOp::Bnot, out)
    }

    fn op_band<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Band, other, out)
    }
    fn op_rband<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rband, other, out)
    }

    fn op_bor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Bor, other, out)
    }
    fn op_rbor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rbor, other, out)
    }

    fn op_bxor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Bxor, other, out)
    }
    fn op_rbxor<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rbxor, other, out)
    }

    fn op_shl<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Shl, other, out)
    }
    fn op_rshl<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rshl, other, out)
    }

    fn op_shr<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Shr, other, out)
    }
    fn op_rshr<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rshr, other, out)
    }

    fn op_add<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Add, other, out)
    }
    fn op_radd<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Radd, other, out)
    }

    fn op_sub<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Sub, other, out)
    }

    fn op_rsub<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rsub, other, out)
    }

    fn op_mul<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Mul, other, out)
    }
    fn op_rmul<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rmul, other, out)
    }

    fn op_div<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Div, other, out)
    }

    fn op_rdiv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rdiv, other, out)
    }

    fn op_ediv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Ediv, other, out)
    }

    fn op_rediv<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rediv, other, out)
    }

    fn op_mod<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Mod, other, out)
    }

    fn op_rmod<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_bin(strand, BinOp::Rmod, other, out)
    }

    fn op_lt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_cmp(strand, CmpOp::Lt, other, out)
    }

    fn op_lte<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_cmp(strand, CmpOp::Lte, other, out)
    }

    fn op_gt<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_cmp(strand, CmpOp::Gt, other, out)
    }

    fn op_gte<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_cmp(strand, CmpOp::Gte, other, out)
    }

    fn op_get<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_get(strand, field, out)
    }

    fn op_set<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_set(strand, field, value)
    }

    fn op_index<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_index(strand, index, out)
    }

    fn op_assign<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        index: Slot<'v, 'a>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_assign(strand, index, value)
    }

    fn op_hash<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_hash(strand, hasher)
    }

    async fn op_next<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, bool> {
        unsafe { self.as_recv() }.dispatch_next(strand, out).await
    }

    async fn op_put<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_put(strand, item).await
    }

    async fn op_iter<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_iter(strand, out).await
    }

    async fn op_sink<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }.dispatch_sink(strand, out).await
    }

    async fn op_spread<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }
            .dispatch_spread(strand, sink)
            .await
    }

    async fn op_unpack<'s>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        unpack: Unpack<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unsafe { self.as_recv() }
            .dispatch_unpack(strand, unpack)
            .await
    }
}

/// The `(init)` of an abstract native type object, which has no representation to
/// initialize. It accepts an instance and does nothing, so a subclass can chain to it.
pub(crate) fn abstract_init<'v, 's, T: ?Sized + Protocol<'v>>(
    strand: &mut Strand<'v, 's>,
    this: &Recv<'v, '_, T>,
    args: Args<'v, '_>,
) -> Result<'v, 's, ()> {
    unpack!(strand, args => instance);
    if !instance.is_instance_of(strand, this) {
        return Err(Error::type_error(strand, "invalid type for unbound method"));
    }
    Ok(())
}

/// The error from instantiating an abstract type named `name`.
pub(crate) fn abstract_call<'v, 's>(strand: &mut Strand<'v, 's>, name: &str) -> Error<'v, 's> {
    Error::type_error(strand, format!("{name} is abstract"))
}

/// Run `method` as the concrete type `ty`'s own instance implementation on the
/// instance `args` begins with, for [`Protocol::op_tcall`].
///
/// The instance is type-tested here, under the type object's frame, so a wrong or
/// missing instance is blamed on the type. An instance of the type itself then runs
/// its own impl of `method`, and the native slot of a Do subclass instance runs it
/// with the instance as delegator.
pub(crate) async fn concrete_tcall<'v, 's>(
    strand: &mut Strand<'v, 's>,
    ty: &Value<'v>,
    method: Sym<'v, '_>,
    args: Args<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    // Pinned out of line in the strand: callers await this inline, and the
    // delegated and direct method calls below would grow their futures
    strand
        .pin_future_call(async |strand| {
            unpack!(strand, args => this, ...trailing);
            if let Some(inst) = this.downcast_ref(strand.builtin_types().class_instance) {
                let receiver = get_native_slot(inst, ty)
                    .ok_or_else(|| Error::type_error(strand, "not a native object subclass"))?;
                return Delegated::new(receiver, &this)
                    .op_mcall(strand, method, trailing, out)
                    .await;
            }
            with_slots!(strand, |mut tmp| {
                this.op_type(strand, Slot::reborrow(&mut tmp));
                if !tmp.repr_eq(ty) {
                    return Err(Error::type_error(strand, "invalid native object type"));
                }
                Ok(())
            })?;
            this.op_mcall(strand, method, trailing, out).await
        })
        .await
}

/// Run `method` as the abstract type `this`'s own instance implementation on the
/// instance `args` begins with, for a [`Protocol::op_tcall`] that has answered its
/// named methods itself: `(init)` accepts the instance and does nothing, so a
/// subclass can chain to it, and a special method runs `T`'s own operation with the
/// instance as delegator, as an inherited one does: `impl(Value).(hash) x` is
/// `Value`'s default hash of `x`, whatever `x`'s own. Any other symbol is a missing
/// member.
pub(crate) async fn abstract_tcall<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    strand: &mut Strand<'v, 's>,
    this: Recv<'v, 'a, T>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    if method.tag() == sym::INIT_METHOD {
        return abstract_init(strand, &this, args);
    }
    if !is_special_mcall(method.tag()) {
        return Err(Error::field(strand, method));
    }
    unpack!(strand, args => instance, ...trailing);
    if !instance.is_instance_of(strand, &this) {
        return Err(Error::type_error(strand, "invalid type for unbound method"));
    }
    special_mcall_direct(
        this.with_delegator(&instance).as_erased(),
        strand,
        method,
        trailing,
        out,
    )
    .await
}

/// The members every value has, which `Value` advertises. Any value can be
/// asked for a field by name with `(get)` and `(set)`, though it may refuse.
pub(crate) fn value_members<'v, 'a>() -> &'a [Member<'v, 'a>] {
    members![..Value]
}

/// Whether `field` is a member every value has.
pub(crate) fn is_universal_member(field: Sym<'_, '_>) -> bool {
    value_members().iter().any(|member| member.sym == field)
}

/// Return a bound method for a member every value has.
#[inline]
pub(crate) fn instance_get_fallback<'v, 'a, 's>(
    strand: &mut Strand<'v, 's>,
    mut receiver: impl Input<'v>,
    field: Sym<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    instance_get_fallback_inner(strand, &mut receiver, field, out)
}

fn instance_get_fallback_inner<'v, 'a, 's>(
    strand: &mut Strand<'v, 's>,
    receiver: &mut dyn Input<'v>,
    field: Sym<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    if is_universal_member(field) {
        BoundMethod::create(strand, receiver, field, out);
        Ok(())
    } else {
        Err(Error::field(strand, field))
    }
}

/// Handle the special methods every value supports when called by name, for a
/// receiver whose `Protocol` impl, if any, doesn't dispatch them itself: a primitive or
/// a class instance. Any other symbol is a missing field.
#[inline]
pub(crate) fn instance_mcall_fallback<'v, 'a, 's>(
    strand: &mut Strand<'v, 's>,
    mut receiver: impl Input<'v>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    instance_mcall_fallback_inner(strand, &mut receiver, method, args, out)
}

fn instance_mcall_fallback_inner<'v, 'a, 's>(
    strand: &mut Strand<'v, 's>,
    receiver: &mut dyn Input<'v>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    if !is_value_special_mcall(method.tag()) {
        return Err(Error::field(strand, method));
    }
    with_slots!(strand, |mut receiver_slot| {
        strand.store(Slot::reborrow(&mut receiver_slot), receiver);
        special_mcall(strand, &receiver_slot, None, method, args, out)
    })
}

/// Handle a special method called by name on `this`, for an impl that turns
/// [`Protocol::SPECIAL_MCALL`] off: `T`'s own operation. Any other symbol is a missing
/// field.
pub(crate) async fn recv_special_mcall<'v, 'a, 's>(
    strand: &'a mut Strand<'v, 's>,
    this: ErasedRecv<'v, 'a>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    if !is_special_mcall(method.tag()) {
        return Err(Error::field(strand, method));
    }
    special_mcall_direct(this, strand, method, args, out).await
}

/// The default [`Protocol::op_mcall`], for an impl that answers some methods itself: a
/// special method runs `T`'s own operation, and any other is read with
/// [`Protocol::op_get`] and called.
pub(crate) async fn recv_mcall<'v, 'a, 's, T: ?Sized + Protocol<'v>>(
    strand: &'a mut Strand<'v, 's>,
    this: Recv<'v, 'a, T>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    if is_special_mcall(method.tag()) {
        return recv_special_mcall(strand, this.as_erased(), method, args, out).await;
    }
    with_slots!(strand, |mut func| {
        T::op_get(this, strand, method, Slot::reborrow(&mut func))?;
        func.op_call(strand, args, out).await
    })
}

/// Whether `this` displays as a type: a type object reached directly, or through a
/// delegator that is itself a type, such as a native type's metatype proxy.
fn displays_as_type<'v, T: ?Sized + Protocol<'v>>(
    strand: &mut Strand<'v, '_>,
    this: &Recv<'v, '_, T>,
) -> bool {
    T::TYPE_OBJECT
        && this
            .delegator()
            .is_none_or(|delegator| delegator.is_instance_of(strand, TypeObject::Type))
}

/// Whether `tag` names a special method that a method call by that name dispatches
/// to the matching operation.
pub(crate) fn is_special_mcall(tag: sym::Tag) -> bool {
    is_value_special_mcall(tag)
        || matches!(
            tag,
            sym::CALL_METHOD
                | sym::ITER_METHOD
                | sym::NEXT_METHOD
                | sym::SINK_METHOD
                | sym::PUT_METHOD
                | sym::INDEX_METHOD
                | sym::ASSIGN_METHOD
        )
}

/// Dispatch the special method `method` on `this` through its [`Vtbl`].
pub(crate) async fn special_mcall_direct<'v, 'a, 's>(
    this: ErasedRecv<'v, 'a>,
    strand: &'a mut Strand<'v, 's>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    // SAFETY: `this.header` is pinned for `'a` and its vtbl lives for `'v`.
    let vtbl = unsafe { this.header.as_ref().vtbl() };

    macro_rules! fmt_op {
        ($op:expr) => {{
            let mut format = StrEmbryo::new();
            (vtbl.op_convert)(this, strand, $op, &mut format, &&())?;
            format.finish(strand, out);
        }};
    }
    // An operator called by name is the receiver's own, with no reflection, which
    // belongs to the operators. A refused `(eq)` or `(ne)` falls back to `Value`'s
    // default, which compares the identity of the delegator, if there is one.
    macro_rules! binary {
        ($op:ident $(, identity $same:literal)?) => {{
            unpack!(strand, args => other);
            let mut out = out;
            match (vtbl.op_bin)(this, strand, BinOp::$op, &other, Slot::reborrow(&mut out), &&()) {
                $(Err(err) if err.kind() == ErrorKind::Unsupported => {
                    strand.store(out, this.is(&other) == $same);
                })?
                result => result?,
            }
        }};
    }

    match method.tag() {
        sym::CALL_METHOD => return (vtbl.op_call)(this, strand, args, out, &&()).await,
        sym::ITER_METHOD => {
            unpack!(strand, args =>);
            (vtbl.op_iter)(this, strand, out, &&()).await?;
        }
        sym::SINK_METHOD => {
            unpack!(strand, args =>);
            (vtbl.op_sink)(this, strand, out, &&()).await?;
        }
        sym::NEXT_METHOD => {
            unpack!(strand, args =>);
            if !(vtbl.op_next)(this, strand, out, &&()).await? {
                return Err(Error::iter_stop(strand));
            }
        }
        sym::PUT_METHOD => {
            unpack!(strand, args => item);
            (vtbl.op_put)(this, strand, item, &&()).await?;
        }
        sym::INDEX_METHOD => {
            unpack!(strand, args => index);
            (vtbl.op_index)(this, strand, &index, out, &&())?;
        }
        sym::ASSIGN_METHOD => {
            unpack!(strand, args => index, value);
            (vtbl.op_assign)(this, strand, index, value, &&())?;
        }
        sym::GET_METHOD => {
            unpack!(strand, args => field);
            let field = field
                .as_sym(strand)
                .ok_or_else(|| Error::type_error(strand, "field: expected `Sym`"))?;
            if vtbl.special_mcall && is_universal_member(field) {
                BoundMethod::create(strand, this, field, out);
            } else {
                (vtbl.op_get)(this, strand, field, out, &&())?;
            }
        }
        sym::SET_METHOD => {
            unpack!(strand, args => field, value);
            let field = field
                .as_sym(strand)
                .ok_or_else(|| Error::type_error(strand, "field: expected `Sym`"))?;
            (vtbl.op_set)(this, strand, field, value, &&())?;
        }
        sym::VERBATIM_METHOD => {
            unpack!(strand, args =>);
            fmt_op!(FmtOp::Verbatim)
        }
        sym::STR_METHOD => {
            unpack!(strand, args =>);
            fmt_op!(FmtOp::Display)
        }
        sym::DBG_METHOD => {
            unpack!(strand, args =>);
            fmt_op!(FmtOp::Debug)
        }
        sym::FMT_METHOD => {
            unpack!(strand, args => spec);
            let spec = crate::stdlib::fmt::spec_of(strand, &spec)?;
            let mut format = StrEmbryo::new();
            (vtbl.op_fmt)(this, strand, &spec, &mut format, &&())?;
            format.finish(strand, out);
        }
        sym::BOOL_METHOD => {
            unpack!(strand, args =>);
            let b = (vtbl.op_bool)(this, strand, &&())?;
            strand.store(out, b);
        }
        sym::HASH_METHOD => {
            unpack!(strand, args =>);
            let mut hasher = strand.vm().hasher();
            (vtbl.op_hash)(this, strand, &mut hasher, &&())?;
            strand.store(out, hasher.finish());
        }
        sym::NEG_METHOD => {
            unpack!(strand, args =>);
            (vtbl.op_unary)(this, strand, UnaryOp::Neg, out, &&())?;
        }
        sym::BNOT_METHOD => {
            unpack!(strand, args =>);
            (vtbl.op_unary)(this, strand, UnaryOp::Bnot, out, &&())?;
        }
        sym::EQ_METHOD => binary!(Eq, identity true),
        sym::REQ_METHOD => binary!(Req),
        sym::NE_METHOD => binary!(Ne, identity false),
        sym::RNE_METHOD => binary!(Rne),
        sym::LT_METHOD => {
            unpack!(strand, args => other);
            (vtbl.op_cmp)(this, strand, CmpOp::Lt, &other, out, &&())?;
        }
        sym::ADD_METHOD => binary!(Add),
        sym::RADD_METHOD => binary!(Radd),
        sym::SUB_METHOD => binary!(Sub),
        sym::RSUB_METHOD => binary!(Rsub),
        sym::MUL_METHOD => binary!(Mul),
        sym::RMUL_METHOD => binary!(Rmul),
        sym::DIV_METHOD => binary!(Div),
        sym::RDIV_METHOD => binary!(Rdiv),
        sym::EDIV_METHOD => binary!(Ediv),
        sym::REDIV_METHOD => binary!(Rediv),
        sym::MOD_METHOD => binary!(Mod),
        sym::RMOD_METHOD => binary!(Rmod),
        sym::BAND_METHOD => binary!(Band),
        sym::RBAND_METHOD => binary!(Rband),
        sym::BOR_METHOD => binary!(Bor),
        sym::RBOR_METHOD => binary!(Rbor),
        sym::BXOR_METHOD => binary!(Bxor),
        sym::RBXOR_METHOD => binary!(Rbxor),
        sym::SHL_METHOD => binary!(Shl),
        sym::RSHL_METHOD => binary!(Rshl),
        sym::SHR_METHOD => binary!(Shr),
        sym::RSHR_METHOD => binary!(Rshr),
        _ => unreachable!("special_mcall_direct requires a special method"),
    }
    Ok(())
}

/// Whether `tag` names a special method that [`instance_mcall_fallback`] dispatches
/// through `Value`: the synchronous value operations.
pub(crate) fn is_value_special_mcall(tag: sym::Tag) -> bool {
    matches!(
        tag,
        sym::GET_METHOD
            | sym::SET_METHOD
            | sym::STR_METHOD
            | sym::VERBATIM_METHOD
            | sym::DBG_METHOD
            | sym::FMT_METHOD
            | sym::BOOL_METHOD
            | sym::HASH_METHOD
            | sym::EQ_METHOD
            | sym::REQ_METHOD
            | sym::NE_METHOD
            | sym::RNE_METHOD
            | sym::LT_METHOD
            | sym::NEG_METHOD
            | sym::BNOT_METHOD
            | sym::ADD_METHOD
            | sym::RADD_METHOD
            | sym::SUB_METHOD
            | sym::RSUB_METHOD
            | sym::MUL_METHOD
            | sym::RMUL_METHOD
            | sym::DIV_METHOD
            | sym::RDIV_METHOD
            | sym::EDIV_METHOD
            | sym::REDIV_METHOD
            | sym::MOD_METHOD
            | sym::RMOD_METHOD
            | sym::BAND_METHOD
            | sym::RBAND_METHOD
            | sym::BOR_METHOD
            | sym::RBOR_METHOD
            | sym::BXOR_METHOD
            | sym::RBXOR_METHOD
            | sym::SHL_METHOD
            | sym::RSHL_METHOD
            | sym::SHR_METHOD
            | sym::RSHR_METHOD
    )
}

fn special_mcall<'v, 'a, 's>(
    strand: &mut Strand<'v, 's>,
    receiver: &Value<'v>,
    delegator: Option<&Value<'v>>,
    method: Sym<'v, 'a>,
    args: Args<'v, 'a>,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    macro_rules! dispatch {
        ($op:ident $(, $arg:expr)*) => {
            match delegator {
                Some(delegator) => Delegated::new(receiver, delegator).$op(strand $(, $arg)*),
                None => receiver.$op(strand $(, $arg)*),
            }
        };
    }
    macro_rules! binary {
        ($op:ident) => {{
            unpack!(strand, args => other);
            dispatch!($op, &other, out)?;
        }};
    }
    match method.tag() {
        sym::GET_METHOD => {
            unpack!(strand, args => field);
            let field = field
                .as_sym(strand)
                .ok_or_else(|| Error::type_error(strand, "field: expected `Sym`"))?;
            dispatch!(op_get, field, out)?;
        }
        sym::SET_METHOD => {
            unpack!(strand, args => field, value);
            let field = field
                .as_sym(strand)
                .ok_or_else(|| Error::type_error(strand, "field: expected `Sym`"))?;
            dispatch!(op_set, field, value)?;
        }
        sym::VERBATIM_METHOD => {
            let mut format = StrEmbryo::new();
            dispatch!(op_verbatim, &mut format)?;
            format.finish(strand, out);
        }
        sym::STR_METHOD => {
            let mut format = StrEmbryo::new();
            dispatch!(op_display, &mut format)?;
            format.finish(strand, out);
        }
        sym::DBG_METHOD => {
            let mut format = StrEmbryo::new();
            dispatch!(op_debug, &mut format)?;
            format.finish(strand, out);
        }
        sym::FMT_METHOD => {
            unpack!(strand, args => spec);
            let spec = crate::stdlib::fmt::spec_of(strand, &spec)?;
            let mut format = StrEmbryo::new();
            dispatch!(op_fmt, &spec, &mut format)?;
            format.finish(strand, out);
        }
        sym::BOOL_METHOD => {
            let b = dispatch!(op_bool)?;
            strand.store(out, b);
        }
        sym::HASH_METHOD => {
            let mut hasher = strand.vm().hasher();
            dispatch!(op_hash, &mut hasher)?;
            strand.store(out, hasher.finish());
        }
        sym::EQ_METHOD => binary!(op_eq),
        sym::REQ_METHOD => binary!(op_req),
        sym::NE_METHOD => binary!(op_ne),
        sym::RNE_METHOD => binary!(op_rne),
        sym::LT_METHOD => binary!(op_lt),
        sym::NEG_METHOD => {
            dispatch!(op_neg, out)?;
        }
        sym::BNOT_METHOD => {
            dispatch!(op_bnot, out)?;
        }
        sym::ADD_METHOD => binary!(op_add),
        sym::RADD_METHOD => binary!(op_radd),
        sym::SUB_METHOD => binary!(op_sub),
        sym::RSUB_METHOD => binary!(op_rsub),
        sym::MUL_METHOD => binary!(op_mul),
        sym::RMUL_METHOD => binary!(op_rmul),
        sym::DIV_METHOD => binary!(op_div),
        sym::RDIV_METHOD => binary!(op_rdiv),
        sym::EDIV_METHOD => binary!(op_ediv),
        sym::REDIV_METHOD => binary!(op_rediv),
        sym::MOD_METHOD => binary!(op_mod),
        sym::RMOD_METHOD => binary!(op_rmod),
        sym::BAND_METHOD => binary!(op_band),
        sym::RBAND_METHOD => binary!(op_rband),
        sym::BOR_METHOD => binary!(op_bor),
        sym::RBOR_METHOD => binary!(op_rbor),
        sym::BXOR_METHOD => binary!(op_bxor),
        sym::RBXOR_METHOD => binary!(op_rbxor),
        sym::SHL_METHOD => binary!(op_shl),
        sym::RSHL_METHOD => binary!(op_rshl),
        sym::SHR_METHOD => binary!(op_shr),
        sym::RSHR_METHOD => binary!(op_rshr),
        _ => unreachable!("special_mcall requires a supported symbol"),
    }
    Ok(())
}
