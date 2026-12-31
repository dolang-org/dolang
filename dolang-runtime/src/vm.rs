use std::{
    any::TypeId,
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{HashMap, hash_map::Entry},
    future::Future,
    hash::{BuildHasher, DefaultHasher, RandomState},
    io,
    marker::PhantomData,
    mem,
    ops::{ControlFlow, Deref, DerefMut},
    pin::Pin,
    ptr::NonNull,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use dolang_util::{alias, mono::MonoVec, verified::Verified};
use futures::{
    channel::{mpsc, oneshot},
    stream::{FuturesUnordered, StreamExt},
};

/// Maximum size in bytes of a serialized bytecode file accepted by the VM.
pub const MAX_BYTECODE_FILE_SIZE: usize = crate::bytecode::MAX_FILE_SIZE;

use crate::{
    DebugCache, Func, Program, ProgramAnnex,
    arg::Args,
    bytecode::file,
    error::{Error, Result},
    frame::{self, CallFrame},
    gc::{
        self, Boxable, Gc,
        arena::{Arena, Header, Scan, Visit},
    },
    object::{
        BuiltinTypes, Singletons, TypeTable, array,
        array_view::{self, ArrayLike},
        dict,
        dict_view::{self, DictLike},
        float,
        function::NativeFunction,
        int,
        module::{Native as NativeModule, NativeField},
        native::{Instance, Object, ObjectVtbl, Type, TypeBuilder},
        protocol::GcObj,
        set,
        sym::SymObj,
    },
    sig::{self, UnpackKey, UnpackKeyKind},
    stdlib,
    strand::{
        InterruptId, InterruptMask, InterruptToken, Local, LocalKey, LocalRootKey, LocalVtbl,
        Pinned, SlotCells, Strand, StrandGroup, StrandInner, StrandRing, StrandSnapshot,
        with_slots_dynamic,
    },
    sym::{self, Sym},
    unpack,
    value::{Input, Nil, Output, Slot, Value, ValueCell},
};

/// Aborts every strand of the VM once the main strand's token is aborted, so a
/// background strand can't outlast it.
struct AbortWatch<'v> {
    vm: &'v Vm<'v>,
    main: InterruptToken<'v>,
    registration: Cell<Option<InterruptId>>,
}

impl<'v> AbortWatch<'v> {
    fn new(vm: &'v Vm<'v>, main: InterruptToken<'v>) -> Self {
        Self {
            vm,
            main,
            registration: Cell::new(None),
        }
    }

    fn poll(&self, cx: &mut Context<'_>) {
        if self.vm.aborted.get() {
            return;
        }
        if let Some(id) = self.registration.take() {
            self.main.unregister(id);
        }
        // Masking the other causes registers for abort alone
        match self.main.register(cx.waker(), InterruptMask::DO) {
            Some(id) => self.registration.set(Some(id)),
            None => StrandInner::abort_all(self.vm),
        }
    }
}

impl Drop for AbortWatch<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.registration.take() {
            self.main.unregister(id);
        }
    }
}

/// The VM isn't inside [`Builder::enter`], so it can't run a task.
#[derive(Clone, Copy, Debug)]
pub struct NotRunning;

impl std::fmt::Display for NotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VM is not running")
    }
}

impl std::error::Error for NotRunning {}

/// A spawned background strand future.
pub(crate) type SpawnedFuture<'v> = Pin<Box<dyn Future<Output = ()> + 'v>>;

pub(crate) struct ImportGuard<'v> {
    pub(crate) owner: *const StrandInner<'v>,
    pub(crate) waiters: Vec<Waker>,
}

impl<'v> Drop for ImportGuard<'v> {
    fn drop(&mut self) {
        for waker in self.waiters.drain(..) {
            waker.wake()
        }
    }
}

pub(crate) enum ImportCacheEntry<'v> {
    Pending(ImportGuard<'v>),
    Ready(Value<'v>),
}

pub(crate) struct ErasedState {
    ptr: NonNull<()>,
    free: unsafe fn(NonNull<()>),
}

impl Drop for ErasedState {
    fn drop(&mut self) {
        unsafe { (self.free)(self.ptr) }
    }
}

/// Names the state type stored under a unique VM state key.
pub trait StateTag: 'static {
    type State<'v>: 'v;
}

pub(crate) mod private {
    pub struct Sealed;
}

/// VM-scoped global state.
pub struct State<'v, T: 'v>(NonNull<T>, PhantomData<(&'v mut T, &'v mut &'v ())>);

impl<'v, T: 'v> Copy for State<'v, T> {}

impl<'v, T: 'v> Clone for State<'v, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'v, T: 'v> Deref for State<'v, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.0.as_ptr() }
    }
}

impl<'v, T: 'v> AsRef<T> for State<'v, T> {
    fn as_ref(&self) -> &T {
        unsafe { &*self.0.as_ptr() }
    }
}

/// Capability to allocate or otherwise perturb GC state in controlled ways.
///
/// Dyn-compatible, so a function can take `&mut dyn Alloc<'v>`. The generic operations live
/// in [`AllocExt`], which every `Alloc` implements.
pub trait Alloc<'v> {
    #[doc(hidden)]
    fn alloc_vm(&mut self, _: private::Sealed) -> &'v Vm<'v>;
}

/// Lets a `&mut dyn Alloc<'v>` be passed where `impl Alloc<'v>` is expected.
impl<'v, A: Alloc<'v> + ?Sized> Alloc<'v> for &mut A {
    fn alloc_vm(&mut self, _: private::Sealed) -> &'v Vm<'v> {
        (**self).alloc_vm(private::Sealed)
    }
}

/// Operations available on every [`Alloc`], including `dyn Alloc`: writes, lazy setup, and
/// constructing values that need nothing rooted while they are built.
pub trait AllocExt<'v>: Alloc<'v> {
    /// Run the lazy setup declared under tag `K` with [`Builder::lazy`], unless it has
    /// already run.
    ///
    /// Does nothing if no lazy setup is declared under `K`, so a crate can move between eager
    /// and lazy registration without affecting callers.
    fn force<K: StateTag>(&mut self) {
        let mut alloc = self;
        let vm = alloc.alloc_vm(private::Sealed);
        let unit = vm.lazy.borrow().by_tag.get(&TypeId::of::<K>()).copied();
        if let Some(unit) = unit {
            force_lazy_unit(&mut alloc, unit);
        }
    }

    /// Run the lazy setup declared under `K`, then fetch the state registered with that
    /// tag.
    ///
    /// # Panics
    ///
    /// Panics if no state is registered under `K` once the setup has run.
    fn force_state<K: StateTag>(&mut self) -> State<'v, K::State<'v>> {
        self.force::<K>();
        self.alloc_vm(private::Sealed).state::<K>()
    }

    /// Store `input` into `out`.
    #[inline]
    fn store(&mut self, mut out: impl Output<'v>, mut input: impl Input<'v>) {
        let mut alloc = self;
        let slot = out.as_slot(crate::value::private::Sealed);
        input.input_take(&mut alloc, slot, crate::value::private::Sealed);
    }

    /// Swap the values of two outputs.
    #[inline]
    fn swap(&mut self, mut a: impl Output<'v>, mut b: impl Output<'v>) {
        let mut a = a.as_slot(crate::value::private::Sealed);
        let mut b = b.as_slot(crate::value::private::Sealed);
        Slot::swap_raw(&mut a, &mut b);
    }

    /// Store a new empty array into `out`.
    #[inline]
    fn new_array(&mut self, mut out: impl Output<'v>) {
        let mut alloc = self;
        new_array_inner(&mut alloc, Slot::from_output(&mut out))
    }

    /// Store a new empty dict into `out`.
    #[inline]
    fn new_dict(&mut self, mut out: impl Output<'v>) {
        let mut alloc = self;
        new_dict_inner(&mut alloc, Slot::from_output(&mut out))
    }

    /// Store a new empty set into `out`.
    #[inline]
    fn new_set(&mut self, mut out: impl Output<'v>) {
        let mut alloc = self;
        new_set_inner(&mut alloc, Slot::from_output(&mut out))
    }

    /// Intern `name` and store the symbol into `out`, as the `sym` function does.
    #[inline]
    fn intern_sym(&mut self, name: &str, mut out: impl Output<'v>) {
        let mut alloc = self;
        intern_sym_inner(&mut alloc, name, Slot::from_output(&mut out));
    }

    /// Store a callable wrapping the async Rust function `func` into `out`.
    #[inline]
    fn native_function<F>(&mut self, func: F, mut out: impl Output<'v>)
    where
        F: for<'a, 's> AsyncFn(
                &mut Strand<'v, 's>,
                Args<'v, 'a>,
                Slot<'v, 'a>,
            ) -> Result<'v, 's, ()>
            + 'v,
    {
        let mut alloc = self;
        native_function_inner(
            &mut alloc,
            NativeFunction::new(func, "<native>", "<function>"),
            Slot::from_output(&mut out),
        )
    }

    /// Store a callable wrapping the async Rust function `func` with a bound argument into
    /// `out`.
    ///
    /// A closure cannot ordinarily capture a `Value`; `func` receives `bound` as its
    /// second argument instead.
    #[inline]
    fn bound_function<F>(&mut self, func: F, mut bound: impl Input<'v>, mut out: impl Output<'v>)
    where
        F: for<'a, 's> AsyncFn(
                &mut Strand<'v, 's>,
                &Value<'v>,
                Args<'v, 'a>,
                Slot<'v, 'a>,
            ) -> Result<'v, 's, ()>
            + 'v,
    {
        let mut alloc = self;
        bound_function_inner(
            &mut alloc,
            NativeFunction::bound(func),
            &mut bound,
            Slot::from_output(&mut out),
        )
    }

    /// Store a lazy array view of `owner`, projected by `view`, into `out`.
    #[inline]
    fn array_view<I: ArrayLike<'v>>(
        &mut self,
        owner: Instance<'v, '_, I::Object>,
        view: I,
        mut out: impl Output<'v>,
    ) {
        let mut alloc = self;
        array_view::create(&mut alloc, owner, view, Slot::from_output(&mut out))
    }

