//! Strands: cooperative tasks over plain futures, with hierarchical
//! cancellation and rooting frames for native code.
//!
//! # The strand tree
//!
//! Every scoped strand belongs to the group of its nearest top-level strand
//! (the main strand or a background strand) and is linked into the leader's
//! flat `descendants` ring, which the GC walks without recursion. Leaders link
//! their otherwise unused `group_link` into the VM's `strands` ring when they
//! first run, and unlink when their [`StrandInner`] drops. A scoped strand
//! also points to its scoped parent, which always outlives it; immediate
//! children are found by filtering the group ring on that pointer.
//!
//! Handles reach strands through a shared [`StrandCell`]. A background
//! strand's [`StrandInner`] lives by value in its future, so it drops when the
//! strand exits rather than when its last `Task` handle goes away. The cell
//! is attached on first poll, once the inner has a stable address; until then
//! the `Task` handle can't trace the queued `start` value, which is
//! conservative under reference counting.
//!
//! Introspection walks these rings and frame chains synchronously and builds
//! Do values only afterwards, since any suspension could let a strand exit. A
//! suspended strand's `sp` points at its innermost frame: Do and slot frames
//! push it for the GC, and async native frames push it so backtraces include
//! the call a strand is blocked in. The running strand walks from its live
//! `fp` instead. [`Vm::snapshot`] does the walk in a task on the VM's event
//! loop, where no strand is running, and returns owned data.
//!
//! # Rooting
//!
//! A [`ScanScope`] owns a [`frame::Scan`]: borrowed data and a function that
//! visits it, headed by a type-erased [`frame::ScanFrame`] that its unsafe
//! `enter` links onto the frame chain and that drop unlinks. `enter` hands
//! back a [`Strand`] whose frame pointer is the linked frame. `with_slots!`
//! declares [`SlotCells`] in the enclosing future, outside the scope that
//! roots them, and runs the body inline with `strand` rebound to that handle;
//! `with_slots_dynamic!` does the same with [`DynSlotCells`], whose cells
//! never move as it grows. A scan frame holds a shared borrow of what it
//! roots, so rooted data that changes needs interior mutability.

use std::{
    borrow::Cow,
    cell::{Cell, OnceCell, RefCell},
    future::Future,
    marker::PhantomData,
    ops::{ControlFlow, Deref, DerefMut},
    pin::Pin,
    ptr::{self, NonNull, null},
    rc::{Rc, Weak},
    task::{self, Poll, Waker},
};

use dolang_util::{alias, mono::MonoVec, pin::Arena, ring, ring::Link};

bitflags::bitflags! {
    /// Interrupt causes blocked by a strand scope or token boundary.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct InterruptMask: u8 {
        /// Block cancellation.
        const CANCELED = 1 << 0;
        /// Block timeout.
        const TIMED_OUT = 1 << 1;
        /// Block abort. Only native code may mask it.
        const ABORTED = 1 << 2;
    }
}

impl InterruptMask {
    /// The causes Do code may mask, as `finally` blocks do: all but abort.
    pub const DO: Self = Self::CANCELED.union(Self::TIMED_OUT);
}

use crate::{
    error::{BacktraceIter, Error, ErrorSlot, ErrorTable, Result, UnwindEntry},
    frame::{self, Frame, FrameIter, Native, Span},
    gc::arena::Visit,
    method,
    object::{BuiltinTypes, Singletons, protocol::GcObj, range, strand::Handle, tuple},
    sym::{self, Sym},
    value::{Input, Output, Singleton, Slot, Slots, Value, ValueCell},
    vm::{Alloc, AllocExt, Vm},
};

/// Run a block with scratch [`Slot`]s rooted for its duration.
///
/// Invoke as:
///
/// ```rust,no_run
/// # use dolang_runtime::{with_slots, strand::Strand, value::Slot, vm::AllocExt};
/// # async fn example<'v, 's>(strand: &mut Strand<'v, 's>) -> dolang_runtime::error::Result<'v, 's, ()> {
/// with_slots!(strand, |mut a, mut b| {
///     strand.store(Slot::reborrow(&mut a), 1i64);
///     strand.store(Slot::reborrow(&mut b), 2i64);
///     Ok(())
/// })
/// # }
/// ```
///
/// The closure-like parameters bind the slots, and their count gives the number of
/// slots. `strand` must be the name of the current [`Strand`]; the body sees the same name
/// rebound to a handle on the same strand whose frame pointer is the slots' frame. The
/// macro evaluates to the body's value.
///
/// The body runs inline in the enclosing function, so `.await` works in it, and `?` and
/// `return` leave the enclosing function, not just the body. The slots stay rooted
/// until the body finishes or the enclosing future is dropped. To inspect the body's
/// result instead of propagating it, wrap the body in `async { … }.await`.
#[macro_export]
macro_rules! with_slots {
    ($strand:ident, |$($slot:pat_param),+ $(,)?| $body:expr) => {{
        let cells = $crate::strand::SlotCells::new();
        let mut scope = $strand.slot_scope(&cells);
        // Safety: the scope is a local of this block that nothing can move or forget
        #[allow(unused_unsafe)]
        let ($strand, [$($slot),+]) = unsafe { scope.enter_slots() };
        $body
    }};
}

/// Run a block with the strand's interrupt mask replaced.
///
/// Invoke as:
///
/// ```rust,no_run
/// # use dolang_runtime::{with_interrupt_mask, strand::{InterruptMask, Strand}};
/// # async fn example<'v, 's>(strand: &mut Strand<'v, 's>) {
/// with_interrupt_mask!(strand, InterruptMask::all(), {
///     // Cleanup that must finish even if the strand is interrupted
/// })
/// # }
/// ```
///
/// The body runs inline, as for [`with_slots!`](crate::with_slots). The mask is restored
/// when the body finishes, including when it leaves by `?` or `return`, or the enclosing
/// future is dropped.
///
/// # Interrupt Semantics
///
/// By default, when a strand is interrupted, all Do-related futures will return
/// a `Canceled` or `TimedOut` error on the next poll, and the deepest future
/// in the stack may be dropped entirely. This is the normal interruption behavior.
///
/// Causes present in `mask` are temporarily suppressed:
/// - Do-related futures will continue to work normally
/// - Futures won't be dropped on the floor
/// - The strand won't see interrupt errors
///
/// # Use Cases
///
/// Interrupt masking is intended for cleanup paths where you must perform
/// certain operations even when the strand is being interrupted:
/// - Deleting temporary files
/// - Closing file handles
/// - Rolling back database transactions
/// - Releasing locks
///
/// # Important Warning
///
/// Interrupted strands are expected to unwind in a timely manner. Do NOT use
/// interrupt masking to perform arbitrary long-running operations.
/// Keep masked operations short and focused on cleanup.
#[macro_export]
macro_rules! with_interrupt_mask {
    ($strand:ident, $mask:expr, $body:expr) => {{
        let _guard = $strand.interrupt_mask_guard($mask);
        $body
    }};
}

/// Run a block with `interrupt` as the strand's selected interrupt token.
///
/// Invoke as:
///
/// ```rust,no_run
/// # use dolang_runtime::{with_interrupt_token, strand::{InterruptMask, Strand}};
/// # async fn example<'v, 's>(strand: &mut Strand<'v, 's>) {
/// let interrupt = strand.interrupt_token().nested(InterruptMask::empty());
/// with_interrupt_token!(strand, interrupt, {
///     // Suspensions here are interrupted through `interrupt`
/// })
/// # }
/// ```
///
/// The body runs inline, as for [`with_slots!`](crate::with_slots). While it runs, interrupt
/// checks and the futures it suspends on use `interrupt`. The prior token is restored when
/// the body finishes, including when it leaves by `?` or `return`, or the enclosing future
/// is dropped.
#[macro_export]
macro_rules! with_interrupt_token {
    ($strand:ident, $interrupt:expr, $body:expr) => {{
        let _guard = $strand.interrupt_token_guard($interrupt);
        $body
    }};
}

/// Anchor bounding a pin minted by [`with_instance!`](crate::with_instance),
/// [`with_str!`](crate::with_str), [`with_slice!`](crate::with_slice), or the crate's
/// internal pinning macros to a block.
#[doc(hidden)]
pub struct PinScope;

/// Scratch cells for [`with_slots!`](crate::with_slots), declared outside the
/// [`ScanScope`] that roots them.
#[doc(hidden)]
pub struct SlotCells<'v, const N: usize>([ValueCell<'v>; N]);

impl<'v, const N: usize> SlotCells<'v, N> {
    #[inline]
    pub fn new() -> Self {
        Self(std::array::from_fn(|_| ValueCell::default()))
    }
}

impl<'v, const N: usize> Default for SlotCells<'v, N> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// A rooting frame over borrowed data, linked onto a strand by [`Self::enter`] and
/// unlinked when dropped.
///
/// It holds a [`Strand`] handle whose frame pointer becomes the frame once entered.
#[doc(hidden)]
pub struct ScanScope<'v, 's, 'f, T> {
    scan: frame::Scan<'v, T>,
    strand: Strand<'v, 's>,
    // The strand's prior stack top, once entered
    prior: Option<Option<frame::Ptr<'v>>>,
    _borrow: PhantomData<&'f mut Strand<'v, 's>>,
}

impl<'v, 's, 'f, T> ScanScope<'v, 's, 'f, T> {
    /// A scope on `strand` whose frame visits `data` through `visit`.
    #[inline]
    pub(crate) fn new(
        strand: &'f mut Strand<'v, 's>,
        data: T,
        visit: fn(&T, &mut dyn Visit) -> ControlFlow<()>,
    ) -> Self {
        Self {
            scan: frame::Scan::new(Some(strand.fp), data, visit),
            strand: Strand {
                inner: strand.inner,
                fp: strand.fp,
                phantom: PhantomData,
            },
            prior: None,
            _borrow: PhantomData,
        }
    }

    /// Link the frame, returning a handle on the strand with the frame as its frame
    /// pointer, and the rooted data.
    ///
    /// # Safety
    ///
    /// Once entered, the scope must be dropped, not moved or forgotten.  Until then, each
    /// visit must visit every GC reference the rooted data owns, exactly once, and nothing
    /// else: the collector counts visits against reference counts, so a missed, repeated,
    /// or foreign visit can free a live object.  The rooted data must not change while a
    /// collection runs, so every visit within one collection sees the same references.
    /// Data that changes between collections needs interior mutability, such as a
    /// [`Cell`] or [`RefCell`], since the frame holds it by shared reference.
    ///
    /// # Panics
    ///
    /// Panics if the scope was entered before.
    #[inline]
    pub unsafe fn enter(&mut self) -> (&mut Strand<'v, 's>, &T) {
        assert!(self.prior.is_none(), "scan scope entered twice");
        let fp = self.scan.link();
        self.prior = Some(self.strand.inner.sp.replace(Some(fp)));
        self.strand.fp = fp;
        (&mut self.strand, self.scan.data())
    }

    /// The handle and rooted data, if entered.
    #[inline]
    pub(crate) fn entered(&mut self) -> Option<(&mut Strand<'v, 's>, &T)> {
        self.prior?;
        Some((&mut self.strand, self.scan.data()))
    }
}

impl<T> Drop for ScanScope<'_, '_, '_, T> {
    #[inline]
    fn drop(&mut self) {
        if let Some(prior) = self.prior {
            self.strand.inner.sp.set(prior);
        }
    }
}

impl<'v, 's, 'f, 'a, const N: usize> ScanScope<'v, 's, 'f, &'a SlotCells<'v, N>> {
    /// [`Self::enter`], returning slots over the cells.
    ///
    /// This backs [`with_slots!`](crate::with_slots).
    ///
    /// # Safety
    ///
    /// Once entered, the scope must be dropped, not moved or forgotten.
    ///
    /// # Panics
    ///
    /// Panics if the scope was entered before.
    #[inline]
    pub unsafe fn enter_slots(&mut self) -> (&mut Strand<'v, 's>, [Slot<'v, '_>; N]) {
        // Safety: the caller's contract; the frame visits each cell once
        let (strand, cells) = unsafe { self.enter() };
        let cells: &'a SlotCells<'v, N> = cells;
        // Safety: the slots are the cells' only writers; the frame only reads
        let slots = cells.0.each_ref().map(|cell| unsafe { cell.slot() });
        (strand, slots)
    }
}

/// Scratch cells for [`with_slots_dynamic!`], sized at run time.
pub(crate) struct DynSlotCells<'v>(pub(crate) MonoVec<ValueCell<'v>>);

impl<'v> DynSlotCells<'v> {
    #[inline]
    pub(crate) fn new(len: usize) -> Self {
        let cells = MonoVec::with_capacity(len);
        for _ in 0..len {
            cells.push(ValueCell::default());
        }
        Self(cells)
    }
}

impl<'v, 's, 'f, 'a> ScanScope<'v, 's, 'f, &'a DynSlotCells<'v>> {
    /// [`Self::enter`], returning slots over the cells.
    ///
    /// This backs [`with_slots_dynamic!`].
    ///
    /// # Safety
    ///
    /// Once entered, the scope must be dropped, not moved or forgotten.
    ///
    /// # Panics
    ///
    /// Panics if the scope was entered before.
    #[inline]
    pub(crate) unsafe fn enter_slots(&mut self) -> (&mut Strand<'v, 's>, Slots<'v, '_>) {
        // Safety: the caller's contract; the frame visits each cell once
        let (strand, cells) = unsafe { self.enter() };
        let cells: &'a DynSlotCells<'v> = cells;
        // Safety: the slots are the cells' only writers; the frame only reads
        let slots = unsafe { Slots::new(&cells.0) };
        (strand, slots)
    }
}

/// Restores a strand's interrupt mask when dropped; see
/// [`with_interrupt_mask!`](crate::with_interrupt_mask).
#[doc(hidden)]
#[must_use]
pub struct InterruptMaskGuard<'v, 's> {
    inner: &'s StrandInner<'v>,
    orig: InterruptMask,
}

impl Drop for InterruptMaskGuard<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        self.inner.interrupt_mask.set(self.orig);
    }
}

/// Restores a strand's interrupt token when dropped; see
/// [`with_interrupt_token!`](crate::with_interrupt_token).
#[doc(hidden)]
#[must_use]
pub struct InterruptTokenGuard<'v, 's> {
    inner: &'s StrandInner<'v>,
    orig: InterruptToken<'v>,
}

