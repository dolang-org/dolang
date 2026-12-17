use std::{
    borrow::Cow,
    error,
    fmt::{self, Display, Formatter},
    ops::ControlFlow,
};

use crate::value::fmt::Format;

use dolang_util::alias;

use crate::{
    arg::Args,
    error::{Error, ErrorKind, Result},
    gc::{Collect, arena::Visit},
    object::protocol::members,
    strand::Strand,
    sym::{self, Sym},
    unpack,
    value::{Slot, Value},
    vm::{AllocExt, Vm},
    with_slots,
};

use super::protocol::{
    Inspect, Protocol, Recv, TypeFlags, abstract_call, abstract_tcall, concrete_tcall,
    instance_get_fallback,
};

#[derive(Debug)]
pub(crate) enum Boxed<'v> {
    Unsupported(Option<Cow<'v, str>>),
    Immutable,
    Concurrency(Option<Cow<'v, str>>),
    Conflict(Option<Cow<'v, str>>),
    Deadlock(Option<Cow<'v, str>>),
    Type(Cow<'v, str>),
    Shapeless(Cow<'v, str>),
    Value(Cow<'v, str>),
    Data(Cow<'v, str>),
    State(Cow<'v, str>),
    Overflow,
    ZeroDiv,
    SinkStop,
    IterStop,
    Index,
    Canceled,
    TimedOut,
    Field(alias::Box<str>),
    UnexpectedPos(usize),
    UnexpectedKey(alias::Box<str>),
    DuplicateKey(alias::Box<str>),
    MissingPos(usize),
    MissingKey(alias::Box<str>),
    CyclicImport(alias::Box<str>),
    Import(alias::Box<str>),
    Compile(Box<dyn error::Error>),
    Runtime(Box<dyn error::Error>),
    Abort,
}

impl<'v> Boxed<'v> {
    pub(crate) fn kind(&self) -> ErrorKind {
        use Boxed::*;
        match self {
            Unsupported(_) => ErrorKind::Unsupported,
            Immutable => ErrorKind::Immutable,
            Concurrency(_) => ErrorKind::Concurrency,
            Conflict(_) => ErrorKind::Conflict,
            Deadlock(_) => ErrorKind::Deadlock,
            Type(_) => ErrorKind::Type,
            Shapeless(_) => ErrorKind::Shapeless,
            Value(_) => ErrorKind::Value,
            Data(_) => ErrorKind::Data,
            State(_) => ErrorKind::State,
            Index => ErrorKind::Index,
            Field(_) => ErrorKind::Field,
            UnexpectedPos(_) => ErrorKind::UnexpectedPos,
            UnexpectedKey(_) | DuplicateKey(_) => ErrorKind::UnexpectedKey,
            MissingPos(_) => ErrorKind::MissingPos,
            MissingKey(_) => ErrorKind::MissingKey,
            Overflow => ErrorKind::Overflow,
            ZeroDiv => ErrorKind::ZeroDiv,
            SinkStop => ErrorKind::SinkStop,
            IterStop => ErrorKind::IterStop,
            CyclicImport(_) => ErrorKind::CyclicImport,
            Import(_) => ErrorKind::Import,
            Compile(_) => ErrorKind::Compile,
            Runtime(_) => ErrorKind::Runtime,
            Abort => ErrorKind::Abort,
            Canceled => ErrorKind::Canceled,
            TimedOut => ErrorKind::TimedOut,
        }
    }
}

impl<'v> Display for Boxed<'v> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        use Boxed::*;

        match self {
            Unsupported(None) => write!(f, "unsupported operation"),
            Unsupported(Some(msg)) => write!(f, "unsupported operation: {msg}"),
            Immutable => write!(f, "object is immutable"),
            Concurrency(None) => write!(f, "conflicting concurrent operation"),
            Concurrency(Some(msg)) => write!(f, "conflicting concurrent operation: {msg}"),
            Conflict(None) => write!(f, "conflicting operation"),
            Conflict(Some(msg)) => write!(f, "conflicting operation: {msg}"),
            Deadlock(None) => write!(f, "deadlock"),
            Deadlock(Some(msg)) => write!(f, "deadlock: {msg}"),
            Type(msg) => write!(f, "type error: {msg}"),
            Shapeless(msg) => write!(f, "shape error: {msg}"),
            Value(msg) => write!(f, "value error: {msg}"),
            Data(msg) => write!(f, "data error: {msg}"),
            State(msg) => write!(f, "state error: {msg}"),
            Overflow => write!(f, "numeric overflow"),
            ZeroDiv => write!(f, "integer zero divisor"),
            SinkStop => write!(f, "sink stopped"),
            IterStop => write!(f, "iterator stopped"),
            Index => write!(f, "index out of range or invalid"),
            Canceled => write!(f, "strand canceled"),
            TimedOut => write!(f, "strand timed out"),
            Field(name) => write!(f, "no such field: {name}"),
            UnexpectedPos(i) => write!(f, "unexpected positional item: {i}"),
            UnexpectedKey(name) => write!(f, "unexpected key item: {name}"),
            DuplicateKey(name) => write!(f, "duplicate key argument: {name}"),
            MissingPos(i) => write!(f, "missing positional item: {i}"),
            MissingKey(name) => write!(f, "missing key item: {name}"),
            Import(name) => write!(f, "module not found: {name}"),
            CyclicImport(name) => {
                write!(f, "cycle detected importing module: {name}")
            }
            Compile(error) => write!(f, "compile error: {error}"),
            Runtime(error) => Display::fmt(error, f),
            Abort => write!(f, "strand aborted"),
        }
    }
}

unsafe impl<'v> crate::gc::ImmState for Boxed<'v> {
    const CYCLIC: bool = false;
}

impl<'v> crate::gc::Annex for Boxed<'v> {
    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

// Out of line, so an error reached through its value needs no pin to render
pub(crate) type BoxedObj<'v> = crate::gc::Imm<dolang_util::alias::Box<Boxed<'v>>>;

impl<'v> Protocol<'v> for BoxedObj<'v> {
    const MODULE: &'v str = "std";
    const NAME: &'v str = "Error";

    fn op_type<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        let kind = this.get().kind();
        let ty = variant_singleton(strand, kind);
        strand.store(out, ty)
    }

    fn op_display<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        crate::fmt!(strand, w, "{}", this.get())
    }

    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        crate::fmt!(strand, w, "<error: {}>", this.get())
    }
}

// ── Error Class ─────────────────────────────────────────────────

pub(crate) struct Type;

unsafe impl Collect for Type {
    const CYCLIC: bool = false;
    type Annex = ();

    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    fn clear(&mut self) {}
}

impl<'v> Protocol<'v> for Type {
    const MODULE: &'v str = "std";
    const NAME: &'v str = "Error";
    const TYPE_OBJECT: bool = true;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().type_obj)
    }

    fn op_inspect<'a>(_this: Recv<'v, 'a, Self>, _vm: &Vm<'v>) -> Option<Inspect<'v, 'a>> {
        Some(Inspect {
            flags: TypeFlags::ABSTRACT | TypeFlags::STATELESS,
            members: &[],
            type_members: members![
                Method(sym::VERBATIM_METHOD),
                Method(sym::STR_METHOD),
                Method(sym::DBG_METHOD),
            ],
        })
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        instance_get_fallback(strand, &this, field, out)
    }

    async fn op_tcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        abstract_tcall(strand, this, method, args, out).await
    }

    async fn op_call<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _args: Args<'v, 'a>,
        _out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        Err(abstract_call(strand, "std.Error"))
    }
}

