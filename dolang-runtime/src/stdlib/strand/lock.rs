//! `strand.Mutex` and `strand.RwLock`: locks that guard a value across
//! suspension points, and the guards their blocks receive.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    marker::PhantomData,
    pin::Pin,
    rc::Rc,
    task::{self, Poll, Waker},
};

use super::{StrandStateTag, StrandTypes};
use crate::{
    arg::Args,
    call,
    error::{Error, Result},
    object::native::{Instance, Mut, Object, Ref, Type, TypeBuilder},
    redirect,
    strand::{InterruptMask, InterruptToken, Strand},
    unpack,
    value::{Input, Output, Singleton, Slot, Value},
    vm::AllocExt,
    with_instance, with_slots,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Mode {
    Read,
    Write,
}

/// One grant of the lock. A guard is live exactly while its hold is in
/// [`LockInner::holds`].
#[derive(Clone, Copy)]
struct Hold {
    token: u64,
    /// The `with`, `read` or `write` call the hold belongs to.
    scope: u64,
    /// ID of the strand that made that call.
    owner: u64,
    mode: Mode,
}

/// A `with`, `read` or `write` call, shared by the guards made under it.
struct Scope {
    id: u64,
    /// Set when the call's block exits; no hold is granted for it afterward.
    closed: Cell<bool>,
}

struct Waiter {
    id: u64,
    waker: Waker,
}

/// Lock state: one `Write` hold or any number of `Read` holds, and a strict
/// FIFO queue of strands waiting for one.
pub(super) struct LockInner {
    holds: RefCell<Vec<Hold>>,
    queue: RefCell<VecDeque<Waiter>>,
    /// `wait_until` callers that released the lock until its value changes.
    sleepers: RefCell<Vec<Waiter>>,
    next_id: Cell<u64>,
    /// Set when an aborted strand released a hold: its cleanup may have been
    /// cut short, leaving the value inconsistent, so the lock is never granted
    /// again.
    poisoned: Cell<bool>,
}

impl LockInner {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            holds: RefCell::default(),
            queue: RefCell::default(),
            sleepers: RefCell::default(),
            next_id: Cell::new(0),
            poisoned: Cell::new(false),
        })
    }

    fn next_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id.strict_add(1));
        id
    }

    fn admits(&self, mode: Mode) -> bool {
        let holds = self.holds.borrow();
        match mode {
            Mode::Write => holds.is_empty(),
            Mode::Read => holds.iter().all(|hold| hold.mode == Mode::Read),
        }
    }

    /// Grants `hold` if that takes no waiting.
    fn try_acquire(&self, hold: Hold) -> bool {
        let free = self.queue.borrow().is_empty() && self.admits(hold.mode);
        if free {
            self.holds.borrow_mut().push(hold);
        }
        free
    }

    fn is_held(&self, token: u64) -> bool {
        self.holds.borrow().iter().any(|hold| hold.token == token)
    }

    fn is_owner(&self, strand: u64) -> bool {
        self.holds.borrow().iter().any(|hold| hold.owner == strand)
    }

    fn wake_front(&self) {
        if let Some(waiter) = self.queue.borrow().front() {
            waiter.waker.wake_by_ref();
        }
    }

    /// Removes the holds `matches` selects, and reports whether any was a
    /// `Write` hold. `None` if it selects none.
    fn remove(&self, matches: impl Fn(&Hold) -> bool) -> Option<bool> {
        let mut removed = None;
        self.holds.borrow_mut().retain(|hold| {
            let keep = !matches(hold);
            if !keep {
                removed = Some(removed == Some(true) || hold.mode == Mode::Write);
            }
            keep
        });
        if removed.is_some() {
            self.wake_front();
        }
        removed
    }

    /// Ends write access: the value may have changed, so sleepers look again.
    fn wake_sleepers(&self) {
        for waiter in self.sleepers.take() {
            waiter.waker.wake();
        }
    }

    /// Releases the hold `token`, if it is still held.
    fn release(&self, token: u64) {
        if self.remove(|hold| hold.token == token) == Some(true) {
            self.wake_sleepers();
        }
    }

    /// Releases the hold `token` without waking sleepers, for a `wait_until`
    /// caller going back to sleep. Reports whether it was held.
    fn release_to_sleep(&self, token: u64) -> bool {
        self.remove(|hold| hold.token == token).is_some()
    }

    /// Releases every hold of `scope`.
    fn release_scope(&self, scope: u64) {
        if self.remove(|hold| hold.scope == scope) == Some(true) {
            self.wake_sleepers();
        }
    }

    /// Turns the `Write` hold `token` into a `Read` hold of the same scope and
    /// returns it. `None` if `token` isn't held.
    fn downgrade(&self, token: u64) -> Option<Hold> {
        let fresh = self.next_id();
        let hold = {
            let mut holds = self.holds.borrow_mut();
            let hold = holds.iter_mut().find(|hold| hold.token == token)?;
            hold.token = fresh;
            hold.mode = Mode::Read;
            *hold
        };
        self.wake_front();
        self.wake_sleepers();
        Some(hold)
    }
}

