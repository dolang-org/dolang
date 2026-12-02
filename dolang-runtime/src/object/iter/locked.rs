//! `locked` and `prelocked`: an iterator or sink whose calls to its source's
//! `next` or `put` take turns, so strands can share one whose `next` or `put`
//! suspends.

use std::ops::ControlFlow;

use futures::lock::Mutex;

use super::{iter_get, iter_mcall, sink_get, sink_mcall, spread_iter};
use crate::{
    arg::Args,
    error::Result,
    gc::{self, arena::Visit},
    method,
    object::{
        interface::Request,
        protocol::{Dispatch, Protocol, Recv, Spread, SpreadContext},
    },
    strand::Strand,
    sym::{self, Sym},
    unpack,
    value::{Case, Output, Slot, Value},
    vm::AllocExt,
};

/// A source and the lock its calls take turns on. Never changes once made.
struct Serialized<'v> {
    source: Value<'v>,
    lock: Mutex<()>,
}

impl<'v> Serialized<'v> {
    fn new(source: Value<'v>) -> Self {
        Self {
            source,
            lock: Mutex::new(()),
        }
    }
}

/// The state of an iterator from `locked`.
pub(crate) struct Locked<'v>(Serialized<'v>);

/// The state of a sink from `prelocked`.
pub(crate) struct Prelocked<'v>(Serialized<'v>);

unsafe impl<'v> gc::ImmState for Locked<'v> {
    const CYCLIC: bool = true;
}

impl<'v> gc::Annex for Locked<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.0.source.accept(visit)
    }
}

unsafe impl<'v> gc::ImmState for Prelocked<'v> {
    const CYCLIC: bool = true;
}

impl<'v> gc::Annex for Prelocked<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.0.source.accept(visit)
    }
}

pub(crate) type LockedIter<'v> = gc::Imm<Locked<'v>>;
pub(crate) type PrelockedSink<'v> = gc::Imm<Prelocked<'v>>;

impl<'v> Protocol<'v> for LockedIter<'v> {
    const MODULE: &'v str = "std";
    const NAME: &'v str = "Locked";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().input_iter)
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
        // The receiver keeps its immutable state, and so the source, alive
        let state = &this.get().0;
        let _turn = strand
            .interrupt_guard(async |_strand| Ok(state.lock.lock().await))
            .await?;
        state.source.next(strand, out).await
    }

    /// Answers for the source, so a program run with this as its input or
    /// output still reaches the stream beneath it.
    fn op_provide<'a, 's>(
        this: Recv<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        provide_source(&this.get().0, request)
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        iter_get(strand, &this, field, out)
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if method.tag() == sym::LOCKED {
            unpack!(strand, args =>);
            strand.store(out, &this);
            Ok(())
        } else {
            iter_mcall(strand, &this, method, args, out).await
        }
    }

    async fn op_spread<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _context: SpreadContext,
        sink: &'a mut dyn Spread<'v, 's>,
    ) -> Result<'v, 's, ()> {
        spread_iter(strand, this.clone(), sink).await
    }
}

impl<'v> Protocol<'v> for PrelockedSink<'v> {
    const MODULE: &'v str = "std";
    const NAME: &'v str = "Prelocked";

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().output_iter)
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
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        // The receiver keeps its immutable state, and so the source, alive
        let state = &this.get().0;
        let _turn = strand
            .interrupt_guard(async |_strand| Ok(state.lock.lock().await))
            .await?;
        state.source.put(strand, value).await
    }

    /// Answers for the source, so a program run with this as its input or
    /// output still reaches the stream beneath it.
    fn op_provide<'a, 's>(
        this: Recv<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        provide_source(&this.get().0, request)
    }

    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        sink_get(strand, &this, field, out)
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        if method.tag() == sym::PRELOCKED {
            unpack!(strand, args =>);
            strand.store(out, &this);
            Ok(())
        } else {
            sink_mcall(strand, &this, method, args, out).await
        }
    }
}

fn provide_source<'v, 's>(
    state: &Serialized<'v>,
    request: &mut Request<'v, 's, '_>,
) -> Result<'v, 's, ()> {
    match state.source.case() {
        Case::Object(source) => source.op_provide(request),
        Case::Prim(_) => Ok(()),
    }
}

/// Stores into `out` an iterator over `source`'s items whose calls to
/// `source`'s `next` take turns.
pub(crate) fn create_locked<'v>(
    strand: &mut Strand<'v, '_>,
    source: &Value<'v>,
    out: impl Output<'v>,
) {
    let embryo = strand.builtin_types().locked_iter.embryo(strand);
    // SAFETY: the copy moves straight into the allocated object
    let source = unsafe { source.dup() };
    embryo.finish_imm(strand, Locked(Serialized::new(source)), out);
}

/// Stores into `out` a sink writing to `source` whose calls to `source`'s
/// `put` take turns.
pub(crate) fn create_prelocked<'v>(
    strand: &mut Strand<'v, '_>,
    source: &Value<'v>,
    out: impl Output<'v>,
) {
    let embryo = strand.builtin_types().prelocked_sink.embryo(strand);
    // SAFETY: the copy moves straight into the allocated object
    let source = unsafe { source.dup() };
    embryo.finish_imm(strand, Prelocked(Serialized::new(source)), out);
}

/// Stores into `out` a version of the iterator `input` whose `next` calls take
/// turns: `input.locked()` where it has the method, else a new `locked`
/// wrapper.
pub(crate) async fn lock_input<'v, 's>(
    strand: &mut Strand<'v, 's>,
    input: &Value<'v>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    lock_with(strand, input, sym::LOCKED, out, |strand, value, out| {
        create_locked(strand, value, out)
    })
    .await
}

/// Stores into `out` a version of the sink `output` whose `put` calls take
/// turns: `output.prelocked()` where it has the method, else a new
/// `prelocked` wrapper.
pub(crate) async fn lock_output<'v, 's>(
    strand: &mut Strand<'v, 's>,
    output: &Value<'v>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    lock_with(strand, output, sym::PRELOCKED, out, |strand, value, out| {
        create_prelocked(strand, value, out)
    })
    .await
}

async fn lock_with<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    method: sym::Tag,
    mut out: Slot<'v, '_>,
    wrap: fn(&mut Strand<'v, '_>, &Value<'v>, Slot<'v, '_>),
) -> Result<'v, 's, ()> {
    let method = Sym::well_known(method);
    match method!(strand, value, method, Slot::reborrow(&mut out)) {
        Ok(()) => Ok(()),
        // A `BaseIter` or `BaseSink` with only `next` or `put`
        Err(error) if error.is_missing_field(method.as_str(strand)) => {
            wrap(strand, value, out);
            Ok(())
        }
        Err(error) => Err(error),
    }
}