    /// Store a dictionary view of `owner`, projected by `view`, into `out`.
    #[inline]
    fn dict_view<I: DictLike<'v>>(
        &mut self,
        owner: Instance<'v, '_, I::Object>,
        view: I,
        mut out: impl Output<'v>,
    ) {
        let mut alloc = self;
        dict_view::create(&mut alloc, owner, view, Slot::from_output(&mut out))
    }
}

impl<'v, A: Alloc<'v> + ?Sized> AllocExt<'v> for A {}

fn new_array_inner<'v>(alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) {
    let types = alloc.alloc_vm(private::Sealed).builtin_types();
    types.array.create(alloc, array::Array::new(), out)
}

fn new_dict_inner<'v>(alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) {
    let types = alloc.alloc_vm(private::Sealed).builtin_types();
    types.dict.create(alloc, dict::Dict::new(), out)
}

fn new_set_inner<'v>(alloc: &mut dyn Alloc<'v>, out: Slot<'v, '_>) {
    let types = alloc.alloc_vm(private::Sealed).builtin_types();
    types.set.create(alloc, set::Set::new(), out)
}

fn intern_sym_inner<'v>(alloc: &mut dyn Alloc<'v>, name: &str, out: Slot<'v, '_>) {
    let vm = alloc.alloc_vm(private::Sealed);
    // SAFETY: stored into the scanned `out` at once
    let sym = unsafe { Value::from_object(vm.sym_register_obj(name)) };
    alloc.store(out, sym);
}

fn native_function_inner<'v>(
    alloc: &mut dyn Alloc<'v>,
    func: NativeFunction<'v>,
    out: Slot<'v, '_>,
) {
    let types = alloc.alloc_vm(private::Sealed).builtin_types();
    types.native_function.create_imm(alloc, func, out)
}

fn bound_function_inner<'v>(
    alloc: &mut dyn Alloc<'v>,
    func: NativeFunction<'v>,
    bound: &mut dyn Input<'v>,
    mut out: Slot<'v, '_>,
) {
    // Root the bound value in `out` while the function is allocated.
    bound.input_take(
        alloc,
        Slot::reborrow(&mut out),
        crate::value::private::Sealed,
    );
    let types = alloc.alloc_vm(private::Sealed).builtin_types();
    let embryo = types.native_function.embryo(alloc);
    // SAFETY: the function is allocated; the bound value moves from the rooted `out`
    // into its payload with no allocation in between
    let bound = unsafe { ValueCell::from_value(out.take(alloc)) };
    embryo.finish_imm(alloc, func.with_bound(bound), out)
}

type LazyInit<'v> = Box<dyn FnOnce(&mut Register<'v>) + 'v>;

enum LazyPhase<'v> {
    Pending(LazyInit<'v>),
    Running,
    Done,
}

struct LazyUnit<'v> {
    tag: TypeId,
    tag_name: &'static str,
    modules: Box<[&'v str]>,
    phase: LazyPhase<'v>,
}

/// Setups declared with [`Builder::lazy`].
#[derive(Default)]
pub(crate) struct LazyTable<'v> {
    units: Vec<LazyUnit<'v>>,
    by_tag: HashMap<TypeId, usize>,
    pub(crate) by_module: HashMap<&'v str, usize>,
    /// Units whose setup is on the call stack, innermost last.
    running: Vec<usize>,
}

/// Run the setup of a lazy unit unless it has already run.
///
/// Requiring `Alloc` ties forcing to a context that may allocate.
pub(crate) fn force_lazy_unit<'v>(alloc: &mut dyn Alloc<'v>, unit: usize) {
    let vm = alloc.alloc_vm(private::Sealed);
    let init = {
        let mut lazy = vm.lazy.borrow_mut();
        let lazy = &mut *lazy;
        let entry = &mut lazy.units[unit];
        match mem::replace(&mut entry.phase, LazyPhase::Running) {
            LazyPhase::Pending(init) => {
                lazy.running.push(unit);
                init
            }
            LazyPhase::Running => panic!("cyclic initialization of lazy unit {}", entry.tag_name),
            LazyPhase::Done => {
                entry.phase = LazyPhase::Done;
                return;
            }
        }
    };

    // Safety: `alloc` holds allocation capability for `vm`, and the register is only lent out
    // behind `&mut` for the duration of `init`
    let mut reg = unsafe { Register::new(vm) };
    init(&mut reg);

    let mut lazy = vm.lazy.borrow_mut();
    let lazy = &mut *lazy;
    lazy.running.pop();
    let entry = &mut lazy.units[unit];
    let native_modules = vm.native_modules.borrow();
    if let Some(name) = entry
        .modules
        .iter()
        .find(|name| !native_modules.contains_key(**name))
    {
        panic!(
            "lazy unit {} did not register declared module {name}",
            entry.tag_name
        );
    }
    assert!(
        vm.state.borrow().contains_key(&entry.tag),
        "lazy unit {} did not register its state",
        entry.tag_name
    );
    entry.phase = LazyPhase::Done;
}

/// The default for [`Builder::work_budget`]
const DEFAULT_WORK_BUDGET: i32 = 100_000;

type YieldHook<'v> = dyn for<'s, 'b> Fn(&'b mut Strand<'v, 's>) -> Pinned<'v, 's, 'b, ()> + 'v;
type ChannelFactory<'v> = dyn for<'s> Fn(&mut Strand<'v, 's>, Slot<'v, '_>, Slot<'v, '_>) + 'v;
type IoErrorHandler<'v> = dyn for<'s> Fn(&mut Strand<'v, 's>, io::Error) -> Error<'v, 's> + 'v;

/// VM handle.
///
/// Many core operations require a VM handle, such as instantiating Do value types.
///
/// Other handles automatically dereference to this type and can be used in its place:
/// - [`Builder`]
/// - [`Register`]
/// - [`Strand`]
pub struct Vm<'v> {
    hash_state: RandomState,
    pub(crate) import_cache: RefCell<HashMap<String, ImportCacheEntry<'v>>>,
    pub(crate) native_modules: RefCell<HashMap<&'v str, Value<'v>>>,
    pub(crate) importers: MonoVec<ValueCell<'v>>,
    pub(crate) pipe_handler: RefCell<Option<Box<ChannelFactory<'v>>>>,
    /// The negated work budget: a strand's work counter may not go below it
    pub(crate) work_floor: Cell<i32>,
    pub(crate) yield_hook: RefCell<Option<Box<YieldHook<'v>>>>,
    pub(crate) io_error_handler: RefCell<Option<Box<IoErrorHandler<'v>>>>,
    // SAFETY: GC objects may point into state, so `arena` must be cleared first (but not dropped)
    pub(crate) state: RefCell<HashMap<TypeId, ErasedState>>,
    // SAFETY: must be unregistered after clearing GC objects and state, as this invalidates
    // all Sym<'v, 'v>
    pub(crate) symroots: MonoVec<GcObj<'v, SymObj>>,
    pub(crate) symtab: sym::Table<'v>,
    // SAFETY: must be dropped before arena, as it holds GC objects
    pub(crate) singletons: Singletons<'v>,
    // SAFETY: must be dropped before any vtbls
    pub(crate) arena: Arena<'v>,
    // SAFETY: this field is self-referential; so it must drop before `types`
    pub(crate) builtin_types: BuiltinTypes<'v>,
    pub(crate) types: TypeTable<'v>,
    /// Class object singletons for user-registered [`Object`] types.
    pub(crate) type_singletons: MonoVec<ValueCell<'v>>,
    /// Instance vtbls of user-registered [`Object`] types that declared an error
    /// kind via a nominal supertype.
    ///
    /// A native error type carries its own representation rather than a boxed
    /// error, so [`crate::error::Error::kind`] classifies its instances by
    /// looking their vtbl up here. Only types that declared a kind appear, which
    /// in practice is a handful per VM.
    pub(crate) error_kind_vtbls: MonoVec<NonNull<ObjectVtbl<'v>>>,
    pub(crate) locals: MonoVec<LocalVtbl<'v>>,
    pub(crate) local_root_count: Cell<usize>,
    /// Sends tasks to the event loop; `None` outside [`Builder::enter`].
    pub(crate) spawn_tx: RefCell<Option<mpsc::UnboundedSender<SpawnedFuture<'v>>>>,
    /// Set once the main future has finished, when `enter` only waits for the
    /// tasks left: new tasks still run, but strands can't be spawned.
    pub(crate) draining: Cell<bool>,
    /// Running top-level strands: the main strand and background strands that
    /// have been polled at least once.
    pub(crate) strands: StrandRing,
    /// Set once the main strand is aborted: every top-level strand, including
    /// any linked later, is aborted too.
    pub(crate) aborted: Cell<bool>,
    /// Next strand handle ID; IDs are never reused.
    pub(crate) next_strand_id: Cell<u64>,
    // Strings that have to be allocated for the lifetime of the VM
    pub(crate) strings: RefCell<Vec<alias::Box<str>>>,
    // SAFETY: pending setups may capture GC values, so this must be cleared before `arena`
    pub(crate) lazy: RefCell<LazyTable<'v>>,
}

impl<'v> Drop for Vm<'v> {
    fn drop(&mut self) {
        // Drop things in a safe order
        *self.lazy.get_mut() = Default::default();
        self.import_cache.get_mut().clear();
        self.native_modules.get_mut().clear();
        self.importers.drain().for_each(drop);
        *self.pipe_handler.get_mut() = None;
        *self.io_error_handler.get_mut() = None;
        self.type_singletons.drain().for_each(drop);
        // Close spawn channel (should already be None after enter() returns)
        self.spawn_tx.get_mut().take();
        // GC objects could point into state, so clear it before state
        self.arena.clear();
        // Anything that still points into state at this point is bound to be leaked
        self.state.get_mut().clear();
        self.symroots.drain().for_each(drop);
        self.symtab.clear();
    }
}