// ── Error Variant Classes ───────────────────────────────────────

pub(crate) struct VariantType(pub(crate) ErrorKind);

unsafe impl crate::gc::ImmState for VariantType {
    const CYCLIC: bool = false;
}

impl crate::gc::Annex for VariantType {
    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

pub(crate) type VariantTypeObj = crate::gc::Imm<VariantType>;

impl<'v> Protocol<'v> for VariantTypeObj {
    const NATIVE_FRAMES: bool = false;
    const TYPE_OBJECT: bool = true;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().type_obj)
    }

    fn op_subtype<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        supertype: &crate::value::Value<'v>,
    ) -> bool {
        if strand
            .singletons()
            .error
            .eq(strand, supertype)
            .unwrap_or(false)
        {
            return true;
        }
        let mut kind = Some(this.get().0);
        while let Some(k) = kind {
            if variant_singleton(strand, k)
                .eq(strand, supertype)
                .unwrap_or(false)
            {
                return true;
            }
            kind = k.parent();
        }
        false
    }

    fn op_display<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        crate::fmt!(strand, w, "std.{}", type_name(this.get().0))
    }

    fn op_inspect<'a>(this: Recv<'v, 'a, Self>, _vm: &Vm<'v>) -> Option<Inspect<'v, 'a>> {
        Some(Inspect {
            flags: variant_flags(this.get().0),
            members: members![..Value, Method(sym::INIT_METHOD), Method(sym::FMT_METHOD),],
            type_members: members![
                Method(sym::VERBATIM_METHOD),
                Method(sym::STR_METHOD),
                Method(sym::DBG_METHOD),
                Method(sym::CALL_METHOD),
            ],
        })
    }

    async fn op_call<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let kind = this.get().0;
        if kind.is_abstract() {
            let name = format!("std.{}", type_name(kind));
            return Err(abstract_call(strand, &name));
        }
        let mut error = construct(kind, strand, args)?;
        error.get_value(strand, out);
        Ok(())
    }

    async fn op_tcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let kind = this.get().0;
        match method.tag() {
            sym::INIT_METHOD => {
                if !is_constructible(kind) {
                    return Err(Error::type_error(strand, "cannot be subclassed"));
                }
                unpack!(strand, args => self_val, ...rest);
                let mut error = construct(kind, strand, rest)?;
                error.get_value(strand, Slot::reborrow(&mut out));
                self_val.op_fill(strand, variant_singleton(strand, kind), out)
            }
            _ => with_slots!(strand, |mut ty| {
                strand.store(Slot::reborrow(&mut ty), &this);
                concrete_tcall(strand, &ty, method, args, out).await
            }),
        }
    }
}

