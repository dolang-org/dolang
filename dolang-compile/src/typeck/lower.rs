//! Lowering of a unit's elaborated syntax tree into its typing CFG.
//!
//! Lowering follows the bytecode lowerer's shape. A [`Scope`] extends a focused
//! block, switching to another as control flow requires. Statement blocks and
//! function bodies are queued as work, each with the context it's lowered in, and
//! expressions are lowered recursively.
//!
//! A step or terminal pops one operand stack entry per [`ExprKind::Operand`] in it,
//! the most recent entries first, so it must be emitted after everything its
//! operands' entries lie on top of. Where a statement needs its value twice, the
//! value goes in a synthetic variable first, before anything else of the statement
//! is lowered.

mod comp;
mod cond;
mod decl;
mod expr;
mod jump;
mod pattern;
mod scope;
mod stmt;
#[cfg(test)]
mod tests;
mod try_;

use std::{cell::RefCell, rc::Rc};

use jump::{Finally, Loop};
use rustc_hash::{FxHashMap, FxHashSet};
use scope::{DeclKey, Frame};

use super::{
    cfg::{
        BlockId, EscapeKind, Expect, Expr, ExprKind, FuncId, FuncKind, Graph, Ir, Origin, Step,
        Terminal, VarId,
    },
    elab::{DeclAst, Tables, surface::SiteId},
    types::{Database, DeclId, Literal, MemberKey, SymbolId, UnitId},
};
use crate::{
    ast::{Class, Function, Stmt},
    diag,
    source::{File, Span},
};

/// Lower `unit` into its typing CFG, one region with the unit's top-level code as
/// its entry function
pub(crate) fn lower(tables: &Tables<'_>, db: &Database, unit: UnitId) -> Ir {
    let lower = Lower::new(tables, db, unit);
    let root = &tables
        .info(unit)
        .source
        .expect("only a unit with source is lowered")
        .ast
        .0;
    let func = lower.graph.alloc_func(FuncKind::Module(unit), None);
    let frame = lower.frame(func, None, &root.body.vars, &root.body.stmts, None);
    let entry = lower.graph.func(func).entry;
    lower.queue(Work {
        bb: entry,
        ctx: Ctx::function(func, false, frame, None),
        job: Job::Function(root),
    });
    while let Some(work) = lower.pop() {
        lower.run(work);
    }
    lower.finish()
}

struct Lower<'t, 'u> {
    tables: &'t Tables<'u>,
    db: &'t Database,
    unit: UnitId,
    /// The unit's source, whose spans the graph holds located
    file: &'u File<'u>,
    graph: Graph,
    queue: RefCell<Vec<Work<'u>>>,
    decls: FxHashMap<DeclKey, DeclId>,
    /// The checked modules, by name
    modules: FxHashMap<&'u str, UnitId>,
    /// The targets each guard block's phantom edges reach, found as closures are
    /// lowered after the statement they're created in
    guards: RefCell<FxHashMap<BlockId, Vec<BlockId>>>,
    /// Each guard's phantom return: a block that assigns the result `Never` and
    /// continues to the exit
    returns: RefCell<FxHashMap<BlockId, BlockId>>,
    /// Each type written in the unit, by its span
    sites: FxHashMap<diag::Span, SiteId>,
    /// The functions created in an `(init)`, which escape its receiver if they
    /// capture it
    captures: RefCell<Vec<Capture>>,
}

/// A function created in an `(init)` whose receiver is `receiver`, in `block`
struct Capture {
    block: BlockId,
    func: FuncId,
    receiver: VarId,
    span: Span,
}

