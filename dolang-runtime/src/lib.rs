#![deny(warnings)]

/// Writes formatted data to a [`Format`](crate::value::fmt::Format) destination.
#[macro_export]
macro_rules! fmt {
    ($strand:expr, $destination:expr, $($arg:tt)*) => {
        $crate::value::fmt::Format::write_fmt(
            $destination,
            $strand,
            format_args!($($arg)*),
        )
    };
}

pub mod arg;
pub mod error;
pub mod frame;
pub(crate) mod gc;
pub(crate) mod interp;
pub mod io;
pub mod object;
pub(crate) mod sig;
pub(crate) mod stdlib;
pub mod strand;
pub mod sym;
#[cfg(test)]
pub(crate) mod test_support;
pub mod value;
pub mod vm;

use std::{
    borrow::Cow,
    cell::OnceCell,
    ops::{ControlFlow, Range},
};

use crate::{
    object::{protocol::GcObj, sym::SymObj},
    sym::Sym,
    value::Value,
};
use dolang_bytecode::{self as bytecode, span::Span};
use dolang_util::alias;

/// How often (in iterations) to check for interrupts in inner loops.
pub(crate) const INTERRUPT_INTERVAL: usize = 1024;

/// Default item size for iterators which produce a stream of bytes.
///
/// This is large enough to amortize file and remote-filesystem operations while
/// still applying backpressure between individual [`Iter`](crate::value::TypeObject::Iter)
/// and [`Sink`](crate::value::TypeObject::Sink) operations.
pub const BYTE_STREAM_CHUNK_SIZE: usize = 512 * 1024;

/// A loaded function; its bytecode range is absolute within the program's bytecode
pub(crate) type Func = bytecode::Func;

/// A function's debug information, decoded on first use
pub(crate) struct FuncDebug {
    entry: bytecode::file::FuncDebug,
    /// Span of the function's header
    definition: Span,
    /// The decoded source map, or `None` if it failed to decode
    sourcemap: OnceCell<Option<SourceMap>>,
}

/// Each source map entry's bytecode offset and span, in order of offset
type SourceMap = alias::Box<[(usize, Span)]>;

/// A program's debug information, decoded on first use
///
/// A table that fails to decode is empty, so every function lacks debug
/// information.
#[derive(Default)]
pub(crate) struct DebugCache {
    funcs: OnceCell<alias::Box<[FuncDebug]>>,
}

// Loaded bytecode program
pub(crate) struct Program<'v> {
    pub(crate) importer: Value<'v>,
}

pub(crate) struct ProgramAnnex<'v> {
    pub(crate) bytecode: Cow<'static, [u8]>,
    pub(crate) funcs: alias::Box<[(Func, usize)]>,
    pub(crate) symtab: Vec<Sym<'v, 'v>>,
    pub(crate) consttab: alias::Box<[Value<'v>]>,
    pub(crate) packtab: alias::Box<[sig::Pack<'v, 'v>]>,
    pub(crate) unpacktab: alias::Box<[sig::Unpack<'v, 'v>]>,
    pub(crate) debugbintab: Range<usize>,
    /// Span of the encoded function debug table in the debug region
    pub(crate) funcdebugtab: Range<usize>,
    pub(crate) debug: alias::Box<DebugCache>,
    pub(crate) module_name: Option<Range<usize>>,
    /// Safety: this roots symbols used by above fields, which are thus implicitly self-referential
    pub(crate) symroots: Vec<GcObj<'v, SymObj>>,
}

