//! `strand.scope`: a fork whose first member, the coordinator, receives a handle
//! that adds further members and waits for their completions.
//!
//! Every member is a scoped child of the strand that called `strand.scope`,
//! which drives them all from that call's frame. A request to add a member is
//! queued on the handle and turned into a strand by the driver.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future,
    pin::Pin,
    rc::Rc,
    task::{Poll, Waker},
};

use futures::stream::{FuturesUnordered, StreamExt};

use super::new_stream;
use crate::{
    call,
    error::{Error, ErrorKind, Result},
    gc::with_pin,
    object::{
        array,
        native::{Instance, Mut, Object, Ref, Type, TypeBuilder},
        strand::{Completion, Handle, close_stream, task_handle},
    },
    strand::{InterruptMask, InterruptToken, Strand, StrandCell},
    unpack,
    value::{Output, Slot, TypeObject, Value},
    vm::AllocExt,
    with_instance, with_interrupt_mask, with_slots,
};

/// Slot of the array of queued requests: a function, its `Task` or nil, and the
/// strand's input and output if the task is a `Stream`, or nil.
const PENDING: usize = 0;
/// Slot of the array of completed tasks `next` hasn't returned.
const READY: usize = 1;
/// Slot of the array of incomplete streams whose channels the scope hasn't closed.
const STREAMS: usize = 2;

/// How a member was started.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Spawn,
    Launch,
    Stream,
}

/// A queued request's share that isn't a GC value, in step with the pending array.
struct Queued<'v> {
    interrupt: InterruptToken<'v>,
    /// Cell of the request's `Task`; `None` for a launched member.
    cell: Option<Rc<StrandCell>>,
}

pub(super) struct ScopeInner<'v> {
    /// Parent of every member's token.
    interrupt: InterruptToken<'v>,
    coordinator: InterruptToken<'v>,
    queued: RefCell<VecDeque<Queued<'v>>>,
    /// Queued requests the driver hasn't made a strand for.
    unstarted: Cell<usize>,
    /// Strand IDs and tokens of the running members other than the coordinator.
    running: RefCell<Vec<(u64, InterruptToken<'v>)>>,
    /// Members with a `Task` that haven't completed, queued ones included.
    tasks: Cell<usize>,
    /// Members other than the coordinator that haven't completed, queued ones
    /// included.
    members: Cell<usize>,
    /// Streams that haven't completed, queued ones included.
    streams: Cell<usize>,
    /// Whether a stream was started since the scope last closed streams' channels.
    open: Cell<bool>,
    driver: RefCell<Option<Waker>>,
    next_waiters: RefCell<Vec<Waker>>,
    wait_waiters: RefCell<Vec<Waker>>,
    closed: Cell<bool>,
}

fn wake_all(wakers: &RefCell<Vec<Waker>>) {
    for waker in wakers.take() {
        waker.wake();
    }
}

impl<'v> ScopeInner<'v> {
    fn new(parent: &InterruptToken<'v>) -> Rc<Self> {
        let interrupt = parent.nested(InterruptMask::empty());
        Rc::new(Self {
            coordinator: interrupt.nested(InterruptMask::empty()),
            interrupt,
            queued: RefCell::default(),
            unstarted: Cell::new(0),
            running: RefCell::default(),
            tasks: Cell::new(0),
            members: Cell::new(0),
            streams: Cell::new(0),
            open: Cell::new(false),
            driver: RefCell::default(),
            next_waiters: RefCell::default(),
            wait_waiters: RefCell::default(),
            closed: Cell::new(false),
        })
    }

    /// Counts a completed member and wakes whoever waits on the counts.
    fn finish(&self, kind: Kind) {
        if kind == Kind::Stream {
            self.streams.set(self.streams.get() - 1);
        }
        if kind != Kind::Launch {
            self.tasks.set(self.tasks.get() - 1);
            wake_all(&self.next_waiters);
        }
        self.members.set(self.members.get() - 1);
        wake_all(&self.wait_waiters);
    }
}

pub(super) struct Scope;

