use std::{
    cell::RefCell,
    future,
    hash::{DefaultHasher, Hash},
    mem,
    ops::ControlFlow,
    rc::Rc,
    task::Poll,
    task::Waker,
};

use crate::value::fmt::Format;

use crate::{
    arg::Args,
    error::{Error, Result, UnwindEntry},
    gc::{Collect, arena::Visit, with_pin},
    method,
    strand::{
        CellState, InterruptMask, InterruptToken, RawInfo, Strand, StrandCell, StrandInner,
        with_slots_dynamic,
    },
    sym::{self, Sym},
    unpack,
    value::{Output, Slot, TypeObject, Value},
    vm::{AllocExt, Vm},
    with_slots,
};

use super::{
    backtrace, iter,
    protocol::{GcObj, Protocol, Recv},
    tuple,
};

/// Result stored in a JoinHandle after a background strand completes.
pub(crate) enum Completion<'v> {
    Ok(Value<'v>),
    /// The error value and its `inspect.Backtrace` object.
    Err {
        value: Value<'v>,
        backtrace: Value<'v>,
    },
}

/// GC-managed handle for a background strand (`strand.Task`).
pub(crate) struct Handle<'v> {
    pub(crate) cell: Rc<StrandCell>,
    /// Whether `accept` scans the strand's stack; cleared by `clear`.
    traced: bool,
    pub(crate) interrupt: InterruptToken<'v>,
    pub(crate) result: Option<Completion<'v>>,
    pub(crate) wakers: Vec<Waker>,
    /// Whether an error result was delivered by `join` or a stream's iterator, or
    /// needs no delivery. A `strand.scope` re-raises the error of a task that exits
    /// unclaimed.
    pub(crate) claimed: bool,
}

impl<'v> Handle<'v> {
    pub(crate) fn new(cell: Rc<StrandCell>, interrupt: InterruptToken<'v>) -> Self {
        Self {
            cell,
            traced: true,
            interrupt,
            result: None,
            wakers: Vec::new(),
            claimed: false,
        }
    }

    /// A handle for a scoped strand. The strand's group scans its stack, so the
    /// handle doesn't, and dropping the handle doesn't cancel the strand.
    pub(crate) fn scoped(cell: Rc<StrandCell>, interrupt: InterruptToken<'v>) -> Self {
        let mut handle = Self::new(cell, interrupt);
        handle.traced = false;
        handle
    }

    /// Store the value of a background strand that succeeded and wake any joiner.
    pub(crate) fn complete_ok(&mut self, value: &Value<'v>) {
        // SAFETY: the value is duplicated straight into this scanned handle
        self.complete(Completion::Ok(unsafe { value.dup() }));
    }

    /// Store the error value and backtrace object of a background strand that failed
    /// and wake any joiner.
    pub(crate) fn complete_err(&mut self, value: &Value<'v>, backtrace: &Value<'v>) {
        // SAFETY: the values are duplicated straight into this scanned handle
        self.complete(unsafe {
            Completion::Err {
                value: value.dup(),
                backtrace: backtrace.dup(),
            }
        });
    }

    fn complete(&mut self, result: Completion<'v>) {
        self.result = Some(result);
        for waker in self.wakers.drain(..) {
            waker.wake();
        }
    }
}

unsafe impl<'v> Collect for Handle<'v> {
    const CYCLIC: bool = true;
    const STRAND: bool = true;
    type Annex = ();

    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        if let Some(Completion::Ok(v)) = &self.result {
            v.accept(visit)?;
        }
        if let Some(Completion::Err { value, backtrace }) = &self.result {
            value.accept(visit)?;
            backtrace.accept(visit)?;
        }

        // Scan the strand's stack (start value, frame chain, input/output).
        //
        // Until first poll the cell is unattached, so the queued `start` value
        // goes untraced.  Under refcounting that is conservative and therefore
        // sound; a tracing collector would have to root it until first poll.
        if self.traced
            && let Some(inner) = self.cell.get()
        {
            // Safety: the cell pointer is cleared before the strand goes away,
            // and collection never runs concurrently with the strand
            unsafe { inner.as_ref().scan_stack(visit)? };
        }
        ControlFlow::Continue(())
    }

    fn clear(&mut self) {
        // Stop tracing the strand and cancel it; it unwinds on its own.
        if mem::take(&mut self.traced) {
            self.interrupt.cancel();
        }
    }
}

