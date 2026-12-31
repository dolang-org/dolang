pub(crate) mod arg;
pub(crate) mod array;
pub mod array_view;
pub(crate) mod backtrace;
pub(crate) mod bin;
pub(crate) mod binbuf;
pub(crate) mod buffered;
pub(crate) mod channel;
pub(crate) mod class;
pub(crate) mod dict;
pub mod dict_view;
pub(crate) mod error;
pub(crate) mod field_proxy;
pub mod flags;
pub(crate) mod float;
pub(crate) mod function;
pub(crate) mod impl_proxy;
pub(crate) mod index;
pub(crate) mod int;
pub mod interface;
pub(crate) mod io;
pub(crate) mod iter;
pub(crate) mod module;
pub mod native;
pub(crate) mod num;
pub(crate) mod pack;
pub(crate) mod protocol;
pub(crate) mod range;
pub(crate) mod record;
pub(crate) mod set;
pub(crate) mod str;
pub(crate) mod strand;
pub(crate) mod strbuf;
pub(crate) mod structure;
pub(crate) mod sym;
pub(crate) mod table;
pub(crate) mod tuple;
pub(crate) mod types;

use std::{ops::ControlFlow, ptr::NonNull};

use crate::value::fmt::Format;

use crate::{
    arg::Args,
    error::{ErrorKind, Result},
    gc::{self, arena::Visit},
    object::protocol::Recv,
    strand::Strand,
    sym::Sym,
    value::{Input, Slot, Value},
    vm::{Alloc, AllocExt},
};

use dolang_util::{alias, mono::MonoVec};
use protocol::{GcObj, Protocol, TypeHandle};

type VtblEntry = (NonNull<()>, unsafe fn(NonNull<()>));

pub(crate) struct TypeTable<'v> {
    entries: MonoVec<VtblEntry>,
    _phantom: std::marker::PhantomData<&'v ()>,
}