/// Stores slot `N` of the scope, one of its arrays, into `out`.
fn load<'v, 's, const N: usize>(
    strand: &mut Strand<'v, 's>,
    this: Instance<'v, '_, Scope>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let borrow = this.borrow(strand)?;
    strand.store(out, Ref::slot::<N>(&borrow));
    Ok(())
}

/// Moves the first item of `array` into `out`, if it has one.
fn take_front<'v, 's>(
    strand: &mut Strand<'v, 's>,
    array: &Value<'v>,
    out: impl Output<'v>,
) -> Result<'v, 's, bool> {
    let array = array
        .downcast_ref(strand.builtin_types().array)
        .expect("an array");
    let value = with_pin!(strand, array, |array| {
        let mut borrow = array
            .borrow_mut()
            .ok_or_else(|| Error::concurrency(strand))?;
        if borrow.inner.is_empty() {
            return Ok(false);
        }
        borrow.inner.remove(0)
    });
    strand.store(out, value);
    Ok(true)
}

/// Removes `item`, a strand handle, from `array` if it's there.
fn remove<'v, 's>(
    strand: &mut Strand<'v, 's>,
    array: &Value<'v>,
    item: &Value<'v>,
) -> Result<'v, 's, ()> {
    let array = array
        .downcast_ref(strand.builtin_types().array)
        .expect("an array");
    with_slots!(strand, |mut other| {
        for index in 0.. {
            let found = with_pin!(strand, array, |array| {
                let borrow = array.borrow().ok_or_else(|| Error::concurrency(strand))?;
                match borrow.inner.get(index) {
                    Some(value) => {
                        strand.store(&mut other, value);
                        true
                    }
                    None => false,
                }
            });
            if !found {
                break;
            }
            if other.eq(strand, item)? {
                with_pin!(strand, array, |array| {
                    array
                        .borrow_mut()
                        .ok_or_else(|| Error::concurrency(strand))?
                        .inner
                        .remove(index);
                });
                break;
            }
        }
        Ok(())
    })
}

/// Queues a request to run `func` as a new member, with a `Task` stored into
/// `task` unless the member is launched.
fn request<'v, 's>(
    this: Instance<'v, '_, Scope>,
    strand: &mut Strand<'v, 's>,
    mut func: Slot<'v, '_>,
    mut task: Slot<'v, '_>,
    kind: Kind,
) -> Result<'v, 's, ()> {
    let inner = Rc::clone(&this.annex());
    if inner.closed.get() {
        return Err(Error::state_error(strand, "scope has exited"));
    }
    let interrupt = inner.interrupt.nested(InterruptMask::empty());
    let cell = (kind != Kind::Launch).then(|| StrandCell::new(strand.vm()));
    with_slots!(strand, |mut pending,
                         mut queued_task,
                         mut input,
                         mut output| {
        load::<PENDING>(strand, this, &mut pending)?;
        if let Some(cell) = &cell {
            let ty = strand.builtin_types().strand_handle;
            let handle = Handle::scoped(cell.clone(), interrupt.clone());
            if kind == Kind::Stream {
                new_stream(
                    strand,
                    Slot::reborrow(&mut task),
                    |strand, strand_input, strand_output, out| {
                        ty.create(strand, handle, out);
                        strand.store(&mut input, strand_input);
                        strand.store(&mut output, strand_output);
                        Ok(())
                    },
                )?;
                with_slots!(strand, |mut streams, mut stream| {
                    load::<STREAMS>(strand, this, &mut streams)?;
                    strand.store(&mut stream, &task);
                    array::push(strand, &streams, stream)?;
                });
            } else {
                ty.create(strand, handle, Slot::reborrow(&mut task));
            }
            strand.store(&mut queued_task, &task);
        }
        array::push(strand, &pending, Slot::reborrow(&mut func))?;
        array::push(strand, &pending, Slot::reborrow(&mut queued_task))?;
        array::push(strand, &pending, Slot::reborrow(&mut input))?;
        array::push(strand, &pending, Slot::reborrow(&mut output))?;
    });
    inner
        .queued
        .borrow_mut()
        .push_back(Queued { interrupt, cell });
    inner.unstarted.set(inner.unstarted.get() + 1);
    inner.members.set(inner.members.get() + 1);
    if kind != Kind::Launch {
        inner.tasks.set(inner.tasks.get() + 1);
    }
    if kind == Kind::Stream {
        inner.streams.set(inner.streams.get() + 1);
        inner.open.set(true);
    }
    if let Some(driver) = inner.driver.borrow().as_ref() {
        driver.wake_by_ref();
    }
    Ok(())
}