/// Waits in the queue for `hold`. Resolves to whether it was granted: `false`
/// if its scope closed first.
struct Acquire<'a> {
    inner: &'a LockInner,
    scope: &'a Scope,
    hold: Hold,
    id: Option<u64>,
}

impl<'a> Acquire<'a> {
    fn new(inner: &'a LockInner, scope: &'a Scope, hold: Hold) -> Self {
        Self {
            inner,
            scope,
            hold,
            id: None,
        }
    }

    /// Leaves the queue, letting the next waiter look if this one was first.
    fn dequeue(&mut self) {
        if let Some(id) = self.id.take() {
            let was_front = {
                let mut queue = self.inner.queue.borrow_mut();
                let was_front = queue.front().is_some_and(|waiter| waiter.id == id);
                queue.retain(|waiter| waiter.id != id);
                was_front
            };
            if was_front {
                self.inner.wake_front();
            }
        }
    }
}

impl Future for Acquire<'_> {
    type Output = bool;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        if self.scope.closed.get() {
            self.dequeue();
            return Poll::Ready(false);
        }
        let Some(id) = self.id else {
            if self.inner.try_acquire(self.hold) {
                return Poll::Ready(true);
            }
            let id = self.inner.next_id();
            self.inner.queue.borrow_mut().push_back(Waiter {
                id,
                waker: cx.waker().clone(),
            });
            self.id = Some(id);
            return Poll::Pending;
        };
        let is_front = {
            let mut queue = self.inner.queue.borrow_mut();
            let is_front = queue.front().is_some_and(|waiter| waiter.id == id);
            if let Some(waiter) = queue.iter_mut().find(|waiter| waiter.id == id) {
                waiter.waker.clone_from(cx.waker());
            }
            is_front
        };
        if is_front && self.inner.admits(self.hold.mode) {
            self.inner.holds.borrow_mut().push(self.hold);
            // A reader behind this one may share the lock
            self.dequeue();
            return Poll::Ready(true);
        }
        Poll::Pending
    }
}

impl Drop for Acquire<'_> {
    fn drop(&mut self) {
        self.dequeue();
    }
}

/// Waits for write access to the lock to end.
struct Sleep<'a> {
    inner: &'a LockInner,
    id: Option<u64>,
}

impl Future for Sleep<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        let Some(id) = self.id else {
            let id = self.inner.next_id();
            self.inner.sleepers.borrow_mut().push(Waiter {
                id,
                waker: cx.waker().clone(),
            });
            self.id = Some(id);
            return Poll::Pending;
        };
        let mut sleepers = self.inner.sleepers.borrow_mut();
        match sleepers.iter_mut().find(|waiter| waiter.id == id) {
            Some(waiter) => {
                waiter.waker.clone_from(cx.waker());
                Poll::Pending
            }
            None => {
                drop(sleepers);
                self.id = None;
                Poll::Ready(())
            }
        }
    }
}

impl Drop for Sleep<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.inner
                .sleepers
                .borrow_mut()
                .retain(|waiter| waiter.id != id);
        }
    }
}

/// Closes a scope and releases its holds when its block exits, however it
/// exits. Releasing them because the strand was aborted poisons the lock.
struct ScopeExit<'v, 'a> {
    inner: &'a LockInner,
    scope: &'a Scope,
    interrupt: InterruptToken<'v>,
}

