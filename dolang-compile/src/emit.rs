//! Emission: the bytecode CFG written as a bytecode file, with each function's
//! code, constants and the debug tables that map instructions back to spans.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    io::{self, Write},
};

use bytecode::Inst as BcInst;
#[cfg(feature = "debug")]
use dolang_util::debug_eprintln;
use dolang_util::{alias::Box, intern::BinTable};
use rustc_hash::{FxHashMap, FxHashSet};

use dolang_bytecode::{
    self as bytecode, InstEncoder, file,
    verify::{Context, Verifier},
};

use super::{
    Mode,
    cfg::{self, BlockId, BlockRef, Func, Graph, InstInfo, TermInfo},
    constant::{self, Const},
    diag,
    sig::{self, Arg},
    source::{File, Span},
    sym,
};

/// The name of a script's or module's top-level code
const MAIN_PART: &str = "<main>";
/// The name part of a closure, after the function enclosing it
const DO_PART: &str = "<do>";

struct SpanEntry {
    offset: usize,
    span: Span,
}

#[derive(Default)]
struct Block {
    bytecode: RefCell<Vec<u8>>,
    spans: RefCell<Vec<SpanEntry>>,
    term_offset: Cell<usize>,
    offset: Cell<usize>,
}

fn checked_signed_diff(left: usize, right: usize) -> Option<isize> {
    if left < right {
        0isize.checked_sub_unsigned(right - left)
    } else {
        (left - right).try_into().ok()
    }
}

struct FuncEmitter<'a, 'b> {
    emitter: &'b mut Emitter<'a>,
    order: Box<[BlockId]>,
    map: FxHashMap<BlockId, usize>,
    blocks: Box<[Block]>,
    func: &'b Func,
}

impl<'a, 'b> FuncEmitter<'a, 'b> {
    fn topological_sort_rec(
        emitter: &Emitter<'a>,
        id: BlockId,
        seen: &mut FxHashSet<BlockId>,
        out: &mut Vec<BlockId>,
    ) {
        let block = emitter.graph.block(id);
        match block.term.0 {
            // No successors
            TermInfo::Ret | TermInfo::NlBranch(..) | TermInfo::ElseFallthrough(_) => (),
            TermInfo::Branch(bid) => {
                if seen.insert(bid) {
                    out.push(bid);
                    drop(block);
                    Self::topological_sort_rec(emitter, bid, seen, out);
                }
            }
            // Short circuits share their targets, so both may be placed already.  An
            // `If` needs one successor next, so fall through to a block that branches
            // to the other.
            TermInfo::If(tid, fid) if seen.contains(&tid) && seen.contains(&fid) => {
                let (func, scope, span) = (block.func, block.scope, block.term.1);
                drop(block);
                let trampoline = emitter.graph.alloc_block(func, scope);
                let mut tblock = emitter.graph.block_mut(trampoline);
                tblock.term = cfg::Term(TermInfo::Branch(fid), span);
                tblock.inbound.insert(id);
                drop(tblock);
                let mut block = emitter.graph.block_mut(id);
                block.term.0 = TermInfo::If(tid, trampoline);
                drop(block);
                let mut fblock = emitter.graph.block_mut(fid);
                fblock.inbound.remove(&id);
                fblock.inbound.insert(trampoline);
                drop(fblock);
                seen.insert(trampoline);
                out.push(trampoline);
            }
            TermInfo::If(tid, fid) | TermInfo::UnpackIf(_, tid, fid) => {
                drop(block);
                if seen.insert(tid) {
                    out.push(tid);
                    Self::topological_sort_rec(emitter, tid, seen, out);
                }
                if seen.insert(fid) {
                    out.push(fid);
                    Self::topological_sort_rec(emitter, fid, seen, out);
                }
            }
        }
    }

    fn topological_sort(emitter: &Emitter<'a>, func: &Func) -> Box<[BlockId]> {
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();
        let enter = func.enter;
        out.push(enter);
        // Nothing branches to the entry block today, but leaving it out of `seen` would
        // let a back edge to it push a second copy
        seen.insert(enter);
        Self::topological_sort_rec(emitter, enter, &mut seen, &mut out);
        out.into()
    }

    fn new(emitter: &'b mut Emitter<'a>, func: &'b Func) -> Self {
        let order = Self::topological_sort(emitter, func);
        let map = order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let blocks = (0..order.len()).map(|_| Default::default()).collect();

        Self {
            emitter,
            map,
            order,
            blocks,
            func,
        }
    }