impl<'v> Drop for Handle<'v> {
    fn drop(&mut self) {
        self.clear()
    }
}

async fn join_handle<'v, 's>(
    handle: &GcObj<'v, Handle<'v>>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    // Borrow only while polling so the handle remains collectable across suspension.
    future::poll_fn(|cx| {
        with_pin!(strand, handle, |handle| {
            let mut borrow = handle
                .borrow_mut()
                .ok_or_else(|| Error::concurrency(strand))?;
            if borrow.result.is_some() {
                return Poll::Ready(Ok(()));
            }
            borrow.wakers.push(cx.waker().clone());
            Poll::Pending
        })
    })
    .await?;
    with_pin!(strand, handle, |handle| {
        let mut borrow = handle
            .borrow_mut()
            .ok_or_else(|| Error::concurrency(strand))?;
        borrow.claimed = true;
        match borrow.result.as_ref().unwrap() {
            Completion::Ok(v) => {
                strand.store(out, v);
                Ok(())
            }
            Completion::Err { value, backtrace } => {
                Err(Error::from_value_backtrace(strand, value, backtrace).unwrap_or_else(|e| e))
            }
        }
    })
}

async fn wait_handle<'v, 's>(
    handle: &GcObj<'v, Handle<'v>>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, ()> {
    future::poll_fn(|cx| {
        with_pin!(strand, handle, |handle| {
            let mut borrow = handle
                .borrow_mut()
                .ok_or_else(|| Error::concurrency(strand))?;
            if borrow.result.is_some() {
                return Poll::Ready(Ok(()));
            }
            borrow.wakers.push(cx.waker().clone());
            Poll::Pending
        })
    })
    .await
}

impl<'v> Protocol<'v> for Handle<'v> {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "Task";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().task)
    }

    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let id = this.borrow(strand)?.cell.id();
        crate::fmt!(strand, w, "<strand.Task {id}>")
    }

    fn op_eq<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let cell = this.borrow(strand)?.cell.clone();
        cell_eq(strand, &cell, other, out)
    }

    fn op_hash<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        cell_hash(&this.borrow(strand)?.cell, hasher);
        Ok(())
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match method.tag() {
            sym::JOIN => {
                unpack!(strand, args =>);
                with_slots!(strand, |mut handle| {
                    strand.store(&mut handle, &this);
                    let handle = handle
                        .downcast_ref(strand.builtin_types().strand_handle)
                        .expect("strand handle");
                    join_handle(handle, strand, out).await
                })
            }
            sym::CANCEL => {
                unpack!(strand, args =>);
                let borrow = this.borrow(strand)?;
                borrow.interrupt.cancel();
                Ok(())
            }
            sym::WAIT => {
                unpack!(strand, args =>);
                with_slots!(strand, |mut handle| {
                    strand.store(&mut handle, &this);
                    let handle = handle
                        .downcast_ref(strand.builtin_types().strand_handle)
                        .expect("strand handle");
                    wait_handle(handle, strand).await
                })
            }
            sym::DONE | sym::ID => Err(field_not_method(strand, method)),
            tag if is_observe_method(tag) => {
                let cell = this.borrow(strand)?.cell.clone();
                observe_mcall(strand, &cell, method, args, out)
            }
            _ => Err(Error::field(strand, method)),
        }
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match field.tag() {
            sym::JOIN | sym::CANCEL | sym::WAIT => {
                super::BoundMethod::create(strand, &this, field, out);
                Ok(())
            }
            sym::DONE => {
                let done = this.borrow(strand)?.result.is_some();
                strand.store(out, done);
                Ok(())
            }
            sym::ID => {
                let id = this.borrow(strand)?.cell.id();
                strand.store(out, id);
                Ok(())
            }
            tag if is_observe_method(tag) => {
                super::BoundMethod::create(strand, &this, field, out);
                Ok(())
            }
            _ => Err(Error::field(strand, field)),
        }
    }
}

/// A background strand together with its caller-facing stream endpoints.
///
/// `input`/`output` are already [`StreamIter`]/[`StreamSink`]-wrapped (built
/// alongside the channels themselves, at construction time) rather than the
/// raw channel values, so that anything extracted from a `Stream` via
/// `op_iter`/`op_sink` keeps [`Handle`] GC-reachable even once the `Stream`
/// itself is no longer referenced (e.g. a `for` loop that discards the
/// original expression once it has extracted an iterator from it). A bare
/// channel value holds no reference back to the strand, so handing one out
/// directly used to let the strand get collected and canceled mid-iteration.
pub(crate) struct Stream<'v> {
    pub(crate) handle: GcObj<'v, Handle<'v>>,
    pub(crate) input: Value<'v>,
    pub(crate) output: Value<'v>,
}