impl<'v> TypeTable<'v> {
    pub(crate) fn new() -> Self {
        Self {
            entries: MonoVec::new(),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Register any vtbl-like value and get a `'v`-lived reference to it.
    ///
    /// The value must be `repr(C)` with `arena::Vtbl` as its (transitive) first field so that
    /// the GC header's vtbl pointer remains valid.
    #[inline(never)]
    pub(crate) fn register<V: 'v>(&self, vtbl: V) -> NonNull<V> {
        let ptr = alias::Box::into_non_null(alias::Box::new(vtbl));
        self.entries.push((ptr.cast(), |ptr| unsafe {
            drop(alias::Box::<V>::from_non_null(ptr.cast()))
        }));
        // Safety: the allocation lives until TypeTable is dropped (within 'v).
        ptr
    }

    /// Register a protocol vtbl for type `T` and return a type-safe handle.
    pub(crate) fn register_type_handle<T>(&self) -> TypeHandle<'v, T>
    where
        T: ?Sized + gc::Boxable<protocol::Header> + Protocol<'v>,
    {
        let registered = self.register(protocol::Vtbl::new::<T>());
        // Safety: the vtbl was created for T.
        unsafe { TypeHandle::new(registered) }
    }
}

impl<'v> Drop for TypeTable<'v> {
    fn drop(&mut self) {
        for (ptr, free) in self.entries.drain() {
            unsafe { free(ptr) }
        }
    }
}

pub(crate) struct BuiltinTypes<'v> {
    pub(crate) adapter_type: TypeHandle<'v, types::AdapterTypeObj>,
    pub(crate) dict_view_rest: TypeHandle<'v, dict_view::RestObj<'v>>,
    pub(crate) pack_rest: TypeHandle<'v, pack::Rest<'v>>,
    pub(crate) arg_acc: TypeHandle<'v, arg::ArgAcc<'v>>,
    pub(crate) array_iter: TypeHandle<'v, array::Iter<'v>>,
    pub(crate) array_rest: TypeHandle<'v, array::RestObj<'v>>,
    pub(crate) array_sink: TypeHandle<'v, array::SinkObj<'v>>,
    pub(crate) array: TypeHandle<'v, array::Array<'v>>,
    pub(crate) array_view: TypeHandle<'v, array_view::ViewObj<'v>>,
    pub(crate) array_view_iter: TypeHandle<'v, array_view::IterObj<'v>>,
    pub(crate) array_view_rest: TypeHandle<'v, array_view::RestObj<'v>>,
    pub(crate) backtrace: TypeHandle<'v, backtrace::BacktraceObj<'v>>,
    pub(crate) backtrace_iter: TypeHandle<'v, backtrace::Iter<'v>>,
    pub(crate) backtrace_frame: TypeHandle<'v, backtrace::FrameObj<'v>>,
    pub(crate) bin: TypeHandle<'v, bin::BinObj>,
    pub(crate) bin_split: TypeHandle<'v, bin::Split<'v>>,
    pub(crate) bin_class: TypeHandle<'v, bin::Class>,
    pub(crate) binbuf: TypeHandle<'v, binbuf::BinBuf<'v>>,
    pub(crate) binbuf_class: TypeHandle<'v, binbuf::Class>,
    pub(crate) binbuf_chunks: TypeHandle<'v, binbuf::Chunks<'v>>,
    pub(crate) bound_method: TypeHandle<'v, BoundMethodObj<'v>>,
    pub(crate) error: TypeHandle<'v, error::BoxedObj<'v>>,
    pub(crate) f64: TypeHandle<'v, float::FloatObj>,
    pub(crate) flags_iter: TypeHandle<'v, flags::IterObj<'v>>,
    pub(crate) field_iter: TypeHandle<'v, field_proxy::FieldIter<'v>>,
    pub(crate) field_proxy: TypeHandle<'v, field_proxy::FieldProxy<'v>>,
    pub(crate) function: TypeHandle<'v, function::FunctionObj<'v>>,
    pub(crate) native_function: TypeHandle<'v, function::NativeFunctionObj<'v>>,
    pub(crate) int: TypeHandle<'v, int::IntObj>,
    pub(crate) dict_iter: TypeHandle<'v, dict::Iter<'v>>,
    pub(crate) dict_keys: TypeHandle<'v, dict::Keys<'v>>,
    pub(crate) dict_values: TypeHandle<'v, dict::Values<'v>>,
    pub(crate) dict_key_values: TypeHandle<'v, dict::KeyValues<'v>>,
    pub(crate) dict_unpack: TypeHandle<'v, dict::Unpack<'v>>,
    pub(crate) dict_unpack_iter: TypeHandle<'v, dict::UnpackIter<'v>>,
    pub(crate) dict: TypeHandle<'v, dict::Dict<'v>>,
    pub(crate) dict_view: TypeHandle<'v, dict_view::ViewObj<'v>>,
    pub(crate) dict_view_iter: TypeHandle<'v, dict_view::Iter<'v>>,
    pub(crate) dict_view_keys: TypeHandle<'v, dict_view::Keys<'v>>,
    pub(crate) dict_view_values: TypeHandle<'v, dict_view::Values<'v>>,
    pub(crate) set_iter: TypeHandle<'v, set::Iter<'v>>,
    pub(crate) set: TypeHandle<'v, set::Set<'v>>,
    pub(crate) strand_handle: TypeHandle<'v, strand::Handle<'v>>,
    pub(crate) strand_ref: TypeHandle<'v, strand::StrandRefObj>,
    pub(crate) strand_info: TypeHandle<'v, strand::StrandInfoObj<'v>>,
    pub(crate) stream: TypeHandle<'v, strand::StreamObj<'v>>,
    pub(crate) stream_iter: TypeHandle<'v, strand::StreamIter<'v>>,
    pub(crate) stream_sink: TypeHandle<'v, strand::StreamSink<'v>>,
    pub(crate) module: TypeHandle<'v, module::ModuleObj<'v>>,
    pub(crate) module_iter: TypeHandle<'v, module::Iter<'v>>,
    pub(crate) native_module: TypeHandle<'v, module::NativeObj<'v>>,
    pub(crate) namespace: TypeHandle<'v, module::Namespace<'v>>,
    pub(crate) str: TypeHandle<'v, str::StrObj>,
    pub(crate) str_split: TypeHandle<'v, str::Split<'v>>,
    pub(crate) str_unicode_iter: TypeHandle<'v, str::UnicodeIter<'v>>,
    pub(crate) strbuf: TypeHandle<'v, strbuf::StrBuf<'v>>,
    pub(crate) strbuf_chunks: TypeHandle<'v, strbuf::Chunks<'v>>,
    pub(crate) sym: TypeHandle<'v, sym::SymObj>,
    pub(crate) verbatim_f64: TypeHandle<'v, float::VerbatimObj>,
    pub(crate) verbatim_int: TypeHandle<'v, int::VerbatimObj>,
    pub(crate) range: TypeHandle<'v, range::RangeObj<'v>>,
    pub(crate) range_iter: TypeHandle<'v, range::Iter<'v>>,
    pub(crate) pack: TypeHandle<'v, pack::PackObj<'v>>,
    pub(crate) pack_class: TypeHandle<'v, pack::Class>,
    pub(crate) pack_iter: TypeHandle<'v, pack::Iter<'v>>,
    pub(crate) record: TypeHandle<'v, record::Record<'v>>,
    pub(crate) record_class: TypeHandle<'v, record::Class>,
    pub(crate) record_iter: TypeHandle<'v, record::Iter<'v>>,
    pub(crate) structure: TypeHandle<'v, structure::Struct<'v>>,
    pub(crate) structure_class: TypeHandle<'v, structure::Class>,
    pub(crate) channel_recv: TypeHandle<'v, channel::Receiver<'v>>,
    pub(crate) channel_send: TypeHandle<'v, channel::SenderObj<'v>>,
    pub(crate) class_object: TypeHandle<'v, class::ClassObject<'v>>,
    pub(crate) class_type_proxy: TypeHandle<'v, class::ClassTypeProxyObj<'v>>,
    pub(crate) native_type_proxy: TypeHandle<'v, native::NativeTypeProxyObj<'v>>,
    pub(crate) native_type_scope: TypeHandle<'v, native::NativeTypeScopeObj<'v>>,
    pub(crate) impl_proxy: TypeHandle<'v, impl_proxy::ImplProxyObj<'v>>,
    pub(crate) impl_type: TypeHandle<'v, impl_proxy::ImplTypeObj>,
    pub(crate) class_instance: TypeHandle<'v, class::ClassInstance<'v>>,
    pub(crate) accessor: TypeHandle<'v, class::AccessorObj<'v>>,
    pub(crate) abstract_method: TypeHandle<'v, class::AbstractMethodObj<'v>>,
    pub(crate) accessor_type: TypeHandle<'v, class::AccessorTypeObj>,
    pub(crate) tuple: TypeHandle<'v, tuple::TupleObj<'v>>,
    pub(crate) tuple_iter: TypeHandle<'v, tuple::Iter<'v>>,