/// Builds the boxed error a variant type's constructor produces.
///
/// Shared by [`VariantTypeObj`]'s `op_call` and the `(init)` case of its
/// `op_tcall`, so a Do subclass chaining to its supertype gets
/// exactly the arguments the direct constructor takes.
fn construct<'v, 's>(
    kind: ErrorKind,
    strand: &mut Strand<'v, 's>,
    args: Args<'v, '_>,
) -> Result<'v, 's, Error<'v, 's>> {
    Ok(match kind {
        ErrorKind::Unsupported => {
            unpack!(strand, args => ?msg);
            let msg = match msg {
                Some(msg) => Some(expect_string(strand, &msg)?.into()),
                None => None,
            };
            Error::unsupported_boxed(strand, msg)
        }
        ErrorKind::Immutable => {
            unpack!(strand, args =>);
            Error::immutable(strand)
        }
        ErrorKind::Concurrency | ErrorKind::Conflict | ErrorKind::Deadlock => {
            unpack!(strand, args => ?msg);
            let msg = match msg {
                Some(msg) => Some(expect_string(strand, &msg)?.into()),
                None => None,
            };
            let boxed = match kind {
                ErrorKind::Concurrency => Boxed::Concurrency(msg),
                ErrorKind::Conflict => Boxed::Conflict(msg),
                _ => Boxed::Deadlock(msg),
            };
            Error::from_boxed(strand, boxed)
        }
        ErrorKind::Type => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::type_error(strand, msg)
        }
        ErrorKind::Shapeless => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::shapeless(strand, msg)
        }
        ErrorKind::Value => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::value(strand, msg)
        }
        ErrorKind::Data => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::data(strand, msg)
        }
        ErrorKind::State => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::state_error(strand, msg)
        }
        ErrorKind::Index => {
            unpack!(strand, args =>);
            Error::index(strand)
        }
        ErrorKind::Field => {
            unpack!(strand, args => name);
            let name = name
                .as_sym(strand)
                .ok_or_else(|| Error::type_error(strand, "expected `Sym`"))?;
            Error::field(strand, name)
        }
        ErrorKind::UnexpectedPos => {
            unpack!(strand, args => index);
            let index = expect_index(strand, &index)?;
            Error::unexpected_positional(strand, index)
        }
        ErrorKind::UnexpectedKey => {
            unpack!(strand, args => key);
            Error::unexpected_key(strand, key)
        }
        ErrorKind::MissingPos => {
            unpack!(strand, args => index);
            let index = expect_index(strand, &index)?;
            Error::missing_positional(strand, index)
        }
        ErrorKind::MissingKey => {
            unpack!(strand, args => key);
            Error::missing_key(strand, key)
        }
        ErrorKind::Overflow => {
            unpack!(strand, args =>);
            Error::overflow(strand)
        }
        ErrorKind::ZeroDiv => {
            unpack!(strand, args =>);
            Error::zero_div(strand)
        }
        ErrorKind::SinkStop => {
            unpack!(strand, args =>);
            Error::sink_stop(strand)
        }
        ErrorKind::IterStop => {
            unpack!(strand, args =>);
            Error::iter_stop(strand)
        }
        ErrorKind::CyclicImport => {
            unpack!(strand, args => name);
            let name = expect_string(strand, &name)?;
            Error::cyclic_import(strand, name.as_ref())
        }
        ErrorKind::Import => {
            unpack!(strand, args => name);
            let name = expect_string(strand, &name)?;
            Error::import(strand, name.as_ref())
        }
        ErrorKind::Compile => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::compile(strand, msg)
        }
        ErrorKind::Abort
        | ErrorKind::Shape
        | ErrorKind::MissingItem
        | ErrorKind::UnexpectedItem => {
            return Err(Error::type_error(strand, "not instantiable"));
        }
        ErrorKind::Runtime => {
            unpack!(strand, args => msg);
            let msg = expect_string(strand, &msg)?;
            Error::runtime(strand, msg)
        }
        ErrorKind::Canceled => {
            unpack!(strand, args =>);
            Error::canceled(strand)
        }
        ErrorKind::TimedOut => {
            unpack!(strand, args =>);
            Error::timed_out(strand)
        }
    })
}