impl<'v> Object<'v> for Scope {
    const NAME: &'v str = "Scope";
    const MODULE: &'v str = "strand";
    const SLOTS: usize = 3;
    type Annex = Rc<ScopeInner<'v>>;
    type Type = ();
    type TypeAnnex = ();

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let inner = Rc::clone(&this.annex());
        with_slots!(strand, |mut ready| {
            load::<READY>(strand, this, &mut ready)?;
            future::poll_fn(
                |cx| match take_front(strand, &ready, Slot::reborrow(&mut out)) {
                    Ok(false) if inner.tasks.get() != 0 => {
                        inner.next_waiters.borrow_mut().push(cx.waker().clone());
                        Poll::Pending
                    }
                    res => Poll::Ready(res),
                },
            )
            .await
        })
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            .method("spawn", async |this, strand, args, out| {
                unpack!(strand, args => func);
                request(this, strand, func, out, Kind::Spawn)
            })
            .method("launch", async |this, strand, args, out| {
                unpack!(strand, args => func);
                request(this, strand, func, out, Kind::Launch)
            })
            .method("stream", async |this, strand, args, out| {
                unpack!(strand, args => func);
                request(this, strand, func, out, Kind::Stream)
            })
            .method("wait", async |this, strand, args, _out| {
                unpack!(strand, args =>);
                let inner = Rc::clone(&this.annex());
                // A member doesn't wait for itself
                let me = strand.inner.cell().id();
                let own = usize::from(inner.running.borrow().iter().any(|(id, _)| *id == me));
                future::poll_fn(|cx| {
                    if inner.members.get() == own {
                        Poll::Ready(Ok(()))
                    } else {
                        inner.wait_waiters.borrow_mut().push(cx.waker().clone());
                        Poll::Pending
                    }
                })
                .await
            })
            .method("cancel", async |this, strand, args, _out| {
                unpack!(strand, args =>);
                let inner = this.annex();
                for queued in inner.queued.borrow().iter() {
                    queued.interrupt.cancel();
                }
                // Canceling wakes strands but runs none, so the list is stable
                for (_, interrupt) in inner.running.borrow().iter() {
                    interrupt.cancel();
                }
                Ok(())
            })
    }
}