unsafe impl<'v> crate::gc::ImmState for Stream<'v> {
    const CYCLIC: bool = true;
}

impl<'v> crate::gc::Annex for Stream<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.handle.accept(visit)?;
        self.input.accept(visit)?;
        self.output.accept(visit)
    }
}

pub(crate) type StreamObj<'v> = crate::gc::Imm<Stream<'v>>;

impl<'v> Stream<'v> {
    /// Closes the caller-facing endpoints, ignoring errors. The stream must stay
    /// rooted until this completes.
    async fn close(&self, strand: &mut Strand<'v, '_>) {
        let close = Sym::well_known(sym::CLOSE);
        with_slots!(strand, |mut tmp| {
            let _ = method!(strand, &self.input, close, &mut tmp);
            let _ = method!(strand, &self.output, close, &mut tmp);
        });
    }
}

/// Closes the caller-facing endpoints of `stream`, a `Stream` that stays rooted until
/// this completes, as joining it does.
pub(crate) async fn close_stream<'v>(strand: &mut Strand<'v, '_>, stream: &Value<'v>) {
    let stream = stream
        .downcast_ref(strand.builtin_types().stream)
        .expect("a stream");
    with_pin!(strand, stream, |stream| stream.get().close(strand).await)
}

/// Stores the [`Handle`] behind `task`, a `Task` or `Stream`, into `out`.
pub(crate) fn task_handle<'v>(strand: &mut Strand<'v, '_>, task: &Value<'v>, out: impl Output<'v>) {
    match task.downcast_ref(strand.builtin_types().stream) {
        Some(stream) => {
            with_pin!(strand, stream, |stream| strand
                .store(out, &stream.get().handle))
        }
        None => strand.store(out, task),
    }
}

/// Wraps the channel `Value` returned by `Stream::iter()`, additionally
/// keeping the background strand's [`Handle`] GC-reachable for as long as
/// the wrapper itself is reachable. See [`Stream`] for why this exists.
pub(crate) struct StreamIter<'v> {
    value: Value<'v>,
    root: GcObj<'v, Handle<'v>>,
}

impl<'v> StreamIter<'v> {
    pub(crate) fn new(value: Value<'v>, root: GcObj<'v, Handle<'v>>) -> Self {
        Self { value, root }
    }
}

unsafe impl<'v> Collect for StreamIter<'v> {
    const CYCLIC: bool = true;
    type Annex = ();

    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.value.accept(visit)?;
        self.root.accept(visit)
    }

    fn clear(&mut self) {
        self.value.clear();
    }
}

impl<'v> Protocol<'v> for StreamIter<'v> {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "StreamIter";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().input_iter);
    }

    async fn op_iter<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, &this);
        Ok(())
    }

    async fn op_next<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        with_slots!(strand, |mut value| {
            {
                let borrow = this.borrow(strand)?;
                strand.store(&mut value, &borrow.value);
            }
            let res = value.next(strand, out).await;
            // An error is the strand's own, unless this strand was interrupted
            if res.is_err() && !strand.interrupt_token().is_pending(InterruptMask::empty()) {
                let borrow = this.borrow(strand)?;
                with_pin!(strand, borrow.root, |handle| {
                    if let Some(mut handle) = handle.borrow_mut()
                        && let Some(Completion::Err { .. }) = handle.result
                    {
                        handle.claimed = true;
                    }
                });
            }
            res
        })
    }

    // `close` isn't part of the `Iter` surface (`iter::classify`), but the
    // channel underneath it has one, and `Stream::JOIN` (below) relies on
    // being able to call it on whatever it gets back from `iter`/`sink` to
    // release the channel promptly rather than waiting on the GC.
    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if field.tag() == sym::CLOSE {
            with_slots!(strand, |mut value| {
                {
                    let borrow = this.borrow(strand)?;
                    strand.store(&mut value, &borrow.value);
                }
                value.op_get(strand, field, out)
            })
        } else {
            iter::iter_get(strand, &this, field, out)
        }
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if method.tag() == sym::CLOSE {
            with_slots!(strand, |mut value| {
                {
                    let borrow = this.borrow(strand)?;
                    strand.store(&mut value, &borrow.value);
                }
                value.op_mcall(strand, method, args, out).await
            })
        } else {
            iter::iter_mcall(strand, &this, method, args, out).await
        }
    }

    async fn op_spread<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn super::protocol::Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        super::iter::spread_iter(strand, this.clone(), sink).await
    }
}