impl<'t, 'u> Lower<'t, 'u> {
    fn new(tables: &'t Tables<'u>, db: &'t Database, unit: UnitId) -> Self {
        let mut decls = FxHashMap::default();
        for id in tables.unit_decl_ids(unit) {
            let Some(ast) = &tables.decl(id).ast else {
                continue;
            };
            match ast {
                DeclAst::Class(class) => {
                    decls.insert(DeclKey::class(class), id);
                }
                DeclAst::Defs(defs) => {
                    decls.extend(defs.iter().map(|def| (DeclKey::def(def), id)));
                }
                DeclAst::Methods(methods) => {
                    decls.extend(methods.iter().map(|method| (DeclKey::method(method), id)));
                }
                DeclAst::Closure(func) => {
                    decls.insert(DeclKey::closure(func), id);
                }
            }
        }
        let modules = tables
            .shards
            .iter()
            .enumerate()
            .filter_map(|(index, shard)| Some((shard.info.module?, UnitId::from_index(index))))
            .collect();
        Self {
            tables,
            db,
            unit,
            file: &tables
                .info(unit)
                .source
                .expect("only a unit with source is lowered")
                .file,
            graph: Graph::new(),
            queue: RefCell::new(Vec::new()),
            decls,
            modules,
            guards: RefCell::new(FxHashMap::default()),
            returns: RefCell::new(FxHashMap::default()),
            captures: RefCell::new(Vec::new()),
            sites: tables
                .unit_sites(unit)
                .map(|(id, site)| (site.ty.span(), id))
                .collect(),
        }
    }

    fn queue(&self, work: Work<'u>) {
        self.queue.borrow_mut().push(work);
    }

    fn pop(&self) -> Option<Work<'u>> {
        self.queue.borrow_mut().pop()
    }

    fn run(&self, work: Work<'u>) {
        let mut scope = Scope {
            lower: self,
            ctx: work.ctx,
            bb: work.bb,
        };
        match work.job {
            Job::Function(func) => scope.function(func),
            Job::DefaultInit => scope.default_init(),
            Job::ClassDefaults(class) => scope.class_defaults(class),
            Job::Block { stmts, dest, end } => {
                if !scope.stmts(stmts, dest) {
                    scope.finish(end);
                }
            }
        }
    }

    /// Fill in the guards' targets, drop the [`Signature`](super::cfg::Signature) variables from each
    /// function's escapes, and freeze the graph, deciding where variables escape
    /// and which captures each function caches.
    fn finish(self) -> Ir {
        // An `(init)`'s receiver escapes before a function capturing it is created,
        // once for the functions a statement creates. Their escapes are complete
        // now.
        for capture in self.captures.take() {
            if !self
                .graph
                .func(capture.func)
                .escapes
                .contains(&capture.receiver)
            {
                continue;
            }
            let mut block = self.graph.block_mut(capture.block);
            let index = block
                .steps
                .iter()
                .position(
                    |step| matches!(step, Step::Capture(funcs) if funcs.contains(&capture.func)),
                )
                .expect("a function is created after its `Capture` step");
            if index > 0
                && let Step::Escape {
                    kind: EscapeKind::Capture,
                    ..
                } = block.steps[index - 1]
            {
                continue;
            }
            block.steps.insert(
                index,
                Step::Escape {
                    span: self.locate(capture.span),
                    kind: EscapeKind::Capture,
                    except: None,
                    supers: true,
                },
            );
        }
        for (guard, targets) in self.guards.take() {
            let mut seen = FxHashSet::default();
            let targets = targets.into_iter().filter(|&t| seen.insert(t)).collect();
            if let Terminal::Guard { targets: slot, .. } = &mut self.graph.block_mut(guard).terminal
            {
                *slot = targets;
            }
        }
        let mut ir = self.graph.freeze();
        ir.settle_escapes();
        ir
    }

    fn decl(&self, key: DeclKey) -> DeclId {
        *self
            .decls
            .get(&key)
            .expect("elaboration collects every declaration of a checked unit")
    }

    /// An import of an item of `name`, or of the module itself. A module no unit
    /// provides is already reported, and its imports are errors.
    fn import(&self, name: &str, item: Option<SymbolId>) -> ExprKind {
        match self.modules.get(name) {
            Some(&module) => ExprKind::Import { module, item },
            None => ExprKind::Error,
        }
    }

    fn text(&self, span: Span) -> &'u str {
        self.tables.text(self.unit, span)
    }

    /// A span of the unit's source as the graph holds it
    fn locate(&self, span: Span) -> diag::Span {
        match span == Span::INVALID {
            true => diag::INVALID_SPAN,
            false => self.file.locate(span),
        }
    }

    fn symbol(&self, text: &str) -> SymbolId {
        self.db.intern_symbol(text)
    }
}