impl Drop for ScopeExit<'_, '_> {
    fn drop(&mut self) {
        let scope = self.scope.id;
        if self.interrupt.is_aborted()
            && self
                .inner
                .holds
                .borrow()
                .iter()
                .any(|hold| hold.scope == scope)
        {
            self.inner.poisoned.set(true);
        }
        self.scope.closed.set(true);
        self.inner.release_scope(self.scope.id);
        // A waiter of this scope may be first in the queue
        self.inner.wake_front();
    }
}

/// A lock object: its protected value is slot 0.
pub(super) trait Shared<'v>: Object<'v, Annex = Rc<LockInner>> {
    fn ty(types: &StrandTypes<'v>) -> Type<'v, Self>;
}

pub(super) struct Mutex;

pub(super) struct RwLock;

impl<'v> Shared<'v> for Mutex {
    fn ty(types: &StrandTypes<'v>) -> Type<'v, Self> {
        types.mutex
    }
}

impl<'v> Shared<'v> for RwLock {
    fn ty(types: &StrandTypes<'v>) -> Type<'v, Self> {
        types.rwlock
    }
}

fn create_shared<'v, O: Shared<'v>>(
    this: Type<'v, O>,
    strand: &mut Strand<'v, '_>,
    lock: O,
    value: impl Input<'v>,
    mut out: Slot<'v, '_>,
) {
    this.create_with_annex(strand, lock, LockInner::new(), &mut out);
    with_instance!(strand, this.cast(&out).unwrap(), |inst| {
        let mut borrow = inst.borrow_mut_unwrap();
        strand.store(Mut::slot_mut::<0>(&mut borrow), value);
    });
}

impl<'v> Object<'v> for Mutex {
    const NAME: &'v str = "Mutex";
    const MODULE: &'v str = "strand";
    const SLOTS: usize = 1;
    type Annex = Rc<LockInner>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => mut value);
        create_shared(this, strand, Mutex, &mut value, out);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .method("with", async |this, strand, args, out| {
                unpack!(strand, args => block);
                enter::<LockGrant>(strand, this, true, block, out).await
            })
            .method("try_with", async |this, strand, args, out| {
                unpack!(strand, args => block);
                enter::<LockGrant>(strand, this, false, block, out).await
            })
    }
}

impl<'v> Object<'v> for RwLock {
    const NAME: &'v str = "RwLock";
    const MODULE: &'v str = "strand";
    const SLOTS: usize = 1;
    type Annex = Rc<LockInner>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => mut value);
        create_shared(this, strand, RwLock, &mut value, out);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .method("read", async |this, strand, args, out| {
                unpack!(strand, args => block);
                enter::<ReadGrant>(strand, this, true, block, out).await
            })
            .method("try_read", async |this, strand, args, out| {
                unpack!(strand, args => block);
                enter::<ReadGrant>(strand, this, false, block, out).await
            })
            .method("write", async |this, strand, args, out| {
                unpack!(strand, args => block);
                enter::<WriteGrant>(strand, this, true, block, out).await
            })
            .method("try_write", async |this, strand, args, out| {
                unpack!(strand, args => block);
                enter::<WriteGrant>(strand, this, false, block, out).await
            })
    }
}

/// What a kind of guard grants, and on which kind of lock.
pub(super) trait Grant<'v>: Sized + 'v {
    type Owner: Shared<'v>;
    const NAME: &'v str;
    const MODE: Mode;
    /// Whether the guard has `downgrade`.
    const DOWNGRADE: bool = false;

    fn ty(types: &StrandTypes<'v>) -> Type<'v, Guard<Self>>;
}

/// `strand.Lock`, the guard of a `Mutex`.
pub(super) struct LockGrant;

/// `strand.ReadLock`, the read guard of an `RwLock`.
pub(super) struct ReadGrant;

/// `strand.WriteLock`, the write guard of an `RwLock`.
pub(super) struct WriteGrant;

impl<'v> Grant<'v> for LockGrant {
    type Owner = Mutex;
    const NAME: &'v str = "Lock";
    const MODE: Mode = Mode::Write;

    fn ty(types: &StrandTypes<'v>) -> Type<'v, Guard<Self>> {
        types.lock
    }
}

impl<'v> Grant<'v> for ReadGrant {
    type Owner = RwLock;
    const NAME: &'v str = "ReadLock";
    const MODE: Mode = Mode::Read;

    fn ty(types: &StrandTypes<'v>) -> Type<'v, Guard<Self>> {
        types.read_lock
    }
}

impl<'v> Grant<'v> for WriteGrant {
    type Owner = RwLock;
    const NAME: &'v str = "WriteLock";
    const MODE: Mode = Mode::Write;
    const DOWNGRADE: bool = true;

