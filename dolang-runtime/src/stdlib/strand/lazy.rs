//! `strand.Lazy`: a thunk that runs at most once, on its first call, and shares
//! its result or error with every later call.

use std::{
    future,
    task::{Poll, Waker},
};

use super::StrandStateTag;
use crate::{
    arg::Args,
    call,
    error::{Error, ErrorKind, Result},
    object::native::{Instance, Mut, Object, Ref, Type, TypeBuilder},
    strand::Strand,
    sym::{self, Sym},
    unpack,
    value::{Nil, Output, Slot, TypeObject},
    vm::AllocExt,
    with_instance, with_slots,
};

/// Progress of a `Lazy`. The object's slot holds the thunk while `Pending`, nothing
/// while `Running`, the value once `Done` and the error value once `Error`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Pending,
    /// The thunk is running on the strand with this ID.
    Running {
        owner: u64,
    },
    Done,
    Error,
}

/// The symbols [`Lazy`]'s `state` reports.
pub(super) struct LazySyms<'v> {
    pub(super) pending: Sym<'v, 'v>,
    pub(super) running: Sym<'v, 'v>,
    pub(super) done: Sym<'v, 'v>,
    pub(super) error: Sym<'v, 'v>,
}

pub(super) struct Lazy {
    state: State,
    /// Strands waiting for the thunk to finish.
    waiters: Vec<Waker>,
}

impl Lazy {
    /// Registers `waker` to be woken when the thunk finishes, once however often
    /// a waiting strand is polled.
    fn wait(&mut self, waker: &Waker) {
        if !self.waiters.iter().any(|w| w.will_wake(waker)) {
            self.waiters.push(waker.clone());
        }
    }

    fn finish(&mut self, state: State) {
        self.state = state;
        for waiter in self.waiters.drain(..) {
            waiter.wake();
        }
    }
}

/// Raises if the thunk is running on this strand or on a scoped ancestor,
/// which can't finish it until this strand does.
fn check_owner<'v, 's>(strand: &mut Strand<'v, 's>, owner: u64) -> Result<'v, 's, ()> {
    if strand.inner.cell().id() == owner {
        return Err(Error::deadlock(
            strand,
            "value is already being computed by this strand",
        ));
    }
    let mut ancestor = strand.inner.parent();
    while let Some(parent) = ancestor {
        if parent.cell().id() == owner {
            return Err(Error::deadlock(
                strand,
                "value is being computed by a scoped parent of this strand",
            ));
        }
        ancestor = parent.parent();
    }
    Ok(())
}

/// Stores the value or rethrows the error of a finished `Lazy`; `None` if it hasn't
/// finished.
fn finished<'v, 's>(
    this: &Instance<'v, '_, Lazy>,
    strand: &mut Strand<'v, 's>,
    out: impl Output<'v>,
) -> Option<Result<'v, 's, ()>> {
    let borrow = this.borrow_unwrap();
    match borrow.state {
        State::Done => {
            strand.store(out, Ref::slot::<0>(&borrow));
            Some(Ok(()))
        }
        State::Error => Some(Err(Error::from_value(strand, Ref::slot::<0>(&borrow)))),
        State::Pending | State::Running { .. } => None,
    }
}

/// Runs the thunk of a `Pending` `Lazy` and records how it ended.
async fn run<'v, 's>(
    this: &Instance<'v, '_, Lazy>,
    strand: &mut Strand<'v, 's>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    with_slots!(strand, |mut thunk, mut err| {
        {
            let mut borrow = this.borrow_mut_unwrap();
            borrow.state = State::Running {
                owner: strand.inner.cell().id(),
            };
            strand.swap(Mut::slot_mut::<0>(&mut borrow), &mut thunk);
        }
        let mut result = call!(strand, &mut thunk, &mut out);
        // Drop the thunk, and whatever it captured, before anyone else runs
        strand.store(&mut thunk, Nil);
        let (state, stored) = match &mut result {
            Ok(()) => (State::Done, &*out),
            Err(e) => {
                if e.as_nl_branch().is_some() || e.kind() == ErrorKind::Abort {
                    // Neither may be rethrown in the strands that see the error later
                    Error::state_error(strand, "computation was cut short")
                        .get_value(strand, &mut err);
                } else {
                    e.get_value(strand, &mut err);
                }
                (State::Error, &*err)
            }
        };
        let mut borrow = this.borrow_mut_unwrap();
        strand.store(Mut::slot_mut::<0>(&mut borrow), stored);
        borrow.finish(state);
        result
    })
}

/// Forces `this`: runs its thunk on the first call, waits for it if another
/// strand is running it, and gives its value or rethrows its error.
async fn force<'v, 's>(
    this: Instance<'v, '_, Lazy>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let state = this.borrow_unwrap().state;
    match state {
        State::Pending => return run(&this, strand, out).await,
        State::Running { owner } => check_owner(strand, owner)?,
        State::Done | State::Error => {}
    }
    future::poll_fn(|cx| {
        let mut borrow = this.borrow_mut_unwrap();
        match borrow.state {
            State::Done | State::Error => Poll::Ready(()),
            State::Pending | State::Running { .. } => {
                borrow.wait(cx.waker());
                Poll::Pending
            }
        }
    })
    .await;
    finished(&this, strand, out).expect("lazy value is finished")
}

impl<'v> Object<'v> for Lazy {
    const NAME: &'v str = "Lazy";
    const MODULE: &'v str = "strand";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => thunk);
        let lazy = Lazy {
            state: State::Pending,
            waiters: Vec::new(),
        };
        this.create(strand, lazy, &mut out);
        with_instance!(strand, this.cast(&out).unwrap(), |inst| {
            let mut borrow = inst.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<0>(&mut borrow), thunk);
        });
        Ok(())
    }

    async fn call<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args =>);
        force(this, strand, out).await
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Func)
            .method("get", async |this, strand, args, mut out| {
                let default = Sym::well_known(sym::DEFAULT);
                let else_key = Sym::well_known(sym::ELSE);
                unpack!(strand, args => ?:default, ?else_key: or_else);
                if default.is_some() && or_else.is_some() {
                    return Err(Error::unexpected_key(strand, else_key));
                }
                if let Some(result) = finished(&this, strand, &mut out) {
                    return result;
                }
                if let Some(mut default) = default {
                    strand.store(out, &mut default);
                } else if let Some(or_else) = or_else {
                    call!(strand, or_else, out)?;
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("state", |this, strand, out| {
                let syms = &strand.state::<StrandStateTag>().lazy;
                let state = match this.borrow(strand)?.state {
                    State::Pending => syms.pending,
                    State::Running { .. } => syms.running,
                    State::Done => syms.done,
                    State::Error => syms.error,
                };
                strand.store(out, state);
                Ok(())
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Wake, Waker},
    };

    use super::{Lazy, State};

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn each_waiter_is_woken_once() {
        let mut lazy = Lazy {
            state: State::Running { owner: 0 },
            waiters: Vec::new(),
        };
        let counts = [
            Arc::new(Count(AtomicUsize::new(0))),
            Arc::new(Count(AtomicUsize::new(0))),
        ];
        let wakers = counts.each_ref().map(|count| Waker::from(count.clone()));
        // A spurious poll registers the same waiter again
        for waker in [&wakers[0], &wakers[1], &wakers[0]] {
            lazy.wait(waker);
        }
        lazy.finish(State::Done);
        assert_eq!(lazy.state, State::Done);
        assert!(lazy.waiters.is_empty());
        for count in &counts {
            assert_eq!(count.0.load(Ordering::Relaxed), 1);
        }
    }
}