/// Where lowering is: the function, lexical frame and control context that new
/// blocks and jumps are synthetic in
#[derive(Clone)]
struct Ctx<'u> {
    func: FuncId,
    /// A `do` block, from which `return` leaves the enclosing def
    lambda: bool,
    frame: Rc<Frame<'u>>,
    handler: Option<BlockId>,
    depth: u32,
    /// The innermost `try` with a `finally` whose body or handlers enclose this
    finally: Option<Rc<Finally>>,
    loop_: Option<Loop>,
    /// The guard block of the innermost `NlGuard` statement being lowered
    guard: Option<BlockId>,
    /// The class whose private members are named here
    class: Option<DeclId>,
    /// Lowering a comprehension body's items, whose variable reads and short
    /// circuits go in variables
    hoist: bool,
    /// Lowering an `(init)`, not a function nested in one
    init: Option<Rc<Init<'u>>>,
    /// Where the receiver is passed to a superclass's `(init)`, which expects it
    /// partly initialized
    partial: Option<Span>,
    /// Lowering the default of a field written without an annotation
    unannotated: bool,
}

impl<'u> Ctx<'u> {
    fn function(func: FuncId, lambda: bool, frame: Rc<Frame<'u>>, class: Option<DeclId>) -> Self {
        Self {
            func,
            lambda,
            frame,
            handler: None,
            depth: 0,
            finally: None,
            loop_: None,
            guard: None,
            class,
            hoist: false,
            init: None,
            partial: None,
            unannotated: false,
        }
    }
}

/// An `(init)`: the class it initializes, and once its parameters are bound,
/// its receiver and the variables standing for the instance fields the class
/// declares
struct Init<'u> {
    ast: &'u Class,
    /// The frame the class statement is in, where its field initializers resolve
    outer: Rc<Frame<'u>>,
    /// The `(init)`'s name, where its return is reported
    span: Span,
    receiver: Option<VarId>,
    fields: FxHashMap<MemberKey, VarId>,
    /// The variables saying whether each superclass with an `(init)` is
    /// initialized
    supers: Vec<(DeclId, VarId)>,
    /// Whether the class is final, so its public fields can't be overridden by
    /// properties: accessing one never dispatches
    final_: bool,
}

struct Work<'u> {
    bb: BlockId,
    ctx: Ctx<'u>,
    job: Job<'u>,
}

enum Job<'u> {
    /// A function's parameters and body, starting in its entry block
    Function(&'u Function),
    /// A default `(init)`, for the class its context's [`Init`] holds
    DefaultInit,
    /// A class's class-level field defaults
    ClassDefaults(&'u Class),
    /// A block's statements, with where its value goes and how it ends
    Block {
        stmts: &'u [Stmt],
        dest: Option<VarId>,
        end: End,
    },
}

/// How a block of statements ends when control reaches its end
enum End {
    Goto {
        target: BlockId,
        /// The `finally` context the target is in
        finally: Option<Rc<Finally>>,
    },
    EndFinally,
}

/// The focused block and the context it's extended in
struct Scope<'l, 't, 'u> {
    lower: &'l Lower<'t, 'u>,
    ctx: Ctx<'u>,
    bb: BlockId,
}

impl<'u> Scope<'_, '_, 'u> {
    fn graph(&self) -> &Graph {
        &self.lower.graph
    }