    fn visit_insts(&self, output: &Block, input: &BlockRef) {
        use InstInfo::*;

        let mut borrow = output.bytecode.borrow_mut();
        let mut cursor = io::Cursor::new(&mut *borrow);
        // All method calls below should succeed when writing to a `Vec<u8>`
        let mut write = InstEncoder::new(&mut cursor);
        let mut spans = output.spans.borrow_mut();

        for inst in input.insts.iter() {
            spans.push(SpanEntry {
                offset: write.offset().unwrap(),
                span: inst.1,
            });
            let inst = match inst.0 {
                Nop => {
                    spans.pop();
                    continue;
                }
                Add => BcInst::Add,
                Div => BcInst::Div,
                Ediv => BcInst::Ediv,
                Dup => BcInst::Dup,
                Pick(n) => BcInst::Pick(n),
                Swap(i, j) => BcInst::Swap(i, j),
                Mod => BcInst::Mod,
                Mul => BcInst::Mul,
                Neg => BcInst::Neg,
                Not => BcInst::Not,
                BitNot => BcInst::BitNot,
                BitAnd => BcInst::BitAnd,
                BitOr => BcInst::BitOr,
                BitXor => BcInst::BitXor,
                Shl => BcInst::Shl,
                Shr => BcInst::Shr,
                Pop => BcInst::Pop,
                Eq => BcInst::Eq,
                Ne => BcInst::Ne,
                Gt => BcInst::Gt,
                Lt => BcInst::Lt,
                Gte => BcInst::Gte,
                Lte => BcInst::Lte,
                Sub => BcInst::Sub,
                PopUpvars => BcInst::PopUpvars,
                Call(id) => BcInst::Call(id.index()),
                MethodCall(sym, sig) => BcInst::MethodCall(sym.index(), sig.index()),
                TypeCall(sym, sig) => BcInst::TypeCall(sym.index(), sig.index()),
                Builtin(idx, sig) => BcInst::Builtin(idx, sig.index()),
                LoadConst(id) => BcInst::LoadConst(id.index()),
                Close(id) => BcInst::Close(id.index()),
                LoadLocal(index) => BcInst::LoadLocal(index),
                StoreLocal(index) => BcInst::StoreLocal(index),
                PushUpvars(count) => BcInst::PushUpvars(count),
                LoadUpvar(index, depth) => BcInst::LoadUpvar(index, depth),
                StoreUpvar(index, depth) => BcInst::StoreUpvar(index, depth),
                Get(sym) => BcInst::Get(sym.index()),
                Set(sym) => BcInst::Set(sym.index()),
                Index => BcInst::Index,
                Assign => BcInst::Assign,
                Reify(id) => BcInst::Reify(id.index()),
                Next => BcInst::Next,
                Unpack(id) => BcInst::Unpack(id.index()),
                NlGuard(id) => BcInst::NlGuard(id.index()),
            };
            if !inst.raises() {
                spans.last_mut().unwrap().span = Span::INVALID;
            }
            inst.write(&mut write).unwrap();
        }
        output.term_offset.set(borrow.len());
    }