impl Drop for InterruptTokenGuard<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        std::mem::swap(&mut *self.inner.interrupt.borrow_mut(), &mut self.orig);
        self.inner.interrupt_registered.set(false);
    }
}

/// Run a block with a runtime-sized scratch [`Slots`] allocation.
///
/// The frame starts with `len` nil cells and grows by
/// [`Slots::push`](crate::value::Slots::push). Like [`with_slots!`](crate::with_slots), the body runs inline with `strand` rebound to a
/// handle whose frame roots the slots: `?` and `return` leave the enclosing function.
macro_rules! with_slots_dynamic {
    ($strand:ident, $len:expr, |$slots:pat_param| $body:expr) => {{
        let cells = $crate::strand::DynSlotCells::new($len);
        let mut scope = $crate::strand::ScanScope::new($strand, &cells, |cells, visitor| {
            cells.0.iter().try_for_each(|cell| cell.accept(visitor))
        });
        // Safety: the scope is a local of this block that nothing can move or forget; the
        // frame visits each cell once
        #[allow(unused_unsafe, unused_variables)]
        let ($strand, $slots) = unsafe { scope.enter_slots() };
        $body
    }};
}
pub(crate) use with_slots_dynamic;

/// Run a block with an ad-hoc rooting frame that visits through `visit`.
///
/// As with [`with_slots_dynamic!`], the body runs inline with `strand` rebound to a handle
/// whose frame is the scan: `?` and `return` leave the enclosing function.
///
/// The expansion calls [`ScanScope::enter`] without an `unsafe` block of its own, so it
/// must be written inside one, with a SAFETY comment showing that `visit` meets that
/// function's contract for the whole body.
macro_rules! with_scan {
    ($strand:ident, $visit:expr, $body:expr) => {{
        let visit = $visit;
        let mut scope =
            $crate::strand::ScanScope::new($strand, &visit, |visit, visitor| visit(visitor));
        #[allow(unused_variables)]
        let ($strand, _) = scope.enter();
        $body
    }};
}
pub(crate) use with_scan;

/// The frame a [`FrameScope`] entered.
enum FrameEntry<'v, 'f> {
    Do(&'f frame::CallFrame<'v>),
    Native(&'f Native<'v>),
}

/// A [`Strand`] handle whose frame pointer is an entered Do or native frame, one call level
/// deeper.  Dropping it pops the frame and the call level.
pub(crate) struct FrameScope<'v, 's, 'f> {
    strand: Strand<'v, 's>,
    prior: Option<frame::Ptr<'v>>,
    prior_link: bool,
    entry: FrameEntry<'v, 'f>,
    _borrow: PhantomData<&'f mut Strand<'v, 's>>,
}

impl<'v, 's> FrameScope<'v, 's, '_> {
    /// Leave the frame, adding its backtrace entry to `res`'s error.
    ///
    /// A Do frame's entry records its pc as of this call.
    #[inline]
    pub(crate) fn finish<R>(self, res: Result<'v, 's, R>) -> Result<'v, 's, R> {
        self.finish_entry(res, false)
    }

    /// As [`Self::finish`], but the entry owns a copy of the native frame's method name,
    /// for a name that lives only as long as the call.
    #[inline]
    pub(crate) fn finish_owning_method<R>(self, res: Result<'v, 's, R>) -> Result<'v, 's, R> {
        self.finish_entry(res, true)
    }

    #[inline]
    fn finish_entry<R>(mut self, res: Result<'v, 's, R>, own_method: bool) -> Result<'v, 's, R> {
        res.map_err(|mut e| {
            let entry = match self.entry {
                // SAFETY: the entry moves straight into the error's backtrace, which
                // its root scans
                FrameEntry::Do(frame) => UnwindEntry::Do {
                    program: unsafe { frame.program.dup() },
                    function_index: frame.func as u32,
                    pc: frame.pc.get() as u32,
                },
                FrameEntry::Native(frame) => UnwindEntry::Native {
                    module: frame.module.clone(),
                    receiver: frame.receiver.clone(),
                    method: match &frame.method {
                        Some(method) if own_method => Some(Cow::Owned(method.to_string())),
                        method => method.clone(),
                    },
                },
            };
            e.push_backtrace(&mut self.strand, entry);
            e
        })
    }
}

impl<'v, 's> Deref for FrameScope<'v, 's, '_> {
    type Target = Strand<'v, 's>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.strand
    }
}

impl<'v, 's> DerefMut for FrameScope<'v, 's, '_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.strand
    }
}

impl Drop for FrameScope<'_, '_, '_> {
    #[inline]
    fn drop(&mut self) {
        let inner = self.strand.inner;
        inner.sp.set(self.prior);
        inner.link_frame.set(self.prior_link);
        inner.call_depth.update(|depth| depth - 1);
    }
}

/// Run an expression in a native frame for `module`, `receiver` and `method`, one call level
/// deeper.
///
/// The expression runs inline with `strand` rebound to a handle on the native frame.  An
/// error it evaluates to gets the frame's backtrace entry; an error leaving through `?` or
/// `return` does not, so wrap such a body in `async { … }.await`.  Exceeding the call
/// depth returns the error from the enclosing function.
///
/// The frame is pushed only if it links, at the start of a logical operation (see
/// [`Strand::start_op`]); otherwise the expression runs in the caller's frame, still one
/// call level deeper.  With `owning`, `$method` is the method's [`Sym`], whose name the
/// frame borrows and an error's backtrace copies.
macro_rules! in_native_frame {
    ($strand:ident, $module:expr, $receiver:expr, $method:expr, $body:expr $(,)?) => {
        $crate::strand::in_native_frame!(@finish finish, $strand, $module, $receiver, $method, $body)
    };
    (owning $strand:ident, $module:expr, $receiver:expr, $method:expr, $body:expr $(,)?) => {
        $crate::strand::in_native_frame!(
            @finish finish_owning_method,
            $strand,
            $module,
            $receiver,
            // SAFETY: the frame lives within the call, and `owning` copies the name out
            Some(::std::borrow::Cow::Borrowed(unsafe {
                $crate::object::protocol::frame_method($method, $strand.vm())
            })),
            $body
        )
    };
    (@finish $finish:ident, $strand:ident, $module:expr, $receiver:expr, $method:expr, $body:expr) => {{
        if $strand.links_frame() {
            let frame = $crate::frame::Native {
                module: $module,
                receiver: $receiver,
                method: $method,
                parent: Some($strand.fp),
            };
            // Safety: the scope is a local of this block that nothing can move or forget
            #[allow(unused_unsafe)]
            let mut scope = unsafe { $strand.enter_native_frame(&frame) }?;
            let $strand = &mut *scope;
            let res = $body;
            scope.$finish(res)
        } else {
            let _depth = $strand.inner.push_call_depth()?;
            $body
        }
    }};
}
pub(crate) use in_native_frame;

pub(crate) type InterruptId = u64;

struct InterruptInner {
    /// Causes that have interrupted the token; each is permanent.
    state: Cell<InterruptMask>,
    next_id: Cell<InterruptId>,
    wakers: RefCell<Vec<(InterruptId, Waker, InterruptMask)>>,
    children: RefCell<Vec<(Weak<InterruptInner>, InterruptMask)>>,
}

impl InterruptInner {
    fn interrupt(&self, cause: InterruptMask) {
        self.state.set(self.state.get() | cause);
        self.wakers.borrow_mut().retain(|(_, waker, mask)| {
            if mask.contains(cause) {
                true
            } else {
                waker.wake_by_ref();
                false
            }
        });
        self.children.borrow_mut().retain(|(child, filter)| {
            let Some(child) = child.upgrade() else {
                return false;
            };
            if !filter.contains(cause) {
                child.interrupt(cause)
            }
            true
        });
    }

    fn pending(&self, mask: InterruptMask) -> bool {
        !self.state.get().difference(mask).is_empty()
    }
}

/// Interrupt token.
///
/// Interrupt tokens permit interrupting one or more strands, causing them to fail with
/// [`ErrorKind::Canceled`](crate::error::ErrorKind::Canceled),
/// [`ErrorKind::TimedOut`](crate::error::ErrorKind::TimedOut) or
/// [`ErrorKind::Abort`](crate::error::ErrorKind::Abort) the next time they would
/// suspend or periodically yield. Every strand has an interrupt token set when it is
/// created.
#[derive(Clone)]
pub struct InterruptToken<'v> {
    inner: Rc<InterruptInner>,
    phantom: PhantomData<&'v mut &'v ()>,
}

impl<'v> InterruptToken<'v> {
    pub(crate) fn new() -> Self {
        Self {
            inner: Rc::new(InterruptInner {
                state: Cell::new(InterruptMask::empty()),
                next_id: Cell::new(0),
                wakers: Default::default(),
                children: Default::default(),
            }),
            phantom: PhantomData,
        }
    }

    pub(crate) fn register(&self, waker: &Waker, mask: InterruptMask) -> Option<InterruptId> {
        if self.inner.pending(mask) {
            return None;
        }
        let id = self.inner.next_id.get();
        self.inner.next_id.set(id.strict_add(1));
        self.inner
            .wakers
            .borrow_mut()
            .push((id, waker.clone(), mask));
        Some(id)
    }

    /// Whether a cause outside `mask` has interrupted the token.
    pub(crate) fn is_pending(&self, mask: InterruptMask) -> bool {
        self.inner.pending(mask)
    }

    pub(crate) fn unregister(&self, id: InterruptId) {
        self.inner.wakers.borrow_mut().retain(|(i, _, _)| *i != id);
    }

    /// Creates a nested interrupt token, blocking inherited causes in `filter`.
    /// Direct interruption of the returned token is not filtered.
    pub fn nested(&self, filter: InterruptMask) -> Self {
        let child = Self::new();
        child
            .inner
            .state
            .set(self.inner.state.get().difference(filter));
        let mut children = self.inner.children.borrow_mut();
        // Prune dead children before the vector grows, so a long-lived token
        // that nests many short-lived ones stays bounded.
        if children.len() == children.capacity() {
            children.retain(|(child, _)| child.strong_count() != 0);
        }
        children.push((Rc::downgrade(&child.inner), filter));
        drop(children);
        child
    }

    /// Cancel all associated strands and nested interrupt tokens.
    /// The canceled state is permanent.
    pub fn cancel(&self) {
        self.inner.interrupt(InterruptMask::CANCELED)
    }

    /// Time out all associated strands and nested interrupt tokens.
    /// The timed out state is permanent.
    pub fn timeout(&self) {
        self.inner.interrupt(InterruptMask::TIMED_OUT)
    }

    /// Abort all associated strands and nested interrupt tokens.
    /// The aborted state is permanent.
    ///
    /// Unlike cancellation, Do code can't mask an abort: `finally` blocks still
    /// run as an aborted strand unwinds, but raise
    /// [`ErrorKind::Abort`](crate::error::ErrorKind::Abort) again at their
    /// next suspension or periodic yield. Native code can still mask it with
    /// [`InterruptMask::ABORTED`] around work that must finish.
    pub fn abort(&self) {
        self.inner.interrupt(InterruptMask::ABORTED)
    }

    /// Is this interrupt token canceled?
    pub fn is_canceled(&self) -> bool {
        self.inner.state.get().contains(InterruptMask::CANCELED)
    }

    /// Is this interrupt token timed out?
    pub fn is_timed_out(&self) -> bool {
        self.inner.state.get().contains(InterruptMask::TIMED_OUT)
    }

    /// Is this interrupt token aborted?
    pub fn is_aborted(&self) -> bool {
        self.inner.state.get().contains(InterruptMask::ABORTED)
    }
}

/// Kind of strand receiving inherited local state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InheritKind {
    /// A child strand whose lifetime is scoped to its parent.
    Scoped,
    /// A detached strand managed by the VM event loop.
    Background,
}

/// Strand-local state.
pub trait Local<'v>: 'v {
    /// Initialize state for main strand.
    fn init() -> Self;
    /// Create inherited state for new strand from current strand.
    fn inherit(&self, strand: &Strand<'v, '_>, kind: InheritKind) -> Self;
}

pub(crate) struct LocalVtbl<'v> {
    drop: unsafe fn(NonNull<()>),
    init: fn() -> NonNull<()>,
    inherit:
        unsafe fn(this: NonNull<()>, strand: &Strand<'v, '_>, kind: InheritKind) -> NonNull<()>,
}

impl<'v> LocalVtbl<'v> {
    pub(crate) fn new<T: Local<'v>>() -> Self {
        Self {
            drop: |ptr| {
                let _ = unsafe { alias::Box::from_non_null(ptr.cast::<T>()) };
            },
            init: || alias::Box::into_non_null(alias::Box::new(T::init())).cast(),
            inherit: |this, strand, kind| unsafe {
                let this: &T = this.cast().as_ref();
                NonNull::new_unchecked(Box::into_raw(Box::new(this.inherit(strand, kind)))).cast()
            },
        }
    }
}

/// Key for accessing strand-local state
pub struct LocalKey<'v, T> {
    index: usize,
    phantom: PhantomData<(*mut T, &'v mut &'v ())>,
}

impl<T> Clone for LocalKey<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for LocalKey<'_, T> {}

impl<'v, T> LocalKey<'v, T> {
    // SAFETY: index must match position of associated vtbl in VmInner
    pub(crate) unsafe fn new(index: usize) -> Self {
        Self {
            index,
            phantom: PhantomData,
        }
    }

    /// Get state for strand.
    pub fn get<'a>(&self, strand: &'a Strand<'v, '_>) -> &'a T {
        unsafe {
            strand
                .inner
                .locals
                .get_unchecked(self.index)
                .cast()
                .as_ref()
        }
    }
}

/// Key for accessing a strand-local GC root.
///
/// Like [`Root`](crate::value::Root), but scoped to a strand rather than the
/// entire VM. The value is duplicated into derived strands when they are created.
pub struct LocalRootKey<'v> {
    index: usize,
    phantom: PhantomData<&'v mut &'v ()>,
}

impl<'v> LocalRootKey<'v> {
    pub(crate) fn new(index: usize) -> Self {
        Self {
            index,
            phantom: PhantomData,
        }
    }

    /// Get a [`Slot`] for reading/writing this root in the given strand.
    pub fn slot<'s>(&self, strand: &Strand<'v, 's>) -> Slot<'v, 's> {
        unsafe { strand.inner.local_roots.get_unchecked(self.index).slot() }
    }
}