/// Wraps the channel `Value` returned by `Stream::sink()`. See [`StreamIter`]
/// for why this exists rather than handing back the raw channel `Value`
/// directly.
pub(crate) struct StreamSink<'v> {
    value: Value<'v>,
    root: GcObj<'v, Handle<'v>>,
}

impl<'v> StreamSink<'v> {
    pub(crate) fn new(value: Value<'v>, root: GcObj<'v, Handle<'v>>) -> Self {
        Self { value, root }
    }
}

unsafe impl<'v> Collect for StreamSink<'v> {
    const CYCLIC: bool = true;
    type Annex = ();

    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.value.accept(visit)?;
        self.root.accept(visit)
    }

    fn clear(&mut self) {
        self.value.clear();
    }
}

impl<'v> Protocol<'v> for StreamSink<'v> {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "StreamSink";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().output_iter);
    }

    async fn op_sink<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, &this);
        Ok(())
    }

    async fn op_put<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        item: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        with_slots!(strand, |mut value| {
            {
                let borrow = this.borrow(strand)?;
                strand.store(&mut value, &borrow.value);
            }
            value.put(strand, item).await
        })
    }

    // See the matching comment on `StreamIter::op_get`.
    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if field.tag() == sym::CLOSE {
            with_slots!(strand, |mut value| {
                {
                    let borrow = this.borrow(strand)?;
                    strand.store(&mut value, &borrow.value);
                }
                value.op_get(strand, field, out)
            })
        } else {
            iter::sink_get(strand, &this, field, out)
        }
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if method.tag() == sym::CLOSE {
            with_slots!(strand, |mut value| {
                {
                    let borrow = this.borrow(strand)?;
                    strand.store(&mut value, &borrow.value);
                }
                value.op_mcall(strand, method, args, out).await
            })
        } else {
            iter::sink_mcall(strand, &this, method, args, out).await
        }
    }
}

impl<'v> Protocol<'v> for StreamObj<'v> {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "Stream";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().stream)
    }

    fn op_eq<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let cell = stream_cell(strand, &this)?;
        cell_eq(strand, &cell, other, out)
    }

    fn op_hash<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        cell_hash(&*stream_cell(strand, &this)?, hasher);
        Ok(())
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match method.tag() {
            sym::JOIN => {
                unpack!(strand, args =>);
                // The stream, pinned as the receiver, keeps its endpoints alive
                let borrow = this.get();
                borrow.close(strand).await;
                let handle = &borrow.handle;
                join_handle(handle, strand, out).await
            }
            sym::CANCEL => {
                unpack!(strand, args =>);
                let handle = &this.get().handle;
                with_pin!(strand, handle, |handle| {
                    let borrow = handle.borrow().ok_or_else(|| Error::concurrency(strand))?;
                    borrow.interrupt.cancel();
                    Ok(())
                })
            }
            sym::WAIT => {
                unpack!(strand, args =>);
                wait_handle(&this.get().handle, strand).await
            }
            sym::DONE | sym::ID => Err(field_not_method(strand, method)),
            tag if is_observe_method(tag) => {
                let cell = stream_cell(strand, &this)?;
                observe_mcall(strand, &cell, method, args, out)
            }
            tag => match iter::classify(tag) {
                Some(iter::Surface::Iterable) => {
                    iter::iterable_mcall(strand, &this, method, args, out).await
                }
                Some(iter::Surface::Sinkable) => {
                    iter::sinkable_mcall(strand, &this, method, args, out).await
                }
                None => Err(Error::field(strand, method)),
            },
        }
    }

    async fn op_iter<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, &this.get().output);
        Ok(())
    }

    async fn op_sink<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, &this.get().input);
        Ok(())
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match field.tag() {
            sym::JOIN | sym::CANCEL | sym::WAIT => {
                super::BoundMethod::create(strand, &this, field, out);
                Ok(())
            }
            sym::DONE => {
                let done = this
                    .get()
                    .handle
                    .read(|p| p.borrow().map(|handle| handle.result.is_some()))
                    .ok_or_else(|| Error::concurrency(strand))?;
                strand.store(out, done);
                Ok(())
            }
            sym::ID => {
                let id = stream_cell(strand, &this)?.id();
                strand.store(out, id);
                Ok(())
            }
            tag if is_observe_method(tag) => {
                super::BoundMethod::create(strand, &this, field, out);
                Ok(())
            }
            tag => match iter::classify(tag) {
                Some(iter::Surface::Iterable) => iter::iterable_get(strand, &this, field, out),
                Some(iter::Surface::Sinkable) => iter::sinkable_get(strand, &this, field, out),
                None => Err(Error::field(strand, field)),
            },
        }
    }

    async fn op_spread<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        sink: &'a mut dyn super::protocol::Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        super::iter::spread_iter(strand, this.clone(), sink).await
    }
}

