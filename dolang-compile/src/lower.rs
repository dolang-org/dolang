//! Lowering of the elaborated AST into the bytecode CFG ([`crate::cfg`]).
//!
//! A focused block is extended and switched as control flow requires.
//! Variables resolve to locals or upvars by their `(index, depth)` resolution.
//! What the runtime implements with closures, a `try`'s parts and the guard
//! that catches a `do` block's non-local `break`, `continue` or `return`
//! (`NlGuard`), is lowered to synthetic functions. The type checker lowers the
//! same AST separately (`typeck/lower.rs`), so syntax that changes control flow
//! needs both.

use std::{cell::OnceCell, mem};

use dolang_bytecode::builtin;
use dolang_util::sort::SortDyn;

use crate::{
    Mode, PreludeImport, RestKind,
    ast::{
        Arg, ArrayElem, Assign, Bind, Block, Body, Class, ClassMember, ClassSuper, CondPattern,
        Const, Decorator, Def, DictElem, Expand, Expr, ExprBody, FieldInit, FmtParamName, For,
        FormatAlign, FormatKind, FormatSign, FormatSpec, Function, GetVariant, Guard, Ident, If,
        Import, ImportElement, ImportItem, Key, LValue, Let, Loop, Match, MemberScope, Method,
        NlGuard, Origin, Pair, PatBind, PatDefault, PatIdent, PatItem, Pattern, PrimStmt, Res,
        Return, Root, Single, Stmt, Try, VarFlags, While, visit::Node,
    },
    cfg::{self, BlockRefMut, Inst, InstInfo, Term, TermInfo},
    constant::{self, ConstantExt},
    intern,
    lex::Op,
    sig,
    source::{File, Span},
    sym,
};

pub(crate) struct Lowerer<'c> {
    pub(crate) mode: Mode<'c>,
    pub(crate) file: &'c File<'c>,
    pub(crate) symtab: &'c sym::Table,
    pub(crate) bintab: &'c intern::BinTable,
    pub(crate) consttab: &'c constant::Table,
    pub(crate) packtab: &'c sig::PackTable,
    pub(crate) unpacktab: &'c sig::UnpackTable,
    pub(crate) prelude: &'c [PreludeImport],
    pub(crate) sentinel_const: OnceCell<constant::Id>,
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct Error {}

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Var {
    Local(usize),
    Upvar(usize, usize),
}

/// The bindings a branch body's prologue makes: how to bind the values its test
/// left on the operand stack, and the pattern carrying any non-constant
/// defaults.
type Binds<'a> = Option<(BindPlan, Option<&'a Pattern>)>;

/// How to bind the values an unpack leaves on the operand stack.
///
/// Sub-patterns unpack in turn, each leaving its own values in place of the value
/// it matched, until only bindings and values to discard remain. Tests check a
/// copy of a value, which stays in place for its inner pattern.
struct BindPlan {
    /// The constant tests, class tests and sub-pattern unpacks, in order
    steps: Vec<BindStep>,
    /// The destinations of remaining values, from the top; `None` discards a value
    vars: Vec<Option<Var>>,
}

/// A test or unpack of a sub-pattern's value, after preceding steps.
struct BindStep {
    /// The value's depth on the operand stack, counting from the top
    depth: usize,
    op: BindOp,
    /// The values a failed match must discard: the others on the stack, and a
    /// tested value
    others: usize,
}

enum BindOp {
    Constant(constant::Id),
    Unpack(sig::UnpackId),
    TypeTest {
        var: Var,
        fields: Vec<sym::Id>,
    },
    /// Alternatives, each matching the value on its own, which leave the values
    /// of `canon`, and above them `indicator`'s, in place of the value
    Alt {
        alts: Vec<BindPlan>,
        /// Every variable an alternative binds, from the top
        canon: Vec<Var>,
        indicator: Option<Var>,
    },
    /// A `?` sub-pattern, whose value is the sentinel when the item is absent.
    /// Either way, it leaves the values of `plan.vars` in place of the value: a
    /// present value as `plan` leaves them, an absent one as `absent` gives them.
    Optional {
        plan: BindPlan,
        absent: Vec<constant::Id>,
    },
}

/// Where a failed match continues
#[derive(Clone, Copy)]
enum Fail {
    /// Nowhere: the match raises
    Raise,
    /// At `target`, after discarding the values the plan left, and `below` more
    Goto { target: cfg::BlockId, below: usize },
}