impl<'v> Vm<'v> {
    /// Build a value hasher with the VM's shared seed.
    #[inline]
    pub(crate) fn hasher(&self) -> DefaultHasher {
        self.hash_state.build_hasher()
    }

    #[doc(hidden)]
    // For internal use only. Extensions may need to invalidate importer-provided
    // modules when their backing provider is unregistered.
    pub fn evict_import_cache(&self, name: &str) {
        self.import_cache.borrow_mut().remove(name);
    }

    /// Spawn a background task on the VM event loop.
    ///
    /// The task is polled alongside the main future passed to [`Builder::enter`]
    /// and any background strands spawned by the runtime. Tasks spawned this way
    /// run until completion, even if the caller that scheduled them has already
    /// returned.
    ///
    /// # Panics
    ///
    /// Panics if called after the VM has left [`Builder::enter`].
    pub fn spawn_task(&self, task: impl Future<Output = ()> + 'v) {
        self.spawn_tx
            .borrow()
            .as_ref()
            .expect("vm task spawned outside enter()")
            .unbounded_send(Box::pin(task))
            .expect("spawn channel closed");
    }

    /// Capture every running strand and its backtrace.
    ///
    /// Unlike `strand.snapshot` in Do, this needs no [`Strand`], so a host can call it
    /// from outside the VM, such as from a signal handler's future. The VM's event loop
    /// does the capture between strand polls, so the future passed to
    /// [`Builder::enter`] must be polled alongside this one. Strands that haven't
    /// started running are not included.
    ///
    /// It works until [`Builder::enter`] returns, including while that waits for
    /// background strands after the main future finishes.
    pub async fn snapshot(&'v self) -> std::result::Result<Vec<StrandSnapshot>, NotRunning> {
        let (tx, rx) = oneshot::channel();
        let task = async move {
            // Safety: only `enter` polls tasks, and it polls one future at a time, so
            // no strand is running
            let _ = tx.send(unsafe { StrandSnapshot::capture(self) });
        };
        self.spawn_tx
            .borrow()
            .as_ref()
            .ok_or(NotRunning)?
            .unbounded_send(Box::pin(task))
            .map_err(|_| NotRunning)?;
        rx.await.map_err(|_| NotRunning)
    }

    pub(crate) fn string(&self, str: &str) -> &'v str {
        let str = alias::Box::new_str(str);
        let ptr = &raw const *str;
        self.strings.borrow_mut().push(str);
        unsafe { &*ptr }
    }

    /// Returns the approximate size of allocated GC objects in bytes.
    #[inline]
    pub fn gc_allocated_size(&self) -> usize {
        self.arena().allocated()
    }

    /// Fetch previously-registered state handle
    ///
    /// # Panics
    ///
    /// Panics if no state is registered under `K`. State registered by a lazy setup
    /// that hasn't run yet is not registered; use [`AllocExt::force_state`] to run it first.
    #[inline]
    pub fn state<K: StateTag>(&self) -> State<'v, K::State<'v>> {
        match self.try_state::<K>() {
            Some(state) => state,
            None => self.state_missing(TypeId::of::<K>()),
        }
    }

    /// Fetch previously-registered state handle, if any.
    ///
    /// Returns `None` for state registered by a lazy setup that hasn't run yet.
    #[inline]
    pub fn try_state<K: StateTag>(&self) -> Option<State<'v, K::State<'v>>> {
        self.state
            .borrow()
            .get(&TypeId::of::<K>())
            // SAFETY: registration under K stores only K::State<'v>.
            .map(|entry| State(entry.ptr.cast::<K::State<'v>>(), PhantomData))
    }

    #[cold]
    #[inline(never)]
    fn state_missing(&self, tag: TypeId) -> ! {
        let lazy = self.lazy.borrow();
        if let Some(&unit) = lazy.by_tag.get(&tag)
            && !matches!(lazy.units[unit].phase, LazyPhase::Done)
        {
            panic!(
                "state of lazy unit {} has not been initialized; use `AllocExt::force_state`",
                lazy.units[unit].tag_name
            )
        }
        panic!("state not registered")
    }

    /// Insert a native module, enforcing ownership of names declared by lazy units.
    fn insert_native_module(
        &self,
        alloc: &mut dyn Alloc<'v>,
        name: &'v str,
        mut module: Slot<'v, '_>,
    ) {
        {
            let lazy = self.lazy.borrow();
            let owner = lazy.by_module.get(name).copied();
            let running = lazy.running.last().copied();
            match (owner, running) {
                (owner, running) if owner == running => {}
                (Some(owner), _) => panic!(
                    "module {name} is declared by lazy unit {}",
                    lazy.units[owner].tag_name
                ),
                (None, Some(running)) => panic!(
                    "lazy unit {} registered undeclared module {name}",
                    lazy.units[running].tag_name
                ),
                (None, None) => unreachable!(),
            }
        }
        // SAFETY: the module moves straight into the scanned table
        let module = unsafe { module.take(alloc) };
        let replaced = self.native_modules.borrow_mut().insert(name, module);
        drop(replaced);
    }

    pub(crate) fn arena(&self) -> &Arena<'v> {
        &self.arena
    }

    pub(crate) fn name_for_sym<'a>(&self, sym: Sym<'v, 'a>) -> &'a str {
        self.symtab.name(sym)
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn sym_register_obj(&self, name: &str) -> GcObj<'v, SymObj> {
        // SAFETY: the caller's contract
        unsafe {
            self.symtab
                .register(self.arena(), self.builtin_types.sym, name)
        }
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn sym_register_unique_obj(&self, name: &str) -> GcObj<'v, SymObj> {
        // SAFETY: the caller's contract
        unsafe {
            self.symtab
                .register_unique(self.arena(), self.builtin_types.sym, name)
        }
    }

    /// # Safety
    /// The result is a loose owned reference: it must move straight into a scanned
    /// location, with no allocation or strand access in between.
    pub(crate) unsafe fn sym_obj(&self, sym: Sym<'v, '_>) -> GcObj<'v, SymObj> {
        // SAFETY: the caller's contract
        unsafe { self.symtab.obj(sym) }
    }

    /// Whether `sym` is a private-field symbol.
    pub(crate) fn sym_private(&self, sym: Sym<'v, '_>) -> bool {
        self.symtab.private(sym)
    }

    /// Collect cycles if enough allocations have accumulated, pruning dead
    /// symbols afterward.
    pub(crate) fn collect(&self) {
        if self.arena.collect() {
            self.symtab.gc();
        }
    }

    /// Unconditionally collect cycles and prune dead symbols.
    pub(crate) fn collect_full(&self) {
        self.arena.collect_full();
        self.symtab.gc();
    }

    /// The type object of a registered native type.
    pub(crate) fn type_singleton(&self, idx: usize) -> &Value<'v> {
        // Safety: each singleton is written once, when its type is registered.
        unsafe { self.type_singletons[idx].as_ref() }
    }

    pub(crate) fn builtin_types(&self) -> &BuiltinTypes<'v> {
        &self.builtin_types
    }

    pub(crate) fn singletons(&self) -> &Singletons<'v> {
        &self.singletons
    }

    /// Load and deserialize bytecode into a Program object.
    ///
    /// # Bytecode Loading Process
    ///
    /// This function transforms serialized bytecode into runtime data structures:
    ///
    /// 1. **Index**: Use the tables decoded and verified by [`Bytecode::new`]
    /// 2. **Function Table**: Build function descriptors with bytecode ranges
    /// 3. **Symbol Table**: Register symbols in the VM's symbol table
    /// 4. **Constant Table**: Convert file constants into runtime Values
    /// 5. **Pack/Unpack Tables**: Build argument packing/unpacking specifications
    /// 6. **Debug Info**: Process source maps for stack traces
    ///
    /// # Table Transformation
    ///
    /// Each bytecode table is transformed for runtime efficiency:
    /// - `symtab`: File symbol indices → registered Symbol objects
    /// - `consttab`: Serialized constants → runtime Value objects
    /// - `packtab`: Argument patterns → sig::Pack specifications
    /// - `unpacktab`: Function signatures → sig::Unpack with default values
    /// - `sourcemap`: Delta-encoded offsets → (offset, line, file) tuples
    ///
    /// # Safety
    /// The program is loose: the caller must move it straight into a scanned location.
    unsafe fn load_bytecode(
        strand: &mut Strand<'v, '_>,
        bytecode: Bytecode,
        importer: &mut dyn Input<'v>,
    ) -> Gc<'v, Program<'v>> {
        let Bytecode {
            bytes,
            content: verified,
        } = bytecode;
        let main = verified.main(&bytes);
        let main_start = verified.main.start;
        let debugbintab = verified.debug.clone();
        let verified = &verified.index;

        let funcs: alias::Box<_> = verified
            .functab
            .content
            .iter()
            .map(|e| {
                let code = &e.func.bytecode;
                (
                    Func {
                        sig: e.func.sig,
                        locals: e.func.locals,
                        upvars: e.func.upvars.clone(),
                        bytecode: main_start + code.start..main_start + code.end,
                    },
                    e.cert.max_operand_depth + e.func.locals,
                )
            })
            .collect();

        // The symbol roots, then the constants, then the importer build in rooted slots,
        // and move into the program once its allocation exists.
        let nsyms = verified.symtab.content.len();
        let nconsts = verified.consttab.content.len();
        with_slots_dynamic!(strand, nsyms + nconsts + 1, |slots| {
            let mut slots: Vec<_> = slots.into_iter().collect();
            let (syms, rest) = slots.split_at_mut(nsyms);
            let (consts, importer_slot) = rest.split_at_mut(nconsts);
            let importer_slot = &mut importer_slot[0];
            strand.store(&mut *importer_slot, importer);
            let sym_ty = strand.builtin_types().sym;
            for (i, s) in verified.symtab.content.iter().enumerate() {
                let name = std::str::from_utf8(&main[s.name.clone()]).expect("verified UTF-8");
                // SAFETY: the new symbol is stored into its rooted slot at once
                let sym = unsafe {
                    if s.private {
                        strand.sym_register_unique_obj(name)
                    } else {
                        strand.sym_register_obj(name)
                    }
                };
                strand.store(&mut syms[i], &sym);
            }
            // SAFETY (each `Sym`): the symbol slots stay rooted, unwritten, until the program
            // owns their symbols, which then root the `Sym`s for the program's life
            let syms = &*syms;
            let symroot = |i: usize| syms[i].downcast_ref(sym_ty).expect("symbol");
            let symtab: Vec<Sym<'v, 'v>> = (0..nsyms)
                .map(|i| unsafe { Sym::from_obj(symroot(i)) })
                .collect();
            for (i, c) in verified.consttab.content.iter().enumerate() {
                let out = &mut consts[i];
                match c {
                    file::Const::Nil => strand.store(out, Nil),
                    file::Const::Int(v) => strand.store(out, *v),
                    file::Const::VerbatimInt(v, file::StrId { start, end }) => {
                        let s = std::str::from_utf8(&main[*start..*end]).expect("verified UTF-8");
                        let verbatim = strand.builtin_types().verbatim_int;
                        verbatim.create_imm(strand, int::Verbatim::new(*v, s), out);
                    }
                    file::Const::F64(v) => strand.store(out, *v),
                    file::Const::VerbatimF64(v, file::StrId { start, end }) => {
                        let s = std::str::from_utf8(&main[*start..*end]).expect("verified UTF-8");
                        let verbatim = strand.builtin_types().verbatim_f64;
                        verbatim.create_imm(strand, float::Verbatim::new(*v, s), out);
                    }
                    file::Const::Bool(v) => strand.store(out, *v),
                    file::Const::Str(file::StrId { start, end }) => {
                        // Safety: the verifier checks that string constants are UTF-8
                        let s = unsafe { std::str::from_utf8_unchecked(&main[*start..*end]) };
                        strand.store(out, s);
                    }
                    file::Const::Bin(file::BinId { start, end }) => {
                        strand.store(out, &main[*start..*end]);
                    }
                    file::Const::Sym(idx) => strand.store(out, symtab[*idx]),
                }
            }

            let embryo = unsafe { gc::Embryo::<Header, Program>::new_sized(strand.arena()) };
            // SAFETY (from here to the finish): the program is allocated, and nothing
            // allocates before its tables move into it
            let symroots: Vec<_> = (0..nsyms).map(|i| unsafe { symroot(i).dup() }).collect();
            let importer = unsafe { importer_slot.take(strand) };
            let consttab: alias::Box<_> = consts
                .iter_mut()
                .map(|slot| unsafe { slot.take(strand) })
                .collect();

            let packtab: alias::Box<_> = verified
                .packtab
                .content
                .iter()
                .map(|s| {
                    if s.iter().any(|p| matches!(p, dolang_bytecode::Arg::Pack)) {
                        sig::Pack::Var(
                            s.iter()
                                .map(|p| match p {
                                    dolang_bytecode::Arg::Value => sig::Arg::Pos,
                                    dolang_bytecode::Arg::Pack => sig::Arg::Expand,
                                    dolang_bytecode::Arg::Key(id) => {
                                        sig::Arg::Key(unsafe { Sym::from_obj(&symroots[*id]) })
                                    }
                                })
                                .collect(),
                        )
                    } else {
                        sig::Pack::Fixed(
                            s.iter()
                                .map(|p| match p {
                                    dolang_bytecode::Arg::Value => None,
                                    dolang_bytecode::Arg::Pack => unreachable!(),
                                    dolang_bytecode::Arg::Key(id) => Some(symtab[*id]),
                                })
                                .collect(),
                        )
                    }
                })
                .collect();

            let unpacktab: alias::Box<_> = verified
                .unpacktab
                .content
                .iter()
                .map(|u| {
                    sig::Unpack::new(
                        u.required,
                        u.optional
                            .iter()
                            .map(|d| unsafe { consttab[*d].dup() })
                            .collect(),
                        u.keys
                            .iter()
                            .map(
                                |dolang_bytecode::file::UnpackKey { kind, default }| unsafe {
                                    UnpackKey {
                                        kind: match kind {
                                            dolang_bytecode::file::UnpackKeyKind::Sym(idx) => {
                                                UnpackKeyKind::Sym(symtab[*idx])
                                            }
                                            dolang_bytecode::file::UnpackKeyKind::Const(idx) => {
                                                UnpackKeyKind::Const(consttab[*idx].dup())
                                            }
                                        },
                                        default: default.map(|d| consttab[d].dup()),
                                    }
                                },
                            )
                            .collect(),
                        u.variadic,
                    )
                })
                .collect::<Vec<_>>()
                .into();

            let module_name = verified.module_name.clone().map(|id| id.start..id.end);

            let funcdebugtab = verified.funcdebugtab.clone();

            // Safety: the header belongs to the embryo's arena and carries `Program`'s
            // vtable.
            unsafe {
                embryo.finish_sized(
                    Header::new(
                        strand.arena(),
                        NonNull::from_ref(<Program as Boxable<Header>>::VTBL),
                    ),
                    Program { importer },
                    ProgramAnnex {
                        bytecode: bytes,
                        funcs,
                        symroots,
                        symtab,
                        consttab,
                        packtab,
                        unpacktab,
                        debugbintab,
                        funcdebugtab,
                        debug: alias::Box::new(DebugCache::default()),
                        module_name,
                    },
                )
            }
        })
    }
}