/// Token permitting short-lived interior borrows of values.
///
/// This is only constructible through [`Strand::access`].
pub struct Access<'v, 's> {
    vm: &'v Vm<'v>,
    phantom: PhantomData<&'s mut &'v ()>,
}

impl<'v, 's> Deref for Access<'v, 's> {
    type Target = Vm<'v>;

    fn deref(&self) -> &Self::Target {
        self.vm
    }
}

/// Ring of descendant strands in a group.
/// Separate struct avoids infinite type recursion with StrandInner.
pub(crate) struct StrandGroup {
    descendants: ring!(StrandInner<'static>, group_link),
}

impl StrandGroup {
    pub(crate) fn new() -> Self {
        Self {
            descendants: Default::default(),
        }
    }
}

/// Ring of running top-level strands (group leaders), owned by the VM.
///
/// Leaders link through their otherwise unused `group_link`.
pub(crate) type StrandRing = ring!(StrandInner<'static>, group_link);

/// Lifecycle of the strand behind a [`StrandCell`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CellState {
    /// Spawned but not yet polled; still queued in the spawn channel.
    Pending,
    /// Running or suspended.
    Live,
    /// Exited; the [`StrandInner`] is gone.
    Exited,
}

/// Shared, non-owning reference to a strand used by handles.
///
/// The pointer is set once the strand is at a stable address and cleared when
/// its [`StrandInner`] drops, so it never dangles. `id` is unique within the VM
/// and never reused.
pub(crate) struct StrandCell {
    ptr: Cell<*const StrandInner<'static>>,
    state: Cell<CellState>,
    id: u64,
}

impl StrandCell {
    pub(crate) fn new(vm: &Vm<'_>) -> Rc<Self> {
        let id = vm.next_strand_id.get();
        vm.next_strand_id.set(id + 1);
        Rc::new(Self {
            ptr: Cell::new(null()),
            state: Cell::new(CellState::Pending),
            id,
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn state(&self) -> CellState {
        self.state.get()
    }

    /// Pointer to the live strand, if any.
    ///
    /// Dereferencing it is only valid until the caller next yields: any
    /// suspension can let the strand exit.
    pub(crate) fn get<'v>(&self) -> Option<NonNull<StrandInner<'v>>> {
        NonNull::new(self.ptr.get().cast_mut()).map(NonNull::cast)
    }

    fn attach(&self, inner: &StrandInner<'_>) {
        debug_assert_eq!(self.state.get(), CellState::Pending);
        self.ptr.set(ptr::from_ref(inner).cast());
        self.state.set(CellState::Live);
    }
}

#[repr(C)]
pub(crate) struct StrandInner<'v> {
    group_link: Link<StrandInner<'static>>,
    vm: &'v Vm<'v>,
    // Strand-local input and output.  A replaced value drops after the access
    // ends: a drop can run native code that touches the strand.
    input: ValueCell<'v>,
    output: ValueCell<'v>,
    errors: ErrorTable<'v>,
    /// Slot of the error being handled by the innermost `guard` call, which
    /// owns the error while the slot is focused.
    error_focus: Cell<Option<NonNull<ErrorSlot<'v>>>>,
    locals: alias::Box<[NonNull<()>]>,
    local_roots: alias::Box<[ValueCell<'v>]>,
    arena: Arena,
    pub(crate) interrupt: RefCell<InterruptToken<'v>>,
    /// The strand's own token, which `interrupt` starts as.  Unlike `interrupt`,
    /// it is never swapped by [`with_interrupt_token!`](crate::with_interrupt_token), so canceling it
    /// cancels the whole strand.
    base_interrupt: InterruptToken<'v>,
    interrupt_registered: Cell<bool>,
    interrupt_mask: Cell<InterruptMask>,
    // Nested synchronous calls depth
    pub(crate) sync_depth: Cell<u32>,
    /// Work left before [`Strand::check_yield`] next yields. Work that can't suspend
    /// takes it below 0; once below the VM's work floor, every work check raises.
    /// Reset whenever the strand suspends.
    work: Cell<i32>,
    // Logical callable frame depth (Do + native frames only)
    call_depth: Cell<u32>,
    /// Whether the next native frame links into the backtrace: set while a logical
    /// operation has started and no native frame has taken it yet.
    link_frame: Cell<bool>,
    sp: Cell<Option<frame::Ptr<'v>>>,
    start: ValueCell<'v>,
    is_leader: Cell<bool>,
    leader: Cell<*const StrandGroup>,
    /// Scoped parent; null for group leaders.  A scoped parent always outlives
    /// its children.
    parent: Cell<*const StrandInner<'static>>,
    /// Handle cell, allocated the first time a handle is taken.
    cell: OnceCell<Rc<StrandCell>>,
}

pub(crate) struct SpGuard<'v, 'a> {
    inner: &'a StrandInner<'v>,
    prior: Option<frame::Ptr<'v>>,
}

pub(crate) struct CallDepthGuard<'v, 'a> {
    inner: &'a StrandInner<'v>,
}

/// Marks the start of a logical operation, so that the next native frame links, until
/// dropped.  See [`Strand::start_op`].
#[must_use]
pub(crate) struct OpGuard<'v, 'a> {
    inner: &'a StrandInner<'v>,
    prior: bool,
}

impl Drop for OpGuard<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        self.inner.link_frame.set(self.prior);
    }
}

pub(crate) struct ErrorFocusGuard<'v, 'a> {
    inner: &'a StrandInner<'v>,
    prior: Option<NonNull<ErrorSlot<'v>>>,
}

impl<'v, 'a> Drop for SpGuard<'v, 'a> {
    fn drop(&mut self) {
        self.inner.sp.set(self.prior)
    }
}

impl<'v, 'a> Drop for CallDepthGuard<'v, 'a> {
    fn drop(&mut self) {
        self.inner.call_depth.update(|depth| depth - 1);
    }
}

impl<'v, 'a> Drop for ErrorFocusGuard<'v, 'a> {
    fn drop(&mut self) {
        self.inner.error_focus.set(self.prior);
    }
}

#[must_use]
pub(crate) struct LeaderGuard<'v, 'a> {
    inner: &'a StrandInner<'v>,
}

impl<'v, 'a> Drop for LeaderGuard<'v, 'a> {
    fn drop(&mut self) {
        self.inner.leader.set(ptr::null());
    }
}

impl<'v> Drop for StrandInner<'v> {
    fn drop(&mut self) {
        // Leaders are linked into the VM ring, members into their leader's
        // `descendants` ring.  A leader's `leader` pointer is already cleared by
        // its `LeaderGuard`, so `is_leader` covers it.
        if self.is_leader.get() || !self.leader.get().is_null() {
            unsafe { self.group_link.remove() }
        }
        if let Some(cell) = self.cell.get() {
            cell.ptr.set(null());
            cell.state.set(CellState::Exited);
        }
        for (vtbl, local) in self.vm.locals.iter().zip(self.locals.iter()) {
            unsafe { (vtbl.drop)(*local) }
        }
    }
}

const ARENA_DEFAULT_SIZE: usize = 1024 * 16;
/// Work between yields in [`Strand::check_yield`].
const YIELD_INTERVAL: i32 = 1024;
#[cfg(debug_assertions)]
const MAX_CALL_DEPTH: u32 = 128;
#[cfg(not(debug_assertions))]
const MAX_CALL_DEPTH: u32 = 1000;

impl<'v> StrandInner<'v> {
    pub(crate) fn interrupt_error(&self) -> Error<'v, '_> {
        let interrupt = self.interrupt.borrow();
        let mask = self.interrupt_mask.get();
        if interrupt.is_aborted() && !mask.contains(InterruptMask::ABORTED) {
            Error::aborted_raw(self)
        } else if interrupt.is_canceled() && !mask.contains(InterruptMask::CANCELED) {
            Error::canceled_raw(self)
        } else if interrupt.is_timed_out() && !mask.contains(InterruptMask::TIMED_OUT) {
            Error::timed_out_raw(self)
        } else {
            unreachable!("interrupt_error without pending interrupt")
        }
    }

    pub(crate) fn new(vm: &'v Vm<'v>, interrupt: Option<InterruptToken<'v>>) -> Self {
        let interrupt = interrupt.unwrap_or_else(InterruptToken::new);
        Self {
            group_link: Link::new(),
            vm,
            input: ValueCell::default(),
            output: ValueCell::default(),
            errors: ErrorTable::new(),
            error_focus: Cell::new(None),
            locals: vm
                .locals
                .iter()
                .map(|vtbl| (vtbl.init)())
                .collect::<Vec<_>>()
                .into(),
            local_roots: (0..vm.local_root_count.get())
                .map(|_| ValueCell::default())
                .collect::<Vec<_>>()
                .into(),
            arena: Arena::new(ARENA_DEFAULT_SIZE),
            base_interrupt: interrupt.clone(),
            interrupt: RefCell::new(interrupt),
            interrupt_registered: Cell::new(false),
            interrupt_mask: Cell::new(InterruptMask::empty()),
            call_depth: Cell::new(0),
            link_frame: Cell::new(false),
            sp: Cell::new(None),
            start: ValueCell::default(),
            is_leader: Cell::new(false),
            leader: Cell::new(std::ptr::null()),
            parent: Cell::new(null()),
            cell: OnceCell::new(),
            sync_depth: Cell::new(0),
            work: Cell::new(YIELD_INTERVAL),
        }
    }

    pub(crate) unsafe fn push_sp(&self, sp: frame::Ptr<'v>) -> SpGuard<'v, '_> {
        let guard = SpGuard {
            inner: self,
            prior: self.sp.get(),
        };
        self.sp.set(Some(sp));
        guard
    }

    pub(crate) fn push_call_depth(&self) -> Result<'v, '_, CallDepthGuard<'v, '_>> {
        if self.call_depth.get() >= MAX_CALL_DEPTH {
            return Err(Error::call_depth_raw(self));
        }
        self.call_depth.update(|depth| depth.strict_add(1));
        Ok(CallDepthGuard { inner: self })
    }

    /// A fresh strand state inheriting `strand`'s locals, streams and local roots.
    ///
    /// # Safety
    ///
    /// The result is unrooted: no scan reaches its cells until it is linked into a strand
    /// group or the VM's strand list. The caller must link it before anything can
    /// collect.
    pub(crate) unsafe fn derived(
        strand: &Strand<'v, '_>,
        interrupt: Option<InterruptToken<'v>>,
        kind: InheritKind,
    ) -> Self {
        let locals = strand
            .locals
            .iter()
            .zip(strand.inner.locals.iter())
            .map(|(vtbl, local)| unsafe { (vtbl.inherit)(*local, strand, kind) })
            .collect::<Vec<_>>();
        let interrupt = interrupt.unwrap_or_else(|| strand.inner.interrupt.borrow().clone());
        Self {
            group_link: Link::new(),
            vm: strand.inner.vm,
            // Safety: nothing writes the cells during the reads; see the caller's contract
            // for the copies
            input: unsafe { ValueCell::from_value(strand.inner.input.as_ref().dup()) },
            output: unsafe { ValueCell::from_value(strand.inner.output.as_ref().dup()) },
            errors: ErrorTable::new(),
            error_focus: Cell::new(None),
            locals: locals.into(),
            local_roots: strand
                .inner
                .local_roots
                .iter()
                // Safety: as for the streams above
                .map(|cell| unsafe { ValueCell::from_value(cell.as_ref().dup()) })
                .collect::<Vec<_>>()
                .into(),
            arena: Arena::new(ARENA_DEFAULT_SIZE),
            base_interrupt: interrupt.clone(),
            interrupt: RefCell::new(interrupt),
            interrupt_registered: Cell::new(false),
            interrupt_mask: Cell::new(InterruptMask::empty()),
            call_depth: Cell::new(strand.inner.call_depth.get()),
            link_frame: Cell::new(false),
            sp: Cell::new(None),
            start: ValueCell::default(),
            is_leader: Cell::new(false),
            leader: Cell::new(null()),
            parent: Cell::new(null()),
            cell: OnceCell::new(),
            sync_depth: Cell::new(0),
            work: Cell::new(YIELD_INTERVAL),
        }
    }

    /// Initialize this strand as a group leader.
    /// Must be called after the strand is at a stable address.
    pub(crate) unsafe fn init_group_leader<'a>(
        &'a self,
        group: &'a StrandGroup,
    ) -> LeaderGuard<'v, 'a> {
        self.group_link.init();
        group.descendants.init();
        self.leader.set(group);
        self.is_leader.set(true);
        LeaderGuard { inner: self }
    }

    /// Initialize this strand as a group member and register with the leader's ring.
    ///
    /// # Safety
    /// The leader's `StrandGroup` (pointed to by `self.leader`) must be valid and at a
    /// stable address.  `self` must be at a stable address.
    pub(crate) unsafe fn init_group_member(&self, parent: &StrandInner<'v>) {
        self.group_link.init();
        let leader = parent.leader.get();
        self.leader.set(leader);
        self.parent.set(ptr::from_ref(parent).cast());
        unsafe {
            (*leader)
                .descendants
                .push_front(NonNull::from_ref(self).cast());
        }
    }

    /// Link this group leader into the VM's ring of top-level strands.
    ///
    /// # Safety
    /// Must follow [`Self::init_group_leader`], with `self` at a stable address
    /// until it drops (which unlinks it).
    pub(crate) unsafe fn link_top_level(&self) {
        debug_assert!(self.is_leader.get());
        unsafe { self.vm.strands.push_front(NonNull::from_ref(self).cast()) }
        if self.vm.aborted.get() {
            self.base_interrupt.abort();
        }
    }

    /// Abort every top-level strand and its scoped descendants, and any
    /// top-level strand linked from now on.
    pub(crate) fn abort_all(vm: &Vm<'v>) {
        vm.aborted.set(true);
        // Safety: the walk is synchronous and aborting only wakes, so every
        // strand in the rings stays live throughout
        unsafe {
            let leaders: Vec<_> = vm
                .strands
                .iter()
                .map(|p| &*p.cast::<StrandInner<'v>>().as_ptr())
                .collect();
            for leader in leaders {
                leader.base_interrupt.abort();
                for member in leader.group_members() {
                    member.base_interrupt.abort();
                }
            }
        }
    }

    /// The handle cell for this strand, allocating it on first use.
    ///
    /// `self` must be at a stable address.
    pub(crate) fn cell(&self) -> Rc<StrandCell> {
        self.cell
            .get_or_init(|| {
                let cell = StrandCell::new(self.vm);
                cell.attach(self);
                cell
            })
            .clone()
    }

    /// The strand's own interrupt token, regardless of any token selected with
    /// [`with_interrupt_token!`](crate::with_interrupt_token).
    pub(crate) fn base_interrupt(&self) -> &InterruptToken<'v> {
        &self.base_interrupt
    }