    // Builtin type object vtbls
    pub(crate) value_type: TypeHandle<'v, types::Value>,
    pub(crate) type_type: TypeHandle<'v, types::Type>,
    pub(crate) iterable: TypeHandle<'v, iter::Iterable>,
    pub(crate) io: TypeHandle<'v, io::Io>,
    pub(crate) io_chunks: TypeHandle<'v, io::ChunksObj<'v>>,
    pub(crate) sinkable: TypeHandle<'v, iter::Sinkable>,
    pub(crate) input_iter: TypeHandle<'v, iter::Iter>,
    pub(crate) output_iter: TypeHandle<'v, iter::Sink>,
    pub(crate) null: TypeHandle<'v, iter::Null>,
    pub(crate) null_type: TypeHandle<'v, iter::NullType>,
    pub(crate) chain_iter: TypeHandle<'v, iter::Chain<'v>>,
    pub(crate) zip_iter: TypeHandle<'v, iter::Zip<'v>>,
    pub(crate) take_iter: TypeHandle<'v, iter::Take<'v>>,
    pub(crate) buffered_iter: TypeHandle<'v, buffered::CursorObj<'v>>,
    pub(crate) buffer_state: TypeHandle<'v, buffered::BufferState<'v>>,
    pub(crate) skip_iter: TypeHandle<'v, iter::Skip<'v>>,
    pub(crate) enumerate_iter: TypeHandle<'v, iter::Enumerate<'v>>,
    pub(crate) kv_iter: TypeHandle<'v, iter::Kv<'v>>,
    pub(crate) flat_map_iter: TypeHandle<'v, iter::FlatMap<'v>>,
    pub(crate) take_while_iter: TypeHandle<'v, iter::TakeWhile<'v>>,
    pub(crate) skip_while_iter: TypeHandle<'v, iter::SkipWhile<'v>>,
    pub(crate) batches_iter: TypeHandle<'v, iter::Batches<'v>>,
    pub(crate) tuples_iter: TypeHandle<'v, iter::Tuples<'v>>,
    pub(crate) windows_iter: TypeHandle<'v, iter::Windows<'v>>,
    pub(crate) iter_spread: TypeHandle<'v, iter::IterSpread<'v>>,
    pub(crate) map_iter: TypeHandle<'v, iter::Map<'v>>,
    pub(crate) filter_iter: TypeHandle<'v, iter::Filter<'v>>,
    pub(crate) premap_iter: TypeHandle<'v, iter::Premap<'v>>,
    pub(crate) prefilter_iter: TypeHandle<'v, iter::Prefilter<'v>>,
    pub(crate) locked_iter: TypeHandle<'v, iter::LockedIter<'v>>,
    pub(crate) prelocked_sink: TypeHandle<'v, iter::PrelockedSink<'v>>,
    pub(crate) chomp_iter: TypeHandle<'v, iter::Chomp<'v>>,
    pub(crate) prechomp_iter: TypeHandle<'v, iter::Prechomp<'v>>,
    pub(crate) crimp_iter: TypeHandle<'v, iter::Crimp<'v>>,
    pub(crate) precrimp_iter: TypeHandle<'v, iter::Precrimp<'v>>,
    pub(crate) map_type: TypeHandle<'v, iter::MapType>,
    pub(crate) filter_type: TypeHandle<'v, iter::FilterType>,
    pub(crate) nil_type: TypeHandle<'v, types::NilType>,
    pub(crate) int_type: TypeHandle<'v, int::Int>,
    pub(crate) float_type: TypeHandle<'v, float::Float>,
    pub(crate) bool_type: TypeHandle<'v, types::Bool>,
    pub(crate) str_type: TypeHandle<'v, str::Type>,
    pub(crate) strbuf_type: TypeHandle<'v, strbuf::Type>,
    pub(crate) sym_type: TypeHandle<'v, sym::Type>,
    pub(crate) array_type: TypeHandle<'v, array::Type>,
    pub(crate) dict_type: TypeHandle<'v, dict::Type>,
    pub(crate) set_type: TypeHandle<'v, set::Type>,
    pub(crate) tuple_type: TypeHandle<'v, tuple::Type>,
    pub(crate) func_type: TypeHandle<'v, function::Type>,
    pub(crate) range_type: TypeHandle<'v, range::Type>,
    pub(crate) backtrace_type: TypeHandle<'v, backtrace::Type>,
    pub(crate) backtrace_frame_type: TypeHandle<'v, backtrace::FrameType>,
    pub(crate) array_view_type: TypeHandle<'v, array_view::Type>,
    pub(crate) dict_view_type: TypeHandle<'v, dict_view::Type>,
    pub(crate) error_type: TypeHandle<'v, error::Type>,
    pub(crate) error_variant_type: TypeHandle<'v, error::VariantTypeObj>,
    pub(crate) module_type: TypeHandle<'v, module::Type>,
    pub(crate) strand_type: TypeHandle<'v, strand::Type>,
    pub(crate) strand_ref_type: TypeHandle<'v, strand::StrandType>,
    pub(crate) strand_info_type: TypeHandle<'v, strand::StrandInfoType>,
    pub(crate) stream_type: TypeHandle<'v, strand::StreamType>,
    pub(crate) arg_acc_type: TypeHandle<'v, types::ArgAccType>,
}

