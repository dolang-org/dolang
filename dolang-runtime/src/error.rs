use std::{
    borrow::Cow,
    cell::{RefCell, UnsafeCell},
    error,
    fmt::{self, Debug, Formatter},
    marker::PhantomData,
    mem,
    ops::{ControlFlow, Deref},
    ptr::NonNull,
    result, slice,
};

use dolang_bytecode::span::Span;
use dolang_util::{alias, mono::MonoVec};

use crate::{
    Program,
    frame::{self, Frame},
    gc::{self, Gc},
    object::{
        backtrace,
        error::Boxed,
        native::{Object, Type},
    },
    strand::{Strand, StrandInner},
    sym::Sym,
    value::{Case, Input, Output, Slot, Value, private::Sealed, view::View},
    vm::{Alloc, AllocExt, Vm},
    with_slots,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
/// Category of execution error
pub enum ErrorKind {
    /// Operation is unsupported by the receiver
    Unsupported,
    /// Attempt to modify an immutable structure
    Immutable,
    /// Abstract supertype of [`Conflict`](Self::Conflict) and
    /// [`Deadlock`](Self::Deadlock); only a Do subclass constructs it directly
    Concurrency,
    /// Operation refused because an existing use holds the resource
    Conflict,
    /// Wait that could never finish
    Deadlock,
    /// Value used in a way inappropriate to its type
    Type,
    /// Caller passed a value of the correct type but invalid contents or meaning
    Value,
    /// External document or stream being parsed, decoded, or read is invalid
    Data,
    /// Operation is invalid for the current object or runtime state
    State,
    /// Index did not exist in index access or assignment operation
    Index,
    /// Field did not exist in field get or set operation
    Field,
    /// Unexpected positional argument (in call) or element (in destructuring bind)
    UnexpectedPos,
    /// Unexpected key argument (in call) or element (in destructuring bind)
    UnexpectedKey,
    /// Missing positional argument (in call) or element (in destructuring bind)
    MissingPos,
    /// Missing key argument (in call) or element (in destructuring bind)
    MissingKey,
    /// Abstract supertype of [`Shapeless`](Self::Shapeless),
    /// [`MissingItem`](Self::MissingItem) and [`UnexpectedItem`](Self::UnexpectedItem);
    /// never the kind of a concrete error
    Shape,
    /// Value has no items to destructure (in a pattern or argument expansion)
    Shapeless,
    /// Abstract supertype of [`MissingPos`](Self::MissingPos) and
    /// [`MissingKey`](Self::MissingKey); never the kind of a concrete error
    MissingItem,
    /// Abstract supertype of [`UnexpectedPos`](Self::UnexpectedPos) and
    /// [`UnexpectedKey`](Self::UnexpectedKey); never the kind of a concrete error
    UnexpectedItem,
    /// Numeric overflow
    Overflow,
    /// Integer zero divisor
    ZeroDiv,
    /// Sink stopped
    SinkStop,
    /// Iterator stopped
    IterStop,
    /// Strand timed out
    TimedOut,
    /// Attempt to import a module already being imported
    CyclicImport,
    /// Failure resolving a module during an import
    Import,
    /// Compilation error when loading a module
    Compile,
    /// Generic runtime error
    Runtime,
    /// Explicit abort
    Abort,
    /// Strand canceled
    Canceled,
}

impl ErrorKind {
    /// The kind's immediate supertype below `std.Error`, if any.
    ///
    /// `None` means the kind's class derives from `std.Error` directly.
    pub fn parent(self) -> Option<ErrorKind> {
        use ErrorKind::*;
        match self {
            MissingPos | MissingKey => Some(MissingItem),
            Conflict | Deadlock => Some(Concurrency),
            UnexpectedPos | UnexpectedKey => Some(UnexpectedItem),
            Shapeless | MissingItem | UnexpectedItem => Some(Shape),
            Unsupported | Immutable | Concurrency | Type | Value | Data | State | Index | Field
            | Shape | Overflow | ZeroDiv | TimedOut | CyclicImport | Import | Compile => {
                Some(Runtime)
            }
            SinkStop | IterStop | Runtime | Abort | Canceled => None,
        }
    }

    /// Whether the kind's class is abstract, as `std.dol` marks it.
    pub(crate) fn is_abstract(self) -> bool {
        use ErrorKind::*;
        matches!(self, Concurrency | Shape | MissingItem | UnexpectedItem)
    }

    /// Whether the kind's class is final, as `std.dol` marks it. Only the host aborts,
    /// and a subclass would let a script make values that [`Error::catchable`] reports
    /// as uncatchable.
    pub(crate) fn is_final(self) -> bool {
        matches!(self, ErrorKind::Abort)
    }

    /// Whether any module may inherit from the kind's class, as `std.dol` marks it. The
    /// abstract shape kinds have no content of their own, so a subclass derives from one
    /// of their concrete subtypes.
    pub(crate) fn is_unsealed(self) -> bool {
        use ErrorKind::*;
        !matches!(
            self,
            Shape | MissingItem | UnexpectedItem | SinkStop | IterStop | Abort | Canceled
        )
    }

    /// Whether the kind's class is mixable, as `std.dol` marks it.
    pub(crate) fn is_mixable(self) -> bool {
        use ErrorKind::*;
        !matches!(
            self,
            Runtime | Shape | MissingItem | UnexpectedItem | SinkStop | IterStop | Abort | Canceled
        )
    }

    /// The nearest kind that isn't mixable: the kind itself, or one of its parents.
    /// Every mixable kind has one.
    pub(crate) fn disjoint_ancestor(self) -> ErrorKind {
        let mut kind = self;
        while kind.is_mixable() {
            kind = kind
                .parent()
                .expect("bug: mixable error kind without a disjoint parent");
        }
        kind
    }

    /// Is this kind `other`, or a subkind of it?
    pub fn is_subkind_of(self, other: ErrorKind) -> bool {
        let mut kind = Some(self);
        while let Some(k) = kind {
            if k == other {
                return true;
            }
            kind = k.parent();
        }
        false
    }
}

pub(crate) enum UnwindEntry<'v> {
    Do {
        program: Gc<'v, Program<'v>>,
        function_index: u32,
        pc: u32,
    },
    Native {
        module: Cow<'v, str>,
        receiver: Cow<'v, str>,
        method: Option<Cow<'v, str>>,
    },
}