    /// Scoped parent, if this is a scoped strand.
    pub(crate) fn parent(&self) -> Option<&StrandInner<'v>> {
        // Safety: a scoped parent outlives its children
        unsafe { self.parent.get().cast::<StrandInner<'v>>().as_ref() }
    }

    /// Immediate scoped children, in creation order.
    pub(crate) fn children(&self) -> Vec<&StrandInner<'v>> {
        let leader = self.leader.get();
        if leader.is_null() {
            return Vec::new();
        }
        let me = ptr::from_ref(self).cast::<StrandInner<'static>>();
        // Safety: the leader's group outlives every member, and members unlink
        // themselves before they go away.
        let mut children: Vec<_> = unsafe { (*leader).descendants.iter() }
            .map(|p| unsafe { &*p.cast::<StrandInner<'v>>().as_ptr() })
            .filter(|child| ptr::eq(child.parent.get(), me))
            .collect();
        // The ring is push-front
        children.reverse();
        children
    }

    /// All strands in this leader's group, in creation order.
    fn group_members(&self) -> Vec<&StrandInner<'v>> {
        let leader = self.leader.get();
        if !self.is_leader.get() || leader.is_null() {
            return Vec::new();
        }
        let mut members: Vec<_> = unsafe { (*leader).descendants.iter() }
            .map(|p| unsafe { &*p.cast::<StrandInner<'v>>().as_ptr() })
            .collect();
        members.reverse();
        members
    }

    /// Backtrace of this strand while it is suspended, walked from `sp`.
    ///
    /// Stops at the strand's own root unless `full` is set.
    ///
    /// # Safety
    /// The strand must be suspended (not the running strand), so `sp` is accurate.
    /// The entries are loose, as for [`UnwindEntry::dup`].
    pub(crate) unsafe fn suspended_entries(&self, full: bool) -> Vec<UnwindEntry<'v>> {
        unsafe { walk_entries(self.sp.get(), full) }
    }

    pub(crate) fn vm(&self) -> &'v Vm<'v> {
        self.vm
    }

    pub(crate) fn input(&self) -> &ValueCell<'v> {
        &self.input
    }

    pub(crate) fn output(&self) -> &ValueCell<'v> {
        &self.output
    }

    pub(crate) fn errors(&self) -> &ErrorTable<'v> {
        &self.errors
    }

    /// Backtrace of the error being handled, if any.
    pub(crate) fn focused_backtrace(&self) -> Option<&[UnwindEntry<'v>]> {
        // Safety: the focusing `guard` owns the error until it restores the
        // prior focus, and nothing writes the slot meanwhile
        self.error_focus
            .get()
            .map(|slot| unsafe { ErrorSlot::backtrace(slot) })
    }

    pub(crate) fn focused_slot(&self) -> Option<NonNull<ErrorSlot<'v>>> {
        self.error_focus.get()
    }

    /// Focus `slot` as the error being handled until the guard drops.
    pub(crate) fn focus_error(
        &self,
        slot: Option<NonNull<ErrorSlot<'v>>>,
    ) -> ErrorFocusGuard<'v, '_> {
        let prior = self.error_focus.replace(slot);
        ErrorFocusGuard { inner: self, prior }
    }

    /// Walk all GC-reachable values held by this strand's stack and mutable state.
    ///
    /// # Safety
    /// The frame chain from `self.sp` must be valid (all pointers must be live).
    pub(crate) unsafe fn scan_stack(&self, visitor: &mut dyn Visit) -> ControlFlow<()> {
        unsafe {
            // Scan start value
            self.start.accept(visitor)?;

            // Scan input/output and error roots
            self.input.accept(visitor)?;
            self.output.accept(visitor)?;
            self.errors.scan(visitor)?;

            // Scan local roots
            for cell in self.local_roots.iter() {
                cell.accept(visitor)?;
            }

            // Walk frame chain
            let mut ptr = self.sp.get();
            while let Some(p) = ptr {
                match p {
                    frame::Ptr::Do(frame_ptr) => {
                        let frame = frame_ptr.as_ref();
                        frame.scan(visitor)?;
                        ptr = frame.parent;
                    }
                    frame::Ptr::Scan(scan_ptr) => {
                        frame::ScanFrame::scan(scan_ptr, visitor)?;
                        ptr = scan_ptr.as_ref().parent;
                    }
                    frame::Ptr::Native(native_ptr) => {
                        let native = native_ptr.as_ref();
                        ptr = native.parent;
                    }
                    frame::Ptr::Boundary(_) => break,
                }
            }

            // Scan descendant strands in the group
            if self.is_leader.get() && !self.leader.get().is_null() {
                for descendant in (*self.leader.get()).descendants.iter() {
                    let descendant = &*descendant.cast::<StrandInner<'v>>().as_ptr();
                    descendant.scan_stack(visitor)?;
                }
            }

            ControlFlow::Continue(())
        }
    }
}

/// One strand's state, as gathered by [`Strand::snapshot_raw`].
pub(crate) struct RawInfo<'v> {
    pub(crate) cell: Rc<StrandCell>,
    pub(crate) parent: Option<Rc<StrandCell>>,
    /// Backtrace up to the nearest boundary.
    pub(crate) entries: Vec<UnwindEntry<'v>>,
}

/// Every running strand in the VM: each top-level strand in creation order,
/// followed by its scoped descendants in creation order.
///
/// # Safety
/// The strands must not be used past the next yield, which could let one exit.
unsafe fn running_strands<'a, 'v>(vm: &'a Vm<'v>) -> Vec<&'a StrandInner<'v>> {
    let mut leaders: Vec<_> = unsafe { vm.strands.iter() }
        .map(|p| unsafe { &*p.cast::<StrandInner<'v>>().as_ptr() })
        .collect();
    leaders.reverse();
    let mut out = Vec::new();
    for leader in leaders {
        out.push(leader);
        out.extend(leader.group_members());
    }
    out
}

/// One frame of a [`StrandSnapshot`]'s backtrace.
#[derive(Clone, Debug)]
pub struct FrameSnapshot {
    source: Option<(String, Span)>,
    receiver: String,
    method: Option<String>,
    module: Option<String>,
}

impl FrameSnapshot {
    fn new(entry: &UnwindEntry<'_>) -> Self {
        Self {
            source: entry.source().map(|(path, span)| (path.into_owned(), span)),
            receiver: entry.receiver().into_owned(),
            method: entry.method().map(Cow::into_owned),
            module: entry.module().map(Cow::into_owned),
        }
    }
}

impl Frame for FrameSnapshot {
    fn source(&self) -> Option<(Cow<'_, str>, Span)> {
        let (path, span) = self.source.as_ref()?;
        Some((Cow::Borrowed(path), *span))
    }

    fn receiver(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.receiver)
    }

    fn method(&self) -> Option<Cow<'_, str>> {
        self.method.as_deref().map(Cow::Borrowed)
    }

    fn module(&self) -> Option<Cow<'_, str>> {
        self.module.as_deref().map(Cow::Borrowed)
    }
}

/// One strand's state, as captured by [`Vm::snapshot`].
#[derive(Clone, Debug)]
pub struct StrandSnapshot {
    id: u64,
    parent: Option<u64>,
    backtrace: Vec<FrameSnapshot>,
}

impl StrandSnapshot {
    /// The strand's ID, which is never reused and matches `strand.Strand.id` in Do.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// ID of the scoped parent, or `None` for a top-level strand.
    pub fn parent(&self) -> Option<u64> {
        self.parent
    }

    /// The strand's frames, deepest first, up to its scoped parent's.
    pub fn backtrace(&self) -> &[FrameSnapshot] {
        &self.backtrace
    }

    /// Capture every running strand in the VM, in the order of [`running_strands`].
    ///
    /// # Safety
    /// Every strand must be suspended.
    pub(crate) unsafe fn capture(vm: &Vm<'_>) -> Vec<Self> {
        // Safety: the walk is synchronous, so the strands stay live and suspended.
        // The loose entries drop before anything allocates a GC object.
        unsafe { running_strands(vm) }
            .into_iter()
            .map(|strand| Self {
                id: strand.cell().id(),
                parent: strand.parent().map(|parent| parent.cell().id()),
                backtrace: unsafe { strand.suspended_entries(false) }
                    .iter()
                    .map(FrameSnapshot::new)
                    .collect(),
            })
            .collect()
    }
}

/// Collect backtrace entries from a frame chain, deepest first.
///
/// Stops at the nearest boundary, a strand's root, unless `full` is set, in which
/// case the walk continues into a scoped strand's parent's frames.  Boundaries
/// and scan frames have no entries.
///
/// # Safety
/// Every frame reachable from `head` must be live.  The entries are loose, as for
/// [`UnwindEntry::dup`].
unsafe fn walk_entries<'v>(mut head: Option<frame::Ptr<'v>>, full: bool) -> Vec<UnwindEntry<'v>> {
    let mut out = Vec::new();
    while let Some(ptr) = head {
        match ptr {
            frame::Ptr::Do(frame) => {
                let frame = unsafe { frame.as_ref() };
                out.push(UnwindEntry::Do {
                    program: unsafe { frame.program.dup() },
                    function_index: frame.func as u32,
                    pc: frame.pc.get() as u32,
                });
                head = frame.parent;
            }
            frame::Ptr::Native(frame) => {
                let frame = unsafe { frame.as_ref() };
                out.push(UnwindEntry::Native {
                    module: frame.module.clone(),
                    receiver: frame.receiver.clone(),
                    method: frame.method.clone(),
                });
                head = frame.parent;
            }
            frame::Ptr::Boundary(frame) => {
                if !full {
                    break;
                }
                head = unsafe { frame.as_ref() }.parent;
            }
            frame::Ptr::Scan(frame) => {
                let frame = unsafe { frame.as_ref() };
                head = frame.parent;
            }
        }
    }
    out
}

/// A pinned future that integrates with strand interrupts.
///
/// ## Interrupt Integration
///
/// This wrapper connects a future to the strand's interrupt system:
/// - When the future suspends, registers the waker with the strand's current
///   interrupt token, unless a nested `Pinned` already did; registering fails,
///   and the future returns an interrupt error, if an unmasked interrupt is pending
/// - When polled again, or dropped, unregisters first, so a registration only
///   lasts while the strand is suspended
///
/// The innermost `Pinned` around the suspension point registers, and therefore
/// returns the error; futures it encloses are dropped with it.
///
/// ## Interrupt Masking
///
/// Causes in the strand's interrupt mask are ignored. Registrations snapshot
/// the mask so a masked cause leaves them available for another cause.
pub(crate) struct Pinned<'v, 's, 'a, R> {
    inner: dolang_util::pin::Pinned<'a, Result<'v, 's, R>>,
    strand: &'s StrandInner<'v>,
    /// Interrupt registration ID. None if not yet registered or already cleaned up.
    registration: Option<(InterruptToken<'v>, InterruptId)>,
}

impl<'v, 's, 'a, R> Future for Pinned<'v, 's, 'a, R> {
    type Output = Result<'v, 's, R>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        // A registration covers a single suspension; drop it on wake, so the next one
        // snapshots the token and mask in effect when the strand suspends again
        self.unregister();
        let res = unsafe { Pin::new_unchecked(&mut self.inner) }.poll(cx);
        if res.is_ready() {
            return res;
        }
        if self.strand.sync_depth.get() != 0 {
            return Poll::Ready(Err(Error::runtime_raw(
                self.strand,
                "attempt to suspend in sync context",
            )));
        }
        // The executor gets a turn, which is all the work budget bounds
        self.strand.work.set(YIELD_INTERVAL);
        if self.strand.interrupt_registered.get() {
            // A nested `Pinned` registered this suspension
            return Poll::Pending;
        }
        let interrupt = self.strand.interrupt.borrow().clone();
        let Some(id) = interrupt.register(cx.waker(), self.strand.interrupt_mask.get()) else {
            // Interrupted, and the cause isn't masked
            return Poll::Ready(Err(self.strand.interrupt_error()));
        };
        self.registration = Some((interrupt, id));
        self.strand.interrupt_registered.set(true);
        Poll::Pending
    }
}

impl<R> Pinned<'_, '_, '_, R> {
    #[inline]
    fn unregister(&mut self) {
        if let Some((interrupt, id)) = self.registration.take() {
            interrupt.unregister(id);
            self.strand.interrupt_registered.set(false);
        }
    }
}