    fn visit_term(&self, output: &Block, input: &BlockRef, next: Option<BlockId>, initial: bool) {
        use TermInfo::*;

        let mut borrow = output.bytecode.borrow_mut();
        let len = borrow.len();
        let trunc = output.term_offset.get();
        borrow.truncate(trunc);
        let mut cursor = io::Cursor::new(&mut *borrow);
        cursor.set_position(trunc.try_into().unwrap());
        // All method calls below should succeed when writing to a `Vec<u8>`
        let mut write = InstEncoder::new(&mut cursor);

        let mut spans = output.spans.borrow_mut();

        if initial {
            spans.push(SpanEntry {
                offset: trunc,
                span: input.term.1,
            });
        }

        // A branch's displacement counts from the end of the term.  The first
        // pass writes every displacement as 0, the shortest encoding, since
        // later blocks have no offsets yet.  Later passes compute it from the
        // previous layout, which is exact once relaxation reaches a fixed point.
        let src = output.offset.get().checked_add(len).unwrap();
        let disp = |id: &BlockId| {
            if initial {
                0
            } else {
                let dest = self.blocks[self.map[id]].offset.get();
                checked_signed_diff(dest, src).unwrap()
            }
        };
        let inst = match &input.term.0 {
            Ret => BcInst::Ret,
            ElseFallthrough(kind) => BcInst::ElseFallthrough(*kind),
            Branch(id) if Some(*id) != next => BcInst::Branch(disp(id)),
            Branch(_) => {
                spans.pop();
                return;
            }
            If(tid, fid) => {
                if Some(*tid) == next {
                    BcInst::BranchFalse(disp(fid))
                } else if Some(*fid) == next {
                    BcInst::BranchTrue(disp(tid))
                } else {
                    panic!("neither successor is next in block order");
                }
            }
            UnpackIf(sig, tid, fid) => {
                // `UnpackBranch` branches only on failure, so unlike `If` its polarity
                // cannot be flipped to suit the block order: the success block has to be
                // next.  The topological sort guarantees it, since it visits the success
                // successor first and a branch body has no other predecessor.
                assert_eq!(Some(*tid), next, "success block is not next in block order");
                BcInst::UnpackBranch(sig.index(), disp(fid))
            }
            NlBranch(depth, indicator) => BcInst::NlBranch(*depth, *indicator as usize),
        };
        if initial && !inst.raises() {
            spans.last_mut().unwrap().span = Span::INVALID;
        }
        match inst {
            // A branch never gets shorter than its previous encoding.  If it
            // could, two branches near a varint length boundary could keep
            // trading sizes, and relaxation would never settle.
            BcInst::Branch(_)
            | BcInst::BranchTrue(_)
            | BcInst::BranchFalse(_)
            | BcInst::UnpackBranch(..) => inst.write_padded(&mut write, len - trunc),
            _ => inst.write(&mut write),
        }
        .unwrap()
    }

    fn debug_table(&self) -> file::FuncDebug {
        let path = self.emitter.file.path().to_string_lossy();
        let debugbintab = &self.emitter.debugbintab;
        let path = debugbintab.range(debugbintab.id_str(&path).as_bin_id());
        let name_str: Cow<'_, str> = self.emitter.qualified_name(self.func).into();
        let name = debugbintab.range(debugbintab.id_str(&name_str).as_bin_id());

        let source = &self.emitter.file;
        let definition = match self.func.span {
            Span::INVALID => diag::Span::new(0, 0, 0),
            span => source.locate(span),
        };
        // An instruction that cannot raise, or that was lowered from an empty
        // node, has no span, so the span before it carries over
        let spans = self.blocks.iter().flat_map(|block| {
            let offset = block.offset.get();
            block
                .spans
                .borrow()
                .iter()
                .filter(|s| s.span != Span::INVALID)
                .map(|s| (s.offset + offset, source.locate(s.span)))
                .collect::<Vec<_>>()
        });
        let mut sourcemap = file::FuncDebug::encode_sourcemap(spans);
        if sourcemap.is_empty() {
            sourcemap = file::FuncDebug::encode_sourcemap([(0, definition)]);
        }
        let sourcemap = postcard::to_stdvec(&sourcemap).expect("source map encodes");
        // Source maps rarely repeat, so they skip interning
        let sourcemap = debugbintab.append(&sourcemap);

        file::FuncDebug {
            name,
            file: path,
            definition: definition.into(),
            sourcemap,
        }
    }

    fn emit(&mut self) -> (Vec<u8>, file::FuncDebug) {
        let mut offset = 0usize;
        for (i, (id, block)) in self.order.iter().zip(self.blocks.iter()).enumerate() {
            block.offset.set(offset);
            let source = self.emitter.graph.block(*id);
            self.visit_insts(block, &source);
            self.visit_term(block, &source, self.order.get(i + 1).copied(), true);
            offset = offset.checked_add(block.bytecode.borrow().len()).unwrap();
        }
        // Terms only grow, each by at most `MAX_GROWTH` bytes in all, every
        // pass but the last grows one, and a pass that changes nothing ends
        // the loop
        const MAX_GROWTH: usize = 8;
        let max_passes = self.blocks.len() * MAX_GROWTH + 1;
        let mut passes = 0usize;
        let mut changing = true;
        while changing {
            passes += 1;
            assert!(passes <= max_passes, "branch relaxation did not converge");
            offset = 0usize;
            changing = false;
            for (i, (id, block)) in self.order.iter().zip(self.blocks.iter()).enumerate() {
                if block.offset.get() != offset {
                    block.offset.set(offset);
                    changing = true;
                }
                let len = block.bytecode.borrow().len();
                self.visit_term(
                    block,
                    &self.emitter.graph.block(*id),
                    self.order.get(i + 1).copied(),
                    false,
                );
                // A term that grew computed its displacement from its old
                // length, so it needs another pass even if no block follows it
                let new_len = block.bytecode.borrow().len();
                changing |= new_len != len;
                offset = offset.checked_add(new_len).unwrap();
            }
        }
        let mut bytecode = Vec::new();
        let write = &mut bytecode;
        for block in self.blocks.iter() {
            write.write_all(&block.bytecode.borrow()).unwrap();
        }
        (bytecode, self.debug_table())
    }
}