/// Runs one queued request in `strand`, the member the driver made for it.
///
/// A member with a `Task` records its outcome there and never fails. A launched
/// member fails with its function's error, unless that is its own cancellation.
async fn run_member<'v, 's>(
    strand: &mut Strand<'v, 's>,
    inner: &ScopeInner<'v>,
    pending: &Value<'v>,
    ready: &Value<'v>,
    streams: &Value<'v>,
) -> Result<'v, 's, ()> {
    with_slots!(strand, |mut func,
                         mut task,
                         mut handle,
                         mut input,
                         mut output,
                         mut out,
                         mut err,
                         mut backtrace| {
        let taken = async {
            take_front(strand, pending, &mut func)?;
            take_front(strand, pending, &mut task)?;
            take_front(strand, pending, &mut input)?;
            take_front(strand, pending, &mut output)
        }
        .await;
        let kind = match (task.is_nil(), input.is_nil()) {
            (true, _) => Kind::Launch,
            (false, true) => Kind::Spawn,
            (false, false) => Kind::Stream,
        };
        if kind == Kind::Stream {
            strand.swap_input(&mut input);
            strand.swap_output(&mut output);
        }
        let res = match taken {
            Ok(_) => {
                let id = strand.inner.cell().id();
                let interrupt = strand.interrupt_token();
                inner.running.borrow_mut().push((id, interrupt.clone()));
                let res = async { call!(strand, &func, &mut out) }.await;
                inner
                    .running
                    .borrow_mut()
                    .retain(|(member, _)| *member != id);
                // Cancellation a member was asked for isn't a failure, nor is a
                // stream's use of a channel closed at the other end
                res.map_err(|e| {
                    let expected = match e.kind() {
                        ErrorKind::Canceled => interrupt.is_canceled(),
                        ErrorKind::IterStop | ErrorKind::SinkStop => kind == Kind::Stream,
                        _ => false,
                    };
                    (e, expected)
                })
            }
            Err(e) => Err((e, false)),
        };
        let res = if kind != Kind::Launch {
            task_handle(strand, &task, &mut handle);
            let handle = handle
                .downcast_ref(strand.builtin_types().strand_handle)
                .expect("strand handle");
            let failed = res.is_err();
            match res {
                Ok(()) => with_pin!(strand, handle, |handle| {
                    handle
                        .borrow_mut()
                        .expect("strand handle had outstanding borrow")
                        .complete_ok(&out)
                }),
                Err((mut e, expected)) => {
                    e.get_value(strand, &mut err);
                    e.backtrace_object(strand, &mut backtrace);
                    with_pin!(strand, handle, |handle| {
                        let mut handle = handle
                            .borrow_mut()
                            .expect("strand handle had outstanding borrow");
                        handle.claimed = expected;
                        handle.complete_err(&err, &backtrace)
                    })
                }
            }
            let removed = if kind == Kind::Stream {
                // The result is recorded by now, so a reader of the output that
                // receives the error can claim it
                strand
                    .close_io(failed.then_some((&*err, &*backtrace)))
                    .await;
                remove(strand, streams, &task)
            } else {
                Ok(())
            };
            removed.and_then(|()| array::push(strand, ready, Slot::reborrow(&mut task)))
        } else {
            match res {
                Err((e, false)) => Err(e),
                _ => Ok(()),
            }
        };
        inner.finish(kind);
        res
    })
}

type Member<'v, 's, 'a> = Pin<Box<dyn Future<Output = (bool, Result<'v, 's, ()>)> + 'a>>;

/// Re-raises the error of the first completed task that nobody claimed.
fn raise_unclaimed<'v, 's>(strand: &mut Strand<'v, 's>, ready: &Value<'v>) -> Result<'v, 's, ()> {
    let array = ready
        .downcast_ref(strand.builtin_types().array)
        .expect("an array");
    with_slots!(strand, |mut task, mut handle| {
        for index in 0.. {
            let found = with_pin!(strand, array, |array| {
                let borrow = array.borrow().ok_or_else(|| Error::concurrency(strand))?;
                match borrow.inner.get(index) {
                    Some(value) => {
                        strand.store(&mut task, value);
                        true
                    }
                    None => false,
                }
            });
            if !found {
                break;
            }
            task_handle(strand, &task, &mut handle);
            let handle = handle
                .downcast_ref(strand.builtin_types().strand_handle)
                .expect("strand handle");
            let error = with_pin!(strand, handle, |handle| {
                let mut borrow = handle
                    .borrow_mut()
                    .ok_or_else(|| Error::concurrency(strand))?;
                let unclaimed = !std::mem::replace(&mut borrow.claimed, true);
                match &borrow.result {
                    Some(Completion::Err { value, backtrace }) if unclaimed => Some(
                        Error::from_value_backtrace(strand, value, backtrace).unwrap_or_else(|e| e),
                    ),
                    _ => None,
                }
            });
            if let Some(error) = error {
                return Err(error);
            }
        }
        Ok(())
    })
}