impl<'v> BuiltinTypes<'v> {
    pub(crate) fn new(types: &mut TypeTable<'v>) -> Self {
        Self {
            adapter_type: types.register_type_handle(),
            dict_view_rest: types.register_type_handle(),
            pack_rest: types.register_type_handle(),
            arg_acc: types.register_type_handle(),
            array_iter: types.register_type_handle(),
            array_rest: types.register_type_handle(),
            array_sink: types.register_type_handle(),
            array: types.register_type_handle(),
            array_view: types.register_type_handle(),
            array_view_iter: types.register_type_handle(),
            array_view_rest: types.register_type_handle(),
            backtrace: types.register_type_handle(),
            backtrace_iter: types.register_type_handle(),
            backtrace_frame: types.register_type_handle(),
            bin: types.register_type_handle(),
            bin_class: types.register_type_handle(),
            bin_split: types.register_type_handle(),
            binbuf: types.register_type_handle(),
            binbuf_class: types.register_type_handle(),
            binbuf_chunks: types.register_type_handle(),
            bound_method: types.register_type_handle(),
            channel_recv: types.register_type_handle(),
            channel_send: types.register_type_handle(),
            class_object: types.register_type_handle(),
            class_type_proxy: types.register_type_handle(),
            native_type_proxy: types.register_type_handle(),
            native_type_scope: types.register_type_handle(),
            impl_proxy: types.register_type_handle(),
            impl_type: types.register_type_handle(),
            class_instance: types.register_type_handle(),
            accessor: types.register_type_handle(),
            abstract_method: types.register_type_handle(),
            accessor_type: types.register_type_handle(),
            dict_iter: types.register_type_handle(),
            dict_keys: types.register_type_handle(),
            dict_values: types.register_type_handle(),
            dict_key_values: types.register_type_handle(),
            dict: types.register_type_handle(),
            dict_view: types.register_type_handle(),
            dict_view_iter: types.register_type_handle(),
            dict_view_keys: types.register_type_handle(),
            dict_view_values: types.register_type_handle(),
            dict_unpack: types.register_type_handle(),
            dict_unpack_iter: types.register_type_handle(),
            set_iter: types.register_type_handle(),
            set: types.register_type_handle(),
            strand_handle: types.register_type_handle(),
            strand_ref: types.register_type_handle(),
            strand_info: types.register_type_handle(),
            stream: types.register_type_handle(),
            stream_iter: types.register_type_handle(),
            stream_sink: types.register_type_handle(),
            error: types.register_type_handle(),
            f64: types.register_type_handle(),
            flags_iter: types.register_type_handle(),
            field_proxy: types.register_type_handle(),
            field_iter: types.register_type_handle(),
            function: types.register_type_handle(),
            native_function: types.register_type_handle(),
            int: types.register_type_handle(),
            module_iter: types.register_type_handle(),
            module: types.register_type_handle(),
            native_module: types.register_type_handle(),
            namespace: types.register_type_handle(),
            range_iter: types.register_type_handle(),
            range: types.register_type_handle(),
            pack: types.register_type_handle(),
            pack_class: types.register_type_handle(),
            pack_iter: types.register_type_handle(),
            record: types.register_type_handle(),
            record_class: types.register_type_handle(),
            record_iter: types.register_type_handle(),
            structure: types.register_type_handle(),
            structure_class: types.register_type_handle(),
            str_split: types.register_type_handle(),
            str_unicode_iter: types.register_type_handle(),
            str: types.register_type_handle(),
            strbuf: types.register_type_handle(),
            strbuf_chunks: types.register_type_handle(),
            sym: types.register_type_handle(),
            tuple_iter: types.register_type_handle(),
            tuple: types.register_type_handle(),
            verbatim_f64: types.register_type_handle(),
            verbatim_int: types.register_type_handle(),
            value_type: types.register_type_handle(),
            type_type: types.register_type_handle(),
            iterable: types.register_type_handle(),
            io: types.register_type_handle(),
            io_chunks: types.register_type_handle(),
            sinkable: types.register_type_handle(),
            int_type: types.register_type_handle(),
            float_type: types.register_type_handle(),
            bool_type: types.register_type_handle(),
            str_type: types.register_type_handle(),
            strbuf_type: types.register_type_handle(),
            sym_type: types.register_type_handle(),
            array_type: types.register_type_handle(),
            dict_type: types.register_type_handle(),
            set_type: types.register_type_handle(),
            tuple_type: types.register_type_handle(),
            func_type: types.register_type_handle(),
            range_type: types.register_type_handle(),
            backtrace_type: types.register_type_handle(),
            backtrace_frame_type: types.register_type_handle(),
            array_view_type: types.register_type_handle(),
            dict_view_type: types.register_type_handle(),
            error_type: types.register_type_handle(),
            error_variant_type: types.register_type_handle(),
            module_type: types.register_type_handle(),
            strand_type: types.register_type_handle(),
            strand_ref_type: types.register_type_handle(),
            strand_info_type: types.register_type_handle(),
            stream_type: types.register_type_handle(),
            arg_acc_type: types.register_type_handle(),
            input_iter: types.register_type_handle(),
            output_iter: types.register_type_handle(),
            null: types.register_type_handle(),
            null_type: types.register_type_handle(),
            chain_iter: types.register_type_handle(),
            zip_iter: types.register_type_handle(),
            take_iter: types.register_type_handle(),
            buffered_iter: types.register_type_handle(),
            buffer_state: types.register_type_handle(),
            skip_iter: types.register_type_handle(),
            enumerate_iter: types.register_type_handle(),
            kv_iter: types.register_type_handle(),
            flat_map_iter: types.register_type_handle(),
            take_while_iter: types.register_type_handle(),
            skip_while_iter: types.register_type_handle(),
            batches_iter: types.register_type_handle(),
            tuples_iter: types.register_type_handle(),
            windows_iter: types.register_type_handle(),
            iter_spread: types.register_type_handle(),
            map_iter: types.register_type_handle(),
            filter_iter: types.register_type_handle(),
            premap_iter: types.register_type_handle(),
            prefilter_iter: types.register_type_handle(),
            locked_iter: types.register_type_handle(),
            prelocked_sink: types.register_type_handle(),
            chomp_iter: types.register_type_handle(),
            prechomp_iter: types.register_type_handle(),
            crimp_iter: types.register_type_handle(),
            precrimp_iter: types.register_type_handle(),
            map_type: types.register_type_handle(),
            filter_type: types.register_type_handle(),
            nil_type: types.register_type_handle(),
        }
    }
}