pub(crate) struct Emitter<'a> {
    pub(crate) file: &'a File<'a>,
    pub(crate) graph: &'a Graph,
    pub(crate) bintab: &'a BinTable,
    pub(crate) symtab: &'a sym::Table,
    pub(crate) consttab: &'a constant::Table,
    pub(crate) packtab: &'a sig::PackTable,
    pub(crate) unpacktab: &'a sig::UnpackTable,
    pub(crate) debugbintab: BinTable,
    pub(crate) mode: Mode<'a>,
}

struct EmitContext<'c> {
    emitter: &'c Emitter<'c>,
    code: &'c [u8],
    funcs: &'c [bytecode::Func],
}

impl Context for EmitContext<'_> {
    fn code(&self) -> &[u8] {
        self.code
    }

    fn function(&self, index: usize) -> Option<&bytecode::Func> {
        self.funcs.get(index)
    }

    fn pack(&self, index: usize) -> Option<impl Iterator<Item = bytecode::Arg>> {
        self.emitter.packtab.get_by_index(index).map(|p| {
            p.iter().map(|p| match p {
                Arg::Value => bytecode::Arg::Value,
                Arg::Pack => bytecode::Arg::Pack,
                Arg::Key(id) => bytecode::Arg::Key(id.index()),
            })
        })
    }

    fn unpack_arity(&self, index: usize) -> Option<usize> {
        self.emitter.unpacktab.get_by_index(index).map(|s| s.len())
    }

    fn symbol_valid(&self, index: usize) -> bool {
        self.emitter.symtab.get_by_index(index).is_some()
    }

    fn constant_valid(&self, index: usize) -> bool {
        self.emitter.consttab.get_by_index(index).is_some()
    }
}

impl<'a> Emitter<'a> {
    fn upvars(&self, func: &cfg::Func) -> Vec<usize> {
        let mut upvars = Vec::new();
        let mut scope = self.graph.scope(self.graph.block(func.enter).scope);

        // Push guard frame
        if scope.is_nl_guard {
            upvars.push(0);
        }

        while let Some(id) = scope.parent {
            scope = self.graph.scope(id);
            if scope.has_upvars() {
                upvars.push(scope.caps);
            }
            // Push guard frame
            if scope.is_nl_guard {
                upvars.push(0);
            }
        }

        upvars.reverse();
        upvars
    }

    /// Emits every function, appending its bytecode to the main bin table,
    /// and returns the function table, the flattened main region and the
    /// function debug table.
    fn emit_funcs(&mut self) -> (Vec<file::FuncEntry>, Vec<u8>, Vec<file::FuncDebug>) {
        let mut funcs = Vec::with_capacity(self.graph.func_count());
        let mut debugs = Vec::with_capacity(self.graph.func_count());

        for id in self.graph.iter_funcs() {
            let func = self.graph.func(id);
            let mut emitter = FuncEmitter::new(self, &func);
            let (bytecode, debug) = emitter.emit();
            #[cfg(feature = "debug")]
            {
                use dolang_bytecode::InstDecoder;

                let cursor = io::Cursor::new(&bytecode);
                debug_eprintln!(topic: "emit", "Function #{} bytecode:", id.index());
                let width = ((bytecode.len() - 1).max(1).ilog2() + 1).div_ceil(4).max(2) as usize;
                for item in InstDecoder::new(cursor).with_offsets() {
                    let item = item.unwrap();
                    debug_eprintln!(topic: "emit", "  {:0width$x} {}", item.before, item.inst)
                }
            }
            funcs.push(bytecode::Func {
                bytecode: self.bintab.append(&bytecode),
                sig: func.sig.index(),
                locals: func.locals,
                upvars: self.upvars(&func),
            });
            debugs.push(debug);
        }

        let main = self.bintab.flatten();
        let context = EmitContext {
            emitter: &*self,
            code: &main,
            funcs: &funcs,
        };
        let verifier = Verifier::new(&context);
        let certs = verifier
            .compute(&funcs)
            .expect("internal compiler error: verification failed");

        let funcs = funcs
            .into_iter()
            .zip(certs)
            .map(|(func, cert)| file::FuncEntry { func, cert })
            .collect();
        (funcs, main, debugs)
    }