impl<'v> UnwindEntry<'v> {
    /// Duplicate the entry.
    ///
    /// # Safety
    /// The result is loose, as for [`gc::Base::dup`].
    pub(crate) unsafe fn dup(&self) -> Self {
        match self {
            UnwindEntry::Do {
                program,
                function_index,
                pc,
            } => UnwindEntry::Do {
                program: unsafe { program.dup() },
                function_index: *function_index,
                pc: *pc,
            },
            UnwindEntry::Native {
                module,
                receiver,
                method,
            } => UnwindEntry::Native {
                module: module.clone(),
                receiver: receiver.clone(),
                method: method.clone(),
            },
        }
    }

    pub(crate) fn accept(&self, visit: &mut dyn gc::arena::Visit) -> ControlFlow<()> {
        match self {
            UnwindEntry::Do { program, .. } => program.accept(visit),
            UnwindEntry::Native { .. } => ControlFlow::Continue(()),
        }
    }
}

impl<'v> UnwindEntry<'v> {
    pub(crate) fn source(&self) -> Option<(Cow<'_, str>, Span)> {
        match self {
            UnwindEntry::Do {
                program,
                function_index,
                pc,
            } => {
                let (file, span) = program.func_source(*function_index as usize, *pc as usize)?;
                Some((Cow::Owned(file.to_owned()), span))
            }
            UnwindEntry::Native { .. } => None,
        }
    }

    pub(crate) fn receiver(&self) -> Cow<'_, str> {
        match self {
            UnwindEntry::Do {
                program,
                function_index,
                ..
            } => Cow::Owned(
                program
                    .func_name(*function_index as usize)
                    .unwrap_or(if *function_index == 0 { "<main>" } else { "?" })
                    .to_owned(),
            ),
            UnwindEntry::Native { receiver, .. } => Cow::Borrowed(receiver.as_ref()),
        }
    }

    pub(crate) fn method(&self) -> Option<Cow<'_, str>> {
        match self {
            UnwindEntry::Do { .. } => None,
            UnwindEntry::Native { method, .. } => method.as_deref().map(Cow::Borrowed),
        }
    }

    pub(crate) fn module(&self) -> Option<Cow<'_, str>> {
        match self {
            UnwindEntry::Do { program, .. } => program
                .module_name()
                .map(|name| Cow::Owned(name.to_owned())),
            // A native frame standing in for a script's function has no module
            UnwindEntry::Native { module, .. } => {
                (!module.is_empty()).then(|| Cow::Borrowed(module.as_ref()))
            }
        }
    }
}

struct SlotData<'v> {
    vm: &'v Vm<'v>,
    value: Value<'v>,
    backtrace: Vec<UnwindEntry<'v>>,
}

/// A strand-owned slot holding one boxed error's value and backtrace.
///
/// Only the owning [`ErrorRoot`] writes a slot, and no write allocates a GC
/// object, so the GC never scans a slot mid-write.  `None` marks a free slot.
pub(crate) struct ErrorSlot<'v>(UnsafeCell<Option<SlotData<'v>>>);

impl<'v> ErrorSlot<'v> {
    /// Backtrace of the error held in this slot.
    ///
    /// # Safety
    /// The slot must be live for `'a`, and its owner must not write it meanwhile.
    pub(crate) unsafe fn backtrace<'a>(slot: NonNull<Self>) -> &'a [UnwindEntry<'v>] {
        match unsafe { &*slot.as_ref().0.get() } {
            Some(data) => &data.backtrace,
            None => &[],
        }
    }
}

/// A strand's error slots, scanned by the GC as roots.
///
/// The table never shrinks, so slot addresses are stable for the strand's
/// lifetime.  A strand rarely has more than one or two outstanding errors, so
/// allocation scans linearly for a free slot.
pub(crate) struct ErrorTable<'v>(MonoVec<ErrorSlot<'v>>);

impl<'v> ErrorTable<'v> {
    pub(crate) fn new() -> Self {
        Self(MonoVec::new())
    }

    fn alloc(&self, data: SlotData<'v>) -> NonNull<ErrorSlot<'v>> {
        // Safety: no access to a slot is live while its owner isn't running
        let free = self
            .0
            .iter()
            .find(|slot| unsafe { (*slot.0.get()).is_none() });
        let slot = match free {
            Some(slot) => slot,
            None => {
                self.0.push(ErrorSlot(UnsafeCell::new(None)));
                &self.0[self.0.len() - 1]
            }
        };
        // Safety: the slot is free, so nothing else refers to it
        unsafe { *slot.0.get() = Some(data) };
        NonNull::from_ref(slot)
    }

    /// Visit the values and backtraces of all live errors.
    ///
    /// # Safety
    /// No slot may be borrowed mutably.
    pub(crate) unsafe fn scan(&self, visit: &mut dyn gc::arena::Visit) -> ControlFlow<()> {
        for slot in self.0.iter() {
            if let Some(data) = unsafe { &*slot.0.get() } {
                data.value.accept(visit)?;
                for entry in &data.backtrace {
                    entry.accept(visit)?;
                }
            }
        }
        ControlFlow::Continue(())
    }
}

/// Owner of an error's slot in its strand's [`ErrorTable`].
///
/// The `'s` lifetime brand ensures the slot outlives this root.  `Drop` frees
/// the slot so the GC no longer treats its contents as roots.
struct ErrorRoot<'v, 's> {
    slot: NonNull<ErrorSlot<'v>>,
    phantom: PhantomData<(&'v mut &'v (), &'s mut &'s ())>,
}

impl<'v, 's> ErrorRoot<'v, 's> {
    /// Register an empty root (`nil`, no backtrace), to fill in place.
    fn new(inner: &'s StrandInner<'v>) -> Self {
        ErrorRoot {
            slot: inner.errors().alloc(SlotData {
                vm: inner.vm(),
                value: Value::NIL,
                backtrace: Vec::new(),
            }),
            phantom: PhantomData,
        }
    }