impl<R> Drop for Pinned<'_, '_, '_, R> {
    #[inline]
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Future that suspends once, waking itself first, so the executor can run other
/// work before it completes. See [`yield_now`].
#[must_use = "futures do nothing unless awaited"]
pub(crate) struct YieldNow {
    yielded: bool,
}

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<()> {
        if self.yielded {
            return Poll::Ready(());
        }
        self.yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Suspends once without help from the executor.
///
/// The future wakes itself and returns `Pending` once. This is the default yield of
/// [`Strand::yield_now`].
pub(crate) fn yield_now() -> YieldNow {
    YieldNow { yielded: false }
}

/// Execution context.
pub struct Strand<'v, 's> {
    pub(crate) inner: &'s StrandInner<'v>,
    pub(crate) fp: frame::Ptr<'v>,
    phantom: PhantomData<&'s mut &'s ()>,
}

impl<'v, 's> Strand<'v, 's> {
    /// A handle on `inner` whose frame pointer is its root `frame`.
    ///
    /// # Safety
    ///
    /// `frame` must outlive the handle.
    pub(crate) unsafe fn from_root(
        inner: &'s StrandInner<'v>,
        frame: &frame::Boundary<'v>,
    ) -> Self {
        Self {
            inner,
            fp: frame::Ptr::Boundary(NonNull::from_ref(frame)),
            phantom: PhantomData,
        }
    }

    /// Enter the Do `frame` one call level deeper, returning a handle on this strand with
    /// `frame` as its frame pointer.
    ///
    /// Pass the frame's result through [`FrameScope::finish`] to add its backtrace entry.
    ///
    /// # Safety
    ///
    /// `frame` must be a live Do frame whose parent is this strand's frame, and the scope
    /// must be dropped, not forgotten, before `frame` is.
    #[inline]
    pub(crate) unsafe fn enter_do_frame<'f>(
        &'f mut self,
        frame: &'f frame::CallFrame<'v>,
    ) -> Result<'v, 's, FrameScope<'v, 's, 'f>> {
        unsafe { self.enter_frame(FrameEntry::Do(frame)) }
    }

    /// Start a logical operation: the next native frame links into the backtrace, until
    /// the guard drops and restores the prior state.
    ///
    /// The public ways of operating on a value, such as [`Value::call`] and
    /// [`Value::next`], start one; the `op_*` methods continue the current one.  Native
    /// code consuming another value on the user's behalf starts one.
    ///
    /// [`Value::call`]: crate::value::Value::call
    /// [`Value::next`]: crate::value::Value::next
    #[inline]
    pub(crate) fn start_op(&self) -> OpGuard<'v, 's> {
        OpGuard {
            inner: self.inner,
            prior: self.inner.link_frame.replace(true),
        }
    }

    /// Whether a native frame entered now links into the backtrace.  An unlinked frame
    /// is not pushed; it only counts a call level, through
    /// [`StrandInner::push_call_depth`].
    #[inline]
    pub(crate) fn links_frame(&self) -> bool {
        self.inner.link_frame.get()
    }

    /// Enter the native `frame` one call level deeper, as for [`Self::enter_do_frame`].
    ///
    /// This backs [`in_native_frame!`] and the frames the `Protocol` vtbl glue pushes.
    ///
    /// # Safety
    ///
    /// `frame`'s parent must be this strand's frame, and the scope must be dropped, not
    /// forgotten, before `frame` is.
    #[inline]
    pub(crate) unsafe fn enter_native_frame<'f>(
        &'f mut self,
        frame: &'f Native<'v>,
    ) -> Result<'v, 's, FrameScope<'v, 's, 'f>> {
        unsafe { self.enter_frame(FrameEntry::Native(frame)) }
    }

    #[inline]
    unsafe fn enter_frame<'f>(
        &'f mut self,
        entry: FrameEntry<'v, 'f>,
    ) -> Result<'v, 's, FrameScope<'v, 's, 'f>> {
        let inner = self.inner;
        if inner.call_depth.get() >= MAX_CALL_DEPTH {
            return Err(Error::call_depth_raw(inner));
        }
        inner.call_depth.update(|depth| depth.strict_add(1));
        // A Do frame's instructions each start a logical operation; a native frame's
        // hops continue its own.
        let (fp, link) = match entry {
            FrameEntry::Do(frame) => (frame::Ptr::Do(NonNull::from_ref(frame)), true),
            FrameEntry::Native(frame) => (frame::Ptr::Native(NonNull::from_ref(frame)), false),
        };
        let prior_link = inner.link_frame.replace(link);
        // Keep `sp` at the innermost frame so a suspended strand's backtrace includes the
        // frame it's blocked in.  The GC skips native frames.
        let prior = inner.sp.replace(Some(fp));
        Ok(FrameScope {
            strand: Strand {
                inner,
                fp,
                phantom: PhantomData,
            },
            prior,
            prior_link,
            entry,
            _borrow: PhantomData,
        })
    }

    /// Iterate over live backtrace, deepest frame first.
    #[inline]
    pub fn backtrace(&self) -> impl Iterator<Item = impl frame::Frame> + '_ {
        FrameIter {
            head: Some(self.fp),
            phantom: PhantomData,
        }
    }

    pub fn error_backtrace(&self) -> Option<impl ExactSizeIterator<Item = impl frame::Frame> + '_> {
        self.inner
            .focused_backtrace()
            .map(|entries| BacktraceIter::new(entries.iter()))
    }

    /// Live backtrace of this (running) strand.
    ///
    /// # Safety
    /// The entries are loose, as for [`UnwindEntry::dup`].
    pub(crate) unsafe fn backtrace_entries(&self) -> Vec<UnwindEntry<'v>> {
        unsafe { walk_entries(Some(self.fp), true) }
    }

    /// Live backtrace of this (running) strand, stopping at its own root unless
    /// `full` is set.
    ///
    /// # Safety
    /// The entries are loose, as for [`UnwindEntry::dup`].
    pub(crate) unsafe fn backtrace_entries_to_boundary(&self, full: bool) -> Vec<UnwindEntry<'v>> {
        unsafe { walk_entries(Some(self.fp), full) }
    }

    /// Backtrace of `target`, which may be this strand (walked from its live
    /// `fp`) or a suspended one (walked from its `sp`).
    ///
    /// # Safety
    /// `target` must be live and must not be used past the next yield.  The
    /// entries are loose, as for [`UnwindEntry::dup`].
    pub(crate) unsafe fn entries_of(
        &self,
        target: &StrandInner<'v>,
        full: bool,
    ) -> Vec<UnwindEntry<'v>> {
        if ptr::eq(target, self.inner) {
            unsafe { self.backtrace_entries_to_boundary(full) }
        } else {
            unsafe { target.suspended_entries(full) }
        }
    }

    /// Observe one strand without allocating GC objects.
    ///
    /// # Safety
    /// As for [`Self::entries_of`].
    pub(crate) unsafe fn observe(&self, target: &StrandInner<'v>) -> RawInfo<'v> {
        RawInfo {
            cell: target.cell(),
            parent: target.parent().map(StrandInner::cell),
            entries: unsafe { self.entries_of(target, false) },
        }
    }

    /// Observe every running strand in the VM, without allocating GC objects.
    ///
    /// The order is that of [`running_strands`].  Strands still queued in the
    /// spawn channel are not included.
    ///
    /// # Safety
    /// The entries are loose, as for [`UnwindEntry::dup`].
    pub(crate) unsafe fn snapshot_raw(&self) -> Vec<RawInfo<'v>> {
        // Safety: the walk is synchronous, so every strand in the rings stays
        // live and suspended (except this one) throughout.
        unsafe {
            running_strands(self.inner.vm)
                .into_iter()
                .map(|strand| self.observe(strand))
                .collect()
        }
    }

    /// Get reference to underlying VM
    #[inline]
    pub fn vm(&self) -> &'v Vm<'v> {
        self.inner.vm
    }

    /// Access value interiors.
    ///
    /// The provided closure is invoked with an [`Access`] token which can be used to
    /// access the interiors of values such as [`Str`](crate::value::view::Str) and
    /// [`Bin`](crate::value::view::Bin)
    #[inline]
    pub fn access<R>(&mut self, f: impl for<'a> FnOnce(&'a Access<'v, 's>) -> R) -> R {
        let access = Access {
            vm: self.inner.vm,
            phantom: PhantomData,
        };
        f(&access)
    }

    /// A scope rooting `cells`, whose [`ScanScope::enter_slots`] links it.
    ///
    /// This backs [`with_slots!`](crate::with_slots).
    #[doc(hidden)]
    #[inline]
    pub fn slot_scope<'f, 'a, const N: usize>(
        &'f mut self,
        cells: &'a SlotCells<'v, N>,
    ) -> ScanScope<'v, 's, 'f, &'a SlotCells<'v, N>> {
        ScanScope::new(self, cells, |cells, visitor| {
            cells.0.iter().try_for_each(|cell| cell.accept(visitor))
        })
    }

    /// Store a new tuple of `items` into `out`.
    ///
    /// Each item is rooted as it is taken, so taking an item may allocate.
    ///
    /// # Panics
    /// Panics if `items` yields a different number of items than its length.
    pub fn tuple<I>(&mut self, items: I, mut out: impl Output<'v>)
    where
        I: IntoIterator,
        I::Item: Input<'v>,
        I::IntoIter: ExactSizeIterator,
    {
        let mut items = items.into_iter();
        let len = items.len();
        let strand = self;
        with_slots_dynamic!(strand, len, |mut cells| {
            for i in 0..len {
                let item = items.next().expect("tuple items fewer than their length");
                strand.store(cells.at(i), item);
            }
            assert!(items.next().is_none(), "tuple items more than their length");
            let embryo = tuple::embryo(strand, len);
            embryo.finish_moving(strand, cells.iter_mut(), Slot::from_output(&mut out))
        })
    }

    /// Store a new tuple of `len` items into `out`, building item `index` with
    /// `fill(strand, index, slot)`.
    ///
    /// Use this for items that must be created rather than taken, such as native
    /// objects. An error from `fill` ends the build and leaves `out` unchanged.
    #[inline]
    pub fn tuple_with(
        &mut self,
        len: usize,
        mut fill: impl FnMut(&mut Strand<'v, 's>, usize, Slot<'v, '_>) -> Result<'v, 's, ()>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        self.tuple_with_inner(len, &mut fill, Slot::from_output(&mut out))
    }

    fn tuple_with_inner(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut Strand<'v, 's>, usize, Slot<'v, '_>) -> Result<'v, 's, ()>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let strand = self;
        with_slots_dynamic!(strand, len, |mut cells| {
            for i in 0..len {
                fill(strand, i, cells.at(i))?;
            }
            let embryo = tuple::embryo(strand, len);
            embryo.finish_moving(strand, cells.iter_mut(), out);
            Ok(())
        })
    }

    /// Store a new range from `start` to `end` into `out`.
    #[inline]
    pub fn range(
        &mut self,
        mut start: impl Input<'v>,
        mut end: impl Input<'v>,
        mut out: impl Output<'v>,
    ) {
        self.range_inner(&mut start, &mut end, Slot::from_output(&mut out));
    }

    /// Store a struct of the elements of the array `values` into `out`, keyed in order
    /// by the elements of the array `keys`, which must be distinct symbols of the same
    /// length.
    pub fn struct_from_columns(
        &mut self,
        keys: &Value<'v>,
        values: &Value<'v>,
        out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        crate::object::structure::Struct::from_columns(self, keys, values, out)
    }

    fn range_inner(
        &mut self,
        start: &mut dyn Input<'v>,
        end: &mut dyn Input<'v>,
        out: Slot<'v, '_>,
    ) {
        let strand = self;
        with_slots!(strand, |mut start_slot, mut end_slot| {
            strand.store(Slot::reborrow(&mut start_slot), start);
            strand.store(Slot::reborrow(&mut end_slot), end);
            let embryo = strand.builtin_types().range.embryo(strand);
            // SAFETY: the range is allocated; the bounds move from their rooted slots
            // straight into it
            let range = unsafe {
                range::Range::new(start_slot.take(strand), end_slot.take(strand), Value::NIL)
            };
            embryo.finish_imm(strand, range, out)
        })
    }

    /// Replace the interrupt mask until the returned guard is dropped.
    ///
    /// This backs [`with_interrupt_mask!`](crate::with_interrupt_mask).
    #[doc(hidden)]
    #[inline]
    pub fn interrupt_mask_guard(&self, mask: InterruptMask) -> InterruptMaskGuard<'v, 's> {
        InterruptMaskGuard {
            inner: self.inner,
            orig: self.inner.interrupt_mask.replace(mask),
        }
    }

    /// Select `interrupt` as the strand's token until the returned guard is dropped.
    ///
    /// This backs [`with_interrupt_token!`](crate::with_interrupt_token).
    #[doc(hidden)]
    #[inline]
    pub fn interrupt_token_guard(
        &self,
        interrupt: InterruptToken<'v>,
    ) -> InterruptTokenGuard<'v, 's> {
        let orig = self.inner.interrupt.replace(interrupt);
        self.inner.interrupt_registered.set(false);
        InterruptTokenGuard {
            inner: self.inner,
            orig,
        }
    }

    /// Return the currently active interrupt mask.
    pub fn interrupt_mask(&self) -> InterruptMask {
        self.inner.interrupt_mask.get()
    }

    /// Run function with interruption interception. If this strand is interrupted, the [`Future`]
    /// returned by `f` may be dropped, but the [`Future`] returned by this function
    /// will return an interrupt error. This allows cleaning up using normal async
    /// error handling instead of drop guards.
    #[inline]
    pub async fn interrupt_guard<R>(
        &mut self,
        f: impl AsyncFnOnce(&mut Strand<'v, 's>) -> Result<'v, 's, R>,
    ) -> Result<'v, 's, R> {
        self.pin_future_call(f).await
    }

    /// Charge one unit of work without running garbage collection.
    ///
    /// Raises once the strand has done more work since it last suspended than its yield
    /// interval and the VM's [work budget](crate::vm::Builder::work_budget) allow, and on
    /// every further check until it suspends. Safe to call while holding GC object
    /// borrows. Host-provided functions that perform CPU-bound work without significant
    /// allocation should use this.
    #[inline]
    pub fn check_work(&mut self) -> Result<'v, 's, ()> {
        self.charge(1)
    }

    /// Charge `n` units of work, as [`check_work`](Self::check_work) charges one.
    ///
    /// One unit is roughly one loop iteration. Bulk operations, such as copying or
    /// searching a large string, charge in proportion to their size.
    #[inline]
    pub fn charge(&mut self, n: u32) -> Result<'v, 's, ()> {
        let inner = self.inner;
        let left = inner.work.get().saturating_sub_unsigned(n);
        if left < inner.vm.work_floor.get() {
            // Left unstored, so the count stays below the floor
            return Err(self.work_exhausted());
        }
        inner.work.set(left);
        Ok(())
    }

    /// Charge for bulk work over `n` bytes or elements: one unit per 1024, the interval
    /// at which native loops make work checks.
    #[inline]
    pub fn charge_bulk(&mut self, n: usize) -> Result<'v, 's, ()> {
        let units = n / crate::INTERRUPT_INTERVAL;
        self.charge(u32::try_from(units).unwrap_or(u32::MAX))
    }

    #[cold]
    #[inline(never)]
    fn work_exhausted(&mut self) -> Error<'v, 's> {
        Error::runtime(self, "work budget exceeded")
    }

    /// Charge one unit of work and run GC if the collection threshold is exceeded.
    ///
    /// Must be called with all GC object borrows released, since GC may collect
    /// objects whose reference counts drop to zero during trial deletion.
    /// Host-provided functions that allocate or iterate over potentially large
    /// structures should use this.
    pub fn check_work_gc(&mut self) -> Result<'v, 's, ()> {
        self.vm().check_work_gc(self)
    }

    /// Charge one unit of work, run GC if needed, and periodically yield.
    ///
    /// Does everything [`check_work_gc`](Self::check_work_gc) does, and once the strand
    /// has done a yield interval of work since it last suspended, suspends it once, so
    /// that its executor gets a turn and pending interrupts are observed even in code
    /// that would otherwise never suspend, as [`yield_now`](Self::yield_now) does. Inside
    /// [`sync`](Self::sync), where suspending is an error, it only charges the work.
    ///
    /// Host-provided functions that loop without bound in an async context, without
    /// calling Do code, should use this instead of `check_work_gc`.
    #[inline]
    pub async fn check_yield(&mut self) -> Result<'v, 's, ()> {
        let inner = self.inner;
        inner.vm.collect();
        let left = inner.work.get() - 1;
        if left > 0 || (inner.sync_depth.get() != 0 && left >= inner.vm.work_floor.get()) {
            inner.work.set(left);
            return Ok(());
        }
        if inner.sync_depth.get() != 0 {
            return Err(self.work_exhausted());
        }
        self.yield_now().await
    }

    /// Suspend once, so that the executor gets a turn, and raise any pending interrupt.
    ///
    /// Raises [`ErrorKind::Canceled`](crate::error::ErrorKind::Canceled),
    /// [`ErrorKind::TimedOut`](crate::error::ErrorKind::TimedOut) or
    /// [`ErrorKind::Abort`](crate::error::ErrorKind::Abort) if an unmasked interrupt is
    /// pending when the strand suspends or resumes. Inside [`sync`](Self::sync),
    /// suspending is an error. See
    /// [`Builder::yield_with`](crate::vm::Builder::yield_with) for how a host can
    /// replace the way a strand yields.
    ///
    /// Loops should use [`check_yield`](Self::check_yield), which yields only
    /// periodically.
    #[inline(never)]
    pub async fn yield_now(&mut self) -> Result<'v, 's, ()> {
        let inner = self.inner;
        let vm = inner.vm;
        // The hook only makes the future, so the borrow ends before it runs
        let fut = match vm.yield_hook.borrow().as_ref() {
            Some(hook) => hook(self),
            None => self.pin_future_call(async |_| {
                yield_now().await;
                Ok(())
            }),
        };
        let res = fut.await;
        // A hook may complete without suspending, so reset here too
        inner.work.set(YIELD_INTERVAL);
        res?;
        // A cause set while suspended lets the yield finish, so observe it here
        if inner
            .interrupt
            .borrow()
            .is_pending(inner.interrupt_mask.get())
        {
            return Err(inner.interrupt_error());
        }
        Ok(())
    }

    /// Exchange the strand's input with the value in `slot`.
    pub(crate) fn swap_input(&mut self, slot: &mut Slot<'v, '_>) {
        let inner = self.inner;
        // Safety: see the field
        self.swap(unsafe { inner.input.slot() }, slot)
    }

    /// Exchange the strand's output with the value in `slot`.
    pub(crate) fn swap_output(&mut self, slot: &mut Slot<'v, '_>) {
        let inner = self.inner;
        // Safety: see the field
        self.swap(unsafe { inner.output.slot() }, slot)
    }

    /// Take the strand's input and output, as a stream strand does on exit, and close
    /// both, ignoring errors. A reader of the output receives `error`, an error value
    /// and its backtrace object, once it has drained the output.
    pub(crate) async fn close_io(&mut self, error: Option<(&Value<'v>, &Value<'v>)>) {
        let strand = self;
        let close = Sym::well_known(sym::CLOSE);
        let backtrace_key = Sym::well_known(sym::BACKTRACE);
        with_slots!(strand, |mut io, mut out| {
            strand.store(&mut io, Singleton::Null);
            strand.swap_input(&mut io);
            if !io.is_nil() {
                let _ = method!(strand, &io, close, &mut out);
            }
            strand.store(&mut io, Singleton::Null);
            strand.swap_output(&mut io);
            if !io.is_nil() {
                let _ = match error {
                    Some((value, backtrace)) => {
                        method!(strand, &io, close, value, backtrace_key: backtrace, &mut out)
                    }
                    None => method!(strand, &io, close, &mut out),
                };
            }
        })
    }

    /// Get current iterator.
    #[inline]
    pub fn input(&mut self, mut out: impl Output<'v>) {
        self.input_inner(Slot::from_output(&mut out));
    }

    fn input_inner(&mut self, out: Slot<'v, '_>) {
        let inner = self.inner;
        // SAFETY: nothing writes the cell during the read, and the copy moves straight
        // into `out`
        self.store(out, unsafe { inner.input().as_ref().dup() });
    }

    /// Get current sink.
    #[inline]
    pub fn output(&mut self, mut out: impl Output<'v>) {
        self.output_inner(Slot::from_output(&mut out));
    }

    fn output_inner(&mut self, out: Slot<'v, '_>) {
        let inner = self.inner;
        // SAFETY: nothing writes the cell during the read, and the copy moves straight
        // into `out`
        self.store(out, unsafe { inner.output().as_ref().dup() });
    }

    /// Spawn a new strand scoped to this strand which executes `f`.
    /// If `interrupt` is [`Some`], it will be the interrupt token for the new strand,
    /// otherwise it gets a fresh token nested under [`Self::interrupt_token`], so
    /// canceling the new strand never cancels this one.
    pub async fn spawn_scoped<R>(
        &self,
        interrupt: Option<InterruptToken<'v>>,
        f: impl for<'ss> AsyncFnOnce(&mut Strand<'v, 'ss>) -> Result<'v, 'ss, R>,
    ) -> Result<'v, 's, R> {
        let interrupt = interrupt
            .unwrap_or_else(|| self.inner.interrupt.borrow().nested(InterruptMask::empty()));
        self.spawn_scoped_late(|| (interrupt, None), f).await
    }

    /// [`Self::spawn_scoped`] for a strand whose interrupt token and handle cell
    /// are settled only when it first runs: `start` is called on first poll, as the
    /// strand is linked. A cell it returns is attached to the new strand, so a
    /// handle made before the strand existed observes it.
    pub(crate) async fn spawn_scoped_late<R>(
        &self,
        start: impl FnOnce() -> (InterruptToken<'v>, Option<Rc<StrandCell>>),
        f: impl for<'ss> AsyncFnOnce(&mut Strand<'v, 'ss>) -> Result<'v, 'ss, R>,
    ) -> Result<'v, 's, R> {
        let (interrupt, cell) = start();
        // Safety: linked into the leader's group below, before anything can collect
        let strand = unsafe { StrandInner::derived(self, Some(interrupt), InheritKind::Scoped) };
        // Safety: strand is at a stable address (async fn generator state is heap-allocated)
        // and the leader's StrandGroup outlives this scoped strand.
        unsafe { strand.init_group_member(self.inner) };
        if let Some(cell) = cell {
            cell.attach(&strand);
            strand.cell.set(cell).ok().expect("strand cell already set");
        }
        let root = frame::Boundary {
            parent: Some(self.fp),
        };
        // Seed `sp` with the boundary so a suspended walk can reach it.  The GC
        // stops at boundaries.
        strand
            .sp
            .set(Some(frame::Ptr::Boundary(NonNull::from_ref(&root))));
        // Safety: `root` outlives the handle
        let mut strand = unsafe { Strand::from_root(&strand, &root) };
        f(&mut strand)
            .await
            .map_err(|e| e.migrate(&mut strand, self.inner))
    }

    /// Spawn a background strand that runs `f` and returns a `Handle`.
    ///
    /// The background strand runs independently of the spawning strand and is managed
    /// by the VM's event loop. The returned `Handle` can be used to join, cancel,
    /// or check completion of the background strand.
    ///
    /// `arg` is an arbitrary GC value handed to `f` as its second parameter and kept
    /// rooted for the lifetime of the background strand (so it stays alive even before
    /// `f` starts running, e.g. while the future is queued in the spawn channel). Most
    /// callers pass a Do callable here and invoke it with `call!` inside `f`, but `f` is
    /// free to do anything with `arg` (or ignore it) — it's a plain Rust `AsyncFnOnce`,
    /// not hard-coded to a single call convention. `f` writes its result into `out`,
    /// exactly like the receiver of `call!`.
    ///
    /// If `stream` is `Some((strand_input, strand_output))`, the strand's input and output
    /// iterators are set to those values before `f` runs, and both are closed when
    /// `f` returns (regardless of success or failure).
    ///
    /// The strand's `Task` handle is written to `out`.
    ///
    /// Returns an error if the main strand has finished (the VM is shutting down).
    pub(crate) fn spawn_background_raw<F>(
        &mut self,
        arg: impl Input<'v>,
        interrupt: InterruptToken<'v>,
        stream: Option<(&Value<'v>, &Value<'v>)>,
        mut out: impl Output<'v>,
        f: F,
    ) -> Result<'v, 's, ()>
    where
        F: for<'ss> AsyncFnOnce(
                &mut Strand<'v, 'ss>,
                &Value<'v>,
                Slot<'v, '_>,
            ) -> Result<'v, 'ss, ()>
            + 'v,
    {
        let close_on_exit = stream.is_some();
        let vm = self.vm();
        if vm.draining.get() || vm.spawn_tx.borrow().is_none() {
            return Err(Error::runtime(self, "cannot spawn: VM is shutting down"));
        }

        // Create StrandInner
        // Safety: not upheld yet; see the FIXME below, which covers these copies too
        let inner =
            unsafe { StrandInner::derived(self, Some(interrupt.clone()), InheritKind::Background) };
        inner.call_depth.set(0);

        // The cell stays unattached until first poll, when `inner` reaches its
        // final address inside the pinned future.
        let cell = StrandCell::new(vm);

        // Create the `Task` handle, and a weak ref to it for the future (doesn't
        // participate in cycles)
        let mut out = Slot::from_output(&mut out);
        let ty = vm.builtin_types().strand_handle;
        ty.create(
            self,
            Handle::new(cell.clone(), interrupt),
            Slot::reborrow(&mut out),
        );
        let weak_handle = GcObj::downgrade(out.downcast_ref(ty).expect("strand handle"));

        // Until first poll nothing scans `inner`, so the start value and stream
        // endpoints wait in `pending`, rooted by an arena scan, and move into `inner`
        // once it is linked into the VM ring. `inner.start` then keeps `arg` rooted (via
        // `scan_stack`) for as long as the strand exists.
        //
        // FIXME: the state `derived` copied above is still loose until first poll (sound
        // only under refcounting).
        let pending = Rc::new(<[ValueCell<'v>; 3]>::default());
        let pending_scan = {
            let pending = pending.clone();
            // SAFETY: visits each pending cell, which holds every reference it owns
            unsafe {
                vm.arena()
                    .scan(move |visit| pending.iter().try_for_each(|cell| cell.accept(visit)))
            }
        };
        // SAFETY: the cells are distinct, and nothing else reaches them before the
        // future takes them over
        let [mut start, mut input, mut output] =
            pending.each_ref().map(|cell| unsafe { cell.slot() });
        self.store(&mut start, arg);
        // Set strand-side I/O if this is a stream strand
        if let Some((recv, send)) = stream {
            self.store(&mut input, recv);
            self.store(&mut output, send);
        }

        // Create the background strand future
        //
        // `inner` is captured by value: nothing links to it before first poll, so
        // moving it is safe.  It drops when the future completes (or is dropped),
        // clearing the cell and unlinking it from the VM ring.
        let future = Box::pin(async move {
            // Safety (here and below): the future is pinned, so `inner` is at a
            // stable address from now on
            inner
                .cell
                .set(cell.clone())
                .ok()
                .expect("strand cell already set");
            cell.attach(&inner);
            drop(cell);
            let root = frame::Boundary { parent: None };
            // Initialize as group leader
            let group = StrandGroup::new();
            let _guard = unsafe { inner.init_group_leader(&group) };
            unsafe { inner.link_top_level() };
            let _sp = unsafe { inner.push_sp(frame::Ptr::Boundary(NonNull::from_ref(&root))) };
            // Safety: `root` outlives `strand`
            let mut strand = unsafe { Strand::from_root(&inner, &root) };
            // `inner` is scanned from here on: take over the pending values
            {
                // SAFETY: the future owns `inner`, and no other slot over `pending` lives
                let [mut start, mut input, mut output] =
                    pending.each_ref().map(|cell| unsafe { cell.slot() });
                strand.swap(unsafe { inner.start.slot() }, &mut start);
                // Without a stream the strand keeps the channels `derived` copied
                if close_on_exit {
                    strand.swap_input(&mut input);
                    strand.swap_output(&mut output);
                }
            }
            drop(pending_scan);
            drop(pending);

            with_slots!(strand, |mut out, mut poison_err, mut poison_bt| {
                let result = strand
                    .pin_future_call(async |strand| {
                        // SAFETY: nothing writes the start value once the strand runs
                        f(
                            strand,
                            unsafe { inner.start.as_ref() },
                            Slot::reborrow(&mut out),
                        )
                        .await
                    })
                    .await;
                // The error, if any, is rooted in slots across the close calls below
                let poisoned = match result {
                    Ok(()) => false,
                    Err(mut e) => {
                        assert!(
                            e.as_nl_branch().is_none(),
                            "non-local jumps cannot escape a strand"
                        );
                        e.get_value(strand, &mut poison_err);
                        e.backtrace_object(strand, Slot::reborrow(&mut poison_bt));
                        true
                    }
                };

                // Store result in Handle via weak reference
                if let Some(handle) = weak_handle.upgrade() {
                    // SAFETY: a transient pin; completing cannot collect
                    let handle = unsafe { handle.pin_unchecked() };
                    let mut handle = handle
                        .borrow_mut()
                        .expect("strand handle had outstanding borrow");
                    if poisoned {
                        handle.complete_err(&poison_err, &poison_bt);
                    } else {
                        handle.complete_ok(&out);
                    }
                }

                if close_on_exit {
                    let error = poisoned.then_some((&*poison_err, &*poison_bt));
                    strand.close_io(error).await;
                }
            })
        });

        // Send future through spawn channel, checked above
        vm.spawn_tx
            .borrow()
            .as_ref()
            .expect("spawn channel checked")
            .unbounded_send(future)
            .expect("spawn channel closed");
        Ok(())
    }

    /// Spawn a background strand that runs `f`, independent of this strand and managed
    /// by the VM's event loop.
    ///
    /// `arg` is an arbitrary value handed to `f` as its second parameter and kept rooted
    /// for the lifetime of the background strand (so it stays alive even before `f` starts
    /// running).
    ///
    /// The resulting handle is written to `out` — store it somewhere reachable (e.g. a
    /// [`Slot`] your extension owns) to keep the background strand rooted; it is a full
    /// `strand.Task` handle with `join`/`cancel`/`wait` operations.
    ///
    /// Returns an error if the VM is shutting down.
    ///
    /// `interrupt` defaults (when `None`) to a fresh token.
    pub fn spawn_background<F>(
        &mut self,
        arg: impl Input<'v>,
        interrupt: Option<&InterruptToken<'v>>,
        mut out: impl Output<'v>,
        f: F,
    ) -> Result<'v, 's, ()>
    where
        F: for<'ss> AsyncFnOnce(
                &mut Strand<'v, 'ss>,
                &Value<'v>,
                Slot<'v, '_>,
            ) -> Result<'v, 'ss, ()>
            + 'v,
    {
        let interrupt = interrupt
            .map(|t| t.nested(InterruptMask::empty()))
            .unwrap_or_else(InterruptToken::new);
        self.spawn_background_raw(arg, interrupt, None, &mut out, f)
    }

    /// Get the interrupt token for this strand
    pub fn interrupt_token(&self) -> InterruptToken<'v> {
        self.inner.interrupt.borrow().clone()
    }

    /// Import a module, running the same import logic as used for Do `import` statements.
    /// See [`Builder::importer`](crate::vm::Builder::importer) for details.
    pub async fn import(&mut self, name: &str, mut out: impl Output<'v>) -> Result<'v, 's, ()> {
        self.inner
            .vm
            .import_raw(self, name, Slot::from_output(&mut out))
            .await
    }

    #[inline]
    pub(crate) fn pin_future_call<'b, R>(
        &'b mut self,
        f: impl for<'c> AsyncFnOnce(&'c mut Strand<'v, 's>) -> Result<'v, 's, R> + 'b,
    ) -> Pinned<'v, 's, 'b, R> {
        let inner = self.inner;
        Pinned {
            inner: unsafe { inner.arena.pin_future_unchecked(f(self)) },
            strand: inner,
            registration: None,
        }
    }

    /// Run `f` to completion without suspending.
    ///
    /// The future must not suspend: if it tries, it fails with an error.
    /// [`check_yield`](Self::check_yield) doesn't yield here. Work in the span counts
    /// against the strand's [work budget](crate::vm::Builder::work_budget) like any
    /// other work that can't suspend: once it is spent, every further work check
    /// raises until the strand next suspends.
    pub fn sync<R>(
        &mut self,
        f: impl AsyncFnOnce(&mut Strand<'v, 's>) -> Result<'v, 's, R>,
    ) -> Result<'v, 's, R> {
        use std::task::{Context, RawWaker, RawWakerVTable};

        // No-op waker: the future must complete in a single poll because
        // `Pinned::poll` turns any `Pending` into `Ready(Err(...))` when
        // `sync_depth != 0`.
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);

        let inner = self.inner;
        inner.sync_depth.update(|x| x.strict_add(1));
        // Scope `fut` so it's dropped before we update sync_depth below.
        let Poll::Ready(res) = Pin::new(&mut self.pin_future_call(f)).poll(&mut cx) else {
            unreachable!("future suspended inside sync context")
        };
        inner.sync_depth.update(|x| x - 1);
        res
    }

    pub(crate) fn builtin_types(&self) -> &'v BuiltinTypes<'v> {
        self.vm().builtin_types()
    }

    pub(crate) fn singletons(&self) -> &'v Singletons<'v> {
        self.vm().singletons()
    }
}