fn variant_flags(kind: ErrorKind) -> TypeFlags {
    let mut flags = TypeFlags::empty();
    flags.set(TypeFlags::ABSTRACT, kind.is_abstract());
    flags.set(TypeFlags::MIXABLE, kind.is_mixable());
    flags
}

/// Whether a variant type has a constructor, and so can be subclassed.
///
/// `Abort` is sealed: only the host aborts, and constructing or subclassing it
/// would let a script mint values that [`Error::catchable`] reports as
/// uncatchable. The abstract shape kinds have no
/// content of their own; a subclass derives from one of their concrete subtypes.
fn is_constructible(kind: ErrorKind) -> bool {
    !matches!(
        kind,
        ErrorKind::Abort | ErrorKind::Shape | ErrorKind::MissingItem | ErrorKind::UnexpectedItem
    )
}

/// The nearest disjoint ancestor of `ty` if it's an error kind's type object.
pub(crate) fn disjoint_ancestor<'v>(
    strand: &Strand<'v, '_>,
    ty: &Value<'v>,
) -> Option<&'v Value<'v>> {
    let variant = ty.downcast_ref(strand.builtin_types().error_variant_type)?;
    let kind = variant.read(|p| p.get().0);
    Some(variant_singleton(strand, kind.disjoint_ancestor()))
}