    pub(crate) fn emit(&'a mut self, mut w: impl Write) -> io::Result<()> {
        let (funcs, main, debugs) = self.emit_funcs();
        let functab = file::FuncTable { content: funcs };
        let consttab_entries: Vec<_> = self
            .consttab
            .iter()
            .map(|(_, c)| match c {
                Const::Nil => file::Const::Nil,
                Const::Int(v) => file::Const::Int(*v),
                Const::VerbatimInt(v, id) => {
                    file::Const::VerbatimInt(*v, self.bintab.range(id.as_bin_id()))
                }
                Const::F64(v) => file::Const::F64(*v),
                Const::VerbatimF64(v, id) => {
                    file::Const::VerbatimF64(*v, self.bintab.range(id.as_bin_id()))
                }
                Const::Bool(v) => file::Const::Bool(*v),
                Const::Str(id) => file::Const::Str(self.bintab.range(id.as_bin_id())),
                Const::Sym(id) => file::Const::Sym(id.index()),
                Const::Bin(id) => file::Const::Bin(self.bintab.range(*id)),
            })
            .collect();
        let symtab = file::SymTable {
            content: self
                .symtab
                .iter()
                .map(|(sym_id, id)| file::SymEntry {
                    name: self.bintab.range(id.as_bin_id()),
                    private: self.symtab.is_fresh(sym_id),
                })
                .collect(),
        };
        let consttab = file::ConstTable {
            content: consttab_entries,
        };
        let packtab = file::PackTable {
            content: self
                .packtab
                .iter()
                .map(|(_, s)| {
                    s.iter()
                        .map(|p| match p {
                            Arg::Value => bytecode::Arg::Value,
                            Arg::Pack => bytecode::Arg::Pack,
                            Arg::Key(id) => bytecode::Arg::Key(id.index()),
                        })
                        .collect()
                })
                .collect(),
        };
        let unpacktab = file::UnpackTable {
            content: self
                .unpacktab
                .iter()
                .map(|(_, u)| file::UnpackSig {
                    required: u.required(),
                    optional: u.optional().map(|c| c.index()).collect(),
                    keys: u
                        .iter_keys()
                        .map(|key| file::UnpackKey {
                            kind: match &key.kind {
                                sig::UnpackKeyKind::Sym(sym) => {
                                    file::UnpackKeyKind::Sym(sym.index())
                                }
                                sig::UnpackKeyKind::Const(c) => {
                                    file::UnpackKeyKind::Const(c.index())
                                }
                            },
                            default: key.default.map(|c| c.index()),
                        })
                        .collect(),
                    variadic: u.variadic(),
                })
                .collect(),
        };
        let module_name = match &self.mode {
            Mode::Module { name } => Some(
                self.debugbintab
                    .range(self.debugbintab.id_str(name).as_bin_id()),
            ),
            _ => None,
        };
        let funcdebugtab = file::FuncDebugTable { content: debugs };
        let funcdebugtab = postcard::to_stdvec(&funcdebugtab).expect("debug table encodes");
        let funcdebugtab = self.debugbintab.append(&funcdebugtab);
        let debug = self.debugbintab.flatten();
        let index = file::Index {
            symtab,
            consttab,
            packtab,
            unpacktab,
            functab,
            funcdebugtab,
            module_name,
        };
        file::serialize(&index, &main, &debug, &mut w)
    }