    /// A new block in the current context
    fn block(&self) -> BlockId {
        self.graph()
            .alloc_block(self.ctx.func, self.ctx.handler, self.ctx.depth)
    }

    fn switch(&mut self, block: BlockId) {
        self.bb = block;
    }

    fn emit(&self, step: Step) {
        #[cfg(debug_assertions)]
        self.check_step(&step);
        self.graph().block_mut(self.bb).steps.push(step);
    }

    fn end(&self, terminal: Terminal) {
        #[cfg(debug_assertions)]
        self.check_terminal(&terminal);
        self.graph().block_mut(self.bb).terminal = terminal;
    }

    /// End the current block with a synthetic branch to `target`
    fn goto(&self, target: BlockId) {
        self.end(Terminal::Branch {
            target,
            span: diag::INVALID_SPAN,
        });
    }

    /// Put `value` in a variable: its own when it already reads one, or a fresh
    /// synthetic otherwise, carrying `expected` to `value` when it allocates one
    fn materialize_expected(&self, value: Expr, expected: Option<Expect>) -> VarId {
        match value.kind {
            ExprKind::Var(var) | ExprKind::Copy(var) => {
                self.emit(Step::Eval(value));
                var
            }
            _ => {
                let var = self.synthetic_expected(expected);
                self.emit(Step::Let {
                    pattern: super::cfg::Pattern::Bind(var),
                    value,
                    expected: None,
                });
                var
            }
        }
    }

    #[cfg(debug_assertions)]
    fn check_var(&self, var: VarId) {
        let graph = self.graph();
        let owner = graph.var(var).owner;
        let ok = owner == self.ctx.func
            || (graph.encloses(owner, self.ctx.func)
                && graph.func(self.ctx.func).captures.contains(&var));
        debug_assert!(
            ok,
            "f{} uses v{} owned by f{} without capturing it",
            self.ctx.func.index(),
            var.index(),
            owner.index()
        );
    }

    #[cfg(debug_assertions)]
    fn check_step(&self, step: &Step) {
        match step {
            Step::Let { pattern, .. } => {
                for var in pattern.vars() {
                    self.check_var(var);
                }
            }
            Step::Assign(super::cfg::Target::Var { var, .. }) | Step::Default { var, .. } => {
                self.check_var(*var)
            }
            Step::Assume(assume) => self.check_var(assume.var),
            Step::Cache(vars) => {
                for &var in vars {
                    self.check_var(var);
                }
            }
            Step::Escape {
                except: Some(var), ..
            } => self.check_var(*var),
            _ => {}
        }
        step.walk_exprs(&mut |expr| {
            expr.walk(&mut |nested| {
                if let ExprKind::Var(var) | ExprKind::Copy(var) = nested.kind {
                    self.check_var(var);
                }
            });
        });
    }