/// Accessors for a program's tables.  They live in their own allocations, so
/// they're projected out of the program and outlive any pin.
impl<'v> gc::Gc<'v, Program<'v>> {
    pub(crate) fn bytecode(&self) -> &[u8] {
        self.project(|p| &p.annex().bytecode)
    }

    pub(crate) fn funcs(&self) -> &[(Func, usize)] {
        self.project(|p| &p.annex().funcs)
    }

    pub(crate) fn symtab(&self) -> &[Sym<'v, 'v>] {
        self.project(|p| &p.annex().symtab)
    }

    pub(crate) fn consttab(&self) -> &[Value<'v>] {
        self.project(|p| &p.annex().consttab)
    }

    pub(crate) fn packtab(&self) -> &[sig::Pack<'v, 'v>] {
        self.project(|p| &p.annex().packtab)
    }

    pub(crate) fn unpacktab(&self) -> &[sig::Unpack<'v, 'v>] {
        self.project(|p| &p.annex().unpacktab)
    }

    /// The debug region, read directly from the bytecode
    fn debug_bin(&self) -> &[u8] {
        let range = self.read(|p| p.annex().debugbintab.clone());
        &self.bytecode()[range]
    }

    /// A string in the debug region
    ///
    /// # Safety
    ///
    /// `range` must be a string the bytecode decoder checked: the module name,
    /// or a name or file from the decoded function debug table.
    unsafe fn debug_str(&self, range: Range<usize>) -> &str {
        // SAFETY: the caller's range was checked to be in bounds and valid UTF-8
        unsafe { std::str::from_utf8_unchecked(self.debug_bin().get_unchecked(range)) }
    }

    /// Function `func`'s debug information, decoding the table on first use
    fn funcdebug(&self, func: usize) -> Option<&FuncDebug> {
        let cache = self.project(|p| &p.annex().debug);
        let funcs = cache.funcs.get_or_init(|| {
            let span = self.read(|p| p.annex().funcdebugtab.clone());
            let table =
                bytecode::file::FuncDebugTable::decode(self.debug_bin(), &span, self.funcs().len());
            let Ok(table) = table else {
                return alias::Box::default();
            };
            table
                .content
                .into_iter()
                .map(|entry| FuncDebug {
                    definition: entry.definition.span().expect("checked definition span"),
                    entry,
                    sourcemap: OnceCell::new(),
                })
                .collect()
        });
        funcs.get(func)
    }

    /// Function `func`'s name, if it has debug information
    pub(crate) fn func_name(&self, func: usize) -> Option<&str> {
        let debug = self.funcdebug(func)?;
        // SAFETY: the decoded table's names were checked
        Some(unsafe { self.debug_str(debug.entry.name.clone()) })
    }

    /// Function `func`'s source file and the span of its header, if it has
    /// debug information
    pub(crate) fn func_definition(&self, func: usize) -> Option<(&str, Span)> {
        let debug = self.funcdebug(func)?;
        // SAFETY: the decoded table's files were checked
        let file = unsafe { self.debug_str(debug.entry.file.clone()) };
        Some((file, debug.definition))
    }

    /// The source file and span of a frame of function `func` resuming at `pc`:
    /// the instruction before it, or the function's header while it is still
    /// unpacking its arguments. `None` if the function lacks debug information
    /// or its source map fails to decode.
    pub(crate) fn func_source(&self, func: usize, pc: usize) -> Option<(&str, Span)> {
        let (file, definition) = self.func_definition(func)?;
        let Some(pc) = pc.checked_sub(1) else {
            return Some((file, definition));
        };
        let debug = self.funcdebug(func)?;
        let sourcemap = debug.sourcemap.get_or_init(|| {
            let len = self.funcs()[func].0.bytecode.len();
            let sourcemap = debug.entry.decode_sourcemap(self.debug_bin(), len).ok()?;
            Some(sourcemap.into())
        });
        let sourcemap = sourcemap.as_deref()?;
        let index = match sourcemap.binary_search_by_key(&pc, |e| e.0) {
            Ok(i) => i,
            Err(i) => i - 1,
        };
        Some((file, sourcemap[index].1))
    }

    /// The module name, if any.
    pub(crate) fn module_name(&self) -> Option<&str> {
        let range = self.read(|p| p.annex().module_name.clone())?;
        // SAFETY: the bytecode verifier checked the module name
        Some(unsafe { self.debug_str(range) })
    }
}

unsafe impl<'v> gc::Collect for Program<'v> {
    const CYCLIC: bool = true;
    type Annex = ProgramAnnex<'v>;

    fn accept(&self, visit: &mut dyn gc::arena::Visit) -> ControlFlow<()> {
        self.importer.accept(visit)
    }

    fn clear(&mut self) {
        self.importer = Value::NIL;
    }
}

impl gc::Annex for ProgramAnnex<'_> {
    fn accept(&self, visit: &mut dyn gc::arena::Visit) -> ControlFlow<()> {
        for value in &self.consttab {
            value.accept(visit)?;
        }
        for unpack in &self.unpacktab {
            unpack.accept(visit)?;
        }
        for sym in &self.symroots {
            sym.accept(visit)?;
        }
        ControlFlow::Continue(())
    }

    // The tables are immutable, so they need no clearing; see `gc::Annex::clear`
    fn clear(&self) {}
}