    fn data(&self) -> &SlotData<'v> {
        // Safety: the slot lives for 's, and only this root writes it
        unsafe { &*self.slot.as_ref().0.get() }
            .as_ref()
            .expect("error slot not set")
    }

    fn data_mut(&mut self) -> &mut SlotData<'v> {
        // Safety: as for `data`; `&mut self` excludes other accesses
        unsafe { &mut *self.slot.as_ref().0.get() }
            .as_mut()
            .expect("error slot not set")
    }

    fn vm(&self) -> &'v Vm<'v> {
        self.data().vm
    }

    /// The backtrace attached to the error's value.
    fn backtrace(&self) -> &[UnwindEntry<'v>] {
        &self.data().backtrace
    }

    fn backtrace_mut(&mut self) -> &mut Vec<UnwindEntry<'v>> {
        &mut self.data_mut().backtrace
    }

    /// Append the entries of the backtrace object `value`, or return `false` if it is
    /// not one.
    fn fill_backtrace(&mut self, vm: &Vm<'v>, value: &Value<'v>) -> bool {
        let Some(entries) = backtrace::iter_from_value(vm, value) else {
            return false;
        };
        // SAFETY: the entries move straight into this root, which the collector scans
        self.backtrace_mut()
            .extend(entries.0.map(|entry| unsafe { entry.dup() }));
        true
    }

    /// Move the contents into a new root registered with `inner`.
    fn rehome<'ps>(
        mut self,
        alloc: &mut dyn Alloc<'v>,
        inner: &'ps StrandInner<'v>,
    ) -> ErrorRoot<'v, 'ps> {
        let mut root = ErrorRoot::new(inner);
        alloc.swap(&mut root, &mut self);
        mem::swap(root.backtrace_mut(), self.backtrace_mut());
        root
    }
}

impl<'v> Deref for ErrorRoot<'v, '_> {
    type Target = Value<'v>;

    fn deref(&self) -> &Value<'v> {
        &self.data().value
    }
}

impl<'v> AsRef<Value<'v>> for ErrorRoot<'v, '_> {
    fn as_ref(&self) -> &Value<'v> {
        self
    }
}

impl<'v> Output<'v> for ErrorRoot<'v, '_> {
    fn as_slot(&mut self, _: Sealed) -> Slot<'v, '_> {
        // Safety: the value lives in the strand's error table, which the collector scans
        // and which never moves its entries; `&mut` excludes other accesses.
        unsafe { Slot::new(NonNull::from(&mut self.data_mut().value)) }
    }
}

/// The value moves in, and the root frees its slot when dropped.
impl<'v> Input<'v> for ErrorRoot<'v, '_> {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        alloc.store(out, Output::as_slot(self, Sealed));
        None
    }
}

impl<'v> Input<'v> for &ErrorRoot<'v, '_> {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        // SAFETY: the copy is stored into the scanned `out` at once
        alloc.store(out, unsafe { self.dup() });
        None
    }
}

/// The value moves in; the root's slot is returned so it can be restored.
impl<'v> Input<'v> for &mut ErrorRoot<'v, '_> {
    fn input_take<'b>(
        &'b mut self,
        alloc: &mut dyn Alloc<'v>,
        out: Slot<'v, '_>,
        _: Sealed,
    ) -> Option<Slot<'v, 'b>> {
        let mut slot = Output::as_slot(*self, Sealed);
        alloc.store(out, &mut slot);
        Some(slot)
    }
}

impl<'v, 's> Drop for ErrorRoot<'v, 's> {
    fn drop(&mut self) {
        // Safety: as for `data_mut`.  The contents drop after the access ends,
        // since dropping them may release other errors.
        let data = unsafe { (*self.slot.as_ref().0.get()).take() };
        drop(data);
    }
}

enum Variant<'v, 's> {
    Unsupported(&'static str),
    Immutable,
    Overflow,
    ZeroDiv,
    SinkStop,
    IterStop,
    Canceled,
    TimedOut,
    Aborted,
    Conflict,
    Runtime(&'static str),
    NonLocalJump(u8, gc::Weak<'v, frame::Upvars<'v>>),
    Boxed(ErrorRoot<'v, 's>),
}

/// Do execution error
pub struct Error<'v, 's> {
    inner: Variant<'v, 's>,
    phantom: PhantomData<(&'v mut &'v (), &'s mut &'s ())>,
}

/// Entry in an error backtrace
pub struct BacktraceEntry<'v, 'a>(&'a UnwindEntry<'v>);

impl<'v, 'a> BacktraceEntry<'v, 'a> {
    pub(crate) fn new(entry: &'a UnwindEntry<'v>) -> Self {
        Self(entry)
    }

    /// Source file, and the span of the code that raised the error.
    ///
    /// This may not be available if:
    /// - The entry represents a native function
    /// - Debug information was not available
    ///
    /// Note that the filename may be a lossy approximation of the native path
    /// on the system on which the code was originally compiled to bytecode.
    pub fn source(&self) -> Option<(Cow<'_, str>, Span)> {
        self.0.source()
    }

    /// Call or method call receiver
    ///
    /// This will be the function name for function calls and the receiver type
    /// name for method calls.  This may be synthetic in some circumstances:
    ///
    /// - Anonymous functions
    /// - Some native functions
    /// - The top level of a module or script
    /// - Functions for which debug information was unavailable
    pub fn receiver(&self) -> Cow<'_, str> {
        self.0.receiver()
    }

    /// Method.  Will be `None` if this entry is an ordinary function call.
    /// Certain method names corresponding to internal operations are synthetic.
    pub fn method(&self) -> Option<Cow<'_, str>> {
        self.0.method()
    }

    /// Module name, or `None` for the code of a script or REPL turn.  The
    /// name of a native module may be synthetic in some cases.
    pub fn module(&self) -> Option<Cow<'_, str>> {
        self.0.module()
    }
}