impl<'v, 'a> Deref for Strand<'v, 'a> {
    type Target = Vm<'v>;

    fn deref(&self) -> &Self::Target {
        self.inner.vm()
    }
}

impl<'v, 'a> AsRef<Vm<'v>> for Strand<'v, 'a> {
    fn as_ref(&self) -> &Vm<'v> {
        self
    }
}

impl<'v, 'a> Alloc<'v> for Strand<'v, 'a> {
    fn alloc_vm(&mut self, _: crate::vm::private::Sealed) -> &'v Vm<'v> {
        self.vm()
    }
}

/// Run a block with the strand-local iterator and sink redirected.
///
/// Invoke as:
///
/// ```rust,no_run
/// # use dolang_runtime::{redirect, strand::Strand, value::{Singleton, Value}};
/// # async fn example<'v, 's>(
/// #     strand: &mut Strand<'v, 's>,
/// #     sink: &Value<'v>,
/// #     input: Option<&Value<'v>>,
/// # ) -> dolang_runtime::error::Result<'v, 's, ()> {
/// redirect!(strand, input: Singleton::Null, output: sink, {
///     Ok(())
/// })?;
/// redirect!(strand, ?input: input, {
///     Ok(())
/// })
/// # }
/// ```
///
/// - `input: x` and `output: x` replace the iterator and the sink with `x`, which can be
///   anything that implements [`Input`].
/// - `?input: x` and `?output: x` take an [`Option`] of one, and leave the channel alone
///   when it is `None`.
/// - Either channel can be left out, but `input` comes before `output`.
///
/// `strand` names both the strand being redirected and, inside the body, the redirected
/// one, as for [`with_slots!`](crate::with_slots). The body runs inline, as for
/// `with_slots!`. The iterator and sink are restored when the body finishes, including
/// when it leaves by `?` or `return`, or the enclosing future is dropped.
#[macro_export]
macro_rules! redirect {
    (@out $strand:ident, $input:expr, output: $output:expr, $body:expr $(,)?) => {
        $crate::redirect!(@emit $strand, $input, ::core::option::Option::Some($output), $body)
    };
    (@out $strand:ident, $input:expr, ?output: $output:expr, $body:expr $(,)?) => {
        $crate::redirect!(@emit $strand, $input, $output, $body)
    };
    (@out $strand:ident, $input:expr, $body:expr $(,)?) => {
        $crate::redirect!(
            @emit $strand,
            $input,
            ::core::option::Option::<$crate::value::Singleton>::None,
            $body
        )
    };
    (@emit $strand:ident, $input:expr, $output:expr, $body:expr) => {{
        let input = $input;
        let output = $output;
        $crate::with_slots!($strand, |saved_input, saved_output| {
            let mut guard = $crate::strand::RedirectGuard::new(
                &mut *$strand,
                input,
                output,
                [saved_input, saved_output],
            );
            let $strand = &mut *guard;
            $body
        })
    }};
    ($strand:ident, input: $input:expr, $($rest:tt)+) => {
        $crate::redirect!(@out $strand, ::core::option::Option::Some($input), $($rest)+)
    };
    ($strand:ident, ?input: $input:expr, $($rest:tt)+) => {
        $crate::redirect!(@out $strand, $input, $($rest)+)
    };
    ($strand:ident, $($rest:tt)+) => {
        $crate::redirect!(
            @out $strand,
            ::core::option::Option::<$crate::value::Singleton>::None,
            $($rest)+
        )
    };
}