    fn ty(types: &StrandTypes<'v>) -> Type<'v, Guard<Self>> {
        types.write_lock
    }
}

/// A guard: slot 0 is the lock object whose value it exposes.
pub(super) struct Guard<G>(PhantomData<G>);

pub(super) struct GuardAnnex {
    inner: Rc<LockInner>,
    scope: Rc<Scope>,
    hold: Hold,
}

fn create_guard<'v, G: Grant<'v>>(
    strand: &mut Strand<'v, '_>,
    owner: impl Input<'v>,
    annex: GuardAnnex,
    mut out: Slot<'v, '_>,
) {
    let state = strand.state::<StrandStateTag>();
    let ty = G::ty(&state.types);
    ty.create_with_annex(strand, Guard(PhantomData), annex, &mut out);
    with_instance!(strand, ty.cast(&out).unwrap(), |inst| {
        let mut borrow = inst.borrow_mut_unwrap();
        strand.store(Mut::slot_mut::<0>(&mut borrow), owner);
    });
}

/// Stores a live guard's lock object into `out`. A dead guard is an error.
fn guard_owner<'v, 's, G: Grant<'v>>(
    this: Instance<'v, '_, Guard<G>>,
    strand: &mut Strand<'v, 's>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let annex = this.annex();
    if !annex.inner.is_held(annex.hold.token) {
        return Err(Error::state_error(strand, "lock is not held"));
    }
    let borrow = this.borrow(strand)?;
    strand.store(out, Ref::slot::<0>(&borrow));
    Ok(())
}

fn load_value<'v, 's, O: Shared<'v>>(
    strand: &mut Strand<'v, 's>,
    owner: &Value<'v>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    let state = strand.state::<StrandStateTag>();
    let cast = O::ty(&state.types)
        .cast(owner)
        .expect("guard refers to its lock");
    with_instance!(strand, cast, |lock| {
        let borrow = lock.borrow(strand)?;
        strand.store(out, Ref::slot::<0>(&borrow));
        Ok(())
    })
}

fn store_value<'v, 's, O: Shared<'v>>(
    strand: &mut Strand<'v, 's>,
    owner: &Value<'v>,
    value: impl Input<'v>,
) -> Result<'v, 's, ()> {
    let state = strand.state::<StrandStateTag>();
    let cast = O::ty(&state.types)
        .cast(owner)
        .expect("guard refers to its lock");
    with_instance!(strand, cast, |lock| {
        let mut borrow = lock.borrow_mut(strand)?;
        strand.store(Mut::slot_mut::<0>(&mut borrow), value);
        Ok(())
    })
}

/// Raises if waiting for the lock could never end: a hold belongs to this
/// strand, or to a scoped ancestor, which can't release it until this strand
/// finishes.
fn check_owner<'v, 's>(strand: &mut Strand<'v, 's>, inner: &LockInner) -> Result<'v, 's, ()> {
    if inner.holds.borrow().is_empty() {
        return Ok(());
    }
    let mut ancestor = strand.inner.parent();
    if inner.is_owner(strand.inner.cell().id()) {
        return Err(Error::deadlock(
            strand,
            "lock is already held by this strand",
        ));
    }
    while let Some(parent) = ancestor {
        if inner.is_owner(parent.cell().id()) {
            return Err(Error::deadlock(
                strand,
                "lock is held by a scoped parent of this strand",
            ));
        }
        ancestor = parent.parent();
    }
    Ok(())
}

/// Raises if an aborted strand poisoned the lock.
fn check_poisoned<'v, 's>(strand: &mut Strand<'v, 's>, inner: &LockInner) -> Result<'v, 's, ()> {
    if inner.poisoned.get() {
        Err(Error::state_error(strand, "lock is poisoned"))
    } else {
        Ok(())
    }
}

/// Calls `block` with a guard of kind `G` on the lock `this`. With `wait`
/// unset the lock is taken only if that takes no waiting, and `block` gets
/// `nil` otherwise.
async fn enter<'v, 's, G: Grant<'v>>(
    strand: &mut Strand<'v, 's>,
    this: Instance<'v, '_, G::Owner>,
    wait: bool,
    block: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let annex = this.annex();
    let inner: &LockInner = &annex;
    if wait {
        check_owner(strand, inner)?;
    }
    let scope = Rc::new(Scope {
        id: inner.next_id(),
        closed: Cell::new(false),
    });
    let hold = Hold {
        token: inner.next_id(),
        scope: scope.id,
        owner: strand.inner.cell().id(),
        mode: G::MODE,
    };
    let _exit = ScopeExit {
        inner,
        scope: &scope,
        interrupt: strand.interrupt_token(),
    };
    check_poisoned(strand, inner)?;
    let held = if wait {
        let acquire = Acquire::new(inner, &scope, hold);
        strand
            .interrupt_guard(async move |_strand| Ok(acquire.await))
            .await?
    } else {
        inner.try_acquire(hold)
    };
    // A waiter woken by the release that poisoned the lock
    check_poisoned(strand, inner)?;
    with_slots!(strand, |mut guard| {
        if held {
            let annex = GuardAnnex {
                inner: Rc::clone(&annex),
                scope: scope.clone(),
                hold,
            };
            create_guard::<G>(strand, this, annex, Slot::reborrow(&mut guard));
        }
        strand
            .interrupt_guard(async move |strand| call!(strand, block, &guard, out))
            .await
    })
}