/// Appends an empty cell to one of the VM's root lists and yields its slot to fill.
pub(crate) fn root_slot<'v, 'a>(roots: &'a MonoVec<ValueCell<'v>>) -> Slot<'v, 'a> {
    // Safety: the cell is new, so nothing else accesses it while the slot lives.
    unsafe { roots.push_ref(ValueCell::default()).slot() }
}

/// Builder for configuring native modules.
///
/// # Native Module Creation
///
/// Native modules allow embedding Rust code into the Do runtime. This builder
/// provides a convenient API for defining functions and values that will be
/// available to Do code.
///
/// # Example
///
/// ```ignore
/// builder.module("my_module")
///     .function("greet", async |strand, args, out| {
///         strand.store(out, "Hello!");
///         Ok(())
///     })
///     .commit();
/// ```
#[must_use]
pub struct ModuleBuilder<'v, 'a> {
    name: &'v str,
    vm: &'a mut Register<'v>,
    staging: Rc<Staging<'v>>,
    _scan: Scan<'v>,
}

/// A native module's members while it is built, and the cell it is created into.
#[derive(Default)]
struct Staging<'v> {
    contents: RefCell<Vec<(Sym<'v, 'v>, NativeField<'v>)>>,
    module: ValueCell<'v>,
}

impl<'v> Staging<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.contents
            .borrow()
            .iter()
            .try_for_each(|(_, field)| field.accept(visit))?;
        self.module.accept(visit)
    }
}

impl<'v, 'a> ModuleBuilder<'v, 'a> {
    #[inline(never)]
    fn push(&mut self, sym: Sym<'v, 'v>, field: NativeField<'v>) {
        self.staging.contents.borrow_mut().push((sym, field));
    }