// ── Task Class ──────────────────────────────────────────────────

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
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "Task";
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
        supertype: &Value<'v>,
    ) -> bool {
        supertype.eq(strand, &this).unwrap_or(false)
            || supertype.eq(strand, TypeObject::Value).unwrap_or(false)
            || strand
                .singletons()
                .strand
                .eq(strand, supertype)
                .unwrap_or(false)
    }
}

// ── Stream Class ────────────────────────────────────────────────

pub(crate) struct StreamType;

unsafe impl Collect for StreamType {
    const CYCLIC: bool = false;
    type Annex = ();

    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    fn clear(&mut self) {}
}

impl<'v> Protocol<'v> for StreamType {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "Stream";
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
        supertype: &Value<'v>,
    ) -> bool {
        supertype.eq(strand, &this).unwrap_or(false)
            || supertype.eq(strand, TypeObject::Value).unwrap_or(false)
            || strand
                .singletons()
                .task
                .eq(strand, supertype)
                .unwrap_or(false)
            || strand
                .singletons()
                .strand
                .eq(strand, supertype)
                .unwrap_or(false)
            || strand
                .singletons()
                .iterable
                .eq(strand, supertype)
                .unwrap_or(false)
            || strand
                .singletons()
                .sinkable
                .eq(strand, supertype)
                .unwrap_or(false)
    }
}

// ── Strand observation ──────────────────────────────────────────

/// Observation handle to any strand (`strand.Strand`).
///
/// Holds no values and does not keep the strand alive.
pub(crate) struct StrandRef {
    cell: Rc<StrandCell>,
}

impl StrandRef {
    pub(crate) fn new(cell: Rc<StrandCell>) -> Self {
        Self { cell }
    }
}

unsafe impl crate::gc::ImmState for StrandRef {
    const CYCLIC: bool = false;
}

impl crate::gc::Annex for StrandRef {
    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

pub(crate) type StrandRefObj = crate::gc::Imm<StrandRef>;

fn stream_cell<'v, 's>(
    strand: &mut Strand<'v, 's>,
    this: &Recv<'v, '_, StreamObj<'v>>,
) -> Result<'v, 's, Rc<StrandCell>> {
    this.get()
        .handle
        .read(|p| p.borrow().map(|handle| handle.cell.clone()))
        .ok_or_else(|| Error::concurrency(strand))
}

/// The cell behind any strand handle value.
fn cell_of<'v>(vm: &Vm<'v>, value: &Value<'v>) -> Option<Rc<StrandCell>> {
    let types = vm.builtin_types();
    if let Some(r) = value.downcast_ref(types.strand_ref) {
        return Some(r.read(|p| p.get().cell.clone()));
    }
    match value.downcast_ref(types.strand_handle) {
        Some(h) => h.read(|p| p.borrow().map(|handle| handle.cell.clone())),
        None => value.downcast_ref(types.stream)?.read(|p| {
            p.get()
                .handle
                .read(|p| p.borrow().map(|handle| handle.cell.clone()))
        }),
    }
}

fn cell_eq<'v, 's>(
    strand: &mut Strand<'v, 's>,
    cell: &StrandCell,
    other: &Value<'v>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    match cell_of(strand.vm(), other) {
        Some(other) => {
            strand.store(&mut out, Value::from_bool(other.id() == cell.id()));
            Ok(())
        }
        None => Err(Error::unsupported(strand, "`==`")),
    }
}

fn cell_hash(cell: &StrandCell, hasher: &mut DefaultHasher) {
    cell.id().hash(hasher)
}