pub(crate) struct Singletons<'v> {
    pub(crate) kv: Value<'v>,
    // Singleton type objects (GC-allocated)
    pub(crate) value: Value<'v>,
    pub(crate) type_obj: Value<'v>,
    pub(crate) iterable: Value<'v>,
    pub(crate) io: Value<'v>,
    pub(crate) sinkable: Value<'v>,
    pub(crate) impl_type: Value<'v>,
    pub(crate) getter: Value<'v>,
    pub(crate) setter: Value<'v>,
    pub(crate) input_iter: Value<'v>,
    pub(crate) output_iter: Value<'v>,
    pub(crate) null: Value<'v>,
    pub(crate) null_type: Value<'v>,
    pub(crate) map_iter: Value<'v>,
    pub(crate) filter_iter: Value<'v>,
    pub(crate) nil: Value<'v>,
    pub(crate) int: Value<'v>,
    pub(crate) float: Value<'v>,
    pub(crate) bool: Value<'v>,
    pub(crate) str: Value<'v>,
    pub(crate) strbuf: Value<'v>,
    pub(crate) sym: Value<'v>,
    pub(crate) array: Value<'v>,
    pub(crate) dict: Value<'v>,
    pub(crate) set: Value<'v>,
    pub(crate) pack: Value<'v>,
    pub(crate) record: Value<'v>,
    pub(crate) structure: Value<'v>,
    pub(crate) tuple: Value<'v>,
    pub(crate) bin: Value<'v>,
    pub(crate) binbuf: Value<'v>,
    pub(crate) func: Value<'v>,
    pub(crate) range: Value<'v>,
    pub(crate) backtrace: Value<'v>,
    pub(crate) backtrace_frame: Value<'v>,
    pub(crate) array_view: Value<'v>,
    pub(crate) dict_view: Value<'v>,
    pub(crate) error: Value<'v>,
    pub(crate) module: Value<'v>,
    pub(crate) task: Value<'v>,
    pub(crate) strand: Value<'v>,
    pub(crate) strand_info: Value<'v>,
    pub(crate) stream: Value<'v>,
    pub(crate) arg_acc: Value<'v>,

    // Error variant classes
    pub(crate) error_unsupported: Value<'v>,
    pub(crate) error_immutable: Value<'v>,
    pub(crate) error_concurrency: Value<'v>,
    pub(crate) error_conflict: Value<'v>,
    pub(crate) error_deadlock: Value<'v>,
    pub(crate) error_type: Value<'v>,
    pub(crate) error_value: Value<'v>,
    pub(crate) error_data: Value<'v>,
    pub(crate) error_shape: Value<'v>,
    pub(crate) error_shapeless: Value<'v>,
    pub(crate) error_missing_item: Value<'v>,
    pub(crate) error_unexpected_item: Value<'v>,
    pub(crate) error_state: Value<'v>,
    pub(crate) error_index: Value<'v>,
    pub(crate) error_field: Value<'v>,
    pub(crate) error_unexpected_pos: Value<'v>,
    pub(crate) error_unexpected_key: Value<'v>,
    pub(crate) error_missing_pos: Value<'v>,
    pub(crate) error_missing_key: Value<'v>,
    pub(crate) error_overflow: Value<'v>,
    pub(crate) error_zerodiv: Value<'v>,
    pub(crate) error_sink_stop: Value<'v>,
    pub(crate) error_iter_stop: Value<'v>,
    pub(crate) error_cyclic_import: Value<'v>,
    pub(crate) error_import: Value<'v>,
    pub(crate) error_compile: Value<'v>,
    pub(crate) error_runtime: Value<'v>,
    pub(crate) error_abort: Value<'v>,
    pub(crate) error_canceled: Value<'v>,
    pub(crate) error_timed_out: Value<'v>,
}

