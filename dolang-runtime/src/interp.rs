use std::{future::poll_fn, hint::unreachable_unchecked, ptr, task::Poll};

use crate::{
    arg::{Arg, Args, OwnedItem},
    bytecode::UnsafeInstDecoder,
    call,
    error::{Error, ErrorKind, Result},
    frame::CallFrame,
    gc::with_pin,
    object::{
        arg::ArgAcc,
        array::Array,
        class,
        dict::Dict,
        function::Function,
        module::{Module, Namespace},
        pack,
        protocol::{Spread, Unpack as ProtoUnpack},
        range,
        record::Record,
        tuple,
    },
    redirect,
    sig::{self, Pack},
    strand::{InterruptMask, Strand},
    sym::{self, Sym},
    unpack,
    value::{Nil, Output, Singleton, Slot, StrEmbryo, Value, ValueCell, with_u8_slice},
    vm::{Alloc, AllocExt, ImportCacheEntry, ImportGuard, Vm, force_lazy_unit},
    with_interrupt_mask, with_slots, with_str,
};
use dolang_bytecode::{Opcode, builtin};

enum Status {
    Ret,
    Running,
}

impl<'v> CallFrame<'v> {
    /// Push a stack cell and return it, for an operation to write its result into.
    ///
    /// Cells at and above `sp` are always nil, so the push writes nothing.
    unsafe fn push(&self) -> Slot<'v, '_> {
        let slot = unsafe { self.slots.get_unchecked(self.sp.get()).slot() };
        self.sp.update(|s| s + 1);
        slot
    }

    /// Pop the top value into `out`.
    unsafe fn pop(&self, alloc: &mut impl Alloc<'v>, out: impl Output<'v>) {
        // Move before dropping `sp`, so the value never leaves the scanned range
        unsafe { alloc.store(out, self.top_slot()) }
        self.sp.update(|s| s - 1);
    }

    /// The top stack slot.
    unsafe fn top_slot(&self) -> Slot<'v, '_> {
        unsafe { self.slots.get_unchecked(self.sp.get() - 1).slot() }
    }

    unsafe fn discard(&self, alloc: &mut impl Alloc<'v>, count: usize) {
        let end = self.sp.get();
        self.sp.update(|s| s - count);
        unsafe {
            for slot in self.slots.get_unchecked(self.sp.get()..end) {
                alloc.store(slot.slot(), Nil);
            }
        }
    }

    unsafe fn dup(&self, alloc: &mut impl Alloc<'v>) {
        unsafe { self.pick(alloc, 0) }
    }

    unsafe fn pick(&self, alloc: &mut impl Alloc<'v>, depth: usize) {
        unsafe { self.push_local(alloc, self.sp.get() - 1 - depth) }
    }

    unsafe fn swap(&self, i: usize, j: usize) {
        unsafe {
            ptr::swap(
                self.slots.get_unchecked(self.sp.get() - 1 - i).as_ptr(),
                self.slots.get_unchecked(self.sp.get() - 1 - j).as_ptr(),
            );
        }
    }

    /// Push a copy of slot `index`.
    unsafe fn push_local(&self, alloc: &mut impl Alloc<'v>, index: usize) {
        unsafe {
            let cell = self.slots.get_unchecked(index);
            alloc.store(self.push(), cell)
        }
    }

    /// The stack slot at `index`.
    unsafe fn local(&self, index: usize) -> Slot<'v, '_> {
        unsafe { self.slots.get_unchecked(index).slot() }
    }

    /// The owned argument buffer, which [`CallFrame::scan`] roots.
    ///
    /// # Safety
    ///
    /// No other reference to the buffer may be live while the result is.
    #[expect(clippy::mut_from_ref)]
    unsafe fn items(&self) -> &mut Vec<OwnedItem<'v>> {
        unsafe { &mut *self.items.get() }
    }

    /// The owned argument buffer, shared.
    ///
    /// # Safety
    ///
    /// The buffer must not change while the result is live.
    unsafe fn owned_items(&self) -> &[OwnedItem<'v>] {
        unsafe { &*self.items.get() }
    }
}