    /// Stage a value member, created by `create` into its rooted cell.
    #[inline(never)]
    fn push_value(
        &mut self,
        sym: Sym<'v, 'v>,
        create: &mut dyn FnMut(&mut Register<'v>, Slot<'v, '_>),
    ) {
        let index = {
            let mut contents = self.staging.contents.borrow_mut();
            contents.push((sym, NativeField::Value(ValueCell::default())));
            contents.len() - 1
        };
        // No mutable borrow of the list is held while `create` allocates, so a collection
        // can scan it.
        let contents = self.staging.contents.borrow();
        let NativeField::Value(cell) = &contents[index].1 else {
            unreachable!()
        };
        // SAFETY: the cell was just staged, and nothing else reaches it while the slot lives
        create(self.vm, unsafe { cell.slot() });
    }

    fn push_native_function(&mut self, name: &str, func: NativeFunction<'v>) {
        let sym = self.vm.sym(name);
        let handle = self.vm.inner.builtin_types.native_function;
        let mut func = Some(func);
        self.push_value(sym, &mut |vm, out| {
            handle.create_imm(vm, func.take().unwrap(), out)
        });
    }

    /// Create a native function in the module with the given name.
    ///
    /// ## Function Signature
    ///
    /// The function must be async and accept three parameters:
    /// - `strand: &mut Strand<'v, 's>` - The current execution strand for async operations
    /// - `args: Args<'v, 'b>` - Arguments passed from the Do code
    /// - `out: Slot<'v, 'b>` - Output slot where the return value should be stored
    ///
    /// The function must return `Result<'v, 's, ()>` where:
    /// - `Ok(())` indicates success
    /// - `Err(...)` propagates an error to the Do code
    ///
    /// ## Example
    ///
    /// ```ignore
    /// .function("add", async |strand, args, out| {
    ///     unpack!(strand, args => a, b);
    ///     let a = a.as_i64(strand).ok_or_else(|| Error::type_error(strand, "expected Int"))?;
    ///     let b = b.as_i64(strand).ok_or_else(|| Error::type_error(strand, "expected Int"))?;
    ///     strand.store(out, a + b);
    ///     Ok(())
    /// })
    /// ```
    ///
    /// ## Type Parameters
    ///
    /// - `F`: The async function type.
    pub fn function<F>(mut self, name: &str, f: F) -> Self
    where
        F: for<'b, 's> AsyncFn(
                &mut Strand<'v, 's>,
                Args<'v, 'b>,
                Slot<'v, 'b>,
            ) -> Result<'v, 's, ()>
            + 'v,
    {
        let interned = self.vm.inner.string(name);
        let func = NativeFunction::new(f, self.name, interned);
        self.push_native_function(name, func);
        self
    }

    pub(crate) fn function_without_frame<F>(mut self, name: &str, f: F) -> Self
    where
        F: for<'b, 's> AsyncFn(
                &mut Strand<'v, 's>,
                Args<'v, 'b>,
                Slot<'v, 'b>,
            ) -> Result<'v, 's, ()>
            + 'v,
    {
        let interned = self.vm.inner.string(name);
        let func = NativeFunction::without_frame(f, self.name, interned);
        self.push_native_function(name, func);
        self
    }

    /// Create a native function with scratch [`Slot`]s for temporary values.
    ///
    /// This is a convenience wrapper around [`ModuleBuilder::function`] that
    /// roots the slots, as [`with_slots!`](crate::with_slots) does, before invoking your
    /// function.
    ///
    /// ## Example
    ///
    /// ```ignore
    /// strand.function_with_slots("process", async |strand, args, out, [mut temp1, mut temp2]| {
    ///     // temp1 and temp2 are available for use
    /// })
    /// ```
    pub fn function_with_slots<const N: usize>(
        self,
        name: &'v str,
        f: impl for<'b, 's> AsyncFn(
            &mut Strand<'v, 's>,
            Args<'v, 'b>,
            Slot<'v, 'b>,
            [Slot<'v, 'b>; N],
        ) -> Result<'v, 's, ()>
        + 'v,
    ) -> Self {
        self.function(name, async move |strand, args, out| {
            let cells = SlotCells::new();
            let mut scope = strand.slot_scope(&cells);
            // Safety: the scope is a local that nothing can move or forget
            let (strand, slots) = unsafe { scope.enter_slots() };
            f(strand, args, out, slots).await
        })
    }

    /// Add a constant value to the module.
    ///
    /// # Example
    ///
    /// ```ignore
    /// builder.value("PI", std::f64::consts::PI)
    /// builder.value("version", "1.0.0")
    /// ```
    #[inline]
    pub fn value(mut self, name: &str, mut value: impl Input<'v>) -> Self {
        self.push_input(name, &mut value);
        self
    }

    fn push_input(&mut self, name: &str, value: &mut dyn Input<'v>) {
        let sym = self.vm.sym(name);
        self.push_value(sym, &mut |vm, out| {
            value.input_take(vm, out, crate::value::private::Sealed);
        });
    }

    /// Register a computed value getter in the module.
    ///
    /// The closure is invoked each time the field is read.
    pub fn get<F>(mut self, name: &str, f: F) -> Self
    where
        F: for<'b, 's> Fn(&mut Strand<'v, 's>, Slot<'v, 'b>) -> Result<'v, 's, ()> + 'v,
    {
        let sym = self.vm.sym(name);
        self.push(sym, NativeField::Getter(Box::new(f)));
        self
    }

    /// Register a computed value getter with scratch [`Slot`]s for temporary values.
    pub fn get_with_slots<const N: usize>(
        self,
        name: &str,
        f: impl for<'b, 's> Fn(
            &mut Strand<'v, 's>,
            Slot<'v, 'b>,
            [Slot<'v, 'b>; N],
        ) -> Result<'v, 's, ()>
        + 'v,
    ) -> Self {
        self.get(name, move |strand, out| {
            let cells = SlotCells::<N>::new();
            let mut scope = strand.slot_scope(&cells);
            // Safety: the scope is a local that nothing can move or forget
            let (strand, slots) = unsafe { scope.enter_slots() };
            f(strand, out, slots)
        })
    }

    /// Create a native object in the module
    pub fn object<T: Object<'v>>(mut self, name: &str, ty: Type<'v, T>, value: T) -> Self
    where
        T::Annex: Default,
    {
        let sym = self.vm.sym(name);
        let mut value = Some(value);
        self.push_value(sym, &mut |vm, out| {
            ty.create(vm, value.take().unwrap(), out)
        });
        self
    }

    /// Create a native object in the module with an annex
    pub fn object_with_annex<T: Object<'v>>(
        mut self,
        name: &str,
        ty: Type<'v, T>,
        value: T,
        annex: T::Annex,
    ) -> Self {
        let sym = self.vm.sym(name);
        let mut payload = Some((value, annex));
        self.push_value(sym, &mut |vm, out| {
            let (value, annex) = payload.take().unwrap();
            ty.create_with_annex(vm, value, annex, out)
        });
        self
    }

    /// Register the module with the VM.
    ///
    /// # Returns
    ///
    /// Returns a reference to the [`Register`] to allow method chaining for
    /// additional configuration.
    ///
    /// # Example
    ///
    /// ```ignore
    /// vm.module("http")
    ///     .function("get", http_get)
    ///     .commit();
    /// // Module is now available to Do code
    /// ```
    pub fn commit(self) -> &'a mut Register<'v> {
        let ModuleBuilder {
            name,
            vm,
            staging,
            _scan,
        } = self;
        {
            let mut items = staging.contents.borrow_mut();
            items.sort_by_key(|(sym, _)| *sym);
            for pair in items.windows(2) {
                if pair[0].0 == pair[1].0 {
                    panic!(
                        "duplicate native module member {name}.{}",
                        pair[0].0.as_str(vm.inner),
                    );
                }
            }
        }

        let embryo = vm.inner.builtin_types.native_module.embryo(vm);
        let items = mem::take(&mut *staging.contents.borrow_mut());
        // SAFETY: the module cell is reached only through this slot while it lives
        embryo.finish_imm(vm, NativeModule::new(name, items), unsafe {
            staging.module.slot()
        });
        // SAFETY: as above
        let inner = vm.inner;
        inner.insert_native_module(vm, name, unsafe { staging.module.slot() });
        vm
    }
}

/// Handle for registering symbols, state, native types, and native modules.
///
/// [`Builder`] and [`TypeBuilder`] dereference to this type, so setup code that only
/// registers things should take `&mut Register<'v>`.
///
/// A `Register` is only ever lent out behind `&mut`. It implements [`Alloc`], so holding one
/// by value would permit allocation outside a context that owns that capability.
pub struct Register<'v> {
    pub(crate) inner: &'v Vm<'v>,
}

impl<'v> Register<'v> {
    /// # Safety
    ///
    /// The result must only be lent out as `&mut Register` from a context that already holds
    /// allocation capability for `vm`.
    pub(crate) unsafe fn new(vm: &'v Vm<'v>) -> Self {
        Self { inner: vm }
    }

    /// The VM's singletons, borrowed for the VM's lifetime rather than the register's, so
    /// registration code can pass them by reference while building.
    pub(crate) fn singletons(&self) -> &'v Singletons<'v> {
        &self.inner.singletons
    }
}

impl<'v> Alloc<'v> for Register<'v> {
    fn alloc_vm(&mut self, _: private::Sealed) -> &'v Vm<'v> {
        self.inner
    }
}

impl<'v> Deref for Register<'v> {
    type Target = Vm<'v>;

    fn deref(&self) -> &Self::Target {
        self.inner
    }
}

impl<'v> AsRef<Vm<'v>> for Register<'v> {
    fn as_ref(&self) -> &Vm<'v> {
        self.inner
    }
}

/// Virtual machine builder.
///
/// Dereferences to [`Register`] for registration. Configuration that affects every strand
/// (strand-local keys, importers, the work budget) is only available here.
pub struct Builder<'v> {
    reg: Register<'v>,
}

impl<'v> Alloc<'v> for Builder<'v> {
    fn alloc_vm(&mut self, _: private::Sealed) -> &'v Vm<'v> {
        self.reg.inner
    }
}

impl<'v> Deref for Builder<'v> {
    type Target = Register<'v>;

    fn deref(&self) -> &Self::Target {
        &self.reg
    }
}

impl<'v> DerefMut for Builder<'v> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.reg
    }
}

impl<'v> AsRef<Vm<'v>> for Builder<'v> {
    fn as_ref(&self) -> &Vm<'v> {
        self.reg.inner
    }
}

impl Builder<'static> {
    /// Build new VM.  The provided function is called with a handle which can be
    /// used to configure and enter the VM.
    pub async fn build<R>(f: impl for<'v> AsyncFnOnce(&mut Builder<'v>) -> R) -> R {
        let mut types = TypeTable::new();

        let builtin_types = BuiltinTypes::new(&mut types);

        let arena = Arena::new();
        let symtab = sym::Table::new(
            // Safety: this transmute represents the promise that anything allocated
            // when constructing the table will remain valid for `'v`; the constructor
            // doesn't actually capture this arena reference, so it's OK that it's moved
            // into the VM below
            unsafe { mem::transmute::<&Arena<'_>, &Arena<'_>>(&arena) },
            builtin_types.sym,
        );

        // Create builtin class singleton objects
        let builtin_classes = Singletons::new(&arena, &builtin_types);

        let vm = Vm {
            hash_state: RandomState::new(),
            arena,
            builtin_types,
            singletons: builtin_classes,
            types,
            symtab,
            symroots: Default::default(),
            state: Default::default(),
            native_modules: Default::default(),
            importers: Default::default(),
            pipe_handler: Default::default(),
            work_floor: Cell::new(-DEFAULT_WORK_BUDGET),
            yield_hook: Default::default(),
            io_error_handler: Default::default(),
            import_cache: Default::default(),
            locals: Default::default(),
            local_root_count: Cell::new(0),
            spawn_tx: Default::default(),
            draining: Cell::new(false),
            strands: Default::default(),
            aborted: Cell::new(false),
            next_strand_id: Cell::new(1),
            strings: Default::default(),
            type_singletons: Default::default(),
            error_kind_vtbls: Default::default(),
            lazy: Default::default(),
        };

        // `vm` is at its final address from here on
        vm.strands.init();

        // Safety: VM is kept alive for the same duration as its contents, as it's self-referential.
        // `vm` is not moved after this point and outlives `this`, which is the only way the
        // reference escapes; every `'v`-branded value is confined to `f`, which returns before
        // `vm` is dropped
        // The builder holds allocation capability, so lending out its `Register` is sound
        let mut this = Builder {
            reg: unsafe {
                Register::new(mem::transmute::<&Vm<'static>, &'static Vm<'static>>(&vm))
            },
        };

        stdlib::configure(&mut this);
        f(&mut this).await
    }
}