fn is_observe_method(tag: sym::Tag) -> bool {
    matches!(tag, sym::BACKTRACE | sym::CHILDREN | sym::INFO)
}

fn field_not_method<'v, 's>(strand: &mut Strand<'v, 's>, field: Sym<'v, '_>) -> Error<'v, 's> {
    let name = field.as_str(strand.vm()).to_owned();
    Error::type_error(strand, format!("`{name}` is a field, not a method"))
}

fn exited<'v, 's>(strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
    Error::state_error(strand, "strand has exited")
}

/// Observation methods shared by every strand handle type.
///
/// Each walk is synchronous: the strand pointer is used only before any GC
/// object is built.
fn observe_mcall<'v, 's>(
    strand: &mut Strand<'v, 's>,
    cell: &Rc<StrandCell>,
    method: Sym<'v, '_>,
    args: Args<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    match method.tag() {
        sym::BACKTRACE => {
            let full = Sym::well_known(sym::FULL);
            unpack!(strand, args => ?:full);
            let full = match full {
                Some(full) => full.to_bool(strand)?,
                None => false,
            };
            match (cell.state(), cell.get()) {
                (CellState::Live, Some(_)) | (CellState::Pending, _) => (),
                _ => return Err(exited(strand)),
            }
            // The state is checked again after allocating, which can unwind a
            // garbage strand
            // SAFETY: the entries move straight into the allocated object
            backtrace::create(
                strand,
                |strand| match (cell.state(), cell.get()) {
                    (CellState::Live, Some(inner)) => unsafe {
                        strand.entries_of(inner.as_ref(), full)
                    },
                    _ => Vec::new(),
                },
                out,
            );
            Ok(())
        }
        sym::CHILDREN => {
            unpack!(strand, args =>);
            let cells: Vec<_> = match (cell.state(), cell.get()) {
                (CellState::Live, Some(inner)) => unsafe { inner.as_ref() }
                    .children()
                    .into_iter()
                    .map(StrandInner::cell)
                    .collect(),
                (CellState::Pending, _) => Vec::new(),
                _ => return Err(exited(strand)),
            };
            let ty = strand.builtin_types().strand_ref;
            with_slots_dynamic!(strand, cells.len(), |mut refs| {
                for (i, cell) in cells.into_iter().enumerate() {
                    ty.create_imm(strand, StrandRef::new(cell), refs.at(i));
                }
                let len = refs.len();
                let embryo = tuple::embryo(strand, len);
                embryo.finish_moving(strand, refs.iter_mut(), out);
            });
            Ok(())
        }
        sym::INFO => {
            unpack!(strand, args =>);
            let raw = match (cell.state(), cell.get()) {
                (CellState::Live, Some(inner)) => unsafe { strand.observe(inner.as_ref()) },
                (CellState::Pending, _) => RawInfo {
                    cell: cell.clone(),
                    parent: None,
                    entries: Vec::new(),
                },
                _ => return Err(exited(strand)),
            };
            strand
                .builtin_types()
                .strand_info
                .create_imm(strand, StrandInfo::new(raw), out);
            Ok(())
        }
        _ => unreachable!("not an observation method"),
    }
}

impl<'v> Protocol<'v> for StrandRefObj {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "Strand";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().strand)
    }

    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let id = this.get().cell.id();
        crate::fmt!(strand, w, "<strand.Strand {id}>")
    }

    fn op_eq<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        other: &Value<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        cell_eq(strand, &this.get().cell, other, out)
    }

    fn op_hash<'a, 's>(
        this: Recv<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut DefaultHasher,
    ) -> Result<'v, 's, ()> {
        cell_hash(&this.get().cell, hasher);
        Ok(())
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let cell = this.get().cell.clone();
        match method.tag() {
            sym::CANCEL => {
                unpack!(strand, args =>);
                if let (CellState::Live, Some(inner)) = (cell.state(), cell.get()) {
                    // Safety: synchronous use
                    unsafe { inner.as_ref() }.base_interrupt().cancel();
                }
                Ok(())
            }
            sym::DONE | sym::ID => Err(field_not_method(strand, method)),
            tag if is_observe_method(tag) => observe_mcall(strand, &cell, method, args, out),
            _ => Err(Error::field(strand, method)),
        }
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        match field.tag() {
            sym::CANCEL | sym::BACKTRACE | sym::CHILDREN | sym::INFO => {
                super::BoundMethod::create(strand, &this, field, out);
                Ok(())
            }
            sym::DONE => {
                let done = this.get().cell.state() == CellState::Exited;
                strand.store(out, done);
                Ok(())
            }
            sym::ID => {
                let id = this.get().cell.id();
                strand.store(out, id);
                Ok(())
            }
            _ => Err(Error::field(strand, field)),
        }
    }
}