impl<'v> Singletons<'v> {
    pub(crate) fn new(
        arena: &crate::gc::arena::Arena<'v>,
        builtin_types: &BuiltinTypes<'v>,
    ) -> Self {
        // SAFETY (both macros): the singletons are permanent: the VM owns them for its
        // whole life and nothing ever releases them, so they are built before anything
        // can run a collection and are never candidates for one afterwards
        macro_rules! v {
            ($vtbl:expr, $data:expr) => {
                unsafe { Value::from_object(GcObj::new(arena, $vtbl, $data)) }
            };
        }
        macro_rules! imm {
            ($vtbl:expr, $data:expr) => {
                unsafe { Value::from_object(GcObj::new_imm(arena, $vtbl, $data)) }
            };
        }

        Self {
            kv: imm!(builtin_types.adapter_type, types::AdapterType("std.Kv")),
            value: v!(builtin_types.value_type, types::Value),
            type_obj: v!(builtin_types.type_type, types::Type),
            iterable: v!(builtin_types.iterable, iter::Iterable),
            io: v!(builtin_types.io, io::Io),
            sinkable: v!(builtin_types.sinkable, iter::Sinkable),
            impl_type: imm!(builtin_types.impl_type, impl_proxy::ImplType),
            getter: imm!(
                builtin_types.accessor_type,
                class::AccessorType(class::AccessorKind::Getter)
            ),
            setter: imm!(
                builtin_types.accessor_type,
                class::AccessorType(class::AccessorKind::Setter)
            ),
            input_iter: v!(builtin_types.input_iter, iter::Iter),
            output_iter: v!(builtin_types.output_iter, iter::Sink),
            null: v!(builtin_types.null, iter::Null),
            null_type: v!(builtin_types.null_type, iter::NullType),
            map_iter: v!(builtin_types.map_type, iter::MapType),
            filter_iter: v!(builtin_types.filter_type, iter::FilterType),
            nil: v!(builtin_types.nil_type, types::NilType),
            int: v!(builtin_types.int_type, int::Int),
            float: v!(builtin_types.float_type, float::Float),
            bool: v!(builtin_types.bool_type, types::Bool),
            str: v!(builtin_types.str_type, str::Type),
            strbuf: v!(builtin_types.strbuf_type, strbuf::Type),
            sym: v!(builtin_types.sym_type, sym::Type),
            array: v!(builtin_types.array_type, array::Type),
            dict: v!(builtin_types.dict_type, dict::Type),
            set: v!(builtin_types.set_type, set::Type),
            pack: v!(builtin_types.pack_class, pack::Class),
            record: v!(builtin_types.record_class, record::Class),
            structure: v!(builtin_types.structure_class, structure::Class),
            tuple: v!(builtin_types.tuple_type, tuple::Type),
            bin: v!(builtin_types.bin_class, bin::Class),
            binbuf: v!(builtin_types.binbuf_class, binbuf::Class),
            func: v!(builtin_types.func_type, function::Type),
            range: v!(builtin_types.range_type, range::Type),
            backtrace: v!(builtin_types.backtrace_type, backtrace::Type),
            backtrace_frame: v!(builtin_types.backtrace_frame_type, backtrace::FrameType),
            array_view: v!(builtin_types.array_view_type, array_view::Type),
            dict_view: v!(builtin_types.dict_view_type, dict_view::Type),
            error: v!(builtin_types.error_type, error::Type),
            module: v!(builtin_types.module_type, module::Type),
            task: v!(builtin_types.strand_type, strand::Type),
            strand: v!(builtin_types.strand_ref_type, strand::StrandType),
            strand_info: v!(builtin_types.strand_info_type, strand::StrandInfoType),
            stream: v!(builtin_types.stream_type, strand::StreamType),
            arg_acc: v!(builtin_types.arg_acc_type, types::ArgAccType),
            error_unsupported: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Unsupported)
            ),
            error_immutable: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Immutable)
            ),
            error_concurrency: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Concurrency)
            ),
            error_conflict: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Conflict)
            ),
            error_deadlock: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Deadlock)
            ),
            error_type: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Type)
            ),
            error_value: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Value)
            ),
            error_data: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Data)
            ),
            error_shape: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Shape)
            ),
            error_shapeless: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Shapeless)
            ),
            error_missing_item: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::MissingItem)
            ),
            error_unexpected_item: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::UnexpectedItem)
            ),
            error_state: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::State)
            ),
            error_index: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Index)
            ),
            error_field: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Field)
            ),
            error_unexpected_pos: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::UnexpectedPos)
            ),
            error_unexpected_key: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::UnexpectedKey)
            ),
            error_missing_pos: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::MissingPos)
            ),
            error_missing_key: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::MissingKey)
            ),
            error_overflow: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Overflow)
            ),
            error_zerodiv: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::ZeroDiv)
            ),
            error_sink_stop: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::SinkStop)
            ),
            error_iter_stop: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::IterStop)
            ),
            error_cyclic_import: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::CyclicImport)
            ),
            error_import: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Import)
            ),
            error_compile: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Compile)
            ),
            error_runtime: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Runtime)
            ),
            error_abort: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Abort)
            ),
            error_canceled: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::Canceled)
            ),
            error_timed_out: imm!(
                builtin_types.error_variant_type,
                error::VariantType(ErrorKind::TimedOut)
            ),
        }
    }
}