/// A strand with its iterator and sink redirected, which restores them when dropped.
///
/// This backs [`redirect!`](crate::redirect).
#[doc(hidden)]
pub struct RedirectGuard<'v, 'a, 's> {
    strand: &'a mut Strand<'v, 's>,
    input: Option<Slot<'v, 'a>>,
    output: Option<Slot<'v, 'a>>,
}

impl<'v, 'a, 's> RedirectGuard<'v, 'a, 's> {
    /// Replace the channels that are given, keeping the old values to restore.
    ///
    /// Each new value is written into its slot of `saved`, then exchanged with the
    /// strand's channel, so the slot holds the old value until the guard drops. Both
    /// values stay rooted throughout.
    #[inline]
    pub fn new(
        strand: &'a mut Strand<'v, 's>,
        input: Option<impl Input<'v>>,
        output: Option<impl Input<'v>>,
        saved: [Slot<'v, 'a>; 2],
    ) -> Self {
        let [mut saved_input, mut saved_output] = saved;
        let input = input.map(|input| {
            strand.store(&mut saved_input, input);
            strand.swap_input(&mut saved_input);
            saved_input
        });
        let output = output.map(|output| {
            strand.store(&mut saved_output, output);
            strand.swap_output(&mut saved_output);
            saved_output
        });
        Self {
            strand,
            input,
            output,
        }
    }
}

impl<'v, 's> Deref for RedirectGuard<'v, '_, 's> {
    type Target = Strand<'v, 's>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.strand
    }
}

impl<'v, 's> DerefMut for RedirectGuard<'v, '_, 's> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.strand
    }
}

impl Drop for RedirectGuard<'_, '_, '_> {
    fn drop(&mut self) {
        if let Some(input) = &mut self.input {
            self.strand.swap_input(input);
        }
        if let Some(output) = &mut self.output {
            self.strand.swap_output(output);
        }
    }
}

#[cfg(test)]
mod interrupt_tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Wake, Waker},
    };

    use super::{InterruptMask, InterruptToken};

    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn counter_waker() -> (Arc<Counter>, Waker) {
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        (counter.clone(), counter.into())
    }

    #[test]
    fn nested_tokens_filter_initial_and_subsequent_causes() {
        let parent = InterruptToken::new();
        parent.timeout();
        let filtered = parent.nested(InterruptMask::TIMED_OUT);
        let inherited = parent.nested(InterruptMask::empty());
        assert!(!filtered.is_timed_out());
        assert!(inherited.is_timed_out());

        let parent = InterruptToken::new();
        let filtered = parent.nested(InterruptMask::CANCELED);
        let inherited = parent.nested(InterruptMask::empty());
        parent.cancel();
        assert!(!filtered.is_canceled());
        assert!(inherited.is_canceled());
    }

    #[test]
    fn masked_registration_remains_for_another_cause() {
        let token = InterruptToken::new();
        let (counter, waker) = counter_waker();
        assert!(token.register(&waker, InterruptMask::TIMED_OUT).is_some());
        token.timeout();
        assert_eq!(counter.0.load(Ordering::Relaxed), 0);
        token.cancel();
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn registration_rejects_pending_unmasked_cause() {
        let token = InterruptToken::new();
        token.timeout();
        let (_, waker) = counter_waker();
        assert!(token.register(&waker, InterruptMask::empty()).is_none());
        assert!(token.register(&waker, InterruptMask::TIMED_OUT).is_some());
    }

    #[test]
    fn filtered_child_can_be_interrupted_directly() {
        let parent = InterruptToken::new();
        let child = parent.nested(InterruptMask::TIMED_OUT);
        parent.timeout();
        assert!(!child.is_timed_out());
        child.timeout();
        assert!(child.is_timed_out());
    }

    #[test]
    fn abort_passes_filters_for_other_causes() {
        let parent = InterruptToken::new();
        let before = parent.nested(InterruptMask::DO);
        let blocked = parent.nested(InterruptMask::ABORTED);
        parent.abort();
        let after = parent.nested(InterruptMask::DO);
        assert!(before.is_aborted());
        assert!(after.is_aborted());
        assert!(!blocked.is_aborted());
        assert!(!before.is_canceled());
    }

    #[test]
    fn abort_wakes_registrations_that_only_do_code_masks() {
        let token = InterruptToken::new();
        let (do_masked, do_waker) = counter_waker();
        let (native_masked, native_waker) = counter_waker();
        assert!(token.register(&do_waker, InterruptMask::DO).is_some());
        assert!(
            token
                .register(&native_waker, InterruptMask::all())
                .is_some()
        );
        token.abort();
        assert_eq!(do_masked.0.load(Ordering::Relaxed), 1);
        assert_eq!(native_masked.0.load(Ordering::Relaxed), 0);
        assert!(token.register(&do_waker, InterruptMask::DO).is_none());
        assert!(token.register(&do_waker, InterruptMask::all()).is_some());
    }
}

#[cfg(test)]
mod yield_tests {
    use std::{future::poll_fn, pin::pin, task::Poll};

    use super::{InterruptMask, Strand, YIELD_INTERVAL};
    use crate::{
        error::ErrorKind,
        test_support::{with_builder, with_vm},
        value::Slot,
    };

    const BUDGET: u32 = 100;
    /// Work checks that pass between two suspensions with [`BUDGET`]
    const ALLOWED: u32 = YIELD_INTERVAL as u32 + BUDGET;