/// The `strand.Strand` class.
pub(crate) struct StrandType;

unsafe impl Collect for StrandType {
    const CYCLIC: bool = false;
    type Annex = ();

    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    fn clear(&mut self) {}
}

impl<'v> Protocol<'v> for StrandType {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "Strand";
    const TYPE_OBJECT: bool = true;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().type_obj)
    }
}

// ── StrandInfo ──────────────────────────────────────────────────

enum InfoBacktrace<'v> {
    Entries(Vec<UnwindEntry<'v>>),
    Built(Value<'v>),
}

/// One strand's state at the time of a snapshot (`strand.StrandInfo`).
///
/// Holds the raw walk data; Do projections are built on demand, and the
/// backtrace is cached once built.
pub(crate) struct StrandInfo<'v> {
    cell: Rc<StrandCell>,
    parent: Option<Rc<StrandCell>>,
    backtrace: RefCell<InfoBacktrace<'v>>,
}

impl<'v> StrandInfo<'v> {
    pub(crate) fn new(raw: RawInfo<'v>) -> Self {
        Self {
            cell: raw.cell,
            parent: raw.parent,
            backtrace: RefCell::new(InfoBacktrace::Entries(raw.entries)),
        }
    }
}

unsafe impl<'v> crate::gc::ImmState for StrandInfo<'v> {
    const CYCLIC: bool = false;
}

impl<'v> crate::gc::Annex for StrandInfo<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        // Never borrowed across an allocation
        match &*self.backtrace.borrow() {
            InfoBacktrace::Entries(entries) => {
                for entry in entries {
                    entry.accept(visit)?;
                }
            }
            InfoBacktrace::Built(value) => value.accept(visit)?,
        }
        ControlFlow::Continue(())
    }
}

pub(crate) type StrandInfoObj<'v> = crate::gc::Imm<StrandInfo<'v>>;

impl<'v> Protocol<'v> for StrandInfoObj<'v> {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "StrandInfo";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().strand_info)
    }

    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let id = this.get().cell.id();
        crate::fmt!(strand, w, "<strand.StrandInfo {id}>")
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let info = this.get();
        match field.tag() {
            sym::STRAND => {
                let ty = strand.builtin_types().strand_ref;
                ty.create_imm(strand, StrandRef::new(info.cell.clone()), out);
                Ok(())
            }
            sym::PARENT => {
                match &info.parent {
                    Some(parent) => {
                        let ty = strand.builtin_types().strand_ref;
                        ty.create_imm(strand, StrandRef::new(parent.clone()), out);
                    }
                    None => strand.store(out, Value::NIL),
                }
                Ok(())
            }
            sym::BACKTRACE => {
                if let InfoBacktrace::Built(value) = &*info.backtrace.borrow() {
                    strand.store(out, value);
                    return Ok(());
                }
                // Allocate before borrowing: `accept` borrows the state
                let embryo = strand.builtin_types().backtrace.embryo(strand);
                let mut state = info.backtrace.borrow_mut();
                let InfoBacktrace::Entries(entries) = &mut *state else {
                    unreachable!("backtrace built during allocation")
                };
                let mut out = out;
                embryo.finish_imm(
                    strand,
                    backtrace::Backtrace::new(mem::take(entries)),
                    &mut out,
                );
                // SAFETY: the copy moves straight into the info object's scanned state
                *state = InfoBacktrace::Built(unsafe { out.dup() });
                Ok(())
            }
            _ => Err(Error::field(strand, field)),
        }
    }
}

/// The `strand.StrandInfo` class.
pub(crate) struct StrandInfoType;

unsafe impl Collect for StrandInfoType {
    const CYCLIC: bool = false;
    type Annex = ();

    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    fn clear(&mut self) {}
}

impl<'v> Protocol<'v> for StrandInfoType {
    const MODULE: &'v str = "strand";
    const NAME: &'v str = "StrandInfo";
    const TYPE_OBJECT: bool = true;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().type_obj)
    }
}