    #[cfg(debug_assertions)]
    fn check_terminal(&self, terminal: &Terminal) {
        use super::cfg::Tag;

        let graph = self.graph();
        let (func, depth) = {
            let block = graph.block(self.bb);
            (block.func, block.depth)
        };
        for to in terminal.successors() {
            let target = graph.block(to);
            debug_assert_eq!(
                target.func,
                func,
                "foreign edge from b{} to b{}",
                self.bb.index(),
                to.index()
            );
            match terminal {
                Terminal::Leave { .. } => debug_assert_eq!(
                    target.depth,
                    depth + 1,
                    "Leave from b{} enters b{} at depth {} (expected {})",
                    self.bb.index(),
                    to.index(),
                    target.depth,
                    depth + 1
                ),
                _ => debug_assert!(
                    target.depth <= depth,
                    "edge from b{} (depth {depth}) enters deeper b{} (depth {})",
                    self.bb.index(),
                    to.index(),
                    target.depth
                ),
            }
        }
        match terminal {
            Terminal::Leave {
                tag: Tag::Goto(to), ..
            } => {
                let target = graph.block(*to);
                debug_assert_eq!(
                    target.func,
                    func,
                    "foreign Leave tag from b{} to b{}",
                    self.bb.index(),
                    to.index()
                );
                debug_assert!(
                    target.depth <= depth,
                    "Leave tag from b{} (depth {depth}) enters deeper b{} (depth {})",
                    self.bb.index(),
                    to.index(),
                    target.depth
                );
            }
            Terminal::EndFinally => {
                debug_assert!(
                    depth > 0,
                    "EndFinally outside finally in b{}",
                    self.bb.index()
                );
            }
            Terminal::Return => {
                debug_assert_eq!(
                    graph.func(func).exit,
                    self.bb,
                    "Return outside exit block in b{}",
                    self.bb.index()
                );
            }
            Terminal::Escape(_) => {
                debug_assert!(
                    graph.func(func).parent.is_some(),
                    "Escape outside closure in b{}",
                    self.bb.index()
                );
            }
            Terminal::ReturnFrom { func: target, .. } => {
                debug_assert!(
                    graph.encloses(*target, func),
                    "ReturnFrom to non-enclosing f{} in b{}",
                    target.index(),
                    self.bb.index()
                );
            }
            Terminal::Unpack { pattern, .. } => {
                for var in pattern.vars() {
                    self.check_var(var);
                }
            }
            Terminal::Next { iter, pattern, .. } => {
                if let Some(var) = iter {
                    self.check_var(*var);
                }
                for var in pattern.vars() {
                    self.check_var(var);
                }
            }
            _ => {}
        }
        terminal.walk_exprs(&mut |expr| {
            expr.walk(&mut |nested| {
                if let ExprKind::Var(var) | ExprKind::Copy(var) = nested.kind {
                    self.check_var(var);
                }
            });
        });
    }

    fn queue(&self, bb: BlockId, ctx: Ctx<'u>, job: Job<'u>) {
        self.lower.queue(Work { bb, ctx, job });
    }

    fn text(&self, span: Span) -> &'u str {
        self.lower.text(span)
    }

    fn symbol(&self, span: Span) -> SymbolId {
        self.lower.symbol(self.text(span))
    }

    fn locate(&self, span: Span) -> diag::Span {
        self.lower.locate(span)
    }

    /// A variable for a value lowering introduces
    fn synthetic(&self) -> VarId {
        self.graph()
            .alloc_var(self.ctx.func, Origin::Synthetic, None)
    }

    /// A synthetic variable for an `if`/`match`/`try` RHS or a `match` scrutinee,
    /// carrying `expected` to its leaves when present
    fn synthetic_expected(&self, expected: Option<Expect>) -> VarId {
        let (origin, annotation) = match expected {
            Some(expected) => (
                Origin::Expect {
                    hint: expected.is_hint(),
                },
                Some(expected.ty()),
            ),
            None => (Origin::Synthetic, None),
        };
        self.graph().alloc_var(self.ctx.func, origin, annotation)
    }

    fn assign(&self, var: VarId, value: Expr) {
        self.emit(Step::Assign(super::cfg::Target::Var { var, value }));
    }

    fn finish(&mut self, end: End) {
        match end {
            End::Goto { target, finally } => {
                let target = self.route(target, finally.as_ref());
                self.goto(target);
            }
            End::EndFinally => self.end(Terminal::EndFinally),
        }
    }
}

fn expr(kind: ExprKind, span: diag::Span) -> Expr {
    Expr {
        kind,
        span,
        synthetic: false,
    }
}

/// An expression lowering makes up, spanned at source it doesn't stand for
fn synthetic(kind: ExprKind, span: diag::Span) -> Expr {
    Expr {
        kind,
        span,
        synthetic: true,
    }
}

/// A statement's value, or a field's, where it has none
fn nil(span: diag::Span) -> Expr {
    synthetic(ExprKind::Literal(Literal::Nil), span)
}