impl<'v, 'a> Frame for BacktraceEntry<'v, 'a> {
    fn source(&self) -> Option<(Cow<'_, str>, Span)> {
        BacktraceEntry::source(self)
    }

    fn receiver(&self) -> Cow<'_, str> {
        BacktraceEntry::receiver(self)
    }

    fn method(&self) -> Option<Cow<'_, str>> {
        BacktraceEntry::method(self)
    }

    fn module(&self) -> Option<Cow<'_, str>> {
        BacktraceEntry::module(self)
    }
}

/// Iterator over backtrace entries
pub struct BacktraceIter<'v, 'a>(slice::Iter<'a, UnwindEntry<'v>>);

impl<'v, 'a> BacktraceIter<'v, 'a> {
    pub(crate) fn new(iter: slice::Iter<'a, UnwindEntry<'v>>) -> Self {
        Self(iter)
    }

    pub(crate) fn empty() -> Self {
        Self([].iter())
    }
}

impl<'v, 'a> Iterator for BacktraceIter<'v, 'a> {
    type Item = BacktraceEntry<'v, 'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(BacktraceEntry)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<'v, 'a> ExactSizeIterator for BacktraceIter<'v, 'a> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

/// Do execution result
pub type Result<'v, 's, T> = result::Result<T, Error<'v, 's>>;

impl<'v, 's> Debug for Error<'v, 's> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Error").field(&self.kind()).finish()
    }
}

impl<'v, 's> fmt::Display for Error<'v, 's> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.inner {
            Variant::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
            Variant::Immutable => write!(f, "object is immutable"),
            Variant::Overflow => write!(f, "numeric overflow"),
            Variant::ZeroDiv => write!(f, "integer zero divisor"),
            Variant::SinkStop => write!(f, "sink stopped"),
            Variant::IterStop => write!(f, "iterator stopped"),
            Variant::Canceled => write!(f, "strand canceled"),
            Variant::TimedOut => write!(f, "strand timed out"),
            Variant::Aborted => write!(f, "strand aborted"),
            Variant::Conflict => write!(f, "conflicting operation"),
            Variant::Runtime(msg) => write!(f, "{msg}"),
            Variant::NonLocalJump(..) => write!(f, "non-local jump"),
            Variant::Boxed(root) => {
                let val: &Value<'v> = root;
                match val.downcast_ref(root.vm().builtin_types().error) {
                    Some(boxed) => write!(f, "{}", boxed.get()),
                    None => write!(f, "<value>"),
                }
            }
        }
    }
}

impl<'v, 's> error::Error for Error<'v, 's> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match &self.inner {
            Variant::Boxed(root) => {
                let val: &Value<'v> = root;
                match val.downcast_ref(root.vm().builtin_types().error) {
                    Some(boxed) => match boxed.get() {
                        Boxed::Compile(error) | Boxed::Runtime(error) => {
                            // Safety: the Box<dyn error::Error + 'static> is out of
                            // line and kept alive by ErrorRoot, which outlives &self.
                            Some(unsafe {
                                mem::transmute::<&dyn error::Error, &dyn error::Error>(&**error)
                            })
                        }
                        _ => None,
                    },
                    None => None,
                }
            }
            _ => None,
        }
    }
}

/// Format helper for `Error`
pub struct Display<'v, 's, 'a> {
    error: &'a Error<'v, 's>,
    strand: RefCell<&'a mut Strand<'v, 's>>,
}

impl<'v, 's, 'a> fmt::Display for Display<'v, 's, 'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Variant::Boxed(root) = &self.error.inner {
            let val: &Value<'v> = root;
            val.op_display(*self.strand.borrow_mut(), f)
                .map_err(|_| fmt::Error)
        } else {
            write!(f, "{}", self.error)
        }
    }
}

/// Describes a key for an error message.
fn key_text<'v>(strand: &mut Strand<'v, '_>, key: &mut dyn Input<'v>) -> String {
    with_slots!(strand, |mut value| {
        strand.store(Slot::reborrow(&mut value), key);
        match value.view(strand.vm()) {
            View::Sym(sym) => sym.as_str(strand).to_string(),
            View::Str(str) => strand.access(|access| format!("{:?}", str.as_str(access))),
            _ => {
                if let Case::Prim(prim) = value.case() {
                    format!("{prim}")
                } else {
                    "<unknown>".to_string()
                }
            }
        }
    })
}

impl<'v, 's> Error<'v, 's> {
    fn new_info(strand: &mut Strand<'v, 's>, kind: Boxed<'v>) -> Self {
        let mut root = ErrorRoot::new(strand.inner);
        let error = strand.builtin_types().error;
        error.create_imm(strand, alias::Box::new(kind), &mut root);
        Self {
            inner: Variant::Boxed(root),
            phantom: PhantomData,
        }
    }

    fn new_variant(variant: Variant<'v, 's>) -> Self {
        Self {
            inner: variant,
            phantom: PhantomData,
        }
    }

    fn expand(&mut self, strand: &mut Strand<'v, 's>) {
        self.inner = match mem::replace(&mut self.inner, Variant::Immutable) {
            Variant::Unsupported(msg) => {
                Self::new_info(strand, Boxed::Unsupported(Some(msg.into()))).inner
            }
            Variant::Immutable => Self::new_info(strand, Boxed::Immutable).inner,
            Variant::Overflow => Self::new_info(strand, Boxed::Overflow).inner,
            Variant::ZeroDiv => Self::new_info(strand, Boxed::ZeroDiv).inner,
            Variant::SinkStop => Self::new_info(strand, Boxed::SinkStop).inner,
            Variant::IterStop => Self::new_info(strand, Boxed::IterStop).inner,
            Variant::Canceled => Self::new_info(strand, Boxed::Canceled).inner,
            Variant::TimedOut => Self::new_info(strand, Boxed::TimedOut).inner,
            Variant::Aborted => Self::new_info(strand, Boxed::Abort).inner,
            Variant::Conflict => Self::new_info(strand, Boxed::Conflict(None)).inner,
            Variant::Runtime(msg) => Self::new_info(strand, Boxed::Runtime(msg.into())).inner,
            Variant::NonLocalJump(..) => unreachable!("non-local jump should never be boxed"),
            Variant::Boxed(..) => return,
        }
    }