impl<'v, G: Grant<'v>> Object<'v> for Guard<G> {
    const NAME: &'v str = G::NAME;
    const MODULE: &'v str = "strand";
    const SLOTS: usize = 1;
    type Annex = GuardAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder = builder
            .get_with_slots("value", |this, strand, out, [mut owner]| {
                guard_owner(this, strand, &mut owner)?;
                load_value::<G::Owner>(strand, &owner, out)
            })
            .method("release", async |this, strand, args, _out| {
                unpack!(strand, args =>);
                let annex = this.annex();
                annex.inner.release(annex.hold.token);
                Ok(())
            })
            .method_with_slots(
                "wait_until",
                async |this, strand, args, _out, [mut owner, mut value, mut verdict]| {
                    unpack!(strand, args => predicate);
                    let annex = this.annex();
                    loop {
                        guard_owner(this, strand, &mut owner)?;
                        load_value::<G::Owner>(strand, &owner, &mut value)?;
                        // Any strand may come to evaluate a waiter's predicate, so
                        // it can't suspend or use this strand's input and output
                        strand.sync(async |strand| {
                            redirect!(
                                strand,
                                input: Singleton::Null,
                                output: Singleton::Null,
                                call!(strand, &predicate, &value, &mut verdict)
                            )
                        })?;
                        if verdict.to_bool(strand)? {
                            return Ok(());
                        }
                        if !annex.inner.release_to_sleep(annex.hold.token) {
                            // The predicate released the guard
                            return guard_owner(this, strand, &mut owner);
                        }
                        let sleep = Sleep {
                            inner: &annex.inner,
                            id: None,
                        };
                        let slept = strand
                            .interrupt_guard(async move |_strand| {
                                sleep.await;
                                Ok(())
                            })
                            .await;
                        // An interrupted waiter unwinds with the lock held, so
                        // retaking it can't be interrupted
                        let retaken = {
                            let _mask = strand.interrupt_mask_guard(InterruptMask::all());
                            let acquire = Acquire::new(&annex.inner, &annex.scope, annex.hold);
                            strand
                                .interrupt_guard(async move |_strand| Ok(acquire.await))
                                .await?
                        };
                        slept?;
                        check_poisoned(strand, &annex.inner)?;
                        if !retaken {
                            return guard_owner(this, strand, &mut owner);
                        }
                    }
                },
            );
        let builder = if G::MODE == Mode::Write {
            builder.set_with_slots("value", |this, strand, mut value, [mut owner]| {
                guard_owner(this, strand, &mut owner)?;
                store_value::<G::Owner>(strand, &owner, &mut value)
            })
        } else {
            builder
        };
        if G::DOWNGRADE {
            builder.method_with_slots("downgrade", async |this, strand, args, out, [mut owner]| {
                unpack!(strand, args =>);
                guard_owner(this, strand, &mut owner)?;
                let annex = this.annex();
                let hold = annex
                    .inner
                    .downgrade(annex.hold.token)
                    .expect("live guard has a hold");
                let annex = GuardAnnex {
                    inner: annex.inner.clone(),
                    scope: annex.scope.clone(),
                    hold,
                };
                create_guard::<ReadGrant>(strand, &owner, annex, out);
                Ok(())
            })
        } else {
            builder
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        future::Future,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll, Wake, Waker},
    };

    use futures::task::noop_waker;

    use super::{Acquire, Hold, LockInner, Mode, Scope, ScopeExit, Sleep};
    use crate::strand::InterruptToken;

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn scopes<const N: usize>(inner: &LockInner) -> [Scope; N] {
        std::array::from_fn(|_| Scope {
            id: inner.next_id(),
            closed: Cell::new(false),
        })
    }

    fn request<'a>(
        inner: &'a LockInner,
        scope: &'a Scope,
        mode: Mode,
    ) -> (Hold, Pin<Box<Acquire<'a>>>) {
        let hold = Hold {
            token: inner.next_id(),
            scope: scope.id,
            owner: 0,
            mode,
        };
        (hold, Box::pin(Acquire::new(inner, scope, hold)))
    }

    fn poll(acquire: &mut Pin<Box<Acquire<'_>>>) -> Poll<bool> {
        let waker = noop_waker();
        acquire.as_mut().poll(&mut Context::from_waker(&waker))
    }

    #[test]
    fn writers_are_admitted_in_arrival_order() {
        let inner = LockInner::new();
        let scopes: [Scope; 3] = scopes(&inner);
        let (held, mut holder) = request(&inner, &scopes[0], Mode::Write);
        let (first_hold, mut first) = request(&inner, &scopes[1], Mode::Write);
        let (_, mut second) = request(&inner, &scopes[2], Mode::Write);

        assert_eq!(poll(&mut holder), Poll::Ready(true));
        assert!(poll(&mut first).is_pending());
        assert!(poll(&mut second).is_pending());
        // A spurious poll doesn't queue the waiter again
        assert!(poll(&mut first).is_pending());
        assert_eq!(inner.queue.borrow().len(), 2);

        inner.release(held.token);
        assert!(poll(&mut second).is_pending());
        assert_eq!(poll(&mut first), Poll::Ready(true));
        assert!(poll(&mut second).is_pending());
        inner.release(first_hold.token);
        assert_eq!(poll(&mut second), Poll::Ready(true));
    }

    #[test]
    fn dropped_waiter_wakes_the_next() {
        let inner = LockInner::new();
        let scopes: [Scope; 3] = scopes(&inner);
        let (held, mut holder) = request(&inner, &scopes[0], Mode::Write);
        let (_, mut first) = request(&inner, &scopes[1], Mode::Write);
        let (_, mut second) = request(&inner, &scopes[2], Mode::Write);
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());

        assert_eq!(poll(&mut holder), Poll::Ready(true));
        assert!(poll(&mut first).is_pending());
        assert!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        inner.release(held.token);
        drop(first);
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        assert_eq!(poll(&mut second), Poll::Ready(true));
    }

    #[test]
    fn readers_share_and_queue_behind_a_writer() {
        let inner = LockInner::new();
        let scopes: [Scope; 5] = scopes(&inner);
        let (first_hold, mut first) = request(&inner, &scopes[0], Mode::Read);
        let (second_hold, mut second) = request(&inner, &scopes[1], Mode::Read);
        let (writer_hold, mut writer) = request(&inner, &scopes[2], Mode::Write);
        let (_, mut third) = request(&inner, &scopes[3], Mode::Read);
        let (_, mut fourth) = request(&inner, &scopes[4], Mode::Read);

        assert_eq!(poll(&mut first), Poll::Ready(true));
        assert_eq!(poll(&mut second), Poll::Ready(true));
        assert!(poll(&mut writer).is_pending());
        // The lock admits readers, but a writer is waiting
        assert!(poll(&mut third).is_pending());
        assert!(poll(&mut fourth).is_pending());

        inner.release(first_hold.token);
        assert!(poll(&mut writer).is_pending());
        inner.release(second_hold.token);
        assert_eq!(poll(&mut writer), Poll::Ready(true));
        assert!(poll(&mut third).is_pending());

        inner.release(writer_hold.token);
        assert_eq!(poll(&mut third), Poll::Ready(true));
        assert_eq!(poll(&mut fourth), Poll::Ready(true));
    }

    #[test]
    fn downgrade_admits_readers_and_keeps_writers_out() {
        let inner = LockInner::new();
        let scopes: [Scope; 3] = scopes(&inner);
        let (held, mut holder) = request(&inner, &scopes[0], Mode::Write);
        let (_, mut reader) = request(&inner, &scopes[1], Mode::Read);
        let (_, mut writer) = request(&inner, &scopes[2], Mode::Write);

        assert_eq!(poll(&mut holder), Poll::Ready(true));
        assert!(poll(&mut reader).is_pending());
        assert!(poll(&mut writer).is_pending());

        let read = inner.downgrade(held.token).unwrap();
        assert!(!inner.is_held(held.token));
        assert!(inner.is_held(read.token));
        assert_eq!(poll(&mut reader), Poll::Ready(true));
        assert!(poll(&mut writer).is_pending());

        // The read hold ends with the scope of the write it came from
        inner.release_scope(held.scope);
        assert!(!inner.is_held(read.token));
    }

    #[test]
    fn closed_scope_is_not_granted() {
        let inner = LockInner::new();
        let scopes: [Scope; 3] = scopes(&inner);
        let (_, mut holder) = request(&inner, &scopes[0], Mode::Write);
        let (_, mut waiter) = request(&inner, &scopes[1], Mode::Write);
        let (_, mut next) = request(&inner, &scopes[2], Mode::Write);

        assert_eq!(poll(&mut holder), Poll::Ready(true));
        assert!(poll(&mut waiter).is_pending());
        assert!(poll(&mut next).is_pending());
        waiter.scope.closed.set(true);
        assert_eq!(poll(&mut waiter), Poll::Ready(false));
        assert_eq!(inner.queue.borrow().len(), 1);
    }

    #[test]
    fn only_the_end_of_write_access_wakes_sleepers() {
        let inner = LockInner::new();
        let scopes: [Scope; 3] = scopes(&inner);
        let (read_hold, mut reader) = request(&inner, &scopes[0], Mode::Read);
        assert_eq!(poll(&mut reader), Poll::Ready(true));

        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        let mut sleep = std::pin::pin!(Sleep {
            inner: &inner,
            id: None,
        });
        assert!(sleep.as_mut().poll(&mut context).is_pending());
        inner.release(read_hold.token);
        assert!(sleep.as_mut().poll(&mut context).is_pending());

        let (write_hold, mut writer) = request(&inner, &scopes[1], Mode::Write);
        assert_eq!(poll(&mut writer), Poll::Ready(true));
        // A `wait_until` caller going back to sleep changed nothing
        assert!(inner.release_to_sleep(write_hold.token));
        assert!(sleep.as_mut().poll(&mut context).is_pending());

        let (write_hold, mut writer) = request(&inner, &scopes[2], Mode::Write);
        assert_eq!(poll(&mut writer), Poll::Ready(true));
        inner.release(write_hold.token);
        assert!(sleep.as_mut().poll(&mut context).is_ready());
    }

    /// Runs a scope that takes the lock and exits while `interrupt` is in the
    /// given state.
    fn exit_holding(inner: &LockInner, interrupt: InterruptToken<'_>) {
        let scope = Scope {
            id: inner.next_id(),
            closed: Cell::new(false),
        };
        let hold = Hold {
            token: inner.next_id(),
            scope: scope.id,
            owner: 0,
            mode: Mode::Write,
        };
        let exit = ScopeExit {
            inner,
            scope: &scope,
            interrupt,
        };
        assert!(inner.try_acquire(hold));
        drop(exit);
        assert!(!inner.is_held(hold.token));
    }

    #[test]
    fn only_an_aborted_release_poisons() {
        let inner = LockInner::new();
        let interrupt = InterruptToken::new();
        interrupt.cancel();
        exit_holding(&inner, interrupt.clone());
        assert!(!inner.poisoned.get());
        interrupt.abort();
        exit_holding(&inner, interrupt);
        assert!(inner.poisoned.get());
    }

    #[test]
    fn an_aborted_waiter_that_holds_nothing_does_not_poison() {
        let inner = LockInner::new();
        let interrupt = InterruptToken::new();
        interrupt.abort();
        let scope = Scope {
            id: inner.next_id(),
            closed: Cell::new(false),
        };
        drop(ScopeExit {
            inner: &inner,
            scope: &scope,
            interrupt,
        });
        assert!(!inner.poisoned.get());
    }
}