/// A value an unpack leaves on the operand stack
enum Slot<'a> {
    Discard,
    Var(Var),
    /// The value of a sub-pattern
    Pattern(&'a Pattern),
    /// The value of a `?` sub-pattern
    Optional(&'a Pattern),
}

/// Where `break` and `continue` in a loop body go
#[derive(Clone, Copy)]
struct LoopTargets {
    break_id: cfg::BlockId,
    continue_id: cfg::BlockId,
    /// Whether `break` leaves a result for the loop
    break_result: bool,
    /// The operands held below the loop, as `Targets::operands` counts them
    operands: usize,
}

/// Where control leaves the body being lowered
#[derive(Clone, Copy)]
struct Targets {
    /// The continuation of a body nested in its function, or `None` for a
    /// function's own body
    next_id: Option<cfg::BlockId>,
    loop_targets: Option<LoopTargets>,
    exit_id: cfg::BlockId,
    /// Operands an enclosing expression holds on the stack while the body
    /// runs, such as an assignment target's receiver and index, which a
    /// statement leaving the body discards
    operands: usize,
}

impl Targets {
    /// The targets of a function body exiting to `exit`
    fn function(exit: cfg::BlockId) -> Self {
        Self {
            next_id: None,
            loop_targets: None,
            exit_id: exit,
            operands: 0,
        }
    }

    /// The targets of a branch body continuing at `next`
    fn branch(self, next: cfg::BlockId) -> Self {
        Self {
            next_id: Some(next),
            ..self
        }
    }

    /// The targets of a loop body continuing at `next`
    fn looping(self, next: cfg::BlockId, loop_targets: Option<LoopTargets>) -> Self {
        Self {
            next_id: Some(next),
            loop_targets,
            ..self
        }
    }
}

struct Scope<'a, 'c> {
    file: &'c File<'c>,
    symtab: &'c sym::Table,
    bintab: &'c intern::BinTable,
    consttab: &'c constant::Table,
    packtab: &'c sig::PackTable,
    unpacktab: &'c sig::UnpackTable,
    prelude: &'c [PreludeImport],
    sentinel_const: &'c OnceCell<constant::Id>,
    graph: &'a cfg::Graph,
    bb: cfg::BlockId,
    mode: &'c Mode<'c>,
    targets: Targets,
    block: BlockRefMut<'a>,
}

impl<'a, 'c> Scope<'a, 'c> {
    /// Lower `f` focused on `bb` with `targets`, then restore the focus and
    /// targets
    fn lower_in(
        &mut self,
        bb: cfg::BlockId,
        targets: Targets,
        f: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let saved_bb = self.bb;
        let saved_targets = mem::replace(&mut self.targets, targets);
        self.switch(bb);
        f(self)?;
        self.switch(saved_bb);
        self.targets = saved_targets;
        Ok(())
    }

    /// The targets of the innermost loop
    fn loop_targets(&self) -> LoopTargets {
        self.targets.loop_targets.expect("no loop target")
    }

    fn switch(&mut self, id: cfg::BlockId) {
        if self.bb != id {
            self.bb = id;
            self.block = self.graph.block_mut(id);
        }
    }

    fn link(&mut self, id: cfg::BlockId) {
        if id == self.bb {
            self.block.inbound.insert(id);
        } else {
            self.graph.block_mut(id).inbound.insert(self.bb);
        }
    }

    /// Branch on `expr`'s truthiness to `then` or `else_`, testing each operand of a
    /// short circuit once.  Each test is blamed on the operand it tests, as testing
    /// can run a user `(bool)` method.
    ///
    /// With `want_result`, both targets receive the value on the stack, and when
    /// they're the same block nothing is tested.  Otherwise `!` swaps the targets.
    fn lower_short_circuit(
        &mut self,
        expr: &'a Expr,
        then: cfg::BlockId,
        else_: cfg::BlockId,
        want_result: bool,
    ) -> Result<()> {
        match expr {
            Expr::Group { expr, .. } | Expr::Cast { expr, .. } => {
                self.lower_short_circuit(expr, then, else_, want_result)
            }
            Expr::Unary {
                op: Op::Bang, expr, ..
            } if !want_result => self.lower_short_circuit(expr, else_, then, false),
            Expr::Logical { op, exprs, .. } => {
                let (last, init) = exprs.split_last().expect("a short circuit has operands");
                for operand in init {
                    let long = self.graph.alloc_block(self.block.func, self.block.scope);
                    let (t, f) = match op {
                        Op::AmpAmp => (long, else_),
                        _ => (then, long),
                    };
                    self.lower_short_circuit(operand, t, f, want_result)?;
                    self.switch(long);
                    if want_result {
                        self.block.insts.push(Inst(InstInfo::Pop, operand.span()));
                    }
                }
                self.lower_short_circuit(last, then, else_, want_result)
            }
            expr => {
                let span = expr.span();
                self.lower_expr(expr)?;
                if then == else_ {
                    if !want_result {
                        self.block.insts.push(Inst(InstInfo::Pop, span));
                    }
                    self.block.term = Term(TermInfo::Branch(then), span);
                } else {
                    if want_result {
                        self.block.insts.push(Inst(InstInfo::Dup, span));
                    }
                    self.block.term = Term(TermInfo::If(then, else_), span);
                    self.link(else_);
                }
                self.link(then);
                Ok(())
            }
        }
    }

    /// # Variable Resolution Algorithm
    ///
    /// This function maps a compile-time variable reference (by index and depth) to its runtime
    /// representation (local variable or upvar).
    ///
    /// ## Depth Calculation
    ///
    /// The `depth` parameter is the lexical scope depth from the resolver. We need to convert this
    /// to an upvar depth for the runtime.
    ///
    /// The algorithm walks up the scope chain:
    /// - Each scope with upvars increments the upvar count
    /// - NL guard scopes are synthetic and *not* counted in the resolver's depth,
    ///   but they *do* create an extra upvar frame at runtime for the non-local jump
    ///   mechanism
    ///
    /// ## NL Guard Scope Handling
    ///
    /// NL guard scopes are created during lowering to implement `break`/`continue`/
    /// `return` across closure boundaries. They:
    /// - Are not present in the source-level scope tree
    /// - Add an extra upvar frame at runtime
    /// - Must be accounted for when calculating upvar depth but not when counting
    ///   lexical scope depth
    ///
    /// ## Local vs Upvar
    ///
    /// Once we reach the target scope:
    /// - If the variable is captured, it's an upvar (index into upvar record chain)
    /// - Otherwise, it's a local (index into local variable array)
    fn resolve_var_in_scope(
        &self,
        mut scope: cfg::ScopeRef<'a>,
        index: usize,
        depth: usize,
    ) -> Var {
        let mut up = 0;
        let mut remaining = depth;
        // Walk up the scope chain, counting upvar frames
        while remaining > 0 {
            up += (scope.has_upvars()) as usize;
            // NL guard scopes are synthetic and not counted by the resolver,
            // but they add an extra upvar frame at runtime for the jump target
            if !scope.is_nl_guard {
                remaining -= 1;
            } else {
                up += 1;
            }
            scope = self
                .graph
                .scope(scope.parent.expect("var depth exceeds scope depth"));
        }
        // If we stopped at an NL guard scope, skip past it to the real scope
        if scope.is_nl_guard {
            up += 1;
            scope = self
                .graph
                .scope(scope.parent.expect("var depth exceeds scope depth"));
        }
        // Find the variable in the target scope
        let mut caps = 0;
        for (i, (j, local)) in scope
            .vars
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_emitted())
            .enumerate()
        {
            if index == j {
                return if local.flags.contains(VarFlags::CAPTURED) {
                    Var::Upvar(caps, up)
                } else {
                    Var::Local(i.strict_sub(caps).strict_add(scope.local_offset))
                };
            }
            caps += local.flags.contains(VarFlags::CAPTURED) as usize
        }
        unreachable!()
    }

    fn resolve_var(&self, index: usize, depth: usize) -> Var {
        self.resolve_var_in_scope(self.graph.scope(self.block.scope), index, depth)
    }

    /// Where the variable a resolution names was bound
    fn var_origin(&self, res: &Res) -> Origin {
        let mut scope = self.graph.scope(self.block.scope);
        let mut remaining = res.depth;
        loop {
            if !scope.is_nl_guard {
                if remaining == 0 {
                    break;
                }
                remaining -= 1;
            }
            scope = self
                .graph
                .scope(scope.parent.expect("var depth exceeds scope depth"));
        }
        scope.vars[res.index].origin
    }

    /// The class `object` names if it's `impl(C)`, with `impl` the prelude's, whose
    /// member a call reaches directly
    fn impl_class<'e>(&self, object: &'e Expr) -> Option<&'e Expr> {
        let Expr::Call { arg0, args, .. } = object else {
            return None;
        };
        let (Expr::Ident(ident), [Arg::Pos(class)]) = (&**arg0, &args[..]) else {
            return None;
        };
        let Origin::PreludeItem { module, item } = self.var_origin(ident.res.as_ref()?) else {
            return None;
        };
        (&self.bintab[module] == "std" && &self.bintab[item] == "impl").then_some(&class.expr)
    }

    /// The arguments of `expr` if it's a direct call to the prelude `std.discard`
    /// with only positional and key arguments, which lower to pops with no call.
    fn discard_call_args<'e>(&self, expr: &'e Expr) -> Option<&'e [Arg]> {
        let Expr::Call { arg0, args, .. } = expr else {
            return None;
        };
        let Expr::Ident(ident) = &**arg0 else {
            return None;
        };
        let Origin::PreludeItem { module, item } = self.var_origin(ident.res.as_ref()?) else {
            return None;
        };
        if &self.bintab[module] != "std" || &self.bintab[item] != "discard" {
            return None;
        }
        args.iter()
            .all(|arg| matches!(arg, Arg::Pos(_) | Arg::Key(_)))
            .then_some(&args[..])
    }

    fn lower_discard_call(&mut self, args: &'a [Arg], span: Span, want_result: bool) -> Result<()> {
        for arg in args {
            let expr = match arg {
                Arg::Pos(Single { expr, .. }) | Arg::Key(Key { expr, .. }) => expr,
                _ => unreachable!(),
            };
            self.lower_expr(expr)?;
            self.block.insts.push(Inst(InstInfo::Pop, expr.span()));
        }
        if want_result {
            self.lower_load_nil(span);
        }
        Ok(())
    }

    // The logic here is similar to the resolution algorithm above, but we only care about upvar
    // depth (for NL branch target calculation) and not resolving a particular variable
    fn scope_to_upvar_depth(&self, scope_depth: usize) -> usize {
        let mut scope = self.graph.scope(self.block.scope);
        let mut upvar_depth = 0;
        for _ in 0..scope_depth {
            upvar_depth += scope.has_upvars() as usize;
            if scope.is_nl_guard {
                upvar_depth += 1;
            }
            scope = self.graph.scope(scope.parent.unwrap());
        }
        upvar_depth
    }

    fn lower_store_res(&mut self, res: &Res, span: Span, want_result: bool) {
        let var = self.resolve_var(res.index, res.depth);
        if want_result {
            self.block.insts.push(Inst(InstInfo::Dup, span));
        }
        self.lower_store(span, var);
    }

    fn lower_store(&mut self, span: Span, var: Var) {
        match var {
            Var::Local(index) => self
                .block
                .insts
                .push(Inst(InstInfo::StoreLocal(index), span)),
            Var::Upvar(index, depth) => self
                .block
                .insts
                .push(Inst(InstInfo::StoreUpvar(index, depth), span)),
        }
    }

    fn lower_load(&mut self, res: &Res, span: Span) {
        let var = self.resolve_var(res.index, res.depth);
        match var {
            Var::Local(index) => self
                .block
                .insts
                .push(Inst(InstInfo::LoadLocal(index), span)),
            Var::Upvar(index, depth) => self
                .block
                .insts
                .push(Inst(InstInfo::LoadUpvar(index, depth), span)),
        }
    }

    fn lower_concat(
        &mut self,
        exprs: &'a [Expr],
        span: Option<Span>,
        external: bool,
    ) -> Result<()> {
        let mut acc = String::new();
        let span = span.unwrap_or_else(|| exprs[0].span() | exprs.last().unwrap().span());
        let mut concat = 0;

        if exprs.is_empty() {
            let cid = self.consttab.str(self.bintab.id_str(&acc));
            self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
            return Ok(());
        }

        for expr in exprs.iter() {
            match expr {
                Expr::Literal(span) => {
                    acc.push_str(self.file.str(*span));
                }
                Expr::Escape(char, _) | Expr::Fold(char, _) => {
                    acc.push(*char);
                }
                other => {
                    if !acc.is_empty() {
                        let cid = self.consttab.str(self.bintab.id_str(&acc));
                        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                        acc.clear();
                        concat += 1;
                    }
                    self.lower_expr(other)?;
                    concat += 1;
                }
            }
        }

        if !acc.is_empty() {
            let cid = self.consttab.str(self.bintab.id_str(&acc));
            self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
            if concat != 0 {
                concat += 1
            }
        }

        if concat != 0 {
            let sig = sig::Pack::new(vec![sig::Arg::Value; concat].into_iter());
            self.block.insts.push(Inst(
                InstInfo::Builtin(
                    if external {
                        builtin::CONCAT_VERBATIM
                    } else {
                        builtin::CONCAT_STR
                    },
                    self.packtab.id(&sig),
                ),
                span,
            ));
        }
        Ok(())
    }

    /// Lowers a `t"..."` sequence: one argument per segment.
    ///
    /// A run of literal text folds to a single constant, exactly as
    /// concatenation folds one, so the segments a consumer sees are the
    /// literal runs and the interpolations between them.
    fn lower_fmt_seq(&mut self, exprs: &'a [Expr], span: Span) -> Result<()> {
        let mut acc = String::new();
        let mut count = 0;

        for expr in exprs.iter() {
            match expr {
                Expr::Literal(span) => acc.push_str(self.file.str(*span)),
                Expr::Escape(char, _) | Expr::Fold(char, _) => acc.push(*char),
                other => {
                    if !acc.is_empty() {
                        self.lower_fmt_seq_literal(&acc, span);
                        acc.clear();
                        count += 1;
                    }
                    self.lower_expr(other)?;
                    if !matches!(other, Expr::Fmt { .. } | Expr::FmtParam { .. }) {
                        // An interpolation stating no specification is an
                        // interpolation all the same: bind it, so every
                        // segment is either literal text or a bound value.
                        self.lower_bare_interp(other.span());
                    }
                    count += 1;
                }
            }
        }
        if !acc.is_empty() {
            self.lower_fmt_seq_literal(&acc, span);
            count += 1;
        }

        let sig = sig::Pack::new(vec![sig::Arg::Value; count].into_iter());
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::FMT, self.packtab.id(&sig)),
            span,
        ));
        Ok(())
    }

    /// Binds the value just lowered to an empty specification, recording the
    /// text it was written as.
    fn lower_bare_interp(&mut self, span: Span) {
        let cid = self.consttab.str(self.bintab.id_str(self.file.str(span)));
        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
        let sig = sig::Pack::new(
            [
                sig::Arg::Value,
                sig::Arg::Key(self.symtab.id(&self.bintab.id_str("source"))),
            ]
            .into_iter(),
        );
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::FMT_VALUE, self.packtab.id(&sig)),
            span,
        ));
    }

    fn lower_fmt_seq_literal(&mut self, text: &str, span: Span) {
        let cid = self.consttab.str(self.bintab.id_str(text));
        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
    }

    fn lower_bin_concat(&mut self, exprs: &'a [Expr], span: Span) -> Result<()> {
        let mut acc: Vec<u8> = Vec::new();
        let mut count = 0usize;

        if exprs.is_empty() {
            let cid = self.consttab.bin(self.bintab.id(&acc));
            self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
            return Ok(());
        }

        for expr in exprs.iter() {
            match expr {
                Expr::Literal(lspan) => {
                    acc.extend_from_slice(self.file.str(*lspan).as_bytes());
                }
                Expr::EscapeByte(b, _) => {
                    acc.push(*b);
                }
                Expr::Escape(char, _) | Expr::Fold(char, _) => {
                    let mut buf = [0; 4];
                    acc.extend_from_slice(char.encode_utf8(&mut buf).as_bytes());
                }
                other => {
                    if !acc.is_empty() {
                        let cid = self.consttab.bin(self.bintab.id(&acc));
                        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                        acc.clear();
                        count += 1;
                    }
                    self.lower_expr(other)?;
                    count += 1;
                }
            }
        }

        if !acc.is_empty() {
            let cid = self.consttab.bin(self.bintab.id(&acc));
            self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
            if count != 0 {
                count += 1;
            }
        }

        if count != 0 {
            let sig = sig::Pack::new(vec![sig::Arg::Value; count].into_iter());
            self.block.insts.push(Inst(
                InstInfo::Builtin(builtin::CONCAT_BIN, self.packtab.id(&sig)),
                span,
            ));
        }
        Ok(())
    }

    fn lower_expr(&mut self, expr: &'a Expr) -> Result<()> {
        match expr {
            Expr::Error => unreachable!(),
            Expr::Literal(span) => {
                let cid = self.consttab.str(self.bintab.id_str(self.file.str(*span)));
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::Concat {
                exprs,
                delim_span,
                verbatim,
            } => self.lower_concat(exprs, *delim_span, *verbatim)?,
            Expr::Fmt { value, spec, .. } => self.lower_fmt(value, spec, expr.span())?,
            Expr::FmtParam { name, spec, .. } => self.lower_fmt_param(name, spec, expr.span())?,
            Expr::Escape(char, span) | Expr::Fold(char, span) => {
                let cid = self.consttab.str(self.bintab.id_str(&format!("{char}")));
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::FmtSeq { exprs, open, close } => {
                let span = close.map_or(*open, |close| *open | close);
                self.lower_fmt_seq(exprs, span)?;
            }
            Expr::BinConcat { exprs, open, close } => {
                let span = *open | *close;
                self.lower_bin_concat(exprs, span)?;
            }
            Expr::EscapeByte(b, span) => {
                let bytes = [*b];
                let cid = self.consttab.bin(self.bintab.id(&bytes));
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::Stub(span) => {
                let sig = self.packtab.id(&sig::Pack::new(std::iter::empty()));
                self.block
                    .insts
                    .push(Inst(InstInfo::Builtin(builtin::STUB, sig), *span));
            }
            Expr::Ident(ident) => {
                let res = ident.res.as_ref().unwrap();
                match self.resolve_var(res.index, res.depth) {
                    Var::Local(index) => self
                        .block
                        .insts
                        .push(Inst(InstInfo::LoadLocal(index), ident.span)),
                    Var::Upvar(index, depth) => self
                        .block
                        .insts
                        .push(Inst(InstInfo::LoadUpvar(index, depth), ident.span)),
                }
            }
            Expr::Int(v, span) => {
                let cid = self.consttab.int(*v);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::VerbatimInt(v, span) => {
                let id = self.bintab.id_str(self.file.str(*span));
                let cid = self.consttab.verbatim_int(*v, id);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::F64(v, span) => {
                let cid = self.consttab.f64(*v);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::VerbatimF64(v, span) => {
                let id = self.bintab.id_str(self.file.str(*span));
                let cid = self.consttab.verbatim_f64(*v, id);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::Bool(v, span) => {
                let cid = self.consttab.bool(*v);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::Nil(span) => {
                let cid = self.consttab.nil();
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::Sym(span) => {
                let id = self.symtab.id(&self.bintab.id_str(self.file.str(*span)));
                let cid = self.consttab.sym(id);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), *span));
            }
            Expr::Group { expr, .. } | Expr::Cast { expr, .. } => self.lower_expr(expr)?,
            Expr::Logical { .. } => {
                let join = self.graph.alloc_block(self.block.func, self.block.scope);
                self.lower_short_circuit(expr, join, join, true)?;
                self.switch(join);
            }
            // Branch on a short circuit rather than test its value again
            Expr::Unary {
                op: Op::Bang,
                expr: operand,
                ..
            } if {
                let mut inner = &**operand;
                while let Expr::Group { expr, .. } | Expr::Cast { expr, .. } = inner {
                    inner = expr;
                }
                matches!(inner, Expr::Logical { .. })
            } =>
            {
                let join = self.graph.alloc_block(self.block.func, self.block.scope);
                let load = |value: bool| {
                    let id = self.graph.alloc_block(self.block.func, self.block.scope);
                    let mut block = self.graph.block_mut(id);
                    let cid = self.consttab.bool(value);
                    block
                        .insts
                        .push(Inst(InstInfo::LoadConst(cid), expr.span()));
                    block.term = Term(TermInfo::Branch(join), expr.span());
                    self.graph.block_mut(join).inbound.insert(id);
                    id
                };
                let (falsy, truthy) = (load(false), load(true));
                self.lower_short_circuit(operand, falsy, truthy, false)?;
                self.switch(join);
            }
            Expr::Unary {
                op, expr: operand, ..
            } => {
                self.lower_expr(operand)?;
                self.block.insts.push(Inst(
                    match op {
                        Op::Minus => InstInfo::Neg,
                        Op::Bang => InstInfo::Not,
                        Op::Tilde => InstInfo::BitNot,
                        _ => unreachable!(),
                    },
                    expr.span(),
                ));
            }
            Expr::Binary { op, exprs, .. } => {
                self.lower_expr(&exprs[0])?;
                self.lower_expr(&exprs[1])?;
                self.block.insts.push(Inst(
                    match op {
                        Op::Minus => InstInfo::Sub,
                        Op::Percent => InstInfo::Mod,
                        Op::Plus => InstInfo::Add,
                        Op::Slash => InstInfo::Div,
                        Op::SlashSlash => InstInfo::Ediv,
                        Op::Star => InstInfo::Mul,
                        Op::EqEq => InstInfo::Eq,
                        Op::BangEq => InstInfo::Ne,
                        Op::Lt => InstInfo::Lt,
                        Op::Gt => InstInfo::Gt,
                        Op::LtEq => InstInfo::Lte,
                        Op::GtEq => InstInfo::Gte,
                        Op::Bar => InstInfo::BitOr,
                        Op::Amp => InstInfo::BitAnd,
                        Op::LtLt => InstInfo::Shl,
                        Op::GtGt => InstInfo::Shr,
                        Op::Tilde => InstInfo::BitNot,
                        Op::Caret => InstInfo::BitXor,
                        Op::Bang
                        | Op::AmpAmp
                        | Op::BarBar
                        | Op::Dot
                        | Op::DotHash
                        | Op::StarStar => {
                            unreachable!()
                        }
                    },
                    expr.span(),
                ));
            }
            Expr::Range { exprs, op_span } => {
                if let Some(start) = &exprs[0] {
                    self.lower_expr(start)?;
                } else {
                    self.lower_load_nil(*op_span);
                }
                if let Some(end) = &exprs[1] {
                    self.lower_expr(end)?;
                } else {
                    self.lower_load_nil(*op_span);
                }
                self.lower_load_nil(*op_span);
                let sig = sig::Pack::new(std::iter::repeat_n(sig::Arg::Value, 3));
                self.block.insts.push(Inst(
                    InstInfo::Builtin(builtin::RANGE, self.packtab.id(&sig)),
                    expr.span(),
                ));
            }
            Expr::Lambda { func, do_span, .. } => {
                let span = do_span.map_or_else(|| func.span(), |s| func.do_head_span(s));
                self.lower_closure(func, span, false)?;
            }
            Expr::Call { arg0, args, .. } => {
                if let Some(discard_args) = self.discard_call_args(expr) {
                    self.lower_discard_call(discard_args, expr.span(), true)?;
                } else {
                    match &**arg0 {
                        Expr::Get { object, field, .. } => {
                            let sym = match field {
                                GetVariant::Normal(span) => {
                                    self.symtab.id(&self.bintab.id_str(self.file.str(*span)))
                                }
                                GetVariant::SpecialMethod { method, .. } => {
                                    self.symtab.id(&self.bintab.id_str(method.sym()))
                                }
                                GetVariant::Private { res: Some(id), .. } => *id,
                                GetVariant::Private { res: None, .. } => unreachable!(),
                            };
                            // `impl(C).m x ...` runs `C`'s `m` without building the proxy
                            let class = self.impl_class(object);
                            self.lower_expr(class.unwrap_or(object))?;
                            let mut sig = Vec::new();
                            for arg in args.iter() {
                                sig.push(self.lower_arg(arg)?);
                            }
                            let sig = sig::Pack::new(sig.into_iter());
                            let sig = self.packtab.id(&sig);
                            let inst = match class {
                                Some(_) => InstInfo::TypeCall(sym, sig),
                                None => InstInfo::MethodCall(sym, sig),
                            };
                            self.block.insts.push(Inst(inst, expr.span()));
                        }
                        _ => {
                            self.lower_expr(arg0)?;
                            let mut sig = Vec::new();
                            for arg in args.iter() {
                                sig.push(self.lower_arg(arg)?);
                            }
                            let sig = sig::Pack::new(sig.into_iter());
                            self.block
                                .insts
                                .push(Inst(InstInfo::Call(self.packtab.id(&sig)), expr.span()));
                        }
                    }
                }
            }
            Expr::Get { object, field, .. } => {
                self.lower_expr(object)?;
                let sym = match field {
                    GetVariant::Normal(span) => {
                        self.symtab.id(&self.bintab.id_str(self.file.str(*span)))
                    }
                    GetVariant::SpecialMethod { method, .. } => {
                        self.symtab.id(&self.bintab.id_str(method.sym()))
                    }
                    GetVariant::Private { res: Some(id), .. } => *id,
                    GetVariant::Private { res: None, .. } => unreachable!(),
                };
                self.block.insts.push(Inst(InstInfo::Get(sym), expr.span()))
            }
            Expr::Index { exprs, .. } => {
                self.lower_expr(&exprs[0])?;
                self.lower_expr(&exprs[1])?;
                self.block.insts.push(Inst(InstInfo::Index, expr.span()))
            }
            Expr::Array { elems, .. } | Expr::Tuple { elems, .. } => {
                let mut sig = Vec::new();
                for elem in elems.iter() {
                    sig.push(self.lower_array_elem(elem)?);
                }
                let sig = sig::Pack::new(sig.into_iter());
                let builtin = if matches!(expr, Expr::Tuple { .. }) {
                    builtin::TUPLE
                } else {
                    builtin::ARRAY
                };
                self.block.insts.push(Inst(
                    InstInfo::Builtin(builtin, self.packtab.id(&sig)),
                    expr.span(),
                ));
            }
            Expr::Pack { args, .. } => {
                let mut sig = Vec::new();
                for arg in args.iter() {
                    sig.push(self.lower_arg(arg)?);
                }
                let sig = sig::Pack::new(sig.into_iter());
                self.block.insts.push(Inst(
                    InstInfo::Builtin(builtin::PACK, self.packtab.id(&sig)),
                    expr.span(),
                ));
            }
            Expr::Dict { elems, .. } if DictElem::has_positional(elems) => {
                let mut sig = Vec::new();
                for elem in elems.iter() {
                    sig.push(self.lower_record_elem(elem)?);
                }
                let sig = sig::Pack::new(sig.into_iter());
                self.block.insts.push(Inst(
                    InstInfo::Builtin(builtin::RECORD, self.packtab.id(&sig)),
                    expr.span(),
                ));
            }
            Expr::Dict { elems, .. } => {
                let mut sig = Vec::new();
                for elem in elems.iter() {
                    let (arg, arg2) = self.lower_dict_elem(elem)?;
                    sig.push(arg);
                    if let Some(arg2) = arg2 {
                        sig.push(arg2)
                    }
                }
                let sig = sig::Pack::new(sig.into_iter());
                self.block.insts.push(Inst(
                    InstInfo::Builtin(builtin::DICT, self.packtab.id(&sig)),
                    expr.span(),
                ));
            }
        }
        Ok(())
    }

    fn lower_fmt(&mut self, value: &'a Expr, spec: &'a FormatSpec, span: Span) -> Result<()> {
        self.lower_expr(value)?;
        let pack = self.lower_fmt_spec(spec, span)?;
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::FMT_VALUE, self.packtab.id(&pack)),
            span,
        ));
        Ok(())
    }

    /// Lowers a `${#0}` or `${#foo}`: the name as the positional, then the
    /// same specification pack an interpolation builds.
    fn lower_fmt_param(
        &mut self,
        name: &'a FmtParamName,
        spec: &'a FormatSpec,
        span: Span,
    ) -> Result<()> {
        match name {
            FmtParamName::Pos(value, name_span) => {
                let cid = self.lower_const(&Const::Int(*value as i128));
                self.block
                    .insts
                    .push(Inst(InstInfo::LoadConst(cid), *name_span));
            }
            FmtParamName::Named(name_span) => {
                let id = self
                    .symtab
                    .id(&self.bintab.id_str(self.file.str(*name_span)));
                let cid = self.consttab.sym(id);
                self.block
                    .insts
                    .push(Inst(InstInfo::LoadConst(cid), *name_span));
            }
        }
        let pack = self.lower_fmt_spec(spec, span)?;
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::FMT_PARAM, self.packtab.id(&pack)),
            span,
        ));
        Ok(())
    }

    /// Lowers a specification as keyword arguments over a value already on the
    /// stack, ending with the `source:` text, and returns the argument pack.
    fn lower_fmt_spec(&mut self, spec: &'a FormatSpec, span: Span) -> Result<sig::Pack> {
        let mut sig = vec![sig::Arg::Value];

        if let Some(fill) = &spec.fill {
            let mut buf = [0; 4];
            let value = Const::Str(fill.value.encode_utf8(&mut buf).to_owned());
            let cid = self.lower_const(&value);
            self.block
                .insts
                .push(Inst(InstInfo::LoadConst(cid), fill.span));
            sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("fill"))));
        }
        if let Some(align) = &spec.align {
            self.lower_known_sym(
                match align.value {
                    FormatAlign::Left => "LEFT",
                    FormatAlign::Right => "RIGHT",
                    FormatAlign::Center => "CENTER",
                },
                align.span,
            );
            sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("align"))));
        }
        if let Some(sign) = &spec.sign {
            self.lower_known_sym(
                match sign.value {
                    FormatSign::Plus => "PLUS",
                    FormatSign::Space => "SPACE",
                },
                sign.span,
            );
            sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("sign"))));
        }
        if let Some(alt_span) = spec.alt {
            let cid = self.lower_const(&Const::Bool(true));
            self.block
                .insts
                .push(Inst(InstInfo::LoadConst(cid), alt_span));
            sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("alt"))));
        }
        if let Some(zero_span) = spec.zero {
            self.lower_known_sym("ZERO", zero_span);
            sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("fill"))));
        }
        for (count, key) in [
            (spec.width.as_ref(), "width"),
            (spec.precision.as_ref(), "precision"),
        ] {
            if let Some(count) = count {
                self.lower_expr(count)?;
                sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str(key))));
            }
        }
        if let Some(kind) = &spec.kind {
            self.lower_known_sym(
                match kind.value {
                    FormatKind::Str => "STR",
                    FormatKind::Dbg => "DBG",
                    FormatKind::Verbatim => "VERBATIM",
                    FormatKind::Hex => "HEX",
                    FormatKind::Oct => "OCT",
                    FormatKind::Bin => "BIN",
                    FormatKind::Dec => "DEC",
                    FormatKind::Exp => "EXP",
                    FormatKind::Fixed => "FIXED",
                },
                kind.span,
            );
            sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("kind"))));
        }
        // The interpolation keeps the text it was written as, sigil and
        // delimiters included, so a consumer can reproduce the source form.
        let cid = self.consttab.str(self.bintab.id_str(self.file.str(span)));
        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
        sig.push(sig::Arg::Key(self.symtab.id(&self.bintab.id_str("source"))));
        Ok(sig::Pack::new(sig.into_iter()))
    }

    fn lower_known_sym(&mut self, value: &str, span: Span) {
        let id = self.symtab.id(&self.bintab.id_str(value));
        let cid = self.consttab.sym(id);
        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
    }

    fn lower_dict_elem(&mut self, elem: &'a DictElem) -> Result<(sig::Arg, Option<sig::Arg>)> {
        let iter_sym = OnceCell::new();
        Ok(match elem {
            DictElem::Single(_) => {
                unreachable!("a dict literal with positional items lowers as a record")
            }
            DictElem::Key(Key { key_span, expr, .. }) => {
                let cid = self.lower_const(&Const::Sym(*key_span));
                self.block
                    .insts
                    .push(Inst(InstInfo::LoadConst(cid), *key_span));
                self.lower_expr(expr)?;
                (sig::Arg::Value, Some(sig::Arg::Value))
            }
            DictElem::Pair(Pair { key, value, .. }) => {
                self.lower_expr(key)?;
                self.lower_expr(value)?;
                (sig::Arg::Value, Some(sig::Arg::Value))
            }
            DictElem::Expand(Expand { expr, .. }) => {
                self.lower_expr(expr)?;
                (
                    sig::Arg::Key(
                        *iter_sym.get_or_init(|| self.symtab.id(&self.bintab.id_str("iter"))),
                    ),
                    None,
                )
            }
            DictElem::If(node) => {
                self.lower_elem_if(node, |this, elem, sig| {
                    let (arg1, arg2) = this.lower_dict_elem(elem)?;
                    sig.push(arg1);
                    sig.extend(arg2);
                    Ok(())
                })?;
                (sig::Arg::Pack, None)
            }
            DictElem::For(node) => {
                self.lower_elem_for(node, |this, elem, sig| {
                    let (arg1, arg2) = this.lower_dict_elem(elem)?;
                    sig.push(arg1);
                    sig.extend(arg2);
                    Ok(())
                })?;
                (sig::Arg::Pack, None)
            }
            DictElem::Match(node) => {
                self.lower_elem_match(node, |this, elem, sig| {
                    let (arg1, arg2) = this.lower_dict_elem(elem)?;
                    sig.push(arg1);
                    sig.extend(arg2);
                    Ok(())
                })?;
                (sig::Arg::Pack, None)
            }
        })
    }

    /// Lowers an item of a record literal as an argument: static symbol keys
    /// lower directly to `sig::Arg::Key`, and computed keys lower to a
    /// single-entry dict spread so the runtime validates that the key is a
    /// symbol.
    fn lower_record_elem(&mut self, elem: &'a DictElem) -> Result<sig::Arg> {
        Ok(match elem {
            DictElem::Single(Single { expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Value
            }
            DictElem::Key(Key { key_span, expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Key(
                    self.symtab
                        .id(&self.bintab.id_str(self.file.str(*key_span))),
                )
            }
            DictElem::Pair(pair) => {
                if let Some(key_span) = pair.sym_key() {
                    self.lower_expr(&pair.value)?;
                    sig::Arg::Key(self.symtab.id(&self.bintab.id_str(self.file.str(key_span))))
                } else {
                    self.lower_expr(&pair.key)?;
                    self.lower_expr(&pair.value)?;
                    let sig = sig::Pack::new([sig::Arg::Value, sig::Arg::Value].into_iter());
                    self.block.insts.push(Inst(
                        InstInfo::Builtin(builtin::DICT, self.packtab.id(&sig)),
                        pair.span(),
                    ));
                    sig::Arg::Pack
                }
            }
            DictElem::Expand(Expand { expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Pack
            }
            DictElem::For(node) => {
                self.lower_elem_for(node, |this, elem, sig| {
                    sig.push(this.lower_record_elem(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            DictElem::If(node) => {
                self.lower_elem_if(node, |this, elem, sig| {
                    sig.push(this.lower_record_elem(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            DictElem::Match(node) => {
                self.lower_elem_match(node, |this, elem, sig| {
                    sig.push(this.lower_record_elem(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
        })
    }

    fn lower_array_elem(&mut self, elem: &'a ArrayElem) -> Result<sig::Arg> {
        let iter_sym = OnceCell::new();
        Ok(match elem {
            ArrayElem::Single(Single { expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Value
            }
            ArrayElem::Expand(Expand { expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Key(*iter_sym.get_or_init(|| self.symtab.id(&self.bintab.id_str("iter"))))
            }
            ArrayElem::If(node) => {
                self.lower_elem_if(node, |this, elem, sig| {
                    sig.push(this.lower_array_elem(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            ArrayElem::For(node) => {
                self.lower_elem_for(node, |this, elem, sig| {
                    sig.push(this.lower_array_elem(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            ArrayElem::Match(node) => {
                self.lower_elem_match(node, |this, elem, sig| {
                    sig.push(this.lower_array_elem(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
        })
    }

    fn lower_arg(&mut self, arg: &'a Arg) -> Result<sig::Arg> {
        Ok(match arg {
            Arg::Pos(Single { expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Value
            }
            Arg::Key(Key { key_span, expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Key(
                    self.symtab
                        .id(&self.bintab.id_str(self.file.str(*key_span))),
                )
            }
            Arg::Expand(Expand { expr, .. }) => {
                self.lower_expr(expr)?;
                sig::Arg::Pack
            }
            Arg::For(node) => {
                self.lower_elem_for(node, |this, elem, sig| {
                    sig.push(this.lower_arg(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            Arg::If(node) => {
                self.lower_elem_if(node, |this, elem, sig| {
                    sig.push(this.lower_arg(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            Arg::Match(node) => {
                self.lower_elem_match(node, |this, elem, sig| {
                    sig.push(this.lower_arg(elem)?);
                    Ok(())
                })?;
                sig::Arg::Pack
            }
            Arg::DynamicKey { .. } => unreachable!(),
        })
    }

    fn lower_let(&mut self, node: &'a Let, want_result: bool) -> Result<()> {
        let Let { bind, rhs, .. } = node;

        self.lower_prim_stmt(rhs, true)?;
        if let Some((body, span)) = &node.else_branch {
            self.lower_binding_else(bind, body, *span, 0, want_result)?;
        } else {
            self.lower_pattern(bind, want_result)?;
        }
        Ok(())
    }

    fn lower_bind(&mut self, node: &'a Bind, want_result: bool) -> Result<()> {
        let Bind { bind, expr, .. } = node;

        self.lower_expr(expr)?;
        if let Some((body, span)) = &node.else_branch {
            self.lower_binding_else(bind, body, *span, 1, want_result)?;
        } else {
            self.lower_pattern(bind, want_result)?;
        }
        Ok(())
    }

    /// Match the already evaluated value, keeping successful bindings in this scope.
    fn lower_binding_else(
        &mut self,
        pattern: &'a Pattern,
        body: &'a Block,
        span: Span,
        kind: usize,
        want_result: bool,
    ) -> Result<()> {
        let scope = self.block.scope;
        let func = self.block.func;
        let success = self.graph.alloc_block(func, scope);
        let failed_scope = self
            .graph
            .alloc_scope(false, false, func, Some(scope), &body.vars);
        let failed = self.graph.alloc_block(func, failed_scope);
        let fallthrough = self.graph.alloc_block(func, scope);
        self.graph.block_mut(fallthrough).term = Term(TermInfo::ElseFallthrough(kind), span);
        self.lower_in(failed, self.targets.branch(fallthrough), |this| {
            this.lower_body(
                body,
                |_, _| Ok(()),
                |this, body| this.lower_stmts(body, false),
            )
        })?;
        let plan = if let Pattern::Ident(PatIdent { ident, .. }) = pattern {
            let cleanup = self.graph.alloc_block(func, scope);
            self.block.insts.push(Inst(InstInfo::Dup, span));
            self.block.term = Term(TermInfo::If(success, cleanup), span);
            self.link(success);
            self.link(cleanup);
            self.switch(cleanup);
            self.block.insts.push(Inst(InstInfo::Pop, span));
            self.block.term = Term(TermInfo::Branch(failed), span);
            self.link(failed);
            let res = ident.res.as_ref().expect("resolved binding");
            BindPlan {
                steps: Vec::new(),
                vars: vec![Some(self.resolve_var(res.index, res.depth))],
            }
        } else {
            let (plan, _) = self.lower_cond_test(pattern, scope, success, failed, span)?;
            plan
        };
        self.switch(success);
        self.lower_bind_plan(plan, span);
        self.lower_pattern_defaults(pattern, span)?;
        if want_result {
            self.lower_load_nil(span);
        }
        Ok(())
    }

    fn lower_pattern(&mut self, bind: &'a Pattern, want_result: bool) -> Result<()> {
        let span = bind.span();
        let plan = self.pattern_plan(bind)?;
        self.lower_bind_plan(plan, span);
        self.lower_pattern_defaults(bind, span)?;
        if want_result {
            self.lower_load_nil(span);
        }

        Ok(())
    }

    fn lower_assign(&mut self, node: &'a Assign, want_result: bool) -> Result<()> {
        let Assign { lhs, rhs, .. } = node;
        let span = node.span();

        match lhs {
            LValue::Ident(id) => {
                self.lower_prim_stmt(rhs, true)?;
                let res = id.res.as_ref().expect("unresolved assignment lhs");
                let var = self.resolve_var(res.index, res.depth);
                match var {
                    Var::Local(index) => self
                        .block
                        .insts
                        .push(Inst(InstInfo::StoreLocal(index), span)),
                    Var::Upvar(index, depth) => self
                        .block
                        .insts
                        .push(Inst(InstInfo::StoreUpvar(index, depth), span)),
                }
            }
            LValue::Field { object, field, .. } => {
                self.lower_expr(object)?;
                self.lower_assign_rhs(rhs, 1)?;
                self.block.insts.push(Inst(
                    InstInfo::Set(self.symtab.id(&self.bintab.id_str(self.file.str(*field)))),
                    span,
                ));
            }
            LValue::PrivateField {
                object,
                res: Some(id),
                ..
            } => {
                self.lower_expr(object)?;
                self.lower_assign_rhs(rhs, 1)?;
                self.block.insts.push(Inst(InstInfo::Set(*id), span));
            }
            LValue::PrivateField { res: None, .. } => unreachable!(),
            LValue::Index { exprs, .. } => {
                self.lower_expr(&exprs[0])?;
                self.lower_expr(&exprs[1])?;
                self.lower_assign_rhs(rhs, 2)?;
                self.block.insts.push(Inst(InstInfo::Assign, span));
            }
        }
        if want_result {
            self.lower_load_nil(span);
        }
        Ok(())
    }

    /// Lower an assignment's right-hand side above the target's `operands`,
    /// which a statement leaving it discards
    fn lower_assign_rhs(&mut self, rhs: &'a PrimStmt, operands: usize) -> Result<()> {
        self.targets.operands += operands;
        let res = self.lower_prim_stmt(rhs, true);
        self.targets.operands -= operands;
        res.map(drop)
    }

    /// Lower the test of a conditional branch and set the current block's terminator.
    ///
    /// `bscope` is the scope allocated for the branch body, `tid` the block the body
    /// starts in, and `fid` the block reached when the test fails.  Returns the
    /// bindings the body's prologue makes. Tests and unpacks each end a block,
    /// with failure edges discarding the values left by earlier steps.
    fn lower_cond(
        &mut self,
        cond: &'a Expr,
        bind: Option<&'a CondPattern>,
        bscope: cfg::ScopeId,
        tid: cfg::BlockId,
        fid: cfg::BlockId,
        span: Span,
    ) -> Result<Binds<'a>> {
        let Some(bind) = bind else {
            self.lower_short_circuit(cond, tid, fid, false)?;
            return Ok(None);
        };
        if let Pattern::Ident(PatIdent { ident, .. }) = &bind.pattern {
            // A bare identifier binds the value itself and branches on its
            // truthiness, so the value has to survive the test.  That leaves it on
            // the failure edge, which needs a block of its own to drop it: the real
            // failure target is shared with predecessors that have no such value to
            // clean up.
            let cleanup = self.graph.alloc_block(self.block.func, self.block.scope);
            self.lower_short_circuit(cond, tid, cleanup, true)?;
            self.switch(cleanup);
            self.block.insts.push(Inst(InstInfo::Pop, span));
            self.block.term = Term(TermInfo::Branch(fid), span);
            self.link(fid);
            let res = ident.res.as_ref().expect("unresolved pattern binding");
            let var = self.resolve_var_in_scope(self.graph.scope(bscope), res.index, res.depth);
            let plan = BindPlan {
                steps: Vec::new(),
                vars: vec![Some(var)],
            };
            return Ok(Some((plan, None)));
        }
        self.lower_expr(cond)?;
        let (plan, pattern) = self.lower_cond_test(&bind.pattern, bscope, tid, fid, span)?;
        Ok(Some((plan, Some(pattern))))
    }

    /// Lower the test of a pattern against the value on top of the stack, as
    /// [`Self::lower_cond`] does, returning the plan binding what the test leaves
    /// and the pattern.  A bare name always matches.
    fn lower_cond_test(
        &mut self,
        pattern: &'a Pattern,
        bscope: cfg::ScopeId,
        tid: cfg::BlockId,
        fid: cfg::BlockId,
        span: Span,
    ) -> Result<(BindPlan, &'a Pattern)> {
        // The test runs here, and the body binds what it leaves in `bscope`
        let BindPlan { steps, vars } =
            self.plan_slots(self.graph.scope(bscope), vec![Slot::Pattern(pattern)])?;
        let test = self.bb;
        let fail = Fail::Goto {
            target: fid,
            below: 0,
        };
        self.lower_steps(steps, fail, span);
        self.block.term = Term(TermInfo::Branch(tid), span);
        self.link(tid);
        self.switch(test);
        let plan = BindPlan {
            steps: Vec::new(),
            vars,
        };
        Ok((plan, pattern))
    }

    /// Make a branch body's prologue bindings
    fn lower_binds(&mut self, binds: Binds<'a>, span: Span) -> Result<()> {
        if let Some((plan, pattern)) = binds {
            self.lower_bind_plan(plan, span);
            if let Some(pattern) = pattern {
                self.lower_pattern_defaults(pattern, span)?;
            }
        }
        Ok(())
    }

    /// Lower a comprehension among a collection's items to an argument pack the
    /// body fills, its items lowered as `elem` lowers each
    fn lower_elem_for<T: Node>(
        &mut self,
        node: &'a For<ExprBody<T>>,
        elem: impl Fn(&mut Self, &'a T, &mut Vec<sig::Arg>) -> Result<()>,
    ) -> Result<()> {
        let span = node.for_span;
        self.lower_arg_acc(span);
        self.lower_for_loop(node, span, false, |this, body| {
            this.lower_elems(&body.elems, &elem)?;
            Ok(false)
        })?;
        self.block.insts.push(Inst(InstInfo::Pop, span));
        Ok(())
    }

    /// Lower an `if` in vertical-element layout, where each branch body is a list
    /// of arguments, array elements, or dict elements rather than a block, its
    /// items lowered as `elem` lowers each.  An empty `ARG_ACC` builtin opens the
    /// accumulator each body pushes into.  There is no result value, so no
    /// `want_result` distinction.
    fn lower_elem_if<T: Node>(
        &mut self,
        node: &'a If<ExprBody<T>>,
        elem: impl Fn(&mut Self, &'a T, &mut Vec<sig::Arg>) -> Result<()>,
    ) -> Result<()> {
        self.lower_arg_acc(node.tbranch.span);
        self.lower_if_chain(node, None, |this, body| {
            this.lower_elems(&body.elems, &elem)?;
            Ok(false)
        })
    }

    /// Push the accumulator a vertical-element `for` or `if` pushes its
    /// elements to
    fn lower_arg_acc(&mut self, span: Span) {
        let empty = {
            let call = sig::Pack::new([].into_iter());
            self.packtab.id(&call)
        };
        self.block
            .insts
            .push(Inst(InstInfo::Builtin(builtin::ARG_ACC, empty), span));
    }

    fn lower_match(&mut self, node: &'a Match<Block>, want_result: bool) -> Result<()> {
        let nil_fallback = (want_result && !node.catch_all()).then_some(node.match_span);
        self.lower_match_chain(node, nil_fallback, |this, body| {
            this.lower_stmts(body, want_result)
        })
    }

    /// Lower a `match` in vertical-element layout, as [`Self::lower_elem_if`]
    /// lowers an `if`
    fn lower_elem_match<T: Node>(
        &mut self,
        node: &'a Match<ExprBody<T>>,
        elem: impl Fn(&mut Self, &'a T, &mut Vec<sig::Arg>) -> Result<()>,
    ) -> Result<()> {
        self.lower_arg_acc(node.match_span);
        self.lower_match_chain(node, None, |this, body| {
            this.lower_elems(&body.elems, &elem)?;
            Ok(false)
        })
    }

    /// Lower a `match` of either form, each body after its prologue as
    /// `contents` lowers it.  The scrutinee is stored once, and each arm loads
    /// it to test its pattern, failing over to the next arm, then `else`.  With
    /// no `else`, a `nil_fallback` span loads `nil` when no arm runs.
    fn lower_match_chain<B: Body>(
        &mut self,
        node: &'a Match<B>,
        nil_fallback: Option<Span>,
        contents: impl Fn(&mut Self, &'a B) -> Result<bool>,
    ) -> Result<()> {
        let span = node.match_span;
        let scrutinee = Res {
            index: node.var.expect("unelaborated match"),
            depth: 0,
            node: None,
        };
        self.lower_expr(&node.scrutinee)?;
        self.lower_store_res(&scrutinee, span, false);

        let next = self.graph.alloc_block(self.block.func, self.block.scope);
        let start = self.bb;
        let mut fallback = next;

        if let Some(span) = nil_fallback {
            fallback = self.graph.alloc_block(self.block.func, self.block.scope);
            self.switch(fallback);
            self.lower_load_nil(span);
            self.block.term = Term(TermInfo::Branch(next), span);
            self.link(next);
        }

        // Build the arms from the last to the first, each failing over to the next
        for arm in node.arms.iter().rev() {
            let current_fallback = fallback;
            fallback = self.graph.alloc_block(self.block.func, self.block.scope);
            let tscope = self.graph.alloc_scope(
                false,
                false,
                self.block.func,
                Some(self.block.scope),
                arm.body.vars(),
            );
            let tid = self.graph.alloc_block(self.block.func, tscope);
            self.switch(fallback);
            let span = arm.pattern.span();
            self.lower_load(&scrutinee, span);
            let (plan, pattern) =
                self.lower_cond_test(&arm.pattern, tscope, tid, current_fallback, span)?;
            let binds = Some((plan, Some(pattern)));
            self.lower_in(tid, self.targets.branch(next), |this| {
                this.lower_body(
                    &arm.body,
                    |this, span| {
                        this.lower_binds(binds, span)?;
                        match &arm.guard {
                            Some(guard) => this.lower_guard(guard, current_fallback, span),
                            None => Ok(()),
                        }
                    },
                    &contents,
                )
            })?;
        }

        self.switch(start);
        self.block.term = Term(TermInfo::Branch(fallback), span);
        self.link(fallback);
        self.switch(next);
        Ok(())
    }

    /// Lower a `match` arm's guard in its body's prologue, after the arm's
    /// bindings.  On failure, leave the arm's scope for `fail`; on success, bind
    /// the guard's own pattern, if it has one.
    fn lower_guard(&mut self, guard: &'a Guard, fail: cfg::BlockId, span: Span) -> Result<()> {
        let leave = self.graph.alloc_block(self.block.func, self.block.scope);
        let pass = self.graph.alloc_block(self.block.func, self.block.scope);
        let binds = self.lower_cond(
            &guard.expr,
            guard.bind.as_ref(),
            self.block.scope,
            pass,
            leave,
            guard.if_span,
        )?;

        self.switch(leave);
        if self.graph.scope(self.block.scope).has_upvars() {
            self.block.insts.push(Inst(InstInfo::PopUpvars, span));
        }
        self.block.term = Term(TermInfo::Branch(fail), span);
        self.link(fail);

        self.switch(pass);
        self.lower_binds(binds, span)
    }

    fn lower_if(&mut self, node: &'a If<Block>, want_result: bool) -> Result<()> {
        let nil_fallback = (want_result && node.else_branch.is_none()).then(|| node.span());
        self.lower_if_chain(node, nil_fallback, |this, body| {
            this.lower_stmts(body, want_result)
        })
    }

    /// Lower an `if` of either form, each branch's body after its prologue as
    /// `contents` lowers it.  With no `else`, a `nil_fallback` span loads `nil`
    /// when no branch runs.
    fn lower_if_chain<B: Body>(
        &mut self,
        node: &'a If<B>,
        nil_fallback: Option<Span>,
        contents: impl Fn(&mut Self, &'a B) -> Result<bool>,
    ) -> Result<()> {
        let next = self.graph.alloc_block(self.block.func, self.block.scope);

        let start = self.bb;

        // Build the control flow structure from the inside out
        let mut fallback = next;

        // Handle final else branch if present
        if let Some((else_body, _)) = &node.else_branch {
            let fscope = self.graph.alloc_scope(
                false,
                false,
                self.block.func,
                Some(self.block.scope),
                else_body.vars(),
            );
            fallback = self.graph.alloc_block(self.block.func, fscope);
            self.lower_in(fallback, self.targets.branch(next), |this| {
                this.lower_body(else_body, |_, _| Ok(()), &contents)
            })?;
        } else if let Some(span) = nil_fallback {
            fallback = self.graph.alloc_block(self.block.func, self.block.scope);
            self.switch(fallback);
            self.lower_load_nil(span);
            self.block.term = Term(TermInfo::Branch(next), span);
            self.link(next);
        }

        // Process elif branches in reverse order (last to first)
        for (elif_branch, _) in node.elif_branches.iter().rev() {
            let current_fallback = fallback;
            fallback = self.graph.alloc_block(self.block.func, self.block.scope);

            let tscope = self.graph.alloc_scope(
                false,
                false,
                self.block.func,
                Some(self.block.scope),
                elif_branch.body.vars(),
            );
            let tid = self.graph.alloc_block(self.block.func, tscope);

            self.switch(fallback);
            let binds = self.lower_cond(
                &elif_branch.expr,
                elif_branch.bind.as_ref(),
                tscope,
                tid,
                current_fallback,
                elif_branch.span,
            )?;
            self.lower_in(tid, self.targets.branch(next), |this| {
                this.lower_body(
                    &elif_branch.body,
                    |this, span| this.lower_binds(binds, span),
                    &contents,
                )
            })?;
        }

        // Finally, process the initial if branch
        self.switch(start);
        let current_fallback = fallback;
        let tscope = self.graph.alloc_scope(
            false,
            false,
            self.block.func,
            Some(self.block.scope),
            node.tbranch.body.vars(),
        );
        let tid = self.graph.alloc_block(self.block.func, tscope);
        let binds = self.lower_cond(
            &node.tbranch.expr,
            node.tbranch.bind.as_ref(),
            tscope,
            tid,
            current_fallback,
            node.tbranch.span,
        )?;
        self.lower_in(tid, self.targets.branch(next), |this| {
            this.lower_body(
                &node.tbranch.body,
                |this, span| this.lower_binds(binds, span),
                &contents,
            )
        })?;

        self.switch(next);

        Ok(())
    }

    /// Lower `func` to a closure; a `synthetic` one, as for a `try`, is left
    /// out of function names
    fn lower_closure(&mut self, func: &'a Function, span: Span, synthetic: bool) -> Result<()> {
        let unpack = self.lower_pattern_sig(&func.params)?;
        let sig = self.unpacktab.id(&unpack);
        let fid = self
            .graph
            .alloc_func(sig, None, span, &func.body.vars, Some(self.block.scope));
        self.graph.func_mut(fid).synthetic = synthetic;
        let (enter, exit) = {
            let f = self.graph.func(fid);
            (f.enter, f.exit)
        };
        self.lower_in(enter, Targets::function(exit), |this| {
            this.lower_function(func, sig)
        })?;
        self.block.insts.push(Inst(InstInfo::Close(fid), span));
        Ok(())
    }

    fn lower_try(&mut self, node: &'a Try, want_result: bool) -> Result<()> {
        let span = node.try_span;
        let mut sig_args = Vec::new();

        // Body closure (0 params)
        self.lower_closure(&node.body, span, true)?;
        sig_args.push(sig::Arg::Value);

        // Catch-all closure or nil (fixed arg, before typed pairs)
        let catch_all_handler = node.handlers.iter().find(|h| h.class_expr.is_none());
        if let Some(handler) = catch_all_handler {
            self.lower_closure(&handler.func, handler.catch_span, true)?;
        } else {
            self.lower_load_nil(span);
        }
        sig_args.push(sig::Arg::Value);

        // Finally closure or nil (fixed arg, before typed pairs)
        if let Some((finally_func, finally_span)) = &node.finally {
            self.lower_closure(finally_func, *finally_span, true)?;
        } else {
            self.lower_load_nil(span);
        }
        sig_args.push(sig::Arg::Value);

        // Typed catch handlers: class_expr, handler_closure pairs (trailing, iterated live)
        for handler in &node.handlers {
            if let Some(class_expr) = &handler.class_expr {
                self.lower_expr(class_expr)?;
                sig_args.push(sig::Arg::Value);
                self.lower_closure(&handler.func, handler.catch_span, true)?;
                sig_args.push(sig::Arg::Value);
            }
        }

        // Emit Guard builtin call
        let sig = sig::Pack::new(sig_args.into_iter());
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::GUARD, self.packtab.id(&sig)),
            span,
        ));

        if !want_result {
            self.block.insts.push(Inst(InstInfo::Pop, span));
        }
        Ok(())
    }

    fn lower_while(&mut self, node: &'a While, want_result: bool) -> Result<()> {
        let test = self.graph.alloc_block(self.block.func, self.block.scope);
        let next = self.graph.alloc_block(self.block.func, self.block.scope);
        let bscope = self.graph.alloc_scope(
            false,
            false,
            self.block.func,
            Some(self.block.scope),
            &node.body.vars,
        );
        let bodyid = self.graph.alloc_block(self.block.func, bscope);
        let span = node.while_span;
        self.block.term = Term(TermInfo::Branch(test), span);
        self.link(test);
        self.switch(test);
        let binds = self.lower_cond(&node.expr, node.bind.as_ref(), bscope, bodyid, next, span)?;
        let loop_targets = LoopTargets {
            break_id: next,
            continue_id: test,
            break_result: false,
            operands: self.targets.operands,
        };
        self.lower_in(
            bodyid,
            self.targets.looping(test, Some(loop_targets)),
            |this| {
                this.lower_body(
                    &node.body,
                    |this, span| this.lower_binds(binds, span),
                    |this, body| this.lower_stmts(body, false),
                )
            },
        )?;
        self.switch(next);
        if want_result {
            self.lower_load_nil(span)
        }
        Ok(())
    }

    /// Lower a `loop`, whose exit only a `break` reaches
    fn lower_loop(&mut self, node: &'a Loop, want_result: bool) -> Result<()> {
        let head = self.graph.alloc_block(self.block.func, self.block.scope);
        let next = self.graph.alloc_block(self.block.func, self.block.scope);
        let bscope = self.graph.alloc_scope(
            false,
            false,
            self.block.func,
            Some(self.block.scope),
            &node.body.vars,
        );
        let bodyid = self.graph.alloc_block(self.block.func, bscope);
        let span = node.loop_span;
        self.block.term = Term(TermInfo::Branch(head), span);
        self.link(head);
        self.switch(head);
        self.block.term = Term(TermInfo::Branch(bodyid), span);
        self.link(bodyid);
        let loop_targets = LoopTargets {
            break_id: next,
            continue_id: head,
            break_result: false,
            operands: self.targets.operands,
        };
        self.lower_in(
            bodyid,
            self.targets.looping(head, Some(loop_targets)),
            |this| {
                this.lower_body(
                    &node.body,
                    |_, _| Ok(()),
                    |this, body| this.lower_stmts(body, false),
                )
            },
        )?;
        self.switch(next);
        if want_result {
            self.lower_load_nil(span)
        }
        Ok(())
    }

    fn lower_for(&mut self, node: &'a For<Block>, want_result: bool) -> Result<()> {
        let span = node.span();
        self.lower_for_loop(node, span, true, |this, body| this.lower_stmts(body, false))?;
        if !want_result {
            self.block.insts.push(Inst(InstInfo::Pop, span));
        }
        Ok(())
    }

    /// Lower a `for` of either form, its body after its prologue as `contents`
    /// lowers it, and finish in the block after the loop.  Only a statement `for`
    /// is a loop that `break` and `continue` target.
    fn lower_for_loop<B: Body>(
        &mut self,
        node: &'a For<B>,
        span: Span,
        is_loop: bool,
        contents: impl FnOnce(&mut Self, &'a B) -> Result<bool>,
    ) -> Result<()> {
        let sig = if let Some(expr) = &node.expr {
            self.lower_expr(expr)?;
            let call = sig::Pack::new([sig::Arg::Value].into_iter());
            self.packtab.id(&call)
        } else {
            let call = sig::Pack::new([].into_iter());
            self.packtab.id(&call)
        };
        let iter_span = node.expr.as_ref().map_or(node.for_span, Expr::span);
        self.block
            .insts
            .push(Inst(InstInfo::Builtin(builtin::ITER, sig), iter_span));
        self.lower_store_res(
            node.iter.as_ref().expect("unresolved for iterator"),
            span,
            false,
        );
        let advance = self.graph.alloc_block(self.block.func, self.block.scope);
        let next = self.graph.alloc_block(self.block.func, self.block.scope);
        let bscope = self.graph.alloc_scope(
            false,
            false,
            self.block.func,
            Some(self.block.scope),
            node.body.vars(),
        );
        let bodyid = self.graph.alloc_block(self.block.func, bscope);
        let loop_targets = is_loop.then_some(LoopTargets {
            break_id: next,
            continue_id: advance,
            break_result: true,
            operands: self.targets.operands,
        });
        // FIXME: include span of keyword, not of block
        self.lower_in(
            bodyid,
            self.targets.looping(advance, loop_targets),
            |this| {
                this.lower_body(
                    &node.body,
                    |this, span| {
                        let plan = this.pattern_plan(&node.bind)?;
                        this.lower_bind_plan(plan, span);
                        this.lower_pattern_defaults(&node.bind, span)
                    },
                    contents,
                )
            },
        )?;
        self.block.term = Term(TermInfo::Branch(advance), span);
        self.link(advance);
        self.switch(advance);
        self.lower_load(node.iter.as_ref().unwrap(), span);
        self.block.insts.push(Inst(InstInfo::Next, iter_span));
        self.block.term = Term(TermInfo::If(bodyid, next), span);
        self.link(bodyid);
        self.link(next);
        self.switch(next);
        Ok(())
    }

    fn lower_pattern_sig(&mut self, items: &'a [PatItem]) -> Result<sig::Unpack> {
        let mut required = 0;
        let mut optional = Vec::new();
        let mut keys = Vec::new();
        let mut variadic = dolang_bytecode::Variadic::NONE;

        for item in items.iter() {
            match item {
                // A `?` item's value is the sentinel when it is absent
                PatItem::Pos {
                    default: None,
                    bind,
                    ..
                } if bind.optional().is_some() => optional.push(self.sentinel_const()),
                PatItem::Pos { default: None, .. } => required += 1,
                PatItem::Pos {
                    default: Some(default),
                    ..
                } => optional.push(self.lower_default_const(default)),
                PatItem::Key {
                    key_span,
                    default,
                    bind,
                    ..
                } => {
                    let constid = match default {
                        Some(default) => Some(self.lower_default_const(default)),
                        None => bind.optional().map(|_| self.sentinel_const()),
                    };
                    keys.push(sig::UnpackKey {
                        kind: sig::UnpackKeyKind::Sym(
                            self.symtab
                                .id(&self.bintab.id_str(self.file.str(*key_span))),
                        ),
                        default: constid,
                    })
                }
                PatItem::ConstKey {
                    key_const,
                    default,
                    bind,
                    ..
                } => {
                    let constid_default = match default {
                        Some(default) => Some(self.lower_default_const(default)),
                        None => bind.optional().map(|_| self.sentinel_const()),
                    };

                    // Lower the key constant value
                    let key_const_id = self.lower_const(key_const);

                    keys.push(sig::UnpackKey {
                        kind: sig::UnpackKeyKind::Const(key_const_id),
                        default: constid_default,
                    })
                }
                PatItem::Rest { kind, ident, .. } => {
                    use dolang_bytecode::{Rest, Variadic};
                    let rest = if ident.is_some() {
                        Rest::Capture
                    } else {
                        Rest::Discard
                    };
                    // The parser allows only `...` alone, or `*` followed by `**`
                    variadic = match (kind, variadic) {
                        (RestKind::Mixed, Variadic::NONE) => match rest {
                            Rest::Capture => Variadic::Capture,
                            _ => Variadic::Discard,
                        },
                        (RestKind::Pos, Variadic::NONE) => Variadic::Split(rest, Rest::None),
                        (RestKind::Key, Variadic::Split(pos, Rest::None)) => {
                            Variadic::Split(pos, rest)
                        }
                        _ => unreachable!("invalid rest items"),
                    };
                }
            }
        }

        Ok(sig::Unpack::new(required, optional, keys, variadic))
    }

    fn lower_non_const_defaults(&mut self, items: &'a [PatItem], span: Span) -> Result<()> {
        for item in items {
            let (default, bind) = match item {
                PatItem::Pos { default, bind, .. }
                | PatItem::Key { default, bind, .. }
                | PatItem::ConstKey { default, bind, .. } => (default, bind),
                PatItem::Rest { .. } => continue,
            };
            let ident = match bind {
                PatBind::Ident(ident) => ident,
                // A sub-pattern has no default of its own, but its items may
                PatBind::Nested { pattern, .. } => {
                    self.lower_pattern_defaults(pattern, span)?;
                    continue;
                }
            };
            if let Some(default) = default {
                self.lower_non_const_default(ident, default, span)?;
            }
        }
        Ok(())
    }

    /// Evaluate `default` into the variable of `ident` if it holds the sentinel,
    /// unless the default was folded into the unpack
    fn lower_non_const_default(
        &mut self,
        ident: &Ident,
        default: &'a PatDefault,
        span: Span,
    ) -> Result<()> {
        if default.fold.is_some() {
            return Ok(());
        }
        let res = ident.res.as_ref().expect("unresolved item");
        let var = self.resolve_var(res.index, res.depth);

        // Load the current value of this item
        self.lower_load(res, span);
        // Load sentinel and compare
        let sentinel = self.sentinel_const();
        self.block
            .insts
            .push(Inst(InstInfo::LoadConst(sentinel), span));
        self.block.insts.push(Inst(InstInfo::Eq, span));

        // Branch: if true (sentinel), evaluate default; else skip
        let eval_bb = self.graph.alloc_block(self.block.func, self.block.scope);
        let skip_bb = self.graph.alloc_block(self.block.func, self.block.scope);
        self.block.term = Term(TermInfo::If(eval_bb, skip_bb), span);
        self.link(eval_bb);
        self.link(skip_bb);

        // Evaluate default expression
        self.switch(eval_bb);
        self.lower_expr(&default.expr)?;
        self.lower_store(span, var);
        self.block.term = Term(TermInfo::Branch(skip_bb), span);
        self.link(skip_bb);

        // Continue in skip block
        self.switch(skip_bb);
        Ok(())
    }

    fn lower_default_const(&mut self, default: &PatDefault) -> constant::Id {
        match &default.fold {
            Some(fold) => self.lower_const(fold),
            None => self.sentinel_const(),
        }
    }

    fn sentinel_const(&mut self) -> constant::Id {
        *self.sentinel_const.get_or_init(|| {
            let sym_id = self.symtab.fresh(self.bintab.id_str("default"));
            self.consttab.sym(sym_id)
        })
    }

    fn lower_const(&mut self, node: &Const) -> constant::Id {
        match node {
            Const::Str(str) => self.consttab.str(self.bintab.id_str(str)),
            Const::Bin(bytes) => self.consttab.bin(self.bintab.id(bytes)),
            Const::Int(v) => self.consttab.int(*v),
            Const::F64(v) => self.consttab.f64(*v),
            Const::Bool(v) => self.consttab.bool(*v),
            Const::Nil => self.consttab.nil(),
            Const::Sym(span) => self
                .consttab
                .sym(self.symtab.id(&self.bintab.id_str(self.file.str(*span)))),
            Const::Error => unreachable!(),
        }
    }

    fn lower_def(&mut self, node: &'a Def, want_result: bool) -> Result<()> {
        self.lower_decorator_exprs(&node.decorators)?;
        let unpack = self.lower_pattern_sig(&node.func.params)?;
        let name = node.ident.span;
        let res = &node.ident.res;
        let sig = self.unpacktab.id(&unpack);
        let fid = self.graph.alloc_func(
            sig,
            Some(name),
            node.def_span | name,
            &node.func.body.vars,
            Some(self.block.scope),
        );
        let (enter, exit) = {
            let func = self.graph.func(fid);
            (func.enter, func.exit)
        };
        self.lower_in(enter, Targets::function(exit), |this| {
            this.lower_function(&node.func, sig)
        })?;
        self.block
            .insts
            .push(Inst(InstInfo::Close(fid), node.def_span));
        self.apply_decorators(&node.decorators);
        let res = res.as_ref().expect("unresolved assignment lhs");
        let var = self.resolve_var(res.index, res.depth);
        if want_result {
            self.block.insts.push(Inst(InstInfo::Dup, node.def_span));
        }
        match var {
            Var::Local(index) => self
                .block
                .insts
                .push(Inst(InstInfo::StoreLocal(index), node.def_span)),
            Var::Upvar(index, depth) => self
                .block
                .insts
                .push(Inst(InstInfo::StoreUpvar(index, depth), node.def_span)),
        }
        Ok(())
    }

    fn lower_decorator_exprs(&mut self, decorators: &'a [Decorator]) -> Result<()> {
        for decorator in decorators {
            self.lower_expr(&decorator.expr)?;
        }
        Ok(())
    }

    fn apply_decorators(&mut self, decorators: &'a [Decorator]) {
        if decorators.is_empty() {
            return;
        }
        let sig = sig::Pack::new([sig::Arg::Value].into_iter());
        let sig = self.packtab.id(&sig);
        for decorator in decorators.iter().rev() {
            self.block
                .insts
                .push(Inst(InstInfo::Call(sig), decorator.site()));
        }
    }

    fn lower_class_method_value(&mut self, node: &'a Method, class_name: Span) -> Result<()> {
        self.lower_decorator_exprs(&node.decorators)?;
        let unpack = self.lower_pattern_sig(&node.func.params)?;
        let name = if node.special.is_some() {
            node.name_span.before_left_char() | node.name_span.after_right_char()
        } else {
            node.name_span
        };
        let sig = self.unpacktab.id(&unpack);
        let fid = self.graph.alloc_func(
            sig,
            Some(name),
            node.def_span | name,
            &node.func.body.vars,
            Some(self.block.scope),
        );
        self.graph.func_mut(fid).class_name = Some(class_name);
        let (enter, exit) = {
            let func = self.graph.func(fid);
            (func.enter, func.exit)
        };
        self.lower_in(enter, Targets::function(exit), |this| {
            this.lower_function(&node.func, sig)
        })?;
        self.block
            .insts
            .push(Inst(InstInfo::Close(fid), node.def_span));
        self.apply_decorators(&node.decorators);
        Ok(())
    }

    fn lower_member_sym_value(&mut self, sym: sym::Id, span: Span) {
        let sym = self.consttab.sym(sym);
        self.block.insts.push(Inst(InstInfo::LoadConst(sym), span));
    }

    fn lower_field_init_value(&mut self, field: &'a crate::ast::FieldDecl) -> Result<()> {
        let span = field
            .fields
            .first()
            .map(|field| field.ident.span)
            .unwrap_or(field.field_span);
        match &field.init {
            FieldInit::None => {
                self.lower_load_nil(field.field_span);
            }
            FieldInit::Const(_, value) => {
                let cid = self.lower_const(value);
                self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
            }
            FieldInit::Expr(expr) => {
                self.lower_expr(expr)?;
            }
            FieldInit::Thunk(func) => {
                self.lower_closure(func, span, false)?;
            }
        }
        Ok(())
    }

    fn lower_class_super(&mut self, node: &'a ClassSuper) {
        let res = node.ident.res.as_ref().expect("unresolved superclass root");
        self.lower_load(res, node.ident.span);
        for field in &node.fields {
            let sym = self.symtab.id(&self.bintab.id_str(self.file.str(*field)));
            self.block
                .insts
                .push(Inst(InstInfo::Get(sym), field.before_left_char()));
        }
    }

    fn lower_field_name_sym(&mut self, field: &'a crate::ast::FieldName) -> sym::Id {
        field.private_sym.unwrap_or_else(|| {
            self.symtab
                .id(&self.bintab.id_str(self.file.str(field.ident.span)))
        })
    }

    fn lower_method_sym(&mut self, def: &'a Method) -> sym::Id {
        def.private_sym.unwrap_or_else(|| {
            if let Some(method) = def.special {
                self.symtab.id(&self.bintab.id_str(method.sym()))
            } else {
                self.symtab
                    .id(&self.bintab.id_str(self.file.str(def.name_span)))
            }
        })
    }

    fn lower_class(&mut self, node: &'a Class, want_result: bool) -> Result<()> {
        let span = node.class_span;

        self.lower_decorator_exprs(&node.decorators)?;

        let name = self.file.str(node.ident.span).to_owned();
        let class_name = self.consttab.str(self.bintab.id_str(&name));
        self.block
            .insts
            .push(Inst(InstInfo::LoadConst(class_name), span));

        let module_name = match self.mode {
            Mode::Module { name } => name,
            _ => "",
        };
        let module_name = self.consttab.str(self.bintab.id_str(module_name));
        self.block
            .insts
            .push(Inst(InstInfo::LoadConst(module_name), span));

        let super_sym = self.symtab.id(&self.bintab.id_str("super"));
        let field_sym = self.symtab.id(&self.bintab.id_str("field"));
        let field_thunk_sym = self.symtab.id(&self.bintab.id_str("field_thunk"));
        let class_field_sym = self.symtab.id(&self.bintab.id_str("class_field"));
        let class_field_thunk_sym = self.symtab.id(&self.bintab.id_str("class_field_thunk"));
        let static_field_sym = self.symtab.id(&self.bintab.id_str("static_field"));
        let method_sym = self.symtab.id(&self.bintab.id_str("method"));

        // Type-only supertypes and methods exist only for documentation
        let supers = node.super_refs.iter().filter(|s| !s.type_only);
        for super_ref in supers.clone() {
            self.lower_class_super(super_ref);
        }

        for member in &node.body.members {
            match member {
                ClassMember::Field(field) => {
                    let Some((first, rest)) = field.fields.split_first() else {
                        continue;
                    };
                    let sym = self.lower_field_name_sym(first);
                    self.lower_member_sym_value(sym, first.ident.span);
                    self.lower_field_init_value(field)?;
                    match &field.init {
                        FieldInit::None => {
                            for name in rest {
                                let sym = self.lower_field_name_sym(name);
                                self.lower_member_sym_value(sym, name.ident.span);
                                self.lower_load_nil(name.ident.span);
                            }
                        }
                        FieldInit::Const(_, value) => {
                            let cid = self.lower_const(value);
                            for name in rest {
                                let sym = self.lower_field_name_sym(name);
                                self.lower_member_sym_value(sym, name.ident.span);
                                self.block
                                    .insts
                                    .push(Inst(InstInfo::LoadConst(cid), name.ident.span));
                            }
                        }
                        _ => {
                            for name in rest {
                                self.block.insts.push(Inst(InstInfo::Dup, name.ident.span));
                                let sym = self.lower_field_name_sym(name);
                                self.lower_member_sym_value(sym, name.ident.span);
                                self.block
                                    .insts
                                    .push(Inst(InstInfo::Swap(0, 1), name.ident.span));
                            }
                        }
                    }
                }
                ClassMember::Method(def) if def.type_only => {}
                ClassMember::Method(def) => {
                    let sym = self.lower_method_sym(def);
                    self.lower_member_sym_value(sym, member.span());
                    self.lower_class_method_value(def, node.ident.span)?;
                }
            }
        }

        let mut class_sig_args =
            Vec::with_capacity(2 + node.super_refs.len() + node.body.members.len() * 2);
        class_sig_args.push(sig::Arg::Value);
        class_sig_args.push(sig::Arg::Value);
        class_sig_args.extend(std::iter::repeat_n(
            sig::Arg::Key(super_sym),
            supers.count(),
        ));
        for member in &node.body.members {
            match member {
                ClassMember::Field(field) => {
                    // A static field is evaluated once, at class creation, so its
                    // initializer is lowered inline rather than as a thunk. Class
                    // and instance fields keep the thunk: it is re-run per subclass
                    // and per instance respectively, which is what gives each its
                    // own storage.
                    let is_thunk = matches!(&field.init, FieldInit::Thunk(_));
                    let key_sym = match (field.scope, is_thunk) {
                        (MemberScope::Instance, true) => field_thunk_sym,
                        (MemberScope::Instance, false) => field_sym,
                        (MemberScope::Class, true) => class_field_thunk_sym,
                        (MemberScope::Class, false) => class_field_sym,
                        (MemberScope::Static, _) => static_field_sym,
                    };
                    for _ in &field.fields {
                        class_sig_args.push(sig::Arg::Key(key_sym));
                        class_sig_args.push(sig::Arg::Value);
                    }
                }
                ClassMember::Method(def) if def.type_only => {}
                ClassMember::Method(_) => {
                    class_sig_args.push(sig::Arg::Key(method_sym));
                    class_sig_args.push(sig::Arg::Value);
                }
            }
        }
        let class_sig = sig::Pack::new(class_sig_args.into_iter());
        let class_sig = self.packtab.id(&class_sig);
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::CLASS_CREATE, class_sig),
            span,
        ));
        self.apply_decorators(&node.decorators);

        // Freeze what the decorators returned, since that's what later code sees
        let freeze_sig = sig::Pack::new([sig::Arg::Value].into_iter());
        let freeze_sig = self.packtab.id(&freeze_sig);
        self.block.insts.push(Inst(
            InstInfo::Builtin(builtin::CLASS_FREEZE, freeze_sig),
            span,
        ));

        // Store class object into the class name variable
        let res = node.ident.res.as_ref().expect("unresolved class name");
        self.lower_store_res(res, node.ident.span, want_result);

        Ok(())
    }

    fn lower_load_nil(&mut self, span: Span) {
        self.block
            .insts
            .push(Inst(InstInfo::LoadConst(self.consttab.nil()), span));
    }

    fn lower_import(&mut self, import: &Import, want_result: bool) -> Result<()> {
        let span = import.span();
        for import in &import.elements {
            let module = match import {
                ImportElement::ModuleAsIs { module, .. }
                | ImportElement::ModuleRenamed { module, .. } => *module,
                ImportElement::Items { module, .. } => *module,
            };

            match import {
                ImportElement::ModuleAsIs {
                    bind,
                    insert,
                    type_only,
                    ..
                } => {
                    if type_only.is_some() {
                        continue;
                    }
                    if *insert {
                        let cid = self.consttab.str(self.bintab.id_str(self.file.str(module)));
                        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                        self.lower_load(bind.res.as_ref().unwrap(), span);
                        let insert = self.symtab.id(&self.bintab.id_str("insert"));
                        let call =
                            sig::Pack::new([sig::Arg::Key(insert), sig::Arg::Value].into_iter());
                        let sig = self.packtab.id(&call);
                        self.block
                            .insts
                            .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));
                        self.block.insts.push(Inst(InstInfo::Pop, span));
                    } else {
                        let cid = self.consttab.str(self.bintab.id_str(self.file.str(module)));
                        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                        let module = self.symtab.id(&self.bintab.id_str("module"));
                        let call = sig::Pack::new([sig::Arg::Key(module)].into_iter());
                        let sig = self.packtab.id(&call);
                        self.block
                            .insts
                            .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));
                        self.lower_store_res(
                            bind.res.as_ref().expect("unresolved import module"),
                            bind.span,
                            false,
                        );
                    }
                }
                ImportElement::ModuleRenamed {
                    bind, type_only, ..
                } => {
                    if type_only.is_some() {
                        continue;
                    }
                    let cid = self.consttab.str(self.bintab.id_str(self.file.str(module)));
                    self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                    let get = self.symtab.id(&self.bintab.id_str("get"));
                    let call = sig::Pack::new([sig::Arg::Key(get)].into_iter());
                    let sig = self.packtab.id(&call);
                    self.block
                        .insts
                        .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));
                    self.lower_store_res(
                        bind.res.as_ref().expect("unresolved import module"),
                        bind.span,
                        false,
                    );
                }
                ImportElement::Items { items, .. } => {
                    // An item named only in types is not imported, nor is a module
                    // whose items all are
                    let count = items.iter().filter(|item| !item.is_type_only()).count();
                    if count == 0 {
                        continue;
                    }
                    let cid = self.consttab.str(self.bintab.id_str(self.file.str(module)));
                    self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                    let get = self.symtab.id(&self.bintab.id_str("get"));
                    let call = sig::Pack::new([sig::Arg::Key(get)].into_iter());
                    let sig = self.packtab.id(&call);
                    self.block
                        .insts
                        .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));

                    for (i, item) in items.iter().filter(|item| !item.is_type_only()).enumerate() {
                        let (item_span, bind) = match item {
                            ImportItem::Renamed { item, bind, .. } => (*item, bind),
                            ImportItem::AsIs { bind, .. } => (bind.span, bind),
                        };
                        if i + 1 != count {
                            self.block.insts.push(Inst(InstInfo::Dup, span));
                        }
                        let sym = self
                            .symtab
                            .id(&self.bintab.id_str(self.file.str(item_span)));
                        self.block.insts.push(Inst(InstInfo::Get(sym), span));
                        self.lower_store_res(
                            bind.res.as_ref().expect("unresolved import item"),
                            bind.span,
                            false,
                        );
                    }
                }
            }
        }

        if want_result {
            let cid = self.consttab.nil();
            self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
        }

        Ok(())
    }

    /// Discard the operands an enclosing expression holds above `keep`, as a
    /// statement leaving it does before it evaluates anything of its own
    fn lower_discard_operands(&mut self, keep: usize, span: Span) {
        for _ in keep..self.targets.operands {
            self.block.insts.push(Inst(InstInfo::Pop, span));
        }
    }

    fn lower_scope_leave(&mut self, target: cfg::BlockId, span: Span) -> Result<()> {
        let cur = self.graph.scope(self.block.scope);
        if target == self.targets.exit_id {
            for _ in 0..cur.func_upvar_depth {
                self.block.insts.push(Inst(InstInfo::PopUpvars, span));
            }
            if self.targets.next_id.is_none() {
                self.block.term = Term(TermInfo::Branch(target), span);
                self.link(target);
            }
        } else {
            let cur = self.graph.scope(self.block.scope);
            let tscope = self.graph.scope(self.graph.block(target).scope);
            for _ in 0..cur.func_upvar_depth.strict_sub(tscope.func_upvar_depth) {
                self.block.insts.push(Inst(InstInfo::PopUpvars, span));
            }
            self.block.term = Term(TermInfo::Branch(target), span);
            self.link(target);
        }
        Ok(())
    }

    /// Enter the focused block's scope, as a body's prologue starts
    fn lower_scope_enter(&mut self, span: Span) {
        let scope = self.graph.scope(self.block.scope);
        if scope.has_upvars() {
            self.block
                .insts
                .push(Inst(InstInfo::PushUpvars(scope.caps), span));
        }
    }

    /// Leave the focused block's scope for the body's continuation, or its
    /// function's exit, as a body's epilogue ends
    fn lower_scope_end(&mut self, span: Span) {
        if self.graph.scope(self.block.scope).has_upvars() {
            self.block.insts.push(Inst(InstInfo::PopUpvars, span));
        }
        let target = self.targets.next_id.unwrap_or(self.targets.exit_id);
        self.block.term = Term(TermInfo::Branch(target), span);
        self.link(target);
    }

    /// Lower a block's statements, the last for its result with `want_result`.
    /// Returns whether a statement ended the block.
    fn lower_stmts(&mut self, block: &'a Block, want_result: bool) -> Result<bool> {
        for (i, stmt) in block.stmts.iter().enumerate() {
            if self.lower_stmt(stmt, want_result && i + 1 == block.stmts.len())? {
                return Ok(true);
            }
        }
        if want_result && block.stmts.is_empty() {
            self.lower_load_nil(block.span());
        }
        Ok(false)
    }

    /// Lower a body nested in its function in the focused block: enter its
    /// scope, make its bindings with `bind`, lower it with `contents`, and leave
    /// unless it ended the block.
    fn lower_body<B: Body>(
        &mut self,
        body: &'a B,
        bind: impl FnOnce(&mut Self, Span) -> Result<()>,
        contents: impl FnOnce(&mut Self, &'a B) -> Result<bool>,
    ) -> Result<()> {
        let span = Node::span(body);
        self.lower_scope_enter(span);
        bind(self, span)?;
        if !contents(self, body)? {
            self.lower_scope_end(span);
        }
        Ok(())
    }

    /// Bind a function's arguments, as its prologue does after entering its
    /// scope
    fn lower_function_bind(
        &mut self,
        plan: BindPlan,
        params: &'a [PatItem],
        span: Span,
    ) -> Result<()> {
        self.lower_bind_plan(plan, span);
        self.lower_non_const_defaults(params, span)
    }

    fn lower_function(&mut self, function: &'a Function, sig: sig::UnpackId) -> Result<()> {
        // Compute order in which to move arguments into locals or upvars
        let plan = self.bind_plan(&function.params, sig)?;
        let body = &function.body;
        // An empty stub block has no span of its own, so use its marker for the
        // parameter-binding prologue as well as the builtin call.
        let span = function.stub_span.unwrap_or_else(|| body.span());
        self.lower_scope_enter(span);
        self.lower_function_bind(plan, &function.params, span)?;
        if let Some(span) = function.stub_span {
            let sig = self.packtab.id(&sig::Pack::new(std::iter::empty()));
            self.block
                .insts
                .push(Inst(InstInfo::Builtin(builtin::STUB, sig), span));
            self.block.term = Term(TermInfo::Branch(self.targets.exit_id), span);
            self.link(self.targets.exit_id);
        } else if !self.lower_stmts(body, true)? {
            self.lower_scope_end(span);
        }
        Ok(())
    }

    /// Lower the root function: import the prelude, and end with the script's
    /// result or the module's bindings
    fn lower_root(&mut self, function: &'a Function, sig: sig::UnpackId) -> Result<()> {
        let plan = self.bind_plan(&function.params, sig)?;
        let block = &function.body;
        let span = block.span();
        let scope = self.graph.scope(self.block.scope);
        // A module with bindings results in those, not its last statement
        let want_result = !(matches!(self.mode, Mode::Module { .. }) && scope.has_upvars());

        self.lower_scope_enter(span);
        for import in self.prelude.iter() {
            let module = match import {
                PreludeImport::Items {
                    module,
                    items: fields,
                } => {
                    if fields.iter().all(|f| f.type_only || f.unused) {
                        // Unused, skip entirely
                        continue;
                    }
                    module
                }
                PreludeImport::ModuleAsIs { module, unused, .. }
                | PreludeImport::ModuleRenamed { module, unused, .. } => {
                    if *unused {
                        // Unused, skip
                        continue;
                    }
                    module
                }
            };
            match import {
                PreludeImport::ModuleAsIs { res, insert, .. } => {
                    if *insert {
                        let cid = self.consttab.str(self.bintab.id_str(module));
                        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                        self.lower_load(res.as_ref().unwrap(), span);
                        let insert = self.symtab.id(&self.bintab.id_str("insert"));
                        let call =
                            sig::Pack::new([sig::Arg::Key(insert), sig::Arg::Value].into_iter());
                        let sig = self.packtab.id(&call);
                        self.block
                            .insts
                            .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));
                        self.block.insts.push(Inst(InstInfo::Pop, span));
                    } else {
                        let cid = self.consttab.str(self.bintab.id_str(module));
                        self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                        let module = self.symtab.id(&self.bintab.id_str("module"));
                        let call = sig::Pack::new([sig::Arg::Key(module)].into_iter());
                        let sig = self.packtab.id(&call);
                        self.block
                            .insts
                            .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));

                        self.lower_store_res(
                            res.as_ref().expect("unresolved prelude module"),
                            span,
                            false,
                        );
                    }
                }
                PreludeImport::ModuleRenamed { res, .. } => {
                    let cid = self.consttab.str(self.bintab.id_str(module));
                    self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                    let get = self.symtab.id(&self.bintab.id_str("get"));
                    let call = sig::Pack::new([sig::Arg::Key(get)].into_iter());
                    let sig = self.packtab.id(&call);
                    self.block
                        .insts
                        .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));

                    self.lower_store_res(
                        res.as_ref().expect("unresolved prelude module"),
                        span,
                        false,
                    );
                }
                PreludeImport::Items { items: fields, .. } => {
                    let cid = self.consttab.str(self.bintab.id_str(module));
                    self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                    let get = self.symtab.id(&self.bintab.id_str("get"));
                    let call = sig::Pack::new([sig::Arg::Key(get)].into_iter());
                    let sig = self.packtab.id(&call);
                    self.block
                        .insts
                        .push(Inst(InstInfo::Builtin(builtin::IMPORT, sig), span));
                    let used: Vec<_> = fields
                        .iter()
                        .filter(|f| !f.type_only && !f.unused)
                        .collect();
                    for (i, field) in used.iter().enumerate() {
                        if i + 1 != used.len() {
                            self.block.insts.push(Inst(InstInfo::Dup, span));
                        }
                        let sym = self.symtab.id(&self.bintab.id_str(&field.item));
                        self.block.insts.push(Inst(InstInfo::Get(sym), span));
                        self.lower_store_res(
                            field.res.as_ref().expect("unresolved prelude field"),
                            span,
                            false,
                        );
                    }
                }
            }
        }

        self.lower_function_bind(plan, &function.params, span)?;
        if self.lower_stmts(block, want_result)? {
            return Ok(());
        }

        if matches!(self.mode, Mode::Repl) {
            assert!(want_result);
            self.lower_store_res(block.repl.as_ref().unwrap(), span, false);
        }

        if matches!(self.mode, Mode::Module { .. } | Mode::Repl) && scope.has_upvars() {
            let captured = block
                .vars
                .iter()
                .filter(|v| v.flags.contains(VarFlags::CAPTURED));
            let module = sig::Pack::new(captured.map(|v| {
                if v.flags.contains(VarFlags::EXPORTED) {
                    sig::Arg::Key(v.sym)
                } else {
                    sig::Arg::Value
                }
            }));
            let sig = self.packtab.id(&module);
            self.block.insts.push(Inst(InstInfo::Reify(sig), span));
        } else if scope.has_upvars() {
            self.block.insts.push(Inst(InstInfo::PopUpvars, span));
        }
        self.block.term = Term(TermInfo::Branch(self.targets.exit_id), span);
        self.link(self.targets.exit_id);
        Ok(())
    }

    fn lower_nl_guard_body(&mut self, stmt: &'a Stmt) -> Result<()> {
        let span = stmt.span();
        // NL guard scopes always have an upvar record
        self.lower_scope_enter(span);
        // Always want the result, which the closure returns
        if !self.lower_stmt(stmt, true)? {
            self.lower_scope_end(span);
        }
        Ok(())
    }

    fn lower_nl_guard(&mut self, guard: &'a NlGuard, want_result: bool) -> Result<bool> {
        let span = guard.span;

        // Create a zero-arg synthetic closure for the guard body
        let empty = sig::Unpack::new(0, [], [], dolang_bytecode::Variadic::NONE);
        let sig = self.unpacktab.id(&empty);
        let fid = self.graph.alloc_nl_guard(sig, span, Some(self.block.scope));
        let (enter, exit) = {
            let func = self.graph.func(fid);
            (func.enter, func.exit)
        };

        // Lower the body statement inside the synthetic closure.
        // Break/continue/return targets are NOT passed through — non-local jumps
        // use NlBranch which terminates via Ret.
        self.lower_in(enter, Targets::function(exit), |this| {
            this.lower_nl_guard_body(&guard.body)
        })?;

        // Emit NlGuard (creates closure internally, invokes it, pushes result + indicator)
        self.block.insts.push(Inst(InstInfo::NlGuard(fid), span));

        // After NlGuard: stack = [result, indicator]
        // If indicator is falsy (nil): normal path, result is the value
        // If indicator is truthy (1/2/3): non-local jump

        // Count possible indicators to determine dispatch strategy
        let indicator_count =
            guard.has_break as u8 + guard.has_continue as u8 + guard.has_return.is_some() as u8;

        // For multi-indicator dispatch, Dup the indicator before If so it's
        // preserved on the dispatch path: stack = [result, indicator, indicator]
        if indicator_count > 1 {
            self.block.insts.push(Inst(InstInfo::Dup, span));
        }

        // TermInfo::If pops top of stack (indicator) and branches
        let normal_bb = self.graph.alloc_block(self.block.func, self.block.scope);
        let dispatch_bb = self.graph.alloc_block(self.block.func, self.block.scope);
        self.block.term = Term(TermInfo::If(dispatch_bb, normal_bb), span);
        self.link(normal_bb);
        self.link(dispatch_bb);

        // === Normal path ===
        // Single indicator: stack = [result]
        // Multi indicator: stack = [result, indicator] — pop extra indicator
        self.switch(normal_bb);
        if indicator_count > 1 {
            self.block.insts.push(Inst(InstInfo::Pop, span));
        }
        if !want_result {
            self.block.insts.push(Inst(InstInfo::Pop, span));
        }
        let after_bb = self.graph.alloc_block(self.block.func, self.block.scope);
        self.block.term = Term(TermInfo::Branch(after_bb), span);
        self.link(after_bb);

        // === Dispatch path ===
        self.switch(dispatch_bb);

        if indicator_count == 1 {
            // Single indicator: stack = [result]. Indicator consumed by If.
            self.block.insts.push(Inst(InstInfo::Pop, span));
            if guard.has_break {
                self.lower_discard_operands(self.loop_targets().operands, span);
                if self.loop_targets().break_result {
                    self.lower_load_nil(span);
                }
                self.lower_scope_leave(self.loop_targets().break_id, span)?;
            } else if guard.has_continue {
                self.lower_discard_operands(self.loop_targets().operands, span);
                self.lower_scope_leave(self.loop_targets().continue_id, span)?;
            } else {
                self.lower_discard_operands(0, span);
                self.lower_load(guard.has_return.as_ref().unwrap(), span);
                self.lower_scope_leave(self.targets.exit_id, span)?;
            }
        } else {
            // Multi indicator: stack = [result, indicator].
            // Cascade-test indicator values. Indicators: 1=break, 2=continue, 3=return.
            // Build list of (indicator_value, action) pairs for present indicators.
            let mut branches: Vec<(i64, u8)> = Vec::new(); // (value, action_code)
            if guard.has_break {
                branches.push((1, 1)); // 1 = break
            }
            if guard.has_continue {
                branches.push((2, 2)); // 2 = continue
            }
            if guard.has_return.is_some() {
                branches.push((3, 3)); // 3 = return
            }

            for (i, &(indicator_val, action)) in branches.iter().enumerate() {
                let is_last = i == branches.len() - 1;

                if !is_last {
                    // Test: Dup indicator, load constant, Eq, If
                    self.block.insts.push(Inst(InstInfo::Dup, span));
                    let cid = self.consttab.int(indicator_val.into());
                    self.block.insts.push(Inst(InstInfo::LoadConst(cid), span));
                    self.block.insts.push(Inst(InstInfo::Eq, span));

                    let match_bb = self.graph.alloc_block(self.block.func, self.block.scope);
                    let next_bb = self.graph.alloc_block(self.block.func, self.block.scope);
                    self.block.term = Term(TermInfo::If(match_bb, next_bb), span);
                    self.link(match_bb);
                    self.link(next_bb);

                    // Match block: pop indicator, then handle action
                    self.switch(match_bb);
                    self.block.insts.push(Inst(InstInfo::Pop, span)); // pop indicator
                    self.lower_nl_dispatch_action(guard, action, span)?;

                    // Continue cascade in next block
                    self.switch(next_bb);
                } else {
                    // Last branch: unconditionally handle (pop indicator first)
                    self.block.insts.push(Inst(InstInfo::Pop, span)); // pop indicator
                    self.lower_nl_dispatch_action(guard, action, span)?;
                }
            }
        }

        // Continue after the guard
        self.switch(after_bb);
        Ok(false)
    }

    /// Emit the action for a single NL dispatch branch.
    /// `action`: 1=break, 2=continue, 3=return.
    /// Stack on entry: `[result]`. Result is NIL from NlGuard dispatch.
    fn lower_nl_dispatch_action(
        &mut self,
        guard: &'a NlGuard,
        action: u8,
        span: Span,
    ) -> Result<()> {
        match action {
            1 => {
                // break: pop NIL result, push break value if needed
                self.block.insts.push(Inst(InstInfo::Pop, span));
                self.lower_discard_operands(self.loop_targets().operands, span);
                if self.loop_targets().break_result {
                    self.lower_load_nil(span);
                }
                self.lower_scope_leave(self.loop_targets().break_id, span)?;
            }
            2 => {
                // continue: pop NIL result
                self.block.insts.push(Inst(InstInfo::Pop, span));
                self.lower_discard_operands(self.loop_targets().operands, span);
                self.lower_scope_leave(self.loop_targets().continue_id, span)?;
            }
            3 => {
                // return: pop NIL result, load return value from upvar
                self.block.insts.push(Inst(InstInfo::Pop, span));
                self.lower_discard_operands(0, span);
                self.lower_load(guard.has_return.as_ref().unwrap(), span);
                self.lower_scope_leave(self.targets.exit_id, span)?;
            }
            _ => unreachable!("invalid NL dispatch action"),
        }
        Ok(())
    }

    fn lower_prim_stmt(&mut self, stmt: &'a PrimStmt, want_result: bool) -> Result<bool> {
        match stmt {
            PrimStmt::Expr(cmd) => {
                if let Some(args) = self.discard_call_args(cmd) {
                    self.lower_discard_call(args, cmd.span(), want_result)?;
                } else {
                    self.lower_expr(cmd)?;
                    if !want_result {
                        self.block.insts.push(Inst(InstInfo::Pop, cmd.span()));
                    }
                }
                Ok(false)
            }
            PrimStmt::If(node) => {
                self.lower_if(node, want_result)?;
                Ok(false)
            }
            PrimStmt::Match(node) => {
                self.lower_match(node, want_result)?;
                Ok(false)
            }
            PrimStmt::Try(node) => {
                self.lower_try(node, want_result)?;
                Ok(false)
            }
        }
    }

    fn lower_stmt(&mut self, stmt: &'a Stmt, want_result: bool) -> Result<bool> {
        match stmt {
            Stmt::Assign(node) => {
                self.lower_assign(node, want_result)?;
                Ok(false)
            }
            Stmt::Bind(node) => {
                self.lower_bind(node, want_result)?;
                Ok(false)
            }
            Stmt::Break(span, None) => {
                self.lower_discard_operands(self.loop_targets().operands, *span);
                if self.loop_targets().break_result {
                    self.lower_load_nil(*span);
                }
                self.lower_scope_leave(self.loop_targets().break_id, *span)?;
                Ok(true)
            }
            Stmt::Class(class) if class.is_protocol() => {
                if want_result {
                    self.lower_load_nil(class.span());
                }
                Ok(false)
            }
            Stmt::Class(class) => {
                self.lower_class(class, want_result)?;
                Ok(false)
            }
            Stmt::Break(span, Some(nl)) => {
                let ud = self.scope_to_upvar_depth(nl.scope_depth);
                self.block.term = Term(TermInfo::NlBranch(ud, nl.indicator), *span);
                Ok(true)
            }
            Stmt::Continue(span, None) => {
                self.lower_discard_operands(self.loop_targets().operands, *span);
                self.lower_scope_leave(self.loop_targets().continue_id, *span)?;
                Ok(true)
            }
            Stmt::Continue(span, Some(nl)) => {
                let ud = self.scope_to_upvar_depth(nl.scope_depth);
                self.block.term = Term(TermInfo::NlBranch(ud, nl.indicator), *span);
                Ok(true)
            }
            Stmt::Def(node) if node.is_type_only() => {
                if want_result {
                    self.lower_load_nil(node.span());
                }
                Ok(false)
            }
            Stmt::Def(node) => {
                self.lower_def(node, want_result)?;
                Ok(false)
            }
            Stmt::For(node) => {
                self.lower_for(node, want_result)?;
                Ok(false)
            }
            Stmt::Import(import) => {
                self.lower_import(import, want_result)?;
                Ok(false)
            }
            Stmt::Let(node) => {
                self.lower_let(node, want_result)?;
                Ok(false)
            }
            Stmt::NlGuard(guard) => self.lower_nl_guard(guard, want_result),
            Stmt::Prim(prim) => self.lower_prim_stmt(prim, want_result),
            Stmt::Return(Return {
                expr,
                span,
                nl: None,
            }) => {
                self.lower_discard_operands(0, *span);
                if let Some(expr) = expr {
                    self.lower_expr(expr)?;
                } else {
                    self.lower_load_nil(*span);
                }
                self.lower_scope_leave(self.targets.exit_id, *span)?;
                Ok(true)
            }
            Stmt::Return(Return {
                expr,
                span,
                nl: Some(nl),
            }) => {
                if let Some(expr) = expr {
                    self.lower_expr(expr)?;
                } else {
                    self.lower_load_nil(*span);
                }
                // Store return value into the synthetic upvar
                let ret_upvar = nl.ret_upvar.as_ref().expect("nl return missing ret_upvar");
                self.lower_store_res(ret_upvar, *span, false);
                let ud = self.scope_to_upvar_depth(nl.scope_depth);
                self.block.term = Term(TermInfo::NlBranch(ud, nl.indicator), *span);
                Ok(true)
            }
            Stmt::Throw(node) => {
                self.lower_discard_operands(0, node.span);
                self.lower_expr(&node.expr)?;
                let sig = sig::Pack::new(std::iter::once(sig::Arg::Value));
                self.block.insts.push(Inst(
                    InstInfo::Builtin(builtin::THROW, self.packtab.id(&sig)),
                    node.span | node.expr.span(),
                ));
                self.lower_scope_leave(self.targets.exit_id, node.span)?;
                Ok(true)
            }
            Stmt::Loop(node) => {
                self.lower_loop(node, want_result)?;
                Ok(false)
            }
            Stmt::While(node) => {
                self.lower_while(node, want_result)?;
                Ok(false)
            }
            Stmt::TypeAlias(node) => {
                if want_result {
                    self.lower_load_nil(node.span());
                }
                Ok(false)
            }
            Stmt::TypeFamily(node) => {
                if want_result {
                    self.lower_load_nil(node.span());
                }
                Ok(false)
            }
        }
    }

    /// The values an unpack with `sig` leaves on the operand stack for `items`,
    /// from the top of the stack.
    fn unpack_order_in_scope(
        &mut self,
        scope: cfg::ScopeRef<'a>,
        items: &'a [PatItem],
        sig: sig::UnpackId,
    ) -> Vec<Slot<'a>> {
        let pos: Vec<_> = items
            .iter()
            .filter_map(|p| {
                if let PatItem::Pos { bind, .. } = p {
                    Some(bind)
                } else {
                    None
                }
            })
            .collect();
        let mut sym_keys: Vec<_> = items
            .iter()
            .filter_map(|p| {
                if let PatItem::Key { key_span, bind, .. } = p {
                    Some((
                        self.symtab
                            .id(&self.bintab.id_str(self.file.str(*key_span))),
                        bind,
                    ))
                } else {
                    None
                }
            })
            .collect();
        let mut const_keys: Vec<_> = items
            .iter()
            .filter_map(|p| {
                if let PatItem::ConstKey {
                    key_const, bind, ..
                } = p
                {
                    Some((self.lower_const(key_const), bind))
                } else {
                    None
                }
            })
            .collect();
        // Capturing rests, which take the last slots in item order
        let rests: Vec<_> = items
            .iter()
            .filter_map(|p| {
                if let PatItem::Rest { ident, .. } = p {
                    ident.as_ref()
                } else {
                    None
                }
            })
            .collect();
        sym_keys.sort_by_key_dyn(&mut |(sym, _)| *sym);
        const_keys.sort_by_key_dyn(&mut |(c, _)| *c);
        let var = |this: &mut Self, ident: &Ident| {
            let res = ident.res.as_ref().expect("unresolved item");
            Slot::Var(this.resolve_var_in_scope(cfg::ScopeRef::clone(&scope), res.index, res.depth))
        };
        let slot = |this: &mut Self, bind: &'a PatBind| match bind {
            PatBind::Ident(ident) => var(this, ident),
            PatBind::Nested {
                pattern,
                optional: Some(_),
                ..
            } => Slot::Optional(pattern),
            PatBind::Nested { pattern, .. } => Slot::Pattern(pattern),
        };
        let unpack = &self.unpacktab[sig];
        let keys: Vec<_> = unpack
            .iter_keys()
            .rev()
            .map(|key| key.kind.clone())
            .collect();
        let mut slots = Vec::new();
        for id in rests.iter().rev() {
            slots.push(var(self, id));
        }
        for kind in keys {
            let bind = match kind {
                sig::UnpackKeyKind::Sym(sym) => {
                    let index = sym_keys
                        .binary_search_by_key(&sym, |(s, _)| *s)
                        .expect("key symbol not in pattern items?!");
                    sym_keys[index].1
                }
                sig::UnpackKeyKind::Const(c) => {
                    let index = const_keys
                        .binary_search_by_key(&c, |(const_id, _)| *const_id)
                        .expect("constant key not in pattern items?!");
                    const_keys[index].1
                }
            };
            slots.push(slot(self, bind));
        }
        for bind in pos.iter().rev() {
            slots.push(slot(self, bind));
        }
        slots
    }

    /// Plan the binding of the values an unpack with `sig` leaves on the operand
    /// stack for `items`, unpacking sub-patterns in turn.
    fn bind_plan(&mut self, items: &'a [PatItem], sig: sig::UnpackId) -> Result<BindPlan> {
        let scope = self.graph.scope(self.block.scope);
        let stack = self.unpack_order_in_scope(cfg::ScopeRef::clone(&scope), items, sig);
        self.plan_slots(scope, stack)
    }

    /// Evaluate the non-constant defaults of a bound pattern. An alternation's
    /// are those of the alternative that matched.
    fn lower_pattern_defaults(&mut self, pattern: &'a Pattern, span: Span) -> Result<()> {
        match pattern {
            Pattern::Constant { .. } | Pattern::Ident(PatIdent { default: None, .. }) => Ok(()),
            Pattern::Ident(PatIdent {
                ident,
                default: Some(default),
                ..
            }) => self.lower_non_const_default(ident, default, span),
            Pattern::Unpack(items) => self.lower_non_const_defaults(items, span),
            Pattern::TypeTest(test) => self.lower_pattern_defaults(&test.pattern, span),
            Pattern::Alt(alt) => {
                let Some(index) = alt.indicator else {
                    return Ok(());
                };
                let indicator = Res {
                    index,
                    depth: 0,
                    node: None,
                };
                let join = self.graph.alloc_block(self.block.func, self.block.scope);
                let count = alt.alts.len();
                for (i, pattern) in alt.alts.iter().enumerate() {
                    if i + 1 < count {
                        let case = self.graph.alloc_block(self.block.func, self.block.scope);
                        let next = self.graph.alloc_block(self.block.func, self.block.scope);
                        self.lower_load(&indicator, span);
                        let i = self.consttab.int(i as constant::Int);
                        self.block.insts.push(Inst(InstInfo::LoadConst(i), span));
                        self.block.insts.push(Inst(InstInfo::Eq, span));
                        self.block.term = Term(TermInfo::If(case, next), span);
                        self.link(case);
                        self.link(next);
                        self.switch(case);
                        self.lower_pattern_defaults(pattern, span)?;
                        self.block.term = Term(TermInfo::Branch(join), span);
                        self.link(join);
                        self.switch(next);
                    } else {
                        self.lower_pattern_defaults(pattern, span)?;
                        self.block.term = Term(TermInfo::Branch(join), span);
                        self.link(join);
                    }
                }
                self.switch(join);
                Ok(())
            }
        }
    }

    /// Plan matching `pattern`, binding in the current scope
    fn pattern_plan(&mut self, pattern: &'a Pattern) -> Result<BindPlan> {
        self.plan_slots(
            self.graph.scope(self.block.scope),
            vec![Slot::Pattern(pattern)],
        )
    }

    /// Plan matching the values `stack` describes, with tests that run in the
    /// current scope, binding in `scope`
    fn plan_slots(
        &mut self,
        scope: cfg::ScopeRef<'a>,
        mut stack: Vec<Slot<'a>>,
    ) -> Result<BindPlan> {
        let mut steps = Vec::new();
        while let Some(depth) = stack
            .iter()
            .position(|slot| matches!(slot, Slot::Pattern(_) | Slot::Optional(_)))
        {
            // Tests leave the value in place, so a failure discards the whole stack.
            let others = stack.len();
            let pattern = match stack[depth] {
                Slot::Pattern(pattern) => pattern,
                Slot::Optional(pattern) => {
                    stack.swap(0, depth);
                    stack.remove(0);
                    let plan = self
                        .plan_slots(cfg::ScopeRef::clone(&scope), vec![Slot::Pattern(pattern)])?;
                    let mut values = Vec::new();
                    self.absent_values(cfg::ScopeRef::clone(&scope), pattern, &mut values);
                    let nil = self.consttab.nil();
                    let absent = plan
                        .vars
                        .iter()
                        .map(|var| {
                            // Another alternative's variables are left nil
                            var.and_then(|var| values.iter().find(|(v, _)| *v == var))
                                .map_or(nil, |(_, value)| *value)
                        })
                        .collect();
                    let slots = plan.vars.iter().map(|var| match var {
                        Some(var) => Slot::Var(*var),
                        None => Slot::Discard,
                    });
                    stack.splice(0..0, slots);
                    steps.push(BindStep {
                        depth,
                        op: BindOp::Optional { plan, absent },
                        others: others - 1,
                    });
                    continue;
                }
                _ => unreachable!(),
            };
            let op = match pattern {
                // A plain binding needs no stack operation.
                Pattern::Ident(PatIdent { ident, .. }) => {
                    let res = ident.res.as_ref().expect("unresolved pattern binding");
                    stack[depth] = Slot::Var(self.resolve_var_in_scope(
                        cfg::ScopeRef::clone(&scope),
                        res.index,
                        res.depth,
                    ));
                    continue;
                }
                Pattern::Unpack(items) => {
                    stack.swap(0, depth);
                    stack.remove(0);
                    let unpack = self.lower_pattern_sig(items)?;
                    let sig = self.unpacktab.id(&unpack);
                    let slots =
                        self.unpack_order_in_scope(cfg::ScopeRef::clone(&scope), items, sig);
                    stack.splice(0..0, slots);
                    steps.push(BindStep {
                        depth,
                        op: BindOp::Unpack(sig),
                        others: others - 1,
                    });
                    continue;
                }
                Pattern::Constant { value, .. } => {
                    stack[depth] = Slot::Discard;
                    BindOp::Constant(self.lower_const(value))
                }
                Pattern::TypeTest(test) => {
                    let res = test
                        .class
                        .ident
                        .res
                        .as_ref()
                        .expect("unresolved pattern class");
                    let var = self.resolve_var(res.index, res.depth);
                    let fields = test
                        .class
                        .fields
                        .iter()
                        .map(|field| self.symtab.id(&self.bintab.id_str(self.file.str(*field))))
                        .collect();
                    stack[depth] = Slot::Pattern(&test.pattern);
                    BindOp::TypeTest { var, fields }
                }
                Pattern::Alt(alt) => {
                    stack.swap(0, depth);
                    stack.remove(0);
                    let mut alts = Vec::new();
                    let mut canon = Vec::new();
                    for pattern in &alt.alts {
                        let plan = self.plan_slots(
                            cfg::ScopeRef::clone(&scope),
                            vec![Slot::Pattern(pattern)],
                        )?;
                        for var in plan.vars.iter().flatten() {
                            if !canon.contains(var) {
                                canon.push(*var);
                            }
                        }
                        alts.push(plan);
                    }
                    let indicator = alt.indicator.map(|index| {
                        self.resolve_var_in_scope(cfg::ScopeRef::clone(&scope), index, 0)
                    });
                    let slots = indicator.iter().chain(&canon).map(|var| Slot::Var(*var));
                    stack.splice(0..0, slots);
                    steps.push(BindStep {
                        depth,
                        op: BindOp::Alt {
                            alts,
                            canon,
                            indicator,
                        },
                        others: others - 1,
                    });
                    continue;
                }
            };
            steps.push(BindStep { depth, op, others });
        }
        let vars = stack
            .into_iter()
            .map(|slot| match slot {
                Slot::Var(var) => Some(var),
                Slot::Discard => None,
                Slot::Pattern(_) | Slot::Optional(_) => unreachable!(),
            })
            .collect();
        Ok(BindPlan { steps, vars })
    }

    /// The values the variables of `pattern` take when its `?` item is absent:
    /// a binding's folded default, or the sentinel for a default to evaluate.
    /// An alternation acts as if its first alternative matched.
    fn absent_values(
        &mut self,
        scope: cfg::ScopeRef<'a>,
        pattern: &'a Pattern,
        values: &mut Vec<(Var, constant::Id)>,
    ) {
        match pattern {
            Pattern::Constant { .. } | Pattern::Ident(PatIdent { default: None, .. }) => {}
            Pattern::Ident(PatIdent {
                ident,
                default: Some(default),
                ..
            }) => {
                let res = ident.res.as_ref().expect("unresolved pattern binding");
                let var = self.resolve_var_in_scope(scope, res.index, res.depth);
                values.push((var, self.lower_default_const(default)));
            }
            Pattern::TypeTest(test) => self.absent_values(scope, &test.pattern, values),
            Pattern::Alt(alt) => {
                if let Some(index) = alt.indicator {
                    let var = self.resolve_var_in_scope(cfg::ScopeRef::clone(&scope), index, 0);
                    values.push((var, self.consttab.int(0)));
                }
                self.absent_values(scope, &alt.alts[0], values);
            }
            Pattern::Unpack(items) => {
                for item in items {
                    let (default, bind) = match item {
                        PatItem::Pos { default, bind, .. }
                        | PatItem::Key { default, bind, .. }
                        | PatItem::ConstKey { default, bind, .. } => (default, bind),
                        PatItem::Rest { .. } => continue,
                    };
                    match (bind, default) {
                        (PatBind::Nested { pattern, .. }, _) => {
                            self.absent_values(cfg::ScopeRef::clone(&scope), pattern, values)
                        }
                        (PatBind::Ident(ident), Some(default)) => {
                            let res = ident.res.as_ref().expect("unresolved item");
                            let var = self.resolve_var_in_scope(
                                cfg::ScopeRef::clone(&scope),
                                res.index,
                                res.depth,
                            );
                            values.push((var, self.lower_default_const(default)));
                        }
                        (PatBind::Ident(_), None) => {}
                    }
                }
            }
        }
    }

    /// Run a plan's tests and unpacks, which raise on a mismatch, and store the
    /// values left.
    fn lower_bind_plan(&mut self, plan: BindPlan, span: Span) {
        self.lower_steps(plan.steps, Fail::Raise, span);
        for var in plan.vars {
            if let Some(var) = var {
                self.lower_store(span, var);
            } else {
                self.block.insts.push(Inst(InstInfo::Pop, span));
            }
        }
    }

    /// Run a plan's tests and unpacks, continuing at `fail` on a mismatch, and on
    /// a match in the current block.
    fn lower_steps(&mut self, steps: Vec<BindStep>, fail: Fail, span: Span) {
        let mut discards = Vec::new();
        for step in steps {
            let next = match (step.op, fail) {
                (
                    BindOp::Alt {
                        alts,
                        canon,
                        indicator,
                    },
                    fail,
                ) => {
                    self.lower_swap(step.depth, span);
                    // The last alternative takes the value, leaving the others
                    let fail = match fail {
                        Fail::Raise => Fail::Raise,
                        Fail::Goto { target, below } => Fail::Goto {
                            target,
                            below: below + step.others,
                        },
                    };
                    let join = self.graph.alloc_block(self.block.func, self.block.scope);
                    self.lower_alts(alts, &canon, indicator, fail, join, span);
                    join
                }
                (BindOp::Optional { plan, absent }, fail) => {
                    // Test a copy for the sentinel; either side then replaces the value
                    let pick = if step.depth == 0 {
                        InstInfo::Dup
                    } else {
                        InstInfo::Pick(step.depth)
                    };
                    self.block.insts.push(Inst(pick, span));
                    let sentinel = self.sentinel_const();
                    self.block
                        .insts
                        .push(Inst(InstInfo::LoadConst(sentinel), span));
                    self.block.insts.push(Inst(InstInfo::Eq, span));
                    let absent_bb = self.graph.alloc_block(self.block.func, self.block.scope);
                    let present_bb = self.graph.alloc_block(self.block.func, self.block.scope);
                    let join = self.graph.alloc_block(self.block.func, self.block.scope);
                    self.block.term = Term(TermInfo::If(absent_bb, present_bb), span);
                    self.link(absent_bb);
                    self.link(present_bb);

                    self.switch(present_bb);
                    self.lower_swap(step.depth, span);
                    let fail = match fail {
                        Fail::Raise => Fail::Raise,
                        Fail::Goto { target, below } => Fail::Goto {
                            target,
                            below: below + step.others,
                        },
                    };
                    self.lower_steps(plan.steps, fail, span);
                    self.block.term = Term(TermInfo::Branch(join), span);
                    self.link(join);

                    self.switch(absent_bb);
                    self.lower_swap(step.depth, span);
                    self.block.insts.push(Inst(InstInfo::Pop, span));
                    for value in absent.into_iter().rev() {
                        self.block
                            .insts
                            .push(Inst(InstInfo::LoadConst(value), span));
                    }
                    self.block.term = Term(TermInfo::Branch(join), span);
                    self.link(join);
                    join
                }
                (BindOp::Unpack(sig), Fail::Raise) => {
                    self.lower_swap(step.depth, span);
                    self.block.insts.push(Inst(InstInfo::Unpack(sig), span));
                    continue;
                }
                (op, Fail::Raise) => {
                    self.lower_test(op, step.depth, true, span);
                    continue;
                }
                (op, Fail::Goto { target, below }) => {
                    let mismatch = self.discard_block(
                        Self::discards_to(&mut discards, target),
                        step.others + below,
                        target,
                        span,
                    );
                    let next = self.graph.alloc_block(self.block.func, self.block.scope);
                    match op {
                        BindOp::Unpack(sig) => {
                            self.lower_swap(step.depth, span);
                            self.block.term = Term(TermInfo::UnpackIf(sig, next, mismatch), span)
                        }
                        op => {
                            self.lower_test(op, step.depth, false, span);
                            self.block.term = Term(TermInfo::If(next, mismatch), span);
                        }
                    }
                    self.link(next);
                    self.link(mismatch);
                    next
                }
            };
            self.switch(next);
        }
    }

    /// Bring the value at `depth` to the top of the stack
    fn lower_swap(&mut self, depth: usize, span: Span) {
        if depth > 0 {
            self.block.insts.push(Inst(InstInfo::Swap(0, depth), span));
        }
    }

    /// The discard chain for failures continuing at `target`
    fn discards_to(
        discards: &mut Vec<(cfg::BlockId, Vec<cfg::BlockId>)>,
        target: cfg::BlockId,
    ) -> &mut Vec<cfg::BlockId> {
        let index = match discards.iter().position(|(t, _)| *t == target) {
            Some(index) => index,
            None => {
                discards.push((target, Vec::new()));
                discards.len() - 1
            }
        };
        &mut discards[index].1
    }

    /// Try alternatives in turn against the value on top of the stack, the last
    /// continuing at `fail` on a mismatch. A match leaves `indicator`'s value
    /// above `canon`'s in place of the value, and continues at `join`.
    fn lower_alts(
        &mut self,
        alts: Vec<BindPlan>,
        canon: &[Var],
        indicator: Option<Var>,
        fail: Fail,
        join: cfg::BlockId,
        span: Span,
    ) {
        let count = alts.len();
        for (index, plan) in alts.into_iter().enumerate() {
            // Each alternative but the last matches a copy, keeping the value
            // for the next
            let next = (index + 1 < count)
                .then(|| self.graph.alloc_block(self.block.func, self.block.scope));
            let fail = match next {
                Some(target) => {
                    self.block.insts.push(Inst(InstInfo::Dup, span));
                    Fail::Goto { target, below: 0 }
                }
                None => fail,
            };
            self.lower_steps(plan.steps, fail, span);
            self.lower_canon(plan.vars, next.is_some(), canon, span);
            if indicator.is_some() {
                let value = self.consttab.int(index as constant::Int);
                self.block
                    .insts
                    .push(Inst(InstInfo::LoadConst(value), span));
            }
            self.block.term = Term(TermInfo::Branch(join), span);
            self.link(join);
            if let Some(next) = next {
                self.switch(next);
            }
        }
    }

    /// Rearrange the values an alternative left, from the top, and the matched
    /// value below them if `original`, into the values of `canon`, from the top.
    fn lower_canon(&mut self, vars: Vec<Option<Var>>, original: bool, canon: &[Var], span: Span) {
        let mut stack = vars;
        if original {
            stack.push(None);
        }
        while let Some(depth) = stack.iter().position(Option::is_none) {
            if depth > 0 {
                self.block.insts.push(Inst(InstInfo::Swap(0, depth), span));
                stack.swap(0, depth);
            }
            self.block.insts.push(Inst(InstInfo::Pop, span));
            stack.remove(0);
        }
        // Another alternative's variables are left nil
        for var in canon {
            if !stack.contains(&Some(*var)) {
                let nil = self.consttab.nil();
                self.block.insts.push(Inst(InstInfo::LoadConst(nil), span));
                stack.insert(0, Some(*var));
            }
        }
        for (depth, var) in canon.iter().enumerate() {
            let at = stack
                .iter()
                .position(|slot| *slot == Some(*var))
                .expect("a canonical variable");
            if at != depth {
                self.block.insts.push(Inst(InstInfo::Swap(depth, at), span));
                stack.swap(depth, at);
            }
        }
    }

    /// Test a copy of the value at `depth`, leaving a boolean unless `assert`,
    /// which raises on a mismatch instead.
    fn lower_test(&mut self, op: BindOp, depth: usize, assert: bool, span: Span) {
        let pick = if depth == 0 {
            InstInfo::Dup
        } else {
            InstInfo::Pick(depth)
        };
        self.block.insts.push(Inst(pick, span));
        let builtin = match op {
            BindOp::Unpack(_) | BindOp::Alt { .. } | BindOp::Optional { .. } => unreachable!(),
            BindOp::Constant(id) => {
                self.block.insts.push(Inst(InstInfo::LoadConst(id), span));
                if !assert {
                    self.block.insts.push(Inst(InstInfo::Eq, span));
                    return;
                }
                builtin::VALUE_ASSERT
            }
            BindOp::TypeTest { var, fields } => {
                let load = match var {
                    Var::Local(index) => InstInfo::LoadLocal(index),
                    Var::Upvar(index, depth) => InstInfo::LoadUpvar(index, depth),
                };
                self.block.insts.push(Inst(load, span));
                for field in fields {
                    self.block.insts.push(Inst(InstInfo::Get(field), span));
                }
                if assert {
                    builtin::TYPE_ASSERT
                } else {
                    builtin::TYPE_TEST
                }
            }
        };
        let args = self.packtab.id(&sig::Pack::new(
            [sig::Arg::Value, sig::Arg::Value].into_iter(),
        ));
        self.block
            .insts
            .push(Inst(InstInfo::Builtin(builtin, args), span));
        if assert {
            self.block.insts.push(Inst(InstInfo::Pop, span));
        }
    }

    /// The block that discards `count` values from the operand stack, then
    /// continues at `target`.
    ///
    /// `blocks` caches the chain built so far: its `n`th block discards `n + 1`
    /// values by discarding one and continuing at the block before it.
    fn discard_block(
        &mut self,
        blocks: &mut Vec<cfg::BlockId>,
        count: usize,
        target: cfg::BlockId,
        span: Span,
    ) -> cfg::BlockId {
        let back = self.bb;
        while blocks.len() < count {
            let next = blocks.last().copied().unwrap_or(target);
            let id = self.graph.alloc_block(self.block.func, self.block.scope);
            self.switch(id);
            self.block.insts.push(Inst(InstInfo::Pop, span));
            self.block.term = Term(TermInfo::Branch(next), span);
            self.link(next);
            blocks.push(id);
        }
        self.switch(back);
        count.checked_sub(1).map_or(target, |index| blocks[index])
    }

    /// Lower a vertical-element body's items, pushing their arguments, as `elem`
    /// lowers each, to the accumulator under them
    fn lower_elems<T: Node>(
        &mut self,
        body: &'a [T],
        mut elem: impl FnMut(&mut Self, &'a T, &mut Vec<sig::Arg>) -> Result<()>,
    ) -> Result<()> {
        // FIXME: choose better span for this
        let span = Node::span(&body);
        let mut sig = Vec::new();
        self.block.insts.push(Inst(InstInfo::Dup, span));
        for item in body.iter() {
            elem(self, item, &mut sig)?;
        }
        let sig = sig::Pack::new(sig.into_iter());
        let sig = self.packtab.id(&sig);

        self.block.insts.push(Inst(
            InstInfo::MethodCall(self.symtab.id(&self.bintab.id_str("push")), sig),
            span,
        ));
        self.block.insts.push(Inst(InstInfo::Pop, span));
        Ok(())
    }
}

impl<'c> Lowerer<'c> {
    fn denormalize(&mut self, graph: &mut cfg::Graph) {
        for bid in graph.iter_blocks() {
            let block = graph.block(bid);
            let sid = if let cfg::Term(TermInfo::Branch(sid), _) = &block.term {
                *sid
            } else {
                continue;
            };
            drop(block);
            let sblock = graph.block(sid);
            if !sblock.insts.is_empty() || !matches!(sblock.term.0, TermInfo::Ret) {
                continue;
            }
            drop(sblock);
            let mut sblock = graph.block_mut(sid);
            sblock.inbound.remove(&bid);
            drop(sblock);
            let mut block = graph.block_mut(bid);
            block.term.0 = TermInfo::Ret;
        }
    }

    pub(crate) fn run(&mut self, root: &Root) -> Result<cfg::Graph> {
        let mut graph = cfg::Graph::new();
        let empty = sig::Unpack::new(0, [], [], dolang_bytecode::Variadic::NONE);
        let sig = self.unpacktab.id(&empty);
        let fid = graph.alloc_func(sig, None, Span::default(), &root.0.body.vars, None);
        let (enter, exit) = {
            let func = graph.func(fid);
            (func.enter, func.exit)
        };
        let mut scope = Scope {
            file: self.file,
            symtab: self.symtab,
            bintab: self.bintab,
            consttab: self.consttab,
            packtab: self.packtab,
            unpacktab: self.unpacktab,
            prelude: self.prelude,
            sentinel_const: &self.sentinel_const,
            graph: &graph,
            bb: enter,
            mode: &self.mode,
            targets: Targets::function(exit),
            block: graph.block_mut(enter),
        };
        scope.lower_root(&root.0, sig)?;
        mem::drop(scope);
        self.denormalize(&mut graph);
        Ok(graph)
    }
}