    /// Get error as a Do `Value`, performing internal conversion if necessary
    #[inline]
    pub fn get_value<'a>(&'a mut self, strand: &mut Strand<'v, 's>, mut output: impl Output<'v>) {
        self.get_value_inner(strand, Slot::from_output(&mut output));
    }

    fn get_value_inner(&mut self, strand: &mut Strand<'v, 's>, output: Slot<'v, '_>) {
        loop {
            match self.inner {
                Variant::Boxed(ref root) => {
                    strand.store(output, root);
                    break;
                }
                _ => self.expand(strand),
            }
        }
    }

    /// Create error: operation not supported.
    ///
    /// `msg` names what is unsupported; it is appended to the generic message.
    /// A static message does not allocate, so this is cheap enough to signal a
    /// declined operator before falling back to the reflected method.
    pub fn unsupported(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'static, str>>) -> Self {
        match msg.into() {
            Cow::Borrowed(msg) => Self::new_variant(Variant::Unsupported(msg)),
            Cow::Owned(msg) => Self::new_info(strand, Boxed::Unsupported(Some(msg.into()))),
        }
    }

    pub(crate) fn unsupported_boxed(
        strand: &mut Strand<'v, 's>,
        msg: Option<Cow<'v, str>>,
    ) -> Self {
        Self::new_info(strand, Boxed::Unsupported(msg))
    }

    /// Create error: immutable structure
    pub fn immutable(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::Immutable)
    }

    /// Create error: operation refused because an existing use holds the
    /// resource
    pub fn conflict(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::Conflict)
    }

    /// Create error: operation refused because an existing use holds the
    /// resource (with message)
    pub fn conflict_msg(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::Conflict(Some(msg.into())))
    }

    pub(crate) fn conflict_raw(#[allow(unused_variables)] strand: &'s StrandInner<'v>) -> Self {
        Self::new_variant(Variant::Conflict)
    }

    /// Create error: a wait that could never finish
    pub fn deadlock(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::Deadlock(Some(msg.into())))
    }

    /// Create error from boxed contents, for a constructor whose message is
    /// optional
    pub(crate) fn from_boxed(strand: &mut Strand<'v, 's>, boxed: Boxed<'v>) -> Self {
        Self::new_info(strand, boxed)
    }

    /// Create error: field does not exist
    pub fn field(strand: &mut Strand<'v, 's>, key: Sym<'v, '_>) -> Self {
        Self::new_info(strand, Boxed::Field(key.as_str(strand).into()))
    }

    /// Create error: absent or invalid index
    pub fn index(strand: &mut Strand<'v, 's>) -> Self {
        Self::new_info(strand, Boxed::Index)
    }

    /// Create error: unexpected positional item.
    pub fn unexpected_positional(strand: &mut Strand<'v, 's>, index: usize) -> Self {
        Self::new_info(strand, Boxed::UnexpectedPos(index))
    }

    /// Create error: unexpected key item.
    #[inline]
    pub fn unexpected_key(strand: &mut Strand<'v, 's>, mut key: impl Input<'v>) -> Self {
        Self::unexpected_key_inner(strand, &mut key)
    }

    fn unexpected_key_inner(strand: &mut Strand<'v, 's>, key: &mut dyn Input<'v>) -> Self {
        let str = key_text(strand, key);
        Self::new_info(strand, Boxed::UnexpectedKey(str.into()))
    }

    /// Create error: a named keyword parameter was supplied more than once.
    pub fn duplicate_key(strand: &mut Strand<'v, 's>, key: Sym<'v, '_>) -> Self {
        let name = key.as_str(strand.vm()).into();
        Self::new_info(strand, Boxed::DuplicateKey(name))
    }

    /// Create error: missing positional item.
    pub fn missing_positional(strand: &mut Strand<'v, 's>, index: usize) -> Self {
        Self::new_info(strand, Boxed::MissingPos(index))
    }

    /// Create error: missing key argument.
    #[inline]
    pub fn missing_key(strand: &mut Strand<'v, 's>, mut key: impl Input<'v>) -> Self {
        Self::missing_key_inner(strand, &mut key)
    }

    fn missing_key_inner(strand: &mut Strand<'v, 's>, key: &mut dyn Input<'v>) -> Self {
        let str = key_text(strand, key);
        Self::new_info(strand, Boxed::MissingKey(str.into()))
    }

    /// Create error: numeric overflow
    pub fn overflow(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::Overflow)
    }

    /// Create error: zero divisor
    pub fn zero_div(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::ZeroDiv)
    }

    /// Create error: output stopped
    pub fn sink_stop(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::SinkStop)
    }

    pub(crate) fn output_stop_raw(#[allow(unused_variables)] strand: &'s StrandInner<'v>) -> Self {
        Self::new_variant(Variant::SinkStop)
    }

    /// Create error: input stopped
    pub fn iter_stop(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::IterStop)
    }

    /// Create error: misuse of value according to type
    pub fn type_error(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::Type(msg.into()))
    }

    /// Create error: value has no items to destructure
    pub fn shapeless(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::Shapeless(msg.into()))
    }

    /// Create error: `value` cannot be unpacked, naming its type
    ///
    /// The default for a value without an `(unpack)` implementation.
    #[inline]
    pub fn cannot_unpack(strand: &mut Strand<'v, 's>, mut input: impl Input<'v>) -> Self {
        Self::cannot_unpack_inner(strand, &mut input)
    }

    fn cannot_unpack_inner(strand: &mut Strand<'v, 's>, input: &mut dyn Input<'v>) -> Self {
        with_slots!(strand, |mut value, mut ty| {
            strand.store(Slot::reborrow(&mut value), input);
            value.op_type(strand, Slot::reborrow(&mut ty));
            match ty.to_string(strand) {
                Ok(name) => {
                    let msg = format!("cannot unpack {name}");
                    Self::shapeless(strand, msg)
                }
                Err(e) => e,
            }
        })
    }

    /// Create error: invalid value with otherwise acceptable type
    pub fn value(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::Value(msg.into()))
    }

    /// Create error: invalid external document or stream contents
    pub fn data(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::Data(msg.into()))
    }

    /// Create error: invalid operation for the current state
    pub fn state_error(strand: &mut Strand<'v, 's>, msg: impl Into<Cow<'v, str>>) -> Self {
        Self::new_info(strand, Boxed::State(msg.into()))
    }

    /// Create error: compilation failed
    pub fn compile(strand: &mut Strand<'v, 's>, err: impl Into<Box<dyn error::Error>>) -> Self {
        Self::new_info(strand, Boxed::Compile(err.into()))
    }

    /// Create error: module could not be imported
    pub fn import(strand: &mut Strand<'v, 's>, name: &str) -> Self {
        Self::new_info(strand, Boxed::Import(name.into()))
    }

    /// Create error: cyclic module import detected
    pub fn cyclic_import(strand: &mut Strand<'v, 's>, name: &str) -> Self {
        Self::new_info(strand, Boxed::CyclicImport(name.into()))
    }

    /// Create error: generic runtime error
    pub fn runtime(strand: &mut Strand<'v, 's>, err: impl Into<Box<dyn error::Error>>) -> Self {
        Self::new_info(strand, Boxed::Runtime(err.into()))
    }

    /// Create error: generic value
    #[inline]
    pub fn from_value(strand: &mut Strand<'v, 's>, mut err: impl Input<'v>) -> Self {
        Self::from_value_inner(strand, &mut err)
    }

    fn from_value_inner(strand: &mut Strand<'v, 's>, err: &mut dyn Input<'v>) -> Self {
        let mut root = ErrorRoot::new(strand.inner);
        strand.store(&mut root, err);
        Self {
            inner: Variant::Boxed(root),
            phantom: PhantomData,
        }
    }

    /// Constuct error from `self` which indicates it was caused by `cause`.
    pub fn caused_by(self, _strand: &mut Strand<'v, 's>, cause: Error<'v, 's>) -> Self {
        match (self.inner, cause.inner) {
            (Variant::Boxed(mut left), Variant::Boxed(mut right)) if left.repr_eq(&right) => {
                // Rethrow of the same error value: the original trace comes
                // first, with the frames unwound from the rethrow site spliced
                // in after it.
                left.backtrace_mut()
                    .splice(0..0, right.backtrace_mut().drain(..));
                Self {
                    inner: Variant::Boxed(left),
                    phantom: PhantomData,
                }
            }
            (left, _) => Self {
                inner: left,
                phantom: PhantomData,
            },
        }
    }

    /// Create error: object
    pub fn object<T: Object<'v>>(strand: &mut Strand<'v, 's>, ty: Type<'v, T>, value: T) -> Self
    where
        T::Annex: Default,
    {
        let mut root = ErrorRoot::new(strand.inner);
        ty.create(strand, value, &mut root);
        Self {
            inner: Variant::Boxed(root),
            phantom: PhantomData,
        }
    }

    /// Create error: object with annex
    pub fn object_with_annex<T: Object<'v>>(
        strand: &mut Strand<'v, 's>,
        ty: Type<'v, T>,
        value: T,
        annex: T::Annex,
    ) -> Self {
        let mut root = ErrorRoot::new(strand.inner);
        ty.create_with_annex(strand, value, annex, &mut root);
        Self {
            inner: Variant::Boxed(root),
            phantom: PhantomData,
        }
    }

    pub(crate) fn runtime_raw(
        #[allow(unused_variables)] strand: &'s StrandInner<'v>,
        msg: &'static str,
    ) -> Self {
        Self::new_variant(Variant::Runtime(msg))
    }

    pub(crate) fn call_depth_raw(strand: &'s StrandInner<'v>) -> Self {
        Self::runtime_raw(strand, "maximum call depth exceeded")
    }

    /// Create error: abort. Do programs can't catch abort errors.
    ///
    /// An abort carries no payload: a host that needs to know why the VM was
    /// aborted, such as for an exit status, records that elsewhere before
    /// raising it.
    pub fn abort(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::Aborted)
    }

    pub(crate) fn aborted_raw(#[allow(unused_variables)] strand: &'s StrandInner<'v>) -> Self {
        Self::new_variant(Variant::Aborted)
    }

    /// Create error: canceled.
    pub fn canceled(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::Canceled)
    }

    pub(crate) fn canceled_raw(#[allow(unused_variables)] strand: &'s StrandInner<'v>) -> Self {
        Self::new_variant(Variant::Canceled)
    }

    /// Create error: timed out.
    pub fn timed_out(#[allow(unused_variables)] strand: &mut Strand<'v, 's>) -> Self {
        Self::new_variant(Variant::TimedOut)
    }

    pub(crate) fn timed_out_raw(#[allow(unused_variables)] strand: &'s StrandInner<'v>) -> Self {
        Self::new_variant(Variant::TimedOut)
    }

    pub(crate) fn non_local_jump(indicator: u8, weak: gc::Weak<'v, frame::Upvars<'v>>) -> Self {
        Self::new_variant(Variant::NonLocalJump(indicator, weak))
    }

    pub(crate) fn as_nl_branch(&self) -> Option<(u8, &gc::Weak<'v, frame::Upvars<'v>>)> {
        match &self.inner {
            Variant::NonLocalJump(indicator, weak) => Some((*indicator, weak)),
            _ => None,
        }
    }

    /// Whether this is a `FieldError` for the field `name`.
    pub(crate) fn is_missing_field(&self, name: &str) -> bool {
        let Variant::Boxed(root) = &self.inner else {
            return false;
        };
        let val: &Value<'v> = root;
        let vm = root.vm();
        val.downcast_native(vm, vm.builtin_types().error)
            .is_some_and(|boxed| matches!(boxed.get(), Boxed::Field(field) if **field == *name))
    }

    /// Get category of error
    pub fn kind(&self) -> ErrorKind {
        match &self.inner {
            Variant::Unsupported(_) => ErrorKind::Unsupported,
            Variant::Immutable => ErrorKind::Immutable,
            Variant::Overflow => ErrorKind::Overflow,
            Variant::ZeroDiv => ErrorKind::ZeroDiv,
            Variant::SinkStop => ErrorKind::SinkStop,
            Variant::IterStop => ErrorKind::IterStop,
            Variant::Canceled => ErrorKind::Canceled,
            Variant::TimedOut => ErrorKind::TimedOut,
            Variant::Aborted => ErrorKind::Abort,
            Variant::Conflict => ErrorKind::Conflict,
            Variant::Runtime(_) => ErrorKind::Runtime,
            Variant::NonLocalJump(..) => ErrorKind::Runtime,
            Variant::Boxed(root) => {
                let val: &Value<'v> = root;
                let vm = root.vm();
                // `downcast_native` walks class-instance native slots, so this
                // covers a Do subclass of an error variant as well as a plain
                // boxed error. A native type declares its kind instead.
                match val.downcast_native(vm, vm.builtin_types().error) {
                    Some(boxed) => boxed.get().kind(),
                    None => val.declared_error_kind(vm).unwrap_or(ErrorKind::Runtime),
                }
            }
        }
    }

    /// The exception value, or `None` for a non-local jump.
    pub(crate) fn exception<'a>(
        &'a mut self,
        strand: &mut Strand<'v, 's>,
    ) -> Option<&'a Value<'v>> {
        if self.as_nl_branch().is_some() {
            return None;
        }
        while !matches!(self.inner, Variant::Boxed(..)) {
            self.expand(strand);
        }
        match &self.inner {
            Variant::Boxed(root) => Some(root),
            _ => unreachable!(),
        }
    }

    /// The message of a core value or data error, without its kind prefix.
    pub(crate) fn value_message(&self) -> Option<String> {
        let Variant::Boxed(root) = &self.inner else {
            return None;
        };
        let vm = root.vm();
        let boxed = root.downcast_native(vm, vm.builtin_types().error)?;
        match boxed.get() {
            Boxed::Value(msg) | Boxed::Data(msg) => Some(msg.to_string()),
            _ => None,
        }
    }

    /// Reclassify a core `ValueError` as a `DataError` with the same message.
    ///
    /// For decoders that share validators with constructors: the validators
    /// raise `ValueError`, which is right for a constructor argument, but the
    /// same failure while decoding means the document is bad. Any other error
    /// is returned unchanged.
    pub fn value_into_data(self, strand: &mut Strand<'v, 's>) -> Self {
        if self.kind() != ErrorKind::Value {
            return self;
        }
        match self.value_message() {
            Some(msg) => Self::data(strand, msg),
            None => self,
        }
    }

    /// Is error ordinarily catchable by Do programs?
    pub fn catchable(&self) -> bool {
        !matches!(self.inner, Variant::NonLocalJump(..)) && !matches!(self.kind(), ErrorKind::Abort)
    }

    /// Is error a [`ErrorKind::Shape`] error: a value did not have the shape a
    /// destructuring pattern or call called for?
    ///
    /// This is the set of failures that a conditional unpack treats as "no match" and
    /// turns into a branch rather than propagating: a value with no items to
    /// destructure, and arity and key mismatches.
    ///
    /// Note that this classifies by kind alone.  An error of one of these kinds raised
    /// from inside a user-defined `(unpack)` method -- including one from a destructuring
    /// it performs itself -- is indistinguishable from one raised by the unpack of the
    /// receiver, and is likewise treated as a failed match.
    pub fn is_shape_error(&self) -> bool {
        !matches!(self.inner, Variant::NonLocalJump(..))
            && self.kind().is_subkind_of(ErrorKind::Shape)
    }

    /// Iterate over backtrace associated with error, deepest entries first.
    ///
    /// Note that the backtrace for a propagating error will cease at the deepest live frame.
    /// Use [`Strand::backtrace`](crate::strand::Strand::backtrace) to continue the trace in that case.
    ///
    /// `strand` must be the strand the error belongs to; an error from a joined
    /// strand must be re-homed first.
    pub fn backtrace<'a>(
        &'a self,
        #[allow(unused_variables)] strand: &mut Strand<'v, 's>,
    ) -> impl ExactSizeIterator<Item = impl Frame + use<'v, 'a>> + use<'v, 's, 'a> {
        match &self.inner {
            Variant::Boxed(root) => BacktraceIter::new(root.backtrace().iter()),
            _ => BacktraceIter::empty(),
        }
    }

    pub fn display<'a>(&'a self, strand: &'a mut Strand<'v, 's>) -> Display<'v, 's, 'a> {
        Display {
            error: self,
            strand: RefCell::new(strand),
        }
    }

    /// The slot holding this error, boxing it if necessary, or `None` for a
    /// non-local jump.
    pub(crate) fn slot(&mut self, strand: &mut Strand<'v, 's>) -> Option<NonNull<ErrorSlot<'v>>> {
        if self.as_nl_branch().is_some() {
            return None;
        }
        loop {
            match &self.inner {
                Variant::Boxed(root) => return Some(root.slot),
                _ => self.expand(strand),
            }
        }
    }

    /// Write this error's backtrace to `out` as a backtrace object.
    pub(crate) fn backtrace_object(&self, strand: &mut Strand<'v, 's>, out: Slot<'v, '_>) {
        let entries = match &self.inner {
            Variant::Boxed(root) => root.backtrace(),
            _ => &[],
        };
        // SAFETY: the entries move straight into the allocated object
        backtrace::create(
            strand,
            |_| entries.iter().map(|e| unsafe { e.dup() }).collect(),
            out,
        );
    }

    #[inline]
    pub fn from_value_backtrace(
        strand: &mut Strand<'v, 's>,
        mut err: impl Input<'v>,
        mut backtrace: impl Input<'v>,
    ) -> Result<'v, 's, Self> {
        Self::from_value_backtrace_inner(strand, &mut err, &mut backtrace)
    }

    fn from_value_backtrace_inner(
        strand: &mut Strand<'v, 's>,
        err: &mut dyn Input<'v>,
        backtrace: &mut dyn Input<'v>,
    ) -> Result<'v, 's, Self> {
        let mut root = ErrorRoot::new(strand.inner);
        strand.store(&mut root, err);
        with_slots!(strand, |mut backtrace_slot| {
            strand.store(Slot::reborrow(&mut backtrace_slot), backtrace);
            if !root.fill_backtrace(strand.vm(), &backtrace_slot) {
                return Err(Error::type_error(strand, "expected inspect.Backtrace"));
            }
            Ok(Self {
                inner: Variant::Boxed(root),
                phantom: PhantomData,
            })
        })
    }

    pub(crate) fn push_backtrace(&mut self, strand: &mut Strand<'v, 's>, entry: UnwindEntry<'v>) {
        if self.as_nl_branch().is_some() {
            return;
        }
        loop {
            match &mut self.inner {
                Variant::Boxed(root) => {
                    root.backtrace_mut().push(entry);
                    break;
                }
                _ => self.expand(strand),
            }
        }
    }

    /// Move the error to the strand whose state is `inner`; `alloc` may belong to
    /// any strand of the VM.
    pub(crate) fn migrate<'ps>(
        self,
        alloc: &mut dyn Alloc<'v>,
        inner: &'ps StrandInner<'v>,
    ) -> Error<'v, 'ps> {
        Error {
            inner: match self.inner {
                Variant::Boxed(root) => Variant::Boxed(root.rehome(alloc, inner)),
                Variant::Unsupported(msg) => Variant::Unsupported(msg),
                Variant::Immutable => Variant::Immutable,
                Variant::Overflow => Variant::Overflow,
                Variant::ZeroDiv => Variant::ZeroDiv,
                Variant::SinkStop => Variant::SinkStop,
                Variant::IterStop => Variant::IterStop,
                Variant::Canceled => Variant::Canceled,
                Variant::TimedOut => Variant::TimedOut,
                Variant::Aborted => Variant::Aborted,
                Variant::Conflict => Variant::Conflict,
                Variant::Runtime(msg) => Variant::Runtime(msg),
                Variant::NonLocalJump(i, w) => Variant::NonLocalJump(i, w),
            },
            phantom: PhantomData,
        }
    }
}