/// Runs `block` as the coordinator of a new scope and stores its result into `out`.
pub(super) async fn run<'v, 's>(
    strand: &mut Strand<'v, 's>,
    ty: Type<'v, Scope>,
    block: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let inner = ScopeInner::new(&strand.interrupt_token());
    with_slots!(strand, |mut scope,
                         mut pending,
                         mut ready,
                         mut streams,
                         mut result| {
        strand.new_array(&mut pending);
        strand.new_array(&mut ready);
        strand.new_array(&mut streams);
        ty.create_with_annex(strand, Scope, inner.clone(), &mut scope);
        with_instance!(strand, ty.cast(&scope).unwrap(), |inst| {
            let mut borrow = inst.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<PENDING>(&mut borrow), &pending);
            strand.store(Mut::slot_mut::<READY>(&mut borrow), &ready);
            strand.store(Mut::slot_mut::<STREAMS>(&mut borrow), &streams);
        });
        // We must avoid being dropped until we've awaited every member
        let failure = with_interrupt_mask!(strand, InterruptMask::all(), {
            async {
                let strand = &*strand;
                let inner = &*inner;
                let (scope, pending, ready, streams) = (&*scope, &*pending, &*ready, &*streams);
                let mut members = FuturesUnordered::<Member<'v, 's, '_>>::new();
                let result = &mut result;
                members.push(Box::pin(async move {
                    let res = strand
                        .spawn_scoped(Some(inner.coordinator.clone()), async move |strand| {
                            call!(strand, block, scope, result)
                        })
                        .await;
                    (true, res)
                }));
                let mut coordinator_done = false;
                let mut failure: Option<Error<'v, 's>> = None;
                future::poll_fn(|cx| {
                    loop {
                        *inner.driver.borrow_mut() = Some(cx.waker().clone());
                        while inner.unstarted.get() != 0 {
                            inner.unstarted.set(inner.unstarted.get() - 1);
                            members.push(Box::pin(async move {
                                let start = || {
                                    let queued = inner.queued.borrow_mut().pop_front();
                                    let queued = queued.expect("a request for each member");
                                    (queued.interrupt, queued.cell)
                                };
                                let res = strand
                                    .spawn_scoped_late(start, async move |strand| {
                                        run_member(strand, inner, pending, ready, streams).await
                                    })
                                    .await;
                                (false, res)
                            }));
                        }
                        // Once only streams are left, nothing else uses their
                        // channels, so close them as joining each stream would
                        if coordinator_done
                            && inner.open.get()
                            && inner.members.get() == inner.streams.get()
                        {
                            inner.open.set(false);
                            members.push(Box::pin(async move {
                                let interrupt = inner.interrupt.nested(InterruptMask::DO);
                                let res = strand
                                    .spawn_scoped(Some(interrupt), async move |strand| {
                                        with_slots!(strand, |mut stream| {
                                            while take_front(strand, streams, &mut stream)? {
                                                close_stream(strand, &stream).await;
                                            }
                                            Ok(())
                                        })
                                    })
                                    .await;
                                (false, res)
                            }));
                        }
                        match members.poll_next_unpin(cx) {
                            Poll::Ready(Some((coordinator, res))) => {
                                coordinator_done |= coordinator;
                                if let Err(e) = res
                                    && failure.as_ref().is_none_or(|previous| {
                                        previous.kind() == ErrorKind::Canceled
                                            && e.kind() != ErrorKind::Canceled
                                    })
                                {
                                    failure = Some(e);
                                }
                                // A failed member cancels the coordinator, and once the
                                // coordinator is gone a failure cancels everyone
                                if failure.is_some() {
                                    if coordinator_done {
                                        inner.interrupt.cancel();
                                    } else {
                                        inner.coordinator.cancel();
                                    }
                                }
                            }
                            Poll::Ready(None) => return Poll::Ready(()),
                            Poll::Pending if inner.unstarted.get() != 0 => (),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                })
                .await;
                failure
            }
            .await
        });
        inner.driver.take();
        inner.closed.set(true);
        wake_all(&inner.next_waiters);
        wake_all(&inner.wait_waiters);
        if let Some(e) = failure {
            return Err(e);
        }
        raise_unclaimed(strand, &ready)?;
        strand.store(out, &result);
        Ok(())
    })
}