impl<'v> Register<'v> {
    /// Resolve a name to a symbol. The returned symbol will live for the life of the VM.
    #[inline(never)]
    pub fn sym(&mut self, name: &str) -> Sym<'v, 'v> {
        // SAFETY: the symbol moves straight into `symroots`, which keeps it for the VM's
        // lifetime (a permanent root, like the singletons)
        let root = unsafe {
            self.inner
                .symtab
                .register(self.inner.arena(), self.inner.builtin_types().sym, name)
        };
        // SAFETY: symroots keeps symbol rooted indefinitely (until VM is dropped).
        let sym = unsafe { Sym::from_obj(&root) };
        self.inner.symroots.push(root);
        sym
    }

    /// Register custom state that will live for the life of the VM, and can therefore be
    /// referenced by native objects, functions, and modules, etc.
    ///
    /// A tag accepts only the state type it names:
    ///
    /// ```compile_fail,E0308
    /// use dolang_runtime::vm::{Register, StateTag};
    /// struct CountTag;
    /// impl StateTag for CountTag {
    ///     type State<'v> = usize;
    /// }
    /// fn register(reg: &mut Register<'_>) {
    ///     reg.register_state::<CountTag>(String::new());
    /// }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if state is already registered under `K`.
    pub fn register_state<K: StateTag>(&mut self, value: K::State<'v>) -> State<'v, K::State<'v>> {
        match self.inner.state.borrow_mut().entry(TypeId::of::<K>()) {
            Entry::Occupied(_) => panic!("duplicate state registration"),
            Entry::Vacant(entry) => {
                let state = alias::Box::into_non_null(alias::Box::new(value));
                entry.insert(ErasedState {
                    ptr: state.cast(),
                    free: |ptr| {
                        // SAFETY: this pointer was allocated as K::State<'v> above.
                        let _ = unsafe { alias::Box::from_non_null(ptr.cast::<K::State<'v>>()) };
                    },
                });
                State(state, PhantomData)
            }
        }
    }

    /// Register a native object type.
    ///
    /// Once registered, native objects can be instantiated with [`Type::create`]. Native objects
    /// can also be registered as module items with [`ModuleBuilder::object`], or as entire
    /// modules with [`Register::module_object`].
    ///
    /// The type's class object singleton is initialized with default values for `T::Type` and
    /// `T::TypeAnnex`.
    ///
    /// Use [`Register::build_type`] when you need to customize registration before committing it.
    pub fn register_type<T: Object<'v>>(&mut self) -> Type<'v, T>
    where
        T::Type: Default,
        T::TypeAnnex: Default,
    {
        self.build_type(Default::default(), Default::default())
            .build()
    }

    /// Begin registering a native object type with explicit class object state and annex.
    ///
    /// The returned [`TypeBuilder`] has already been passed through [`Object::build`]. Finish
    /// registration with [`TypeBuilder::build`].
    ///
    /// See [`Register::register_type`] for the common case where `T::Type` and `T::TypeAnnex`
    /// are both `Default`.
    pub fn build_type<T: Object<'v>>(
        &mut self,
        value: T::Type,
        annex: T::TypeAnnex,
    ) -> TypeBuilder<'v, '_, T> {
        T::build(TypeBuilder::<T>::new(self, value, annex))
    }

    /// Registers a native module which may be imported by Do code with the provided name.
    /// The returned builder object must be used to configure the module and finished
    /// with [`ModuleBuilder::commit`].
    ///
    /// The contents of native modules are immutable.
    pub fn module<'a>(&'a mut self, name: &'a str) -> ModuleBuilder<'v, 'a> {
        let staging = Rc::new(Staging::default());
        let rooted = Rc::clone(&staging);
        // SAFETY: the staging owns every value it visits, and changes only through its
        // `RefCell` and value cells, never during a collection
        let scan = unsafe { self.inner.arena().scan(move |visit| rooted.accept(visit)) };
        ModuleBuilder {
            name: self.inner.string(name),
            vm: self,
            staging,
            _scan: scan,
        }
    }

    /// Registers a native object as an importable module with the provided name.  This
    /// allows full control over the behavior of the module.  The object must implement
    /// [`Object::get`] in order for item imports to succeed.
    pub fn module_object<T: Object<'v>>(
        &mut self,
        name: &str,
        ty: &Type<'v, T>,
        value: T,
    ) -> &mut Self
    where
        T::Annex: Default,
    {
        let name = self.inner.string(name);
        let module = Rc::new(ValueCell::default());
        let rooted = Rc::clone(&module);
        // SAFETY: the closure visits the one cell, which owns its value
        let _scan = unsafe { self.inner.arena().scan(move |visit| rooted.accept(visit)) };
        // SAFETY: the cell is reached only through this slot while it lives
        ty.create(self, value, unsafe { module.slot() });
        // SAFETY: as above
        let inner = self.inner;
        inner.insert_native_module(self, name, unsafe { module.slot() });
        self
    }

    /// Registers a native object with an annex as an importable module with the provided name.
    pub fn module_object_with_annex<T: Object<'v>>(
        &mut self,
        name: &str,
        ty: &Type<'v, T>,
        value: T,
        annex: T::Annex,
    ) -> &mut Self {
        let name = self.inner.string(name);
        let module = Rc::new(ValueCell::default());
        let rooted = Rc::clone(&module);
        // SAFETY: the closure visits the one cell, which owns its value
        let _scan = unsafe { self.inner.arena().scan(move |visit| rooted.accept(visit)) };
        // SAFETY: the cell is reached only through this slot while it lives
        ty.create_with_annex(self, value, annex, unsafe { module.slot() });
        // SAFETY: as above
        let inner = self.inner;
        inner.insert_native_module(self, name, unsafe { module.slot() });
        self
    }
}

impl<'v> Builder<'v> {
    /// Register strand-local state key.
    pub fn local<T: Local<'v>>(&mut self) -> LocalKey<'v, T> {
        let index = self.reg.inner.locals.len();
        let vtbl = LocalVtbl::new::<T>();
        self.reg.inner.locals.push(vtbl);
        // Safety: index matches position of vtbl in vector
        unsafe { LocalKey::new(index) }
    }