/// [`std::error::Error`] extension trait.
///
/// Each conversion names the Do class at the call site. For an
/// [`io::Error`](std::io::Error), use
/// [`IoErrorExt::into_do_io`](crate::io::IoErrorExt::into_do_io), which keeps its
/// class. When an untyped error is really intended, use [`Error::runtime`].
pub trait ErrorExt {
    /// Convert into a Do value error ([`Error::value`]) carrying the error's message.
    fn into_do_value<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's>;

    /// Convert into a Do data error ([`Error::data`]) carrying the error's message.
    fn into_do_data<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's>;
}

impl<T: Into<Box<dyn error::Error + 'static>>> ErrorExt for T {
    fn into_do_value<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        let err: Box<dyn error::Error> = self.into();
        Error::value(strand, err.to_string())
    }

    fn into_do_data<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        let err: Box<dyn error::Error> = self.into();
        Error::data(strand, err.to_string())
    }
}

/// [`std::result::Result`] extension trait.
///
/// See [`ErrorExt`] for which conversion to prefer.
pub trait ResultExt<T> {
    /// Convert error into a Do value error ([`Error::value`]).
    fn into_do_value<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T>;

    /// Convert error into a Do data error ([`Error::data`]).
    fn into_do_data<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T>;
}

impl<T, E: ErrorExt> ResultExt<T> for result::Result<T, E> {
    fn into_do_value<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T> {
        self.map_err(|e| e.into_do_value(strand))
    }