    /// Run `body` in a VM with a work budget of [`BUDGET`].
    fn with_budget<R: 'static>(
        body: impl for<'v, 's, 'b> AsyncFnOnce(&mut Strand<'v, 's>, [Slot<'v, 'b>; 0]) -> R + 'static,
    ) -> R {
        with_builder(async move |vm| {
            vm.work_budget(BUDGET);
            vm.enter_with_slots::<0, _>(body).await
        })
    }

    /// Await `fut`, and whether it suspended.
    async fn suspends<T>(fut: impl Future<Output = T>) -> (T, bool) {
        let mut fut = pin!(fut);
        let mut pending = false;
        let res = poll_fn(|cx| {
            let res = fut.as_mut().poll(cx);
            pending |= res.is_pending();
            res
        })
        .await;
        (res, pending)
    }

    /// Make work checks until one raises, and the number that passed.
    fn exhaust(strand: &mut Strand<'_, '_>) -> u32 {
        let mut passed = 0;
        while strand.check_work().is_ok() {
            passed += 1;
        }
        passed
    }

    #[test]
    fn work_checks_bring_the_next_yield_forward() {
        with_vm(async |strand, []| {
            for _ in 1..YIELD_INTERVAL {
                strand.check_work().unwrap();
            }
            let (res, pending) = suspends(strand.check_yield()).await;
            assert!(res.is_ok());
            assert!(pending);
        })
    }

    #[test]
    fn sync_span_raises_once_the_budget_is_spent() {
        with_budget(async |strand, []| {
            let res = strand.sync(async |strand| {
                let mut passed = 0;
                strand.sync(async |strand| {
                    for _ in 0..YIELD_INTERVAL {
                        strand.check_yield().await?;
                        passed += 1;
                    }
                    Ok(())
                })?;
                while strand.check_yield().await.is_ok() {
                    passed += 1;
                }
                // Catching the error doesn't buy more work
                assert!(strand.check_work().is_err());
                Ok(passed)
            });
            assert_eq!(res.ok(), Some(ALLOWED));
        })
    }

    #[test]
    fn deficit_outside_sync_lasts_until_a_yield() {
        with_budget(async |strand, []| {
            assert_eq!(exhaust(strand), ALLOWED);
            assert!(strand.check_work().is_err());
            let (res, pending) = suspends(strand.check_yield()).await;
            assert!(res.is_ok());
            assert!(pending);
            assert_eq!(exhaust(strand), ALLOWED);
        })
    }

    #[test]
    fn any_suspension_resets_the_count() {
        with_budget(async |strand, []| {
            assert_eq!(exhaust(strand), ALLOWED);
            let fut = strand.pin_future_call(async |_| {
                super::yield_now().await;
                Ok(())
            });
            let (res, pending) = suspends(fut).await;
            assert!(res.is_ok());
            assert!(pending);
            assert_eq!(exhaust(strand), ALLOWED);
        })
    }

    #[test]
    fn yield_hook_that_returns_at_once_resets_the_count() {
        with_builder(async |vm| {
            vm.work_budget(BUDGET).yield_with(|_| async {});
            vm.enter_with_slots::<0, _>(async |strand, []| {
                assert_eq!(exhaust(strand), ALLOWED);
                let (res, pending) = suspends(strand.check_yield()).await;
                assert!(res.is_ok());
                assert!(!pending);
                assert_eq!(exhaust(strand), ALLOWED);
            })
            .await
        })
    }

    #[test]
    fn bulk_charge_counts_as_many_checks() {
        with_budget(async |strand, []| {
            assert!(strand.charge(ALLOWED + 1).is_err());
            assert!(strand.charge(u32::MAX).is_err());
            strand.charge(ALLOWED - 1).unwrap();
            strand.check_work().unwrap();
            assert!(strand.check_work().is_err());
        })
    }

    #[test]
    fn check_yield_suspends_once_per_interval_outside_sync() {
        with_vm(async |strand, []| {
            let mut pending = 0;
            for _ in 0..YIELD_INTERVAL * 3 {
                let mut check = pin!(strand.check_yield());
                let res = poll_fn(|cx| {
                    let res = check.as_mut().poll(cx);
                    if res.is_pending() {
                        pending += 1;
                    }
                    res
                })
                .await;
                assert!(res.is_ok());
            }
            assert_eq!(pending, 3);
            // A yield in a sync span would fail
            let res = strand.sync(async |strand| {
                for _ in 0..YIELD_INTERVAL * 2 {
                    strand.check_yield().await?;
                }
                Ok(())
            });
            assert!(res.is_ok());
        })
    }

    #[test]
    fn yield_now_raises_pending_interrupt_at_once() {
        with_vm(async |strand, []| {
            assert!(strand.yield_now().await.is_ok());
            strand.interrupt_token().cancel();
            let kind = strand.yield_now().await.map_err(|e| e.kind());
            assert_eq!(kind, Err(ErrorKind::Canceled));
        })
    }

    #[test]
    fn check_yield_raises_pending_interrupt_only_at_a_yield() {
        with_vm(async |strand, []| {
            strand.interrupt_token().cancel();
            for _ in 1..YIELD_INTERVAL {
                assert!(strand.check_yield().await.is_ok());
            }
            let kind = strand.check_yield().await.map_err(|e| e.kind());
            assert_eq!(kind, Err(ErrorKind::Canceled));
        })
    }

    #[test]
    fn check_yield_observes_interrupt_set_while_suspended() {
        with_vm(async |strand, []| {
            for _ in 1..YIELD_INTERVAL {
                assert!(strand.check_yield().await.is_ok());
            }
            let token = strand.interrupt_token();
            let mut check = pin!(strand.check_yield());
            let mut polls = 0;
            let kind = poll_fn(|cx| {
                polls += 1;
                match check.as_mut().poll(cx) {
                    Poll::Pending => {
                        token.cancel();
                        Poll::Pending
                    }
                    Poll::Ready(res) => Poll::Ready(res.map_err(|e| e.kind())),
                }
            })
            .await;
            assert_eq!(polls, 2);
            assert_eq!(kind, Err(ErrorKind::Canceled));
        })
    }

    #[test]
    fn check_yield_raises_abort_despite_do_mask() {
        with_vm(async |strand, []| {
            strand.interrupt_token().abort();
            let kind = with_interrupt_mask!(strand, InterruptMask::DO, {
                let mut res = Ok(());
                for _ in 0..YIELD_INTERVAL {
                    res = strand.check_yield().await;
                }
                res.map_err(|e| e.kind())
            });
            assert_eq!(kind, Err(ErrorKind::Abort));
            // Native code can still mask it
            with_interrupt_mask!(strand, InterruptMask::all(), {
                for _ in 0..YIELD_INTERVAL {
                    assert!(strand.check_yield().await.is_ok());
                }
            });
        })
    }
}

#[cfg(test)]
mod scan_tests {
    use std::{future, ops::ControlFlow, pin::pin, ptr::NonNull};

    use super::{Error, InterruptMask, ScanScope, Strand};
    use crate::{
        gc::arena::Header,
        object::tuple,
        test_support::with_vm,
        value::{Slot, Value},
    };

    /// Headers visited by scanning `strand`'s stack.
    fn scanned(strand: &Strand<'_, '_>) -> Vec<NonNull<Header>> {
        let mut out = Vec::new();
        let mut visit = |header| {
            out.push(header);
            ControlFlow::Continue(())
        };
        // Safety: the frame chain is live while the strand runs
        let _ = unsafe { strand.inner.scan_stack(&mut visit) };
        out
    }

    /// The header of `value`, if it is on the heap.
    fn heap_header(value: &Value<'_>) -> Option<NonNull<Header>> {
        let mut out = None;
        let _ = value.accept(&mut |header| {
            out = Some(header);
            ControlFlow::Continue(())
        });
        out
    }

    /// The header of a heap value.
    fn header(value: &Value<'_>) -> NonNull<Header> {
        heap_header(value).expect("heap value")
    }

    /// Take a fresh one-element tuple out of `slot`, leaving the slot nil.
    fn make_tuple<'v>(strand: &mut Strand<'v, '_>, mut slot: Slot<'v, '_>) -> Value<'v> {
        let item = Value::from_i16(1);
        tuple::create(strand, [item], Slot::reborrow(&mut slot));
        // SAFETY: the test only inspects the tuple's header
        unsafe { slot.take(strand) }
    }

    #[test]
    fn scan_frame_visits_its_data_only_while_entered() {
        with_vm(async |strand, [tmp]| {
            let held = make_tuple(strand, tmp);
            let target = header(&held);
            assert!(!scanned(strand).contains(&target));
            {
                let mut scope = ScanScope::new(strand, &held, |held, visitor| held.accept(visitor));
                // Safety: `held` owns one reference, which the frame visits; the scope is a
                // local that nothing moves or forgets
                let (strand, _) = unsafe { scope.enter() };
                assert!(scanned(strand).contains(&target));
            }
            assert!(!scanned(strand).contains(&target));
        });
    }

    #[test]
    fn dropped_scopes_restore_strand_state() {
        with_vm(async |strand, [tmp]| {
            let sink = make_tuple(strand, tmp);
            let mask = strand.interrupt_mask();
            let output = heap_header(unsafe { strand.inner.output().as_ref() });
            let mut rooted = None;
            {
                let mut body = pin!(async {
                    with_interrupt_mask!(strand, InterruptMask::all(), {
                        with_slots!(strand, |mut inner| {
                            let item = Value::from_i16(2);
                            tuple::create(strand, [item], Slot::reborrow(&mut inner));
                            rooted = Some(header(&inner));
                            redirect!(strand, output: &sink, {
                                assert_eq!(strand.interrupt_mask(), InterruptMask::all());
                                assert_eq!(
                                    heap_header(unsafe { strand.inner.output().as_ref() }),
                                    Some(header(&sink))
                                );
                                future::pending::<()>().await;
                                Ok::<_, Error<'_, '_>>(())
                            })
                        })
                    })
                });
                assert!(futures::poll!(body.as_mut()).is_pending());
            }
            assert_eq!(strand.interrupt_mask(), mask);
            assert_eq!(
                heap_header(unsafe { strand.inner.output().as_ref() }),
                output
            );
            assert!(!scanned(strand).contains(&rooted.unwrap()));
        });
    }

    #[test]
    fn scan_frame_visits_across_await_and_nested_slots() {
        with_vm(async |strand, [tmp]| {
            let held = make_tuple(strand, tmp);
            let target = header(&held);
            {
                let mut scope = ScanScope::new(strand, &held, |held, visitor| held.accept(visitor));
                // Safety: `held` owns one reference, which the frame visits; the scope is a
                // local that nothing moves or forgets
                let (strand, _) = unsafe { scope.enter() };
                with_slots!(strand, |mut inner| {
                    let item = Value::from_i16(2);
                    tuple::create(strand, [item], Slot::reborrow(&mut inner));
                    let slot_target = header(&inner);
                    futures::future::ready(()).await;
                    let seen = scanned(strand);
                    assert!(seen.contains(&target));
                    assert!(seen.contains(&slot_target));
                })
            }
            assert!(!scanned(strand).contains(&target));
        });
    }
}

#[cfg(test)]
mod constructor_tests {
    use crate::{
        call,
        error::Result,
        strand::Strand,
        sym::{self, Sym},
        test_support::with_vm,
        unpack,
        value::{Slot, Value},
        vm::AllocExt,
    };

    fn text<'v>(strand: &Strand<'v, '_>, value: &Value<'v>) -> String {
        String::from(value.as_str(strand.vm()).expect("a string"))
    }

    #[test]
    fn tuple_keeps_item_order() {
        with_vm(async |strand, [mut out, mut item]| {
            strand.tuple(["a", "b", "c"], Slot::reborrow(&mut out));
            let tuple = out.as_tuple(strand).expect("a tuple");
            assert_eq!(tuple.len(), 3);
            for (index, expected) in ["a", "b", "c"].into_iter().enumerate() {
                assert!(tuple.get(strand, index, Slot::reborrow(&mut item)).unwrap());
                assert_eq!(text(strand, &item), expected);
            }
        });
    }

    #[test]
    fn tuple_with_builds_each_item() {
        with_vm(async |strand, [mut out, mut item]| {
            let names = ["a", "b", "c"];
            let built = strand.tuple_with(
                names.len(),
                |strand, index, slot| {
                    strand.store(slot, names[index]);
                    Ok(())
                },
                Slot::reborrow(&mut out),
            );
            assert!(built.is_ok());
            let tuple = out.as_tuple(strand).expect("a tuple");
            assert_eq!(tuple.len(), 3);
            for (index, expected) in names.into_iter().enumerate() {
                assert!(tuple.get(strand, index, Slot::reborrow(&mut item)).unwrap());
                assert_eq!(text(strand, &item), expected);
            }
        });
    }

    #[test]
    #[should_panic(expected = "tuple items more than their length")]
    fn tuple_rejects_extra_items() {
        struct Lying(std::vec::IntoIter<i64>);
        impl Iterator for Lying {
            type Item = i64;
            fn next(&mut self) -> Option<i64> {
                self.0.next()
            }
        }
        impl ExactSizeIterator for Lying {
            fn len(&self) -> usize {
                1
            }
        }
        with_vm(async |strand, [out]| {
            strand.tuple(Lying(vec![1, 2].into_iter()), out);
        });
    }

    #[test]
    fn call_restores_a_moved_slot_argument() {
        with_vm(async |strand, [mut func, mut arg, mut result]| {
            strand.native_function(
                async |strand: &mut Strand<'_, '_>, args, out| -> Result<'_, '_, ()> {
                    unpack!(strand, args => value);
                    strand.store(out, &value);
                    Ok(())
                },
                Slot::reborrow(&mut func),
            );
            strand.store(Slot::reborrow(&mut arg), "kept");
            call!(strand, &func, &mut arg, Slot::reborrow(&mut result)).unwrap();
            assert_eq!(text(strand, &result), "kept");
            assert_eq!(text(strand, &arg), "kept");
        });
    }

    #[test]
    fn output_set_moves_a_slot_input() {
        with_vm(async |strand, [mut from, mut to]| {
            strand.store(Slot::reborrow(&mut from), "moved");
            strand.store(Slot::reborrow(&mut to), &mut from);
            assert_eq!(text(strand, &to), "moved");
            assert!(from.is_nil());
        });
    }

    #[test]
    fn bound_function_receives_its_bound_value() {
        with_vm(async |strand, [mut func, mut result]| {
            strand.bound_function(
                async |strand: &mut Strand<'_, '_>, bound: &Value<'_>, _args, out| {
                    strand.store(out, bound);
                    Ok(())
                },
                "bound",
                Slot::reborrow(&mut func),
            );
            call!(strand, &func, Slot::reborrow(&mut result)).unwrap();
            assert_eq!(text(strand, &result), "bound");
        });
    }

    #[test]
    fn range_takes_both_ends() {
        with_vm(async |strand, [mut out, mut item]| {
            strand.range(1i64, 3i64, Slot::reborrow(&mut out));
            for (field, expected) in [(sym::START, 1i128), (sym::END, 3)] {
                out.get(strand, Sym::well_known(field), Slot::reborrow(&mut item))
                    .unwrap();
                assert_eq!(item.as_int(strand), Some(expected));
            }
        });
    }
}

#[cfg(test)]
mod slots_tests {
    use crate::{
        test_support::with_vm,
        value::{Slot, Value},
        vm::AllocExt,
    };

    // Long enough to live on the heap, so a collection would free it
    fn item(index: usize) -> String {
        format!("{index:04} pushed into a growable slot frame, kept alive")
    }

    fn text<'v>(strand: &crate::strand::Strand<'v, '_>, value: &Value<'v>) -> String {
        String::from(value.as_str(strand.vm()).expect("a string"))
    }

    #[test]
    fn pushed_slots_stay_rooted() {
        with_vm(async |strand, []| {
            with_slots_dynamic!(strand, 1, |mut slots| {
                strand.store(slots.at(0), item(0).as_str());
                // Many pushed slots live at once, across chunk boundaries and collections
                let mut pushed: Vec<Slot<'_, '_>> = Vec::new();
                for index in 1..40 {
                    pushed.push(slots.push());
                    strand.store(pushed.last_mut().unwrap(), item(index).as_str());
                    if index % 8 == 0 {
                        strand.vm().collect_full();
                    }
                }
                for (index, slot) in pushed.iter().enumerate() {
                    assert_eq!(text(strand, slot), item(index + 1));
                }
                drop(pushed);
                strand.vm().collect_full();

                assert_eq!(slots.len(), 40);
                let seen: Vec<_> = slots.iter_mut().map(|slot| text(strand, &slot)).collect();
                assert_eq!(seen, (0..40).map(item).collect::<Vec<_>>());
                let moved: Vec<_> = slots.into_iter().collect();
                assert_eq!(moved.len(), 40);
                assert_eq!(text(strand, &moved[39]), item(39));
            });
        });
    }
}