fn variant_singleton<'v>(strand: &Strand<'v, '_>, kind: ErrorKind) -> &'v Value<'v> {
    let class = strand.singletons();
    match kind {
        ErrorKind::Unsupported => &class.error_unsupported,
        ErrorKind::Immutable => &class.error_immutable,
        ErrorKind::Concurrency => &class.error_concurrency,
        ErrorKind::Conflict => &class.error_conflict,
        ErrorKind::Deadlock => &class.error_deadlock,
        ErrorKind::Type => &class.error_type,
        ErrorKind::Value => &class.error_value,
        ErrorKind::Data => &class.error_data,
        ErrorKind::Shape => &class.error_shape,
        ErrorKind::Shapeless => &class.error_shapeless,
        ErrorKind::MissingItem => &class.error_missing_item,
        ErrorKind::UnexpectedItem => &class.error_unexpected_item,
        ErrorKind::State => &class.error_state,
        ErrorKind::Index => &class.error_index,
        ErrorKind::Field => &class.error_field,
        ErrorKind::UnexpectedPos => &class.error_unexpected_pos,
        ErrorKind::UnexpectedKey => &class.error_unexpected_key,
        ErrorKind::MissingPos => &class.error_missing_pos,
        ErrorKind::MissingKey => &class.error_missing_key,
        ErrorKind::Overflow => &class.error_overflow,
        ErrorKind::ZeroDiv => &class.error_zerodiv,
        ErrorKind::SinkStop => &class.error_sink_stop,
        ErrorKind::IterStop => &class.error_iter_stop,
        ErrorKind::CyclicImport => &class.error_cyclic_import,
        ErrorKind::Import => &class.error_import,
        ErrorKind::Compile => &class.error_compile,
        ErrorKind::Runtime => &class.error_runtime,
        ErrorKind::Abort => &class.error_abort,
        ErrorKind::Canceled => &class.error_canceled,
        ErrorKind::TimedOut => &class.error_timed_out,
    }
}

fn type_name(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Unsupported => "UnsupportedError",
        ErrorKind::Immutable => "ImmutableError",
        ErrorKind::Concurrency => "ConcurrencyError",
        ErrorKind::Conflict => "ConflictError",
        ErrorKind::Deadlock => "DeadlockError",
        ErrorKind::Type => "TypeError",
        ErrorKind::Value => "ValueError",
        ErrorKind::Data => "DataError",
        ErrorKind::Shape => "ShapeError",
        ErrorKind::Shapeless => "ShapelessError",
        ErrorKind::MissingItem => "MissingItemError",
        ErrorKind::UnexpectedItem => "UnexpectedItemError",
        ErrorKind::State => "StateError",
        ErrorKind::Index => "IndexError",
        ErrorKind::Field => "FieldError",
        ErrorKind::UnexpectedPos => "UnexpectedPosError",
        ErrorKind::UnexpectedKey => "UnexpectedKeyError",
        ErrorKind::MissingPos => "MissingPosError",
        ErrorKind::MissingKey => "MissingKeyError",
        ErrorKind::Overflow => "OverflowError",
        ErrorKind::ZeroDiv => "ZeroDivError",
        ErrorKind::SinkStop => "SinkStop",
        ErrorKind::IterStop => "IterStop",
        ErrorKind::CyclicImport => "CyclicImportError",
        ErrorKind::Import => "ImportError",
        ErrorKind::Compile => "CompileError",
        ErrorKind::Runtime => "RuntimeError",
        ErrorKind::Abort => "AbortError",
        ErrorKind::Canceled => "CanceledError",
        ErrorKind::TimedOut => "TimedOutError",
    }
}

fn expect_index<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, usize> {
    let index = value
        .to_i64(strand)
        .map_err(|_| Error::type_error(strand, "expected `Int`"))?;
    usize::try_from(index).map_err(|_| Error::value(strand, "expected non-negative value"))
}

fn expect_string<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, String> {
    if let Some(str) = value.as_str(strand) {
        Ok(str.into())
    } else {
        Err(Error::type_error(strand, "expected `Str`"))
    }
}