pub(crate) struct BoundMethod<'v> {
    rcvr: Value<'v>,
    method: protocol::GcObj<'v, sym::SymObj>,
}

unsafe impl<'v> gc::ImmState for BoundMethod<'v> {
    const CYCLIC: bool = true;
}

impl<'v> gc::Annex for BoundMethod<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.rcvr.accept(visit)?;
        self.method.accept(visit)
    }
}

pub(crate) type BoundMethodObj<'v> = gc::Imm<BoundMethod<'v>>;

impl<'v> Protocol<'v> for BoundMethodObj<'v> {
    const NATIVE_FRAMES: bool = false;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().func)
    }

    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let me = this.receiver.get();
        crate::fmt!(strand, w, "<bound method: {} receiver: ", me.method.name())?;
        me.rcvr.debug(strand, w)?;
        crate::fmt!(strand, w, ">")
    }

    async fn op_call<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let me = this.receiver.get();
        let method = unsafe { Sym::from_tag(me.method.tag()) };
        me.rcvr.op_mcall(strand, method, args, out).await
    }
}

impl<'v> BoundMethod<'v> {
    /// The receiver the method is looked up on
    pub(crate) fn receiver(&self) -> &Value<'v> {
        &self.rcvr
    }

    /// The method name
    pub(crate) fn method(&self) -> Sym<'v, '_> {
        // Safety: `self.method` roots the symbol
        unsafe { Sym::from_tag(self.method.tag()) }
    }

    #[inline]
    pub(crate) fn create(
        alloc: &mut dyn Alloc<'v>,
        mut rcvr: impl Input<'v>,
        method: Sym<'v, '_>,
        out: Slot<'v, '_>,
    ) {
        Self::create_inner(alloc, &mut rcvr, method, out);
    }

    fn create_inner(
        alloc: &mut dyn Alloc<'v>,
        rcvr: &mut dyn Input<'v>,
        method: Sym<'v, '_>,
        out: Slot<'v, '_>,
    ) {
        let vm = alloc.alloc_vm(crate::vm::private::Sealed);
        let embryo = vm.builtin_types().bound_method.embryo(alloc);
        // SAFETY: the bound method is allocated; the receiver moves from its input
        // straight into the payload
        let rcvr = unsafe { Value::from_input(alloc, rcvr) };
        let bound = BoundMethod {
            rcvr,
            // SAFETY: as for the receiver
            method: unsafe { vm.sym_obj(method) },
        };
        embryo.finish_imm(alloc, bound, out);
    }
}