    fn qualified_name(&self, func: &cfg::Func) -> String {
        let mut parts = Vec::new();
        let mut scope_id = Some(self.graph.block(func.enter).scope);

        while let Some(id) = scope_id {
            let scope = self.graph.scope(id);
            // Function-entry scope: record the def name or `<do>`.
            if let Some(func_id) = scope.func {
                let scope_func = self.graph.func(func_id);
                if scope_func.synthetic {
                    // Invisible: named for the function enclosing it.
                } else if let Some(span) = scope_func.name {
                    parts.push(self.file.str(span).to_string());
                } else if scope.parent.is_some() {
                    // A closure is named for the function enclosing it: one
                    // `<do>` for any depth of closures, which the frame's
                    // location tells apart.
                    if parts.last().is_none_or(|part| part != DO_PART) {
                        parts.push(DO_PART.into());
                    }
                } else if parts.last().is_some_and(|part| part == DO_PART) {
                    // A top-level closure is `<main>.<do>`; `<main>` itself is
                    // otherwise left out of names.
                    parts.push(MAIN_PART.into());
                }

                // Methods are qualified by their class, which encloses them:
                // pushed after the method name so the final reversal orders it
                // as `Class.method`.
                if let Some(span) = scope_func.class_name {
                    parts.push(self.file.str(span).to_string());
                }
            }
            scope_id = scope.parent;
        }

        if parts.is_empty() {
            MAIN_PART.into()
        } else {
            parts.reverse();
            parts.join(".")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, path::Path};

    use dolang_bytecode::{Inst, InstDecoder, file, span::Span};

    use crate::{Config, Mode};

    /// Each source map entry's bytecode offset and span
    type SourceMap = Vec<(usize, Span)>;

    /// Each function's name, debug info and decoded source map, from compiling
    /// `source`
    fn debug_info(source: &str) -> Vec<(String, file::FuncDebug, SourceMap)> {
        let mut config = Config::new();
        config.mode(Mode::Script);
        let unit = config.unit(Path::new("t.dol"), source);
        let mut bytes = Vec::new();
        unit.emit(&mut bytes).unwrap();
        let content = file::deserialize(&bytes).unwrap().into_inner();
        let debug = content.debug(&bytes);
        let functab = &content.index.functab.content;
        let table = file::FuncDebugTable::decode(debug, &content.index.funcdebugtab, functab.len())
            .unwrap();
        table
            .content
            .into_iter()
            .zip(functab)
            .map(|(entry, func)| {
                let name = String::from_utf8(debug[entry.name.clone()].to_vec()).unwrap();
                let len = func.func.bytecode.len();
                let sourcemap = entry.decode_sourcemap(debug, len).unwrap();
                (name, entry, sourcemap)
            })
            .collect()
    }

    /// Each function's instructions, from compiling `source`
    fn instructions(source: &str) -> Vec<Vec<Inst>> {
        let mut config = Config::new();
        config.mode(Mode::Script);
        let unit = config.unit(Path::new("t.dol"), source);
        let mut bytes = Vec::new();
        unit.emit(&mut bytes).unwrap();
        let content = file::deserialize(&bytes).unwrap().into_inner();
        let main = content.main(&bytes);
        content
            .index
            .functab
            .content
            .iter()
            .map(|entry| {
                let code = Cursor::new(&main[entry.func.bytecode.clone()]);
                InstDecoder::new(code).map(Result::unwrap).collect()
            })
            .collect()
    }

    #[test]
    fn prelude_impl_calls_are_type_calls() {
        let source = "\
class Base
  pub def m self
    1
let b = Base()
impl(Base).m(b)
impl(Base).(str) $b
let f = impl(Base).m
def shadowed()
  let impl = do |c| c
  impl(Base).m(b)
";
        let funcs = instructions(source);
        let count =
            |insts: &[Inst], pred: fn(&Inst) -> bool| insts.iter().filter(|i| pred(i)).count();
        let tcalls: usize = funcs
            .iter()
            .map(|insts| count(insts, |inst| matches!(inst, Inst::TypeCall(..))))
            .sum();
        // The two direct calls, but not the read, nor the call through a local `impl`
        assert_eq!(tcalls, 2);
        let mcalls: usize = funcs
            .iter()
            .map(|insts| count(insts, |inst| matches!(inst, Inst::MethodCall(..))))
            .sum();
        assert_eq!(mcalls, 1);
    }

    #[test]
    fn prelude_discard_calls_are_pops() {
        let count =
            |insts: &[Inst], pred: fn(&Inst) -> bool| insts.iter().filter(|i| pred(i)).count();

        // Statement-position direct calls emit no Call and no nil load.
        let stmt_source = "\
def f x
  discard()
  discard $x
  discard 1 2 a: 3 :x
  42
";
        let stmt_funcs = instructions(stmt_source);
        let calls: usize = stmt_funcs
            .iter()
            .map(|insts| count(insts, |inst| matches!(inst, Inst::Call(..))))
            .sum();
        assert_eq!(calls, 0);
        let f_insts = stmt_funcs
            .iter()
            .find(|insts| count(insts, |inst| matches!(inst, Inst::Pop)) == 5)
            .expect("expected 5 pops for the 5 discarded arguments");
        // Only 1, 2, 3, and 42 are loaded as constants (no nil load for discard).
        assert_eq!(
            count(f_insts, |inst| matches!(inst, Inst::LoadConst(..))),
            4
        );

        // Value-position direct calls still push nil, with no Call.
        let val_source = "\
def g x -> nil
  discard $x
let r = discard 1
";
        let val_funcs = instructions(val_source);
        let val_calls: usize = val_funcs
            .iter()
            .map(|insts| count(insts, |inst| matches!(inst, Inst::Call(..))))
            .sum();
        assert_eq!(val_calls, 0);
        let g_insts = instructions("def g x -> nil\n  discard $x")
            .into_iter()
            .find(|insts| count(insts, |inst| matches!(inst, Inst::Pop)) == 1)
            .expect("expected g with 1 pop");
        assert_eq!(
            count(&g_insts, |inst| matches!(inst, Inst::LoadConst(..))),
            1
        );

        // First-class reads, spread args, and shadowed locals keep Call / load.
        let fallback_source = "\
let xs = [1, 2]
discard ...xs
let f = discard
f 1 2
def shadowed()
  let discard = do |x| x
  discard 1
";
        let fallback_funcs = instructions(fallback_source);
        let fallback_calls: usize = fallback_funcs
            .iter()
            .map(|insts| count(insts, |inst| matches!(inst, Inst::Call(..))))
            .sum();
        assert_eq!(fallback_calls, 3);
    }

    #[test]
    fn functions_record_definition_spans() {
        let source = "\
class Box
  pub field v = 0
  pub def get self
    self.v
def greet name
  name
let f = do |x| x
";
        let funcs = debug_info(source);
        let definition = |name: &str| {
            let (_, debug, _) = funcs
                .iter()
                .find(|(n, _, _)| n == name)
                .unwrap_or_else(|| panic!("no function {name}"));
            debug.definition.span().unwrap()
        };
        assert_eq!(
            definition("greet"),
            Span::new(4, 0, "def greet".len() as u32)
        );
        assert_eq!(
            definition("Box.get"),
            Span::new(2, 6, "def get".len() as u32)
        );
        assert_eq!(
            definition("<main>.<do>"),
            Span::new(6, 8, "do |x|".len() as u32)
        );
    }

    #[test]
    fn closures_are_named_for_their_enclosing_function() {
        let source = "\
class Box
  pub def get self
    do 1
def outer()
  let f = do
    let g = do 2
    def helper()
      do 3
    g
  for x = [1]
    try
      let k = do 5
      break
    catch e
      e
    finally
      x
  f
let h = do 4
try
  h
catch _
  nil
";
        let names: Vec<_> = debug_info(source)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        let expected = [
            "<main>",
            "Box.get",
            "Box.get.<do>",
            "outer",
            "outer.<do>",
            "outer.<do>.helper",
            "outer.<do>.helper.<do>",
            "<main>.<do>",
        ];
        for name in expected {
            assert!(names.iter().any(|n| n == name), "{name} not in {names:?}");
        }
        // `try` closures and NL guards are named for the function enclosing them.
        for name in &names {
            assert!(expected.contains(&name.as_str()), "unexpected {name}");
        }
        assert!(
            names.iter().filter(|n| *n == "outer").count() > 3,
            "{names:?}"
        );
        assert_eq!(
            names.iter().filter(|n| *n == "outer.<do>").count(),
            3,
            "{names:?}"
        );
    }

    #[test]
    fn source_map_records_columns() {
        let source = "\
def f x
  x
let a = (f(1) + f(2))
";
        let funcs = debug_info(source);
        let (_, _, main) = funcs.first().unwrap();
        let columns: Vec<_> = main
            .iter()
            .map(|&(_, span)| span)
            .filter(|span| span.start().line_offset() == 2)
            .map(|span| span.start().column_offset())
            .collect();
        for call in ["f(1)", "f(2)"] {
            let column = source.lines().nth(2).unwrap().find(call).unwrap() as u32;
            assert!(
                columns.contains(&column),
                "{call} at {column}, not in {columns:?}"
            );
        }
    }
}