    /// Register a strand-local GC root key.
    pub fn local_root(&mut self) -> LocalRootKey<'v> {
        let index = self.reg.inner.local_root_count.get();
        self.reg.inner.local_root_count.set(index + 1);
        LocalRootKey::new(index)
    }

    /// Declare a lazy setup under tag `K`.
    ///
    /// `init` runs at most once: when Do code imports one of `modules`, or when Rust code
    /// calls [`AllocExt::force`] with `K`. Declaring the setup under the tag naming the state it
    /// registers lets [`AllocExt::force_state`] run it and fetch that state in one step.
    ///
    /// `init` must register state under `K`, every module in `modules`, and no other modules.
    /// Strand-local keys and importers are only available on `Builder`; reserve them
    /// before declaring the setup and move them into `init`.
    ///
    /// # Panics
    ///
    /// Panics if a setup is already declared under `K`, or if a module in `modules` is already
    /// registered or declared by another setup.
    pub fn lazy<K: StateTag>(
        &mut self,
        modules: &[&str],
        init: impl FnOnce(&mut Register<'v>) + 'v,
    ) -> &mut Self {
        let vm = self.reg.inner;
        let tag_name = std::any::type_name::<K>();
        let mut lazy = vm.lazy.borrow_mut();
        let lazy = &mut *lazy;
        let unit = lazy.units.len();
        match lazy.by_tag.entry(TypeId::of::<K>()) {
            Entry::Occupied(_) => panic!("duplicate lazy unit {tag_name}"),
            Entry::Vacant(entry) => {
                entry.insert(unit);
            }
        }
        let native_modules = vm.native_modules.borrow();
        let modules = modules
            .iter()
            .map(|name| {
                if native_modules.contains_key(*name) || lazy.by_module.contains_key(*name) {
                    panic!("module {name} declared by lazy unit {tag_name} is already registered");
                }
                let name = vm.string(name);
                lazy.by_module.insert(name, unit);
                name
            })
            .collect();
        lazy.units.push(LazyUnit {
            tag: TypeId::of::<K>(),
            tag_name,
            modules,
            phase: LazyPhase::Pending(Box::new(init)),
        });
        drop(native_modules);
        self
    }

    // Internal function for dolang-ext-shell only
    #[doc(hidden)]
    pub fn pipe_handler(
        &mut self,
        factory: impl for<'s> Fn(&mut Strand<'v, 's>, Slot<'v, '_>, Slot<'v, '_>) + 'v,
    ) -> &mut Self {
        *self.reg.inner.pipe_handler.borrow_mut() = Some(Box::new(factory));
        self
    }

    /// Registers a module importer function.  Do `import` statements check 3 sources of modules
    /// in order:
    ///
    /// 1. Native modules (registered with [`Register::module`] or [`Register::module_object`]).
    /// 2. Cached, previously imported Do modules.
    /// 3. Module importers in order of registration.  If any succeed, the module is cached so long as it
    ///    remains referenced.
    ///
    /// A typical importer should try the following sequence of steps :
    /// 1. If applicable, locate cached bytecode for the named module
    ///     - Decode it with [`Bytecode::new`]. If that fails (e.g. version mismatch), treat
    ///       the cache as expired; otherwise run it. Errors from running it are the module's own
    ///       and must not trigger a recompile.
    /// 2. If cached bytecode is not available, locate and compile Do source for the named module
    ///     - A typical organization scheme is to replace `.` in the module name with path separators,
    ///       append `.dol` to the result, then search one or more source paths for the resulting
    ///       relative path.
    ///     - Compile the source code in module mode with the Do `compile` module.
    ///     - If this fails, log any emitted diagnostics and return [`Error::compile()`].
    ///     - Try to run the bytecode
    /// 3. On success, pass back the verbatim result of [`Bytecode::run`] in `out` on success,
    ///    or the returned error on failure.
    ///
    /// Of course, you're free to construct and return any sort of result or error whatsoever.
    /// Note that `import` statements that import individual items from modules do so through
    /// field access (equivalent to `.field` syntax).
    ///
    /// The importer runs with strand input and output redirected to `std.null`.
    /// Input ends immediately and output is discarded; the caller's channels are
    /// restored when import resolution returns or raises.
    ///
    /// # Arguments
    /// - `import`: takes 3 arguments
    ///   * `strand`: the current strand
    ///   * `name`: the name of the module, conventionally in lower-case dotted form, e.g. `foo.bar.baz`
    ///   * `out`: an output slot to fill with the result
    pub fn importer(
        &mut self,
        import: impl for<'b, 's> AsyncFn(
            &'b mut Strand<'v, 's>,
            &'b str,
            Slot<'v, 'b>,
        ) -> Result<'v, 's, ()>
        + 'v,
    ) -> &mut Self {
        let vtbl = self.reg.inner.builtin_types.native_function;
        let func = NativeFunction::new(
            async move |strand, args, out| {
                unpack!(strand, args => name);
                let name = name.to_string(strand)?;
                import(strand, &name, out).await
            },
            "<host>",
            "import",
        );
        let vm: &'v Vm<'v> = self.reg.inner;
        vtbl.create_imm(self, func, root_slot(&vm.importers));
        self
    }

    /// Set the work budget: how much work a strand may do beyond its yield interval
    /// without returning to the executor.
    ///
    /// Work is counted by work checks, roughly one per loop iteration or call, with bulk
    /// operations charging more. A strand that can suspend yields every so many units, as
    /// [`Strand::check_yield`] does, and each suspension resets its count. Work that can't
    /// suspend, inside [`Strand::sync`] or in a native loop that only makes synchronous
    /// checks, keeps counting, and once it has done `budget` units more than the yield
    /// interval, every further check raises until the strand next suspends. This bounds
    /// the work between two returns to the embedder's poll loop or
    /// [yield hook](Self::yield_with), where it can check a clock or count yields and
    /// drop the VM future to enforce a time limit.
    ///
    /// The default is 100,000. Budgets above `i32::MAX` count as `i32::MAX`.
    pub fn work_budget(&mut self, budget: u32) -> &mut Self {
        let budget = i32::try_from(budget).unwrap_or(i32::MAX);
        self.reg.inner.work_floor.set(-budget);
        self
    }

    /// Set the yield hook, which replaces the default yield of
    /// [`Strand::yield_now`] and [`Strand::check_yield`].
    ///
    /// The VM periodically suspends a running strand, after a bounded number of work
    /// checks, so that its executor gets a turn and interrupts reach code that would
    /// otherwise never suspend. Each time, it calls `hook` and awaits the future it
    /// returns; a pending interrupt raises when the future suspends or completes. The
    /// hook is only called where the strand yields, so its future should always
    /// suspend at least once. It may choose how: a host whose event source the
    /// default yield, which only wakes itself, can't reach (such as a browser event
    /// loop, which only runs between macrotasks) can yield to it here, and keep
    /// expensive yields rare by only waking itself most of the time.
    ///
    /// The future may not borrow the strand. It is pinned in the strand's own arena,
    /// so yielding doesn't allocate.
    pub fn yield_with<F: Future<Output = ()> + 'v>(
        &mut self,
        hook: impl for<'s> Fn(&mut Strand<'v, 's>) -> F + 'v,
    ) -> &mut Self {
        *self.reg.inner.yield_hook.borrow_mut() = Some(Box::new(move |strand| {
            let fut = hook(strand);
            strand.pin_future_call(async move |_| {
                fut.await;
                Ok(())
            })
        }));
        self
    }

    /// Sets the function that maps an [`io::Error`] to a Do error.
    ///
    /// [`io::error`](crate::io::error) calls it for errors from native byte handles, so
    /// an extension that defines system error classes can raise them for OS errors. An
    /// error a Do stream raised through the [`io.Io`](crate::io) bridge in the runtime's
    /// own form comes back without calling the handler. Without a handler, errors map to
    /// the core classes.
    pub fn io_error_handler(
        &mut self,
        handler: impl for<'s> Fn(&mut Strand<'v, 's>, io::Error) -> Error<'v, 's> + 'v,
    ) -> &mut Self {
        *self.reg.inner.io_error_handler.borrow_mut() = Some(Box::new(handler));
        self
    }

    /// Finalize configuration and enter VM.  The given async function is invoked with a
    /// [`Strand`] which can be used for further operations. For example, a [`Bytecode`] object
    /// can be run to obtain its return value. The result of the function is returned.
    pub async fn enter<R>(&mut self, f: impl AsyncFnOnce(&mut Strand<'v, '_>) -> R) -> R {
        let (tx, mut rx) = mpsc::unbounded();
        *self.reg.inner.spawn_tx.borrow_mut() = Some(tx);
        self.reg.inner.draining.set(false);

        let group = StrandGroup::new();
        let strand = StrandInner::new(self.reg.inner, None);
        let _guard = unsafe { strand.init_group_leader(&group) };
        // Safety: `strand` stays put until it drops, which unlinks it
        unsafe { strand.link_top_level() };
        let watch = AbortWatch::new(self.reg.inner, strand.base_interrupt().clone());
        let root = frame::Boundary { parent: None };
        let _sp = unsafe { strand.push_sp(frame::Ptr::Boundary(NonNull::from_ref(&root))) };
        // Safety: `root` outlives `strand`
        let mut strand = unsafe { Strand::from_root(&strand, &root) };

        let mut background = FuturesUnordered::new();

        // Run main future, polling background tasks alongside it
        let res = {
            let main_fut = f(&mut strand);
            futures::pin_mut!(main_fut);

            futures::future::poll_fn(|cx| {
                watch.poll(cx);
                // Drain spawn channel
                while let Poll::Ready(Some(task)) = rx.poll_next_unpin(cx) {
                    background.push(task);
                }
                // Poll background tasks
                while let Poll::Ready(Some(())) = background.poll_next_unpin(cx) {}
                // Poll main future
                main_fut.as_mut().poll(cx)
            })
            .await
        };

        // Refuse new strands, but keep running tasks while the remaining strands unwind
        self.reg.inner.draining.set(true);

        // Cancel all join handles so orphaned background strands can unwind
        self.reg.inner.arena.cancel_join_handles();

        // Drain remaining background tasks
        futures::future::poll_fn(|cx| {
            watch.poll(cx);
            loop {
                // A finished task may have sent another
                while let Poll::Ready(Some(task)) = rx.poll_next_unpin(cx) {
                    background.push(task);
                }
                match background.poll_next_unpin(cx) {
                    Poll::Ready(Some(())) => {}
                    Poll::Ready(None) => break Poll::Ready(()),
                    Poll::Pending => break Poll::Pending,
                }
            }
        })
        .await;

        // Close spawn channel, now empty
        *self.reg.inner.spawn_tx.borrow_mut() = None;
        drop(watch);

        self.reg.inner.collect_full();
        res
    }

    /// Finalize and enter VM with additional scratch [`Slot`]s.
    ///
    /// Combines [`Builder::enter`] with [`with_slots!`](crate::with_slots).
    pub async fn enter_with_slots<const N: usize, R>(
        &mut self,
        f: impl for<'a> AsyncFnOnce(&mut Strand<'v, '_>, [Slot<'v, 'a>; N]) -> R,
    ) -> R {
        self.enter(async move |strand| {
            let cells = SlotCells::new();
            let mut scope = strand.slot_scope(&cells);
            // Safety: the scope is a local that nothing can move or forget
            let (strand, slots) = unsafe { scope.enter_slots() };
            f(strand, slots).await
        })
        .await
    }
}

/// Bytecode
///
/// Decoded and verified, ready to be consumed by a VM with [`Bytecode::run`].
pub struct Bytecode {
    bytes: Cow<'static, [u8]>,
    // Only valid for `bytes`, so both stay private
    content: Verified<file::Content>,
}

impl Bytecode {
    /// Decode and verify bytecode from raw bytes
    pub fn new(bytes: impl Into<Cow<'static, [u8]>>) -> std::result::Result<Self, BytecodeError> {
        let bytes = bytes.into();
        let content = file::deserialize(&bytes).map_err(BytecodeError)?;
        Ok(Self { bytes, content })
    }
}

/// Error decoding or verifying [`Bytecode`]
#[derive(Debug)]
pub struct BytecodeError(dolang_bytecode::Error);