    fn into_do_data<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, T> {
        self.map_err(|e| e.into_do_data(strand))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_vm;

    #[test]
    fn unsupported_message_survives_boxing() {
        with_vm(async |strand, [mut out]| {
            let mut static_err = Error::unsupported(strand, "`+`");
            let mut owned_err = Error::unsupported(strand, format!("{} feature", "dynamic"));
            for (err, expected) in [
                (&mut static_err, "unsupported operation: `+`"),
                (&mut owned_err, "unsupported operation: dynamic feature"),
            ] {
                assert_eq!(err.kind(), ErrorKind::Unsupported);
                assert_eq!(err.to_string(), expected);
                err.get_value(strand, Slot::reborrow(&mut out));
                assert_eq!(err.kind(), ErrorKind::Unsupported);
                assert_eq!(err.to_string(), expected);
            }
        });
    }

    #[test]
    fn error_slots_are_stable_and_reused() {
        with_vm(async |strand, []| {
            let mut errors: Vec<_> = (0..40)
                .map(|i| Error::type_error(strand, format!("e{i}")))
                .collect();
            let slots: Vec<_> = errors
                .iter_mut()
                .map(|err| err.slot(strand).unwrap())
                .collect();
            // Growing the table moved no earlier slot
            for (err, slot) in errors.iter_mut().zip(&slots) {
                assert_eq!(err.slot(strand), Some(*slot));
            }
            let entry = UnwindEntry::Native {
                module: "m".into(),
                receiver: "r".into(),
                method: None,
            };
            errors[3].push_backtrace(strand, entry);
            assert_eq!(errors[3].backtrace(strand).len(), 1);
            assert_eq!(unsafe { ErrorSlot::backtrace(slots[3]) }.len(), 1);

            // A dropped error's slot is reused, and empty again
            errors.remove(3);
            let mut fresh = Error::type_error(strand, "fresh");
            assert_eq!(fresh.slot(strand), Some(slots[3]));
            assert_eq!(fresh.backtrace(strand).len(), 0);
            assert_eq!(fresh.to_string(), "type error: fresh");
        });
    }
}