impl<'v> Vm<'v> {
    pub(crate) async fn import_raw<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        name: &str,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        redirect!(
            strand,
            input: Singleton::Null,
            output: Singleton::Null,
            {
                let mut found = self.native_modules.borrow().contains_key(name);
                if !found {
                    let unit = self.lazy.borrow().by_module.get(name).copied();
                    if let Some(unit) = unit {
                        force_lazy_unit(strand, unit);
                        found = self.native_modules.borrow().contains_key(name);
                    }
                }
                if found {
                    let modules = self.native_modules.borrow();
                    strand.store(&mut out, &modules[name]);
                    return Ok(());
                }
                loop {
                    match self.import_cache.borrow().get(name) {
                        Some(ImportCacheEntry::Pending(guard)) => {
                            if ptr::eq(guard.owner, strand.inner) {
                                return Err(Error::cyclic_import(strand, name));
                            }
                        }
                        Some(ImportCacheEntry::Ready(value)) => {
                            strand.store(&mut out, value);
                            return Ok(());
                        }
                        None => break,
                    }
                    poll_fn(|cx| {
                        let mut borrow = self.import_cache.borrow_mut();
                        if let Some(ImportCacheEntry::Pending(guard)) = borrow.get_mut(name) {
                            if ptr::eq(guard.owner, strand.inner) {
                                return Poll::Ready(Err(Error::cyclic_import(strand, name)));
                            }
                            guard.waiters.push(cx.waker().clone());
                            Poll::Pending
                        } else {
                            Poll::Ready(Ok(()))
                        }
                    })
                    .await?;
                }

                let mut err = Error::unsupported(strand, "no importer");
                {
                    let mut borrow = self.import_cache.borrow_mut();
                    borrow.insert(
                        name.to_owned(),
                        ImportCacheEntry::Pending(ImportGuard {
                            owner: strand.inner,
                            waiters: Vec::new(),
                        }),
                    );
                }
                for importer in self.importers.iter() {
                    // Safety: each importer is written once, when it is registered.
                    let importer = unsafe { importer.as_ref() };
                    if let Err(e) = call!(strand, importer, name, Slot::reborrow(&mut out)) {
                        if e.kind() == ErrorKind::Import {
                            err = e;
                            continue;
                        }
                        self.import_cache.borrow_mut().remove(name);
                        return Err(e);
                    }
                    // SAFETY: the copy moves straight into the import cache, which, like
                    // `native_modules`, holds it for the VM's lifetime
                    let module = unsafe { out.dup() };
                    self.import_cache
                        .borrow_mut()
                        .insert(name.to_owned(), ImportCacheEntry::Ready(module));
                    return Ok(());
                }
                self.import_cache.borrow_mut().remove(name);
                Err(err)
            }
        )
    }

    #[inline(never)]
    pub(crate) async fn import<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut args: Args<'v, 'a>,
        importer: &Value<'v>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        redirect!(
            strand,
            input: Singleton::Null,
            output: Singleton::Null,
            {
                enum Mode {
                    Get,
                    Insert,
                    Module,
                }

                let (name, mode) = match args.next() {
                    Some(Arg::Key(key, slot)) if key.tag() == sym::GET => (slot, Mode::Get),
                    Some(Arg::Key(key, slot)) if key.tag() == sym::INSERT => (slot, Mode::Insert),
                    Some(Arg::Key(key, slot)) if key.tag() == sym::MODULE => (slot, Mode::Module),
                    Some(Arg::Pos(_)) => return Err(Error::unexpected_positional(strand, 0)),
                    _ => return Err(Error::missing_key(strand, Sym::well_known(sym::GET))),
                };
                let name = name
                    .as_str(strand)
                    .ok_or_else(|| Error::type_error(strand, "import must be a string"))?;
                // Pinned across the import, which runs arbitrary code
                with_str!(strand, name, |name| {
                    let components: Vec<_> = name.split('.').collect();
                    with_slots!(strand, |mut raw| {
                        if importer.is_nil() {
                            self.import_raw(strand, name, Slot::reborrow(&mut raw))
                                .await?
                        } else {
                            call!(strand, importer, name, Slot::reborrow(&mut raw))?
                        }
                        match mode {
                            Mode::Get => strand.store(out, raw),
                            Mode::Insert => {
                                let root = args
                                    .next()
                                    .ok_or_else(|| Error::missing_positional(strand, 0))?;
                                let root = match root {
                                    Arg::Pos(slot) => slot,
                                    Arg::Key(sym, _) => {
                                        return Err(Error::unexpected_key(strand, sym));
                                    }
                                };
                                let ns = root
                                    .downcast_ref(strand.builtin_types().namespace)
                                    .ok_or_else(|| {
                                        Error::type_error(strand, "import root must be a namespace")
                                    })?;
                                with_pin!(strand, ns, |ns| {
                                    ns.borrow_mut()
                                        .ok_or_else(|| Error::conflict(strand))?
                                        .insert(strand, components.get(1..).unwrap_or(&[]), raw)
                                })?;
                            }
                            Mode::Module => {
                                let mut out = out;
                                Namespace::create(strand, Slot::reborrow(&mut out));
                                let ns = out
                                    .downcast_ref(strand.builtin_types().namespace)
                                    .unwrap();
                                with_pin!(strand, ns, |ns| {
                                    ns.borrow_mut()
                                        .ok_or_else(|| Error::conflict(strand))?
                                        .insert(strand, components.get(1..).unwrap_or(&[]), raw)
                                })?;
                            }
                        }
                        Ok(())
                    })
                })
            }
        )
    }

    async fn array<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Array::from_builtin_args(strand, args, out).await
    }

    async fn tuple<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        tuple::from_builtin_args(strand, args, out).await
    }

    fn args<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, '_>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        pack::Pack::from_args(strand, args, out);
        Ok(())
    }

    fn record<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, '_>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Record::from_args(strand, args, out);
        Ok(())
    }

    async fn dict<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        Dict::from_builtin_args(strand, args, out).await
    }

    fn range<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, '_>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => mut start, mut end, mut step);
        let embryo = strand.builtin_types().range.embryo(strand);
        // SAFETY: the range is allocated; the values move straight into it
        let range =
            unsafe { range::Range::new(start.take(strand), end.take(strand), step.take(strand)) };
        embryo.finish_imm(strand, range, out);
        Ok(())
    }

    async fn iter<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => ?obj);
        if let Some(obj) = obj {
            obj.op_iter(strand, out).await
        } else {
            let inner = strand.inner;
            strand.store(out, inner.input());
            Ok(())
        }
    }

    fn concat_str<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut acc = StrEmbryo::new();
        for arg in args {
            let value = match arg {
                Arg::Pos(slot) => slot.into_ref(),
                Arg::Key(sym, _) => return Err(Error::unexpected_key(strand, sym)),
            };
            value.op_display(strand, &mut acc)?;
        }
        acc.finish(strand, out);
        Ok(())
    }

    fn concat_bin<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut acc: Vec<u8> = Vec::new();
        for arg in args {
            let value = match arg {
                Arg::Pos(slot) => slot.into_ref(),
                Arg::Key(sym, _) => return Err(Error::unexpected_key(strand, sym)),
            };
            with_u8_slice!(strand, value, |bytes| acc.extend_from_slice(bytes)).ok_or_else(
                || Error::type_error(strand, "expected binary or string value in binary concat"),
            )?;
        }
        strand.store(out, &acc[..]);
        Ok(())
    }

    fn concat_verbatim<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut acc = StrEmbryo::new();
        for arg in args {
            let value = match arg {
                Arg::Pos(slot) => slot.into_ref(),
                Arg::Key(sym, _) => return Err(Error::unexpected_key(strand, sym)),
            };
            value.op_verbatim(strand, &mut acc)?;
        }
        acc.finish(strand, out);
        Ok(())
    }

    fn arg_acc<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, '_>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let embryo = strand.builtin_types().arg_acc.embryo(strand);
        // SAFETY: the accumulator is allocated; the items move straight into it
        let items = unsafe { pack::pack_items(strand, args) };
        embryo.finish(strand, ArgAcc::new(items), out);
        Ok(())
    }

    #[inline(never)]
    fn type_test<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, '_>,
        out: Slot<'v, '_>,
        assert: bool,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => value, class);
        // The class is an ordinary runtime name, which may hold anything
        if !class.is_instance_of(strand, &strand.singletons().type_obj) {
            return with_slots!(strand, |mut actual| {
                class.op_type(strand, Slot::reborrow(&mut actual));
                let actual = actual.to_string(strand)?;
                Err(Error::type_error(
                    strand,
                    format!("type-test pattern: expected a type, got {actual}"),
                ))
            });
        }
        let matches = value.is_instance_of(strand, &class);
        if assert && !matches {
            return with_slots!(strand, |mut actual| {
                value.op_type(strand, Slot::reborrow(&mut actual));
                let expected = class.to_string(strand)?;
                let actual = actual.to_string(strand)?;
                Err(Error::type_error(
                    strand,
                    format!("expected {expected}, got {actual}"),
                ))
            });
        }
        if assert {
            strand.store(out, &Value::NIL);
        } else {
            strand.store(out, matches);
        }
        Ok(())
    }

    #[inline(never)]
    async fn guard<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        mut args: Args<'v, 'a>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        // Calling convention:
        //   arg 0: body closure (0 params)
        //   arg 1: catch-all closure (1 param) or nil
        //   arg 2: finally closure (0 params) or nil
        //   args 3..N (pairs): class_value, handler_closure (1 param)

        // Read fixed args
        let (body, catch_all, finally) = match (args.next(), args.next(), args.next()) {
            (Some(Arg::Pos(body)), Some(Arg::Pos(catch_all)), Some(Arg::Pos(finally))) => {
                (body, catch_all, finally)
            }
            _ => return Err(Error::runtime(strand, "invalid argument count")),
        };
        with_slots!(strand, |mut tmp| {
            // 1. Call body
            let mut status = call!(strand, &body, &mut out);

            // 2. On catchable error, try handlers
            status = match status {
                Ok(()) => Ok(()),
                Err(mut err) if err.catchable() => {
                    err.get_value(strand, &mut tmp);
                    // Handlers see the error being handled.  Its slot stays
                    // put while `cause` moves, and `cause` outlives the call.
                    let slot = err.slot(strand);

                    let mut cause = Some(err);
                    let res = loop {
                        let (ty, handler) = match (args.next(), args.next()) {
                            (None, None) => {
                                break if !catch_all.is_nil() {
                                    let _focus = strand.inner.focus_error(slot);
                                    call!(strand, &catch_all, &tmp, &mut out)
                                } else {
                                    Err(cause.take().unwrap())
                                };
                            }
                            (Some(Arg::Pos(c)), Some(Arg::Pos(h))) => (c, h),
                            _ => {
                                return Err(Error::runtime(strand, "invalid argument count"));
                            }
                        };
                        if tmp.is_instance_of(strand, &ty) {
                            let _focus = strand.inner.focus_error(slot);
                            break call!(strand, &handler, &tmp, &mut out);
                        }
                    };

                    if let Err(err2) = res {
                        if let Some(cause) = cause {
                            Err(err2.caused_by(strand, cause))
                        } else {
                            Err(err2)
                        }
                    } else {
                        res
                    }
                }
                err => err,
            };

            // 3. Run finally under cancel mask.  It sees the error that
            // will propagate from it, or else whatever an enclosing
            // `guard` is handling.
            if !finally.is_nil() {
                let slot = match &mut status {
                    Err(err) if err.catchable() => err.slot(strand),
                    _ => strand.inner.focused_slot(),
                };
                let _focus = strand.inner.focus_error(slot);
                let finally_status = with_interrupt_mask!(strand, InterruptMask::DO, {
                    call!(strand, &finally, &mut tmp)
                });
                match (status, finally_status) {
                    (Ok(()), Ok(())) => Ok(()),
                    (Err(e), Ok(())) | (_, Err(e)) => Err(e),
                }
            } else {
                status
            }
        })
    }

    pub(crate) fn check_trap<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
        let inner = strand.inner;
        if inner.sync_depth.get() != 0 {
            // Once spent, the budget stays at 0 for the rest of the span, so every
            // later check raises again
            let left = inner.sync_budget.get();
            if left == 0 {
                inner.sync_exhausted.set(true);
                return Err(Error::runtime(
                    strand,
                    "sync context exceeded its work budget",
                ));
            }
            inner.sync_budget.set(left - 1);
        }
        if let Some(trap) = self.trap.borrow().as_ref() {
            trap(strand)?
        }
        Ok(())
    }

    pub(crate) fn check_trap_gc<'s>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
        self.collect();
        self.check_trap(strand)
    }

    async unsafe fn expand_args<'s>(
        strand: &mut Strand<'v, 's>,
        frame: &CallFrame<'v>,
        slot: &Value<'v>,
    ) -> Result<'v, 's, ()> {
        // Each item goes straight into the frame's item buffer, which the frame's
        // scan roots.  The buffer is borrowed only for each push, since the spread
        // can collect, and a collection reads it.
        struct ArgSpread<'b, 'v> {
            frame: &'b CallFrame<'v>,
        }

        impl<'b, 'v, 's> Spread<'v, 's> for ArgSpread<'b, 'v> {
            fn positional(
                &mut self,
                strand: &mut Strand<'v, 's>,
                value: Slot<'v, '_>,
            ) -> Result<'v, 's, ()> {
                // SAFETY: the value moves from its slot into the frame's scanned item
                // buffer, and nothing else borrows the buffer during the push
                unsafe {
                    let value = ValueCell::new(strand, value);
                    self.frame.items().push((None, value));
                }
                Ok(())
            }

            fn symbol(
                &mut self,
                strand: &mut Strand<'v, 's>,
                key: Sym<'v, '_>,
                value: Slot<'v, '_>,
            ) -> Result<'v, 's, ()> {
                // SAFETY: as for `positional`; making the symbol object does not allocate
                unsafe {
                    let key = strand.sym_obj(key);
                    let value = ValueCell::new(strand, value);
                    self.frame.items().push((Some(key), value));
                }
                Ok(())
            }

            fn keyed(
                &mut self,
                strand: &mut Strand<'v, 's>,
                key: Slot<'v, '_>,
                value: Slot<'v, '_>,
            ) -> Result<'v, 's, ()> {
                if let Some(sym) = key.as_sym(strand) {
                    self.symbol(strand, sym, value)
                } else {
                    Err(Error::unexpected_key(strand, key))
                }
            }
        }

        let mut sink = ArgSpread { frame };
        slot.op_spread(strand, &mut sink).await
    }

    fn throw<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => value);
        Err(Error::from_value(strand, value))
    }

    fn stub<'a, 's>(
        &self,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args =>);
        Err(Error::runtime(strand, "stub expression evaluated"))
    }

    #[inline(never)]
    async unsafe fn marshal_var_args<'a, 's>(
        strand: &mut Strand<'v, 's>,
        frame: &'a CallFrame<'v>,
        slice: &[ValueCell<'v>],
        args: &Vec<sig::Arg<'v, '_>>,
        headroom: usize,
    ) -> Result<'v, 's, Args<'v, 'a>> {
        unsafe {
            for _ in 0..headroom {
                frame.items().push((None, ValueCell::default()));
            }
            for (slot, arg) in slice[headroom..].iter().zip(args.iter()) {
                match arg {
                    sig::Arg::Pos => {
                        let value = ValueCell::new(strand, slot.slot());
                        frame.items().push((None, value))
                    }
                    sig::Arg::Key(sym) => {
                        let key = strand.sym_obj(*sym);
                        let value = ValueCell::new(strand, slot.slot());
                        frame.items().push((Some(key), value))
                    }
                    sig::Arg::Expand => Self::expand_args(strand, frame, slot.as_ref()).await?,
                }
            }
            Ok(Args::new_owned(frame.owned_items(), headroom))
        }
    }

    #[inline]
    async unsafe fn marshal_args<'a, 's>(
        strand: &mut Strand<'v, 's>,
        frame: &'a CallFrame<'v>,
        sig: &'a Pack<'v, 'a>,
        headroom: usize,
    ) -> Result<'v, 's, Args<'v, 'a>> {
        unsafe {
            let depth = frame.sp.get();
            let slice = frame
                .slots
                .get_unchecked(depth - sig.len() - headroom..depth);
            match sig {
                Pack::Fixed(syms) => Ok(Args::new(slice, syms, headroom)),
                // Only signatures with a spread are variadic. Pinned out of line
                // in the strand: inlining the spread's future would grow every
                // frame's
                Pack::Var(args) => {
                    strand
                        .pin_future_call(async |strand| {
                            Self::marshal_var_args(strand, frame, slice, args, headroom).await
                        })
                        .await
                }
            }
        }
    }

    /// Execute a single bytecode instruction.
    ///
    /// On `Ret`, the returned value moves into `out`.
    ///
    /// ## Safety
    ///
    /// This function uses unsafe code extensively because it:
    /// - Decodes bytecode directly without bounds checking (relies on verifier)
    /// - Manipulates raw pointers into the value stack
    ///
    /// The safety invariants are:
    /// - `frame` must be valid and have sufficient stack space for the operation
    /// - `reader` must be positioned at a valid instruction opcode
    /// - The bytecode must have passed verification
    /// - Decoding instructions must be correct to avoid desyncing the reader
    ///
    /// # Scratch Slots
    ///
    /// Operands that must stay rooted across an allocation or await, such as a
    /// popped receiver or a call's result while its arguments are still on the
    /// stack, live in the `scratch` slots of a [`with_slots!`] frame around the
    /// instruction.  It runs one instruction, so they clear when it returns.
    async unsafe fn step<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        frame: &CallFrame<'v>,
        reader: &mut UnsafeInstDecoder<'_>,
        out: &mut Slot<'v, '_>,
    ) -> Result<'v, 's, Status> {
        use Opcode::*;
        // Projected tables outlive any pin, so they may be held across awaits
        let program = &frame.program;
        let symtab = program.symtab();
        let consttab = program.consttab();

        // SAFETY: This large unsafe block is necessary for performance reasons:
        // - Bytecode decoding uses unchecked accesses
        // - Bounds checking (on operand stack, upvars, etc.) is avoided where possible
        // - Runtime borrow checking is avoided
        //
        // The verifier ensures:
        // - All reachable instruction offsets are valid
        // - Operand stack depth is always in bounds
        // - Local variable indices are in bounds
        //
        // A pushed slot is used at once, and never alongside a slot for the same cell.
        unsafe {
            with_slots!(strand, |mut scratch1, mut scratch2, mut scratch3| {
                match reader.opcode() {
                    Pop => frame.discard(strand, 1),
                    Dup => frame.dup(strand),
                    Pick => frame.pick(strand, reader.usize()),
                    Swap => {
                        let i = reader.usize();
                        let j = reader.usize();
                        frame.swap(i, j);
                    }
                    LoadConst => {
                        let index = reader.usize();
                        strand.store(frame.push(), consttab.get_unchecked(index))
                    }
                    LoadLocal => {
                        let index = reader.usize();
                        frame.push_local(strand, index)
                    }
                    LoadUpvar => {
                        let index = reader.usize();
                        let depth = reader.usize();
                        frame.get_upvar(strand, index, depth, frame.push())
                    }
                    StoreLocal => {
                        let index = reader.usize();
                        frame.pop(strand, frame.local(index))
                    }
                    StoreUpvar => {
                        let index = reader.usize();
                        let depth = reader.usize();
                        frame.set_upvar(strand, index, depth, frame.top_slot());
                        frame.sp.update(|s| s - 1);
                    }
                    Get => {
                        frame.pc.set(reader.offset());
                        let index = reader.usize();
                        let sym = *symtab.get_unchecked(index);
                        let mut obj = Slot::reborrow(&mut scratch1);
                        frame.pop(strand, &mut obj);
                        obj.op_get(strand, sym, frame.push())?;
                    }
                    Set => {
                        frame.pc.set(reader.offset());
                        let index = reader.usize();
                        let sym = *symtab.get_unchecked(index);
                        let mut value = Slot::reborrow(&mut scratch1);
                        let mut obj = Slot::reborrow(&mut scratch2);
                        frame.pop(strand, &mut value);
                        frame.pop(strand, &mut obj);
                        obj.op_set(strand, sym, value)?;
                    }
                    Index => {
                        frame.pc.set(reader.offset());
                        let mut index = Slot::reborrow(&mut scratch1);
                        let mut obj = Slot::reborrow(&mut scratch2);
                        frame.pop(strand, &mut index);
                        frame.pop(strand, &mut obj);
                        obj.op_index(strand, &index, frame.push())?;
                    }
                    Assign => {
                        frame.pc.set(reader.offset());
                        let mut value = Slot::reborrow(&mut scratch1);
                        let mut index = Slot::reborrow(&mut scratch2);
                        let mut obj = Slot::reborrow(&mut scratch3);
                        frame.pop(strand, &mut value);
                        frame.pop(strand, &mut index);
                        frame.pop(strand, &mut obj);
                        obj.op_assign(strand, index, value)?;
                    }
                    PushUpvars => {
                        let count = reader.usize();
                        frame.push_upvars(strand, count)
                    }
                    // SAFETY: the popped frame is dropped at once
                    PopUpvars => drop(frame.pop_upvars(strand)),
                    Call => {
                        // Set current PC in frame header in case a backtrace is needed
                        frame.pc.set(reader.offset());
                        let index = reader.usize();
                        let sig = program.packtab().get_unchecked(index);
                        let count = sig.len() + 1;
                        let depth = frame.sp.get();
                        let mut func = Slot::reborrow(&mut scratch1);
                        let mut res = Slot::reborrow(&mut scratch2);
                        strand.store(&mut func, frame.local(depth - count));
                        let args = Self::marshal_args(strand, frame, sig, 1).await?;
                        strand.check_yield().await?;
                        func.op_call(strand, args, Slot::reborrow(&mut res)).await?;
                        frame.items().clear();
                        frame.discard(strand, count);
                        strand.store(frame.push(), res);
                    }
                    MethodCall => {
                        frame.pc.set(reader.offset());
                        let sym = reader.usize();
                        let index = reader.usize();
                        let method = *symtab.get_unchecked(sym);
                        let sig = program.packtab().get_unchecked(index);
                        let count = sig.len() + 1;
                        let depth = frame.sp.get();
                        let mut obj = Slot::reborrow(&mut scratch1);
                        let mut res = Slot::reborrow(&mut scratch2);
                        strand.store(&mut obj, frame.local(depth - count));
                        let args = Self::marshal_args(strand, frame, sig, 1).await?;
                        strand.check_yield().await?;
                        obj.op_mcall(strand, method, args, Slot::reborrow(&mut res))
                            .await?;
                        frame.discard(strand, count);
                        strand.store(frame.push(), res);
                        frame.items().clear();
                    }
                    TypeCall => {
                        frame.pc.set(reader.offset());
                        let sym = reader.usize();
                        let index = reader.usize();
                        let method = *symtab.get_unchecked(sym);
                        let sig = program.packtab().get_unchecked(index);
                        let count = sig.len() + 1;
                        let depth = frame.sp.get();
                        let mut ty = Slot::reborrow(&mut scratch1);
                        let mut res = Slot::reborrow(&mut scratch2);
                        strand.store(&mut ty, frame.local(depth - count));
                        let args = Self::marshal_args(strand, frame, sig, 1).await?;
                        strand.check_yield().await?;
                        ty.op_tcall(strand, method, args, Slot::reborrow(&mut res))
                            .await?;
                        frame.discard(strand, count);
                        strand.store(frame.push(), res);
                        frame.items().clear();
                    }
                    Builtin => {
                        frame.pc.set(reader.offset());
                        let index = reader.usize();
                        let sig = reader.usize();
                        let sig = program.packtab().get_unchecked(sig);
                        let count = sig.len();
                        let args = Self::marshal_args(strand, frame, sig, 0).await?;
                        let mut res = Slot::reborrow(&mut scratch1);
                        match index {
                            builtin::IMPORT => {
                                // Root the program's importer across the import
                                let mut importer = Slot::reborrow(&mut scratch2);
                                // SAFETY: the copy moves straight into the scratch slot
                                let value =
                                    frame.program.read(|p| p.borrow().unwrap().importer.dup());
                                strand.store(&mut importer, value);
                                // Pinned out of line in the strand: inlining the import's
                                // future would grow every frame's
                                strand
                                    .pin_future_call(async |strand| {
                                        self.import(
                                            strand,
                                            args,
                                            &importer,
                                            Slot::reborrow(&mut res),
                                        )
                                        .await
                                    })
                                    .await
                            }
                            // Each pinned out of line in the strand, as for `IMPORT`, and
                            // separately, so each allocation is sized to its own future
                            builtin::ARRAY => {
                                strand
                                    .pin_future_call(async |strand| {
                                        self.array(strand, args, Slot::reborrow(&mut res)).await
                                    })
                                    .await
                            }
                            builtin::DICT => {
                                strand
                                    .pin_future_call(async |strand| {
                                        self.dict(strand, args, Slot::reborrow(&mut res)).await
                                    })
                                    .await
                            }
                            builtin::TUPLE => {
                                strand
                                    .pin_future_call(async |strand| {
                                        self.tuple(strand, args, Slot::reborrow(&mut res)).await
                                    })
                                    .await
                            }
                            builtin::CLASS_CREATE => {
                                strand
                                    .pin_future_call(async |strand| {
                                        class::create(strand, args, Slot::reborrow(&mut res)).await
                                    })
                                    .await
                            }
                            builtin::CLASS_FREEZE => {
                                unpack!(strand, args => value);
                                class::freeze(strand, &value)?;
                                strand.store(Slot::reborrow(&mut res), value);
                                Ok(())
                            }
                            // No trap check or yield before entering the guard, as on
                            // a call's return: a resource returned by the preceding
                            // statement reaches the `try` that releases it without an
                            // interrupt in between
                            builtin::GUARD => {
                                strand
                                    .pin_future_call(async |strand| {
                                        self.guard(strand, args, Slot::reborrow(&mut res)).await
                                    })
                                    .await
                            }
                            builtin::PACK => self.args(strand, args, Slot::reborrow(&mut res)),
                            builtin::RECORD => self.record(strand, args, Slot::reborrow(&mut res)),
                            builtin::RANGE => self.range(strand, args, Slot::reborrow(&mut res)),
                            builtin::ITER => {
                                self.iter(strand, args, Slot::reborrow(&mut res)).await
                            }
                            builtin::CONCAT_STR => {
                                self.concat_str(strand, args, Slot::reborrow(&mut res))
                            }
                            builtin::CONCAT_VERBATIM => {
                                self.concat_verbatim(strand, args, Slot::reborrow(&mut res))
                            }
                            builtin::ARG_ACC => {
                                self.arg_acc(strand, args, Slot::reborrow(&mut res))
                            }
                            builtin::VALUE_ASSERT => {
                                unpack!(strand, args => value, expected);
                                if !value.eq(strand, &expected)? {
                                    // Report the mismatch even if a value can't be formatted
                                    let msg =
                                        match (expected.to_debug(strand), value.to_debug(strand)) {
                                            (Ok(expected), Ok(actual)) => {
                                                format!("expected {expected}, got {actual}")
                                            }
                                            _ => "constant pattern: value mismatch".into(),
                                        };
                                    return Err(Error::type_error(strand, msg));
                                }
                                strand.store(Slot::reborrow(&mut res), Nil);
                                Ok(())
                            }
                            builtin::TYPE_TEST | builtin::TYPE_ASSERT => self.type_test(
                                strand,
                                args,
                                Slot::reborrow(&mut res),
                                index == builtin::TYPE_ASSERT,
                            ),
                            builtin::THROW => self.throw(strand, args),
                            builtin::CONCAT_BIN => {
                                self.concat_bin(strand, args, Slot::reborrow(&mut res))
                            }
                            builtin::FMT_VALUE => {
                                let global = strand.vm().state::<crate::stdlib::fmt::Tag>();
                                crate::stdlib::fmt::create(
                                    strand,
                                    global,
                                    crate::value::fmt::Spec::default(),
                                    args,
                                    Slot::reborrow(&mut res),
                                )
                            }
                            builtin::FMT_PARAM => {
                                let global = strand.vm().state::<crate::stdlib::fmt::Tag>();
                                crate::stdlib::fmt::create_fmt_param(
                                    strand,
                                    global,
                                    args,
                                    Slot::reborrow(&mut res),
                                )
                            }
                            builtin::FMT => {
                                let global = strand.vm().state::<crate::stdlib::fmt::Tag>();
                                crate::stdlib::fmt::create_fmt(
                                    strand,
                                    global,
                                    args,
                                    Slot::reborrow(&mut res),
                                )
                            }
                            builtin::STUB => self.stub(strand, args),
                            _ => unreachable_unchecked(),
                        }?;
                        frame.discard(strand, count);
                        strand.store(frame.push(), res);
                        frame.items().clear();
                    }
                    inst @ (Neg | Not | BitNot) => {
                        frame.pc.set(reader.offset());
                        let mut slot = Slot::reborrow(&mut scratch1);
                        frame.pop(strand, &mut slot);
                        let out = frame.push();
                        match inst {
                            Neg => slot.op_neg(strand, out),
                            Not => slot.op_not(strand, out),
                            BitNot => slot.op_bnot(strand, out),
                            _ => unreachable_unchecked(),
                        }?;
                    }
                    Close => {
                        let index = reader.usize();
                        let embryo = strand.builtin_types().function.embryo(strand);
                        // SAFETY: the program and upvar chain move straight into the
                        // allocated function
                        let func = Function::new(frame.program.dup(), frame.upvars(), index);
                        embryo.finish_imm(strand, func, frame.push());
                    }
                    inst @ (BitAnd | BitOr | BitXor | Shl | Shr | Add | Sub | Mul | Div | Ediv
                    | Mod | Eq | Ne | Lt | Gt | Lte | Gte) => {
                        frame.pc.set(reader.offset());
                        let mut left = Slot::reborrow(&mut scratch1);
                        let mut right = Slot::reborrow(&mut scratch2);
                        frame.pop(strand, &mut right);
                        frame.pop(strand, &mut left);
                        let out = frame.push();
                        match inst {
                            BitAnd => left.op_band(strand, &right, out),
                            BitOr => left.op_bor(strand, &right, out),
                            BitXor => left.op_bxor(strand, &right, out),
                            Shl => left.op_shl(strand, &right, out),
                            Shr => left.op_shr(strand, &right, out),
                            Add => left.op_add(strand, &right, out),
                            Div => left.op_div(strand, &right, out),
                            Ediv => left.op_ediv(strand, &right, out),
                            Mod => left.op_mod(strand, &right, out),
                            Mul => left.op_mul(strand, &right, out),
                            Sub => left.op_sub(strand, &right, out),
                            Eq => left.op_eq(strand, &right, out),
                            Ne => left.op_ne(strand, &right, out),
                            Lt => left.op_lt(strand, &right, out),
                            Gt => left.op_gt(strand, &right, out),
                            Lte => left.op_lte(strand, &right, out),
                            Gte => left.op_gte(strand, &right, out),
                            _ => unreachable_unchecked(),
                        }?;
                    }
                    Ret => {
                        frame.pop(strand, out);
                        return Ok(Status::Ret);
                    }
                    Branch => {
                        let offset = reader.isize();
                        if offset < 0 {
                            frame.pc.set(reader.offset());
                            strand.check_yield().await?
                        }
                        reader.seek(offset)
                    }
                    op @ (BranchTrue | BranchFalse) => {
                        frame.pc.set(reader.offset());
                        let offset = reader.isize();
                        let mut slot = Slot::reborrow(&mut scratch1);
                        frame.pop(strand, &mut slot);
                        if offset < 0 {
                            strand.check_yield().await?
                        }
                        let value = slot.op_bool(strand)?;
                        if (op == BranchTrue) == value {
                            reader.seek(offset)
                        }
                    }
                    Reify => {
                        let index = reader.usize();
                        let sig = program.packtab().get_unchecked(index);
                        let embryo = self.builtin_types().module.embryo(strand);
                        // SAFETY: the program and the popped upvar frame move straight
                        // into the allocated module
                        let upvars = frame.pop_upvars(strand);
                        let value = Module::from_upvars_syms(
                            frame.program.dup(),
                            upvars,
                            match sig {
                                Pack::Fixed(syms) => syms.iter().cloned(),
                                Pack::Var(_) => unreachable!(),
                            },
                        );
                        embryo.finish_imm(strand, value, frame.push());
                    }
                    Next => {
                        frame.pc.set(reader.offset());
                        let mut value = Slot::reborrow(&mut scratch1);
                        frame.pop(strand, &mut value);
                        let flag = value.op_next(strand, frame.push()).await?;
                        strand.store(frame.push(), flag);
                    }
                    Unpack => {
                        // Set current PC in frame header in case a backtrace is needed
                        frame.pc.set(reader.offset());
                        let index = reader.usize();
                        let mut value = Slot::reborrow(&mut scratch1);
                        frame.pop(strand, &mut value);
                        let sig = program.unpacktab().get_unchecked(index);
                        let depth = frame.sp.get();
                        let slice = frame.slots.get_unchecked(depth..depth + sig.len());
                        frame.sp.update(|s| s + sig.len());
                        value
                            .op_unpack(strand, ProtoUnpack::new(sig, slice))
                            .await?;
                    }
                    // Conditional unpack: on success the unpacked values are left on the
                    // operand stack exactly as `Unpack` leaves them; on a shape mismatch
                    // they are discarded and control branches instead.  Errors that are
                    // not shape mismatches propagate, so a genuine fault inside a
                    // user-defined `(unpack)` method is never mistaken for a failed match.
                    UnpackBranch => {
                        // Set current PC in frame header in case a backtrace is needed
                        frame.pc.set(reader.offset());
                        let index = reader.usize();
                        let offset = reader.isize();
                        let mut value = Slot::reborrow(&mut scratch1);
                        frame.pop(strand, &mut value);
                        let sig = program.unpacktab().get_unchecked(index);
                        let depth = frame.sp.get();
                        let slice = frame.slots.get_unchecked(depth..depth + sig.len());
                        frame.sp.update(|s| s + sig.len());
                        if offset < 0 {
                            strand.check_yield().await?
                        }
                        let matched =
                            match value.op_unpack(strand, ProtoUnpack::new(sig, slice)).await {
                                Ok(()) => true,
                                Err(e) if e.is_shape_error() => false,
                                Err(e) => return Err(e),
                            };
                        if !matched {
                            // Release the slots reserved above, clearing them so the
                            // collector does not see partially written values
                            frame.discard(strand, sig.len());
                            reader.seek(offset)
                        }
                    }
                    ElseFallthrough => {
                        frame.pc.set(reader.offset());
                        let message = match reader.usize() {
                            0 => "`let` else block did not diverge",
                            _ => "`bind` else block did not diverge",
                        };
                        return Err(Error::runtime(strand, message));
                    }
                    // Non-local branch: jump to a target frame outside the current call
                    // stack. Used to implement break/continue/return across closure
                    // boundaries.
                    //
                    // The `indicator` value tells the target what kind of jump this is:
                    // - 0: break
                    // - 1: continue
                    // - 2: return
                    NlBranch => {
                        frame.pc.set(reader.offset());
                        let depth = reader.usize();
                        let indicator = reader.usize() as u8;
                        let Some(weak) = frame.nl_target(depth) else {
                            return Err(Error::runtime(strand, "stale non-local branch"));
                        };
                        return Err(Error::non_local_jump(indicator, weak));
                    }
                    // Non-local guard: creates a closure to mark an NlBranch boundary and
                    // immediately invokes it, catching an NlBranch exception.
                    //
                    // Stack effect: ... -> ... result indicator
                    // - If the guarded function returns normally: pushes result, NIL
                    //   indicator
                    // - If an NlBranch is caught: pushes NIL result, indicator value
                    NlGuard => {
                        frame.pc.set(reader.offset());
                        // Push marker upvar frame used as NlBranch target
                        frame.push_upvars(strand, 0);
                        let index = reader.usize();
                        let mut func = Slot::reborrow(&mut scratch1);
                        let mut res = Slot::reborrow(&mut scratch2);
                        // Create and call the closure that will execute the guarded code
                        let embryo = strand.builtin_types().function.embryo(strand);
                        // SAFETY: the program and upvar chain move straight into the
                        // allocated function
                        let closure = Function::new(frame.program.dup(), frame.upvars(), index);
                        embryo.finish_imm(strand, closure, &mut func);
                        let call_result = func
                            .op_call(strand, Args::new(&[], &[], 0), Slot::reborrow(&mut res))
                            .await;
                        // Pop the guard's upvar frame and mark it stale so future jumps to
                        // it fail
                        // SAFETY: the popped frame is only compared and dropped below;
                        // nothing allocates while it is held
                        let guard = frame.pop_upvars(strand);
                        guard.read(|p| p.annex().prefix.stale.set(true));
                        // Check if this was a normal return or a caught NlBranch
                        match call_result {
                            Ok(()) => {
                                drop(guard);
                                strand.store(frame.push(), res);
                                strand.store(frame.push(), Nil);
                            }
                            Err(err) => {
                                if let Some((indicator, weak)) = err.as_nl_branch()
                                    && weak.ptr_eq_strong(&guard)
                                {
                                    drop(guard);
                                    strand.store(frame.push(), Nil);
                                    strand.store(frame.push(), &Value::from_i16(indicator.into()));
                                } else {
                                    return Err(err);
                                }
                            }
                        }
                    }
                }
                Ok(Status::Running)
            })
        }
    }

    /// Run `frame`, first unpacking `args` into it, if given.
    ///
    /// The frame is entered before unpacking, so the collector scans its slots
    /// while they fill, and an unpack error is attributed to the called function.
    ///
    /// # Safety
    /// With `args`, as for [`CallFrame::unpack_unchecked`].
    pub(crate) async unsafe fn run<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        frame: &CallFrame<'v>,
        args: Option<Args<'v, '_>>,
        mut out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let loaded = &frame.program;
        let mut reader = UnsafeInstDecoder::new(
            &loaded.bytecode()[loaded.funcs()[frame.func].0.bytecode.clone()],
        );
        // SAFETY: `frame` is a live Do frame whose parent is `strand`'s frame, and the scope
        // is a local that is dropped before `frame`
        let mut scope = unsafe { strand.enter_do_frame(frame) }?;
        if let Some(args) = args {
            // SAFETY: as for this function
            if let Err(e) = unsafe { frame.unpack_unchecked(&mut scope, args) } {
                return scope.finish(Err(e));
            }
        }
        let res = loop {
            // SAFETY: `frame` is live and verified, and `reader` decodes its function from
            // the start, one instruction per step
            match unsafe { self.step(&mut scope, frame, &mut reader, &mut out) }.await {
                Ok(Status::Ret) => break Ok(()),
                Ok(Status::Running) => (),
                Err(e) => break Err(e),
            }
        };
        scope.finish(res)
    }
}