impl std::fmt::Display for BytecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for BytecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl Bytecode {
    /// Run bytecode
    ///
    /// For Do code compiled in script mode, the result (if not a raised error) is that of the
    /// final top-level statement, or any top-level early `return`.  For module mode, it's a
    /// module containing all exported bindings. The compiler disallows top-level `return`
    /// in module mode; bytecode itself does not identify its compilation mode.
    ///
    /// The bytecode is gifted to the VM.
    ///
    /// # Arguments
    /// - `strand`: current strand
    /// - `out`: set to the returned value on success
    #[inline]
    pub async fn run<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        self.run_inner(strand, &mut Nil, Slot::from_output(&mut out))
            .await
    }

    /// Run bytecode with a program-bound import handler.
    #[inline]
    pub async fn run_with_importer<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        mut importer: impl Input<'v>,
        mut out: impl Output<'v>,
    ) -> Result<'v, 's, ()> {
        self.run_inner(strand, &mut importer, Slot::from_output(&mut out))
            .await
    }

    async fn run_inner<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        importer: &mut dyn Input<'v>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        // SAFETY: the program moves straight into the frame, which `run` links into the
        // strand's scanned stack before anything allocates
        let frame = unsafe {
            let loaded = Vm::load_bytecode(strand, self, importer);
            CallFrame::new(loaded, 0, None, Some(strand.fp))
        };
        // SAFETY: no arguments to unpack
        unsafe { strand.vm().run(strand, &frame, None, out).await }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, hash::Hasher, rc::Rc};

    use super::*;
    use crate::{strand::yield_now, test_support::with_builder};

    #[test]
    fn snapshot_captures_suspended_strands() {
        with_builder(async |builder| {
            let (vm, strands) = builder
                .enter_with_slots(async |strand, [mut task]| {
                    strand
                        .spawn_background(Nil, None, &mut task, async |_, _, _| {
                            futures::future::pending().await
                        })
                        .unwrap();
                    // Let the background strand start
                    yield_now().await;
                    let vm = strand.vm();
                    (vm, vm.snapshot().await.unwrap())
                })
                .await;
            let [main, background] = &strands[..] else {
                panic!("expected two strands: {strands:?}");
            };
            assert_ne!(main.id(), background.id());
            assert_eq!(main.parent(), None);
            assert_eq!(background.parent(), None);
            // Neither runs a frame of its own, and their roots don't show
            assert!(main.backtrace().is_empty());
            assert!(background.backtrace().is_empty());
            assert!(vm.snapshot().await.is_err());
        });
    }

    #[test]
    fn snapshot_works_while_draining() {
        with_builder(async |builder| {
            let captured = Rc::new(Cell::new(None));
            let result = captured.clone();
            builder
                .enter_with_slots(async move |strand, [mut task]| {
                    strand
                        .spawn_background(Nil, None, &mut task, async move |strand, _, mut out| {
                            // As in a `finally` block: shutdown cancels the strand
                            let _mask = strand.interrupt_mask_guard(InterruptMask::DO);
                            let vm = strand.vm();
                            while !vm.draining.get() {
                                yield_now().await;
                            }
                            let strands = vm.snapshot().await.unwrap();
                            let spawn = strand.spawn_background(
                                Nil,
                                None,
                                &mut out,
                                async |_, _, _| Ok(()),
                            );
                            result.set(Some((strands.len(), spawn.is_err())));
                            Ok(())
                        })
                        .unwrap();
                    yield_now().await;
                })
                .await;
            let (strands, spawn_failed) = captured.take().expect("background strand finished");
            // The main strand stays linked until `enter` returns
            assert_eq!(strands, 2);
            assert!(spawn_failed);
        });
    }

    #[test]
    fn invalid_bytecode_fails_to_decode() {
        assert!(Bytecode::new(&b"not bytecode"[..]).is_err());
    }

    #[test]
    fn value_hashers_share_vm_seed() {
        with_builder(async |builder| {
            let vm = builder.as_ref();
            let mut seeded = Vec::new();
            let mut unseeded = Vec::new();
            for value in 0..16 {
                let mut first = vm.hasher();
                let mut second = vm.hasher();
                let mut expected = vm.hash_state.build_hasher();
                let mut zero = DefaultHasher::new();
                for hasher in [&mut first, &mut second, &mut expected, &mut zero] {
                    hasher.write_u64(value);
                }
                assert_eq!(first.finish(), second.finish());
                assert_eq!(first.finish(), expected.finish());
                seeded.push(first.finish());
                unseeded.push(zero.finish());
            }
            assert_ne!(seeded, unseeded);
        });
    }

    #[test]
    fn value_hash_seed_is_vm_scoped() {
        fn hashes() -> Vec<u64> {
            with_builder(async |builder| {
                (0..16)
                    .map(|value| {
                        let mut hasher = builder.hasher();
                        hasher.write_u64(value);
                        hasher.finish()
                    })
                    .collect()
            })
        }

        assert_ne!(hashes(), hashes());
    }

    struct TagA;
    struct TagB;

    struct TestState {
        value: i64,
    }

    impl StateTag for TagB {
        type State<'v> = TestState;
    }

    impl StateTag for TagA {
        type State<'v> = TestState;
    }

    #[test]
    fn lazy_unit_runs_once_on_import() {
        with_builder(async |vm| {
            let runs = Rc::new(Cell::new(0));
            let counter = runs.clone();
            vm.lazy::<TagA>(&["lazy_test"], move |reg| {
                counter.set(counter.get() + 1);
                reg.register_state::<TagA>(TestState { value: 7 });
                reg.module("lazy_test").value("x", 7_i64).commit();
            });
            assert_eq!(runs.get(), 0);
            vm.enter_with_slots(async move |strand, [mut out]| {
                assert!(strand.try_state::<TagA>().is_none());
                strand.import("lazy_test", &mut out).await.unwrap();
                strand.import("lazy_test", &mut out).await.unwrap();
                assert_eq!(runs.get(), 1);
                assert_eq!(strand.state::<TagA>().value, 7);
            })
            .await
        });
    }

    #[test]
    fn force_state_runs_setup() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&[], |reg| {
                reg.register_state::<TagA>(TestState { value: 3 });
            });
            vm.enter(async |strand| {
                assert!(strand.try_state::<TagA>().is_none());
                assert_eq!(strand.force_state::<TagA>().value, 3);
                assert_eq!(strand.try_state::<TagA>().unwrap().value, 3);
                // Forcing again is a no-op
                strand.force::<TagA>();
            })
            .await
        });
    }

    #[test]
    fn force_without_lazy_unit_is_noop() {
        with_builder(async |vm| {
            vm.register_state::<TagA>(TestState { value: 5 });
            assert_eq!(vm.force_state::<TagA>().value, 5);
        });
    }

    #[test]
    #[should_panic(expected = "has not been initialized")]
    fn state_before_force_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&[], |reg| {
                reg.register_state::<TagA>(TestState { value: 1 });
            });
            vm.state::<TagA>();
        });
    }

    #[test]
    fn same_state_type_under_distinct_tags() {
        with_builder(async |vm| {
            let a = vm.register_state::<TagA>(TestState { value: 1 });
            let b = vm.register_state::<TagB>(TestState { value: 2 });
            assert_eq!(a.value, 1);
            assert_eq!(b.value, 2);
            assert_eq!(vm.state::<TagA>().value, 1);
            assert_eq!(vm.try_state::<TagB>().unwrap().value, 2);
        });
    }

    #[test]
    #[should_panic(expected = "duplicate state registration")]
    fn duplicate_state_panics() {
        with_builder(async |vm| {
            vm.register_state::<TagA>(TestState { value: 1 });
            vm.register_state::<TagA>(TestState { value: 2 });
        });
    }

    #[test]
    #[should_panic(expected = "did not register its state")]
    fn force_without_registering_state_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&[], |reg| {
                reg.register_state::<TagB>(TestState { value: 1 });
            });
            vm.force::<TagA>();
        });
    }

    #[test]
    #[should_panic(expected = "did not register its state")]
    fn import_without_registering_state_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&["lazy_missing_state"], |reg| {
                reg.module("lazy_missing_state").commit();
            });
            vm.enter_with_slots(async |strand, [mut out]| {
                strand.import("lazy_missing_state", &mut out).await.unwrap();
            })
            .await;
        });
    }

    #[test]
    fn unit_state_runs_once() {
        struct UnitTag;
        impl StateTag for UnitTag {
            type State<'v> = ();
        }
        with_builder(async |vm| {
            let runs = Rc::new(Cell::new(0));
            let counter = runs.clone();
            vm.lazy::<UnitTag>(&["lazy_unit_state"], move |reg| {
                counter.set(counter.get() + 1);
                reg.register_state::<UnitTag>(());
                reg.module("lazy_unit_state").commit();
            });
            vm.enter_with_slots(async |strand, [mut out]| {
                assert!(strand.try_state::<UnitTag>().is_none());
                strand.force_state::<UnitTag>();
                strand.import("lazy_unit_state", &mut out).await.unwrap();
                strand.force::<UnitTag>();
                assert!(strand.try_state::<UnitTag>().is_some());
                assert_eq!(runs.get(), 1);
            })
            .await;
        });
    }

    #[test]
    #[should_panic(expected = "cyclic initialization")]
    fn cyclic_force_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&[], |reg| reg.force::<TagB>());
            vm.lazy::<TagB>(&[], |reg| reg.force::<TagA>());
            vm.force::<TagA>();
        });
    }

    #[test]
    #[should_panic(expected = "did not register declared module")]
    fn missing_declared_module_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&["lazy_missing"], |_| {});
            vm.force::<TagA>();
        });
    }

    #[test]
    #[should_panic(expected = "registered undeclared module")]
    fn undeclared_module_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&[], |reg| {
                reg.module("lazy_undeclared").commit();
            });
            vm.force::<TagA>();
        });
    }

    #[test]
    #[should_panic(expected = "is already registered")]
    fn declaring_registered_module_panics() {
        with_builder(async |vm| {
            vm.module("lazy_taken").commit();
            vm.lazy::<TagA>(&["lazy_taken"], |_| {});
        });
    }

    #[test]
    #[should_panic(expected = "is already registered")]
    fn declaring_module_of_other_unit_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&["lazy_taken"], |_| {});
            vm.lazy::<TagB>(&["lazy_taken"], |_| {});
        });
    }

    #[test]
    #[should_panic(expected = "is declared by lazy unit")]
    fn committing_module_of_lazy_unit_panics() {
        with_builder(async |vm| {
            vm.lazy::<TagA>(&["lazy_owned"], |_| {});
            vm.module("lazy_owned").commit();
        });
    }
}
