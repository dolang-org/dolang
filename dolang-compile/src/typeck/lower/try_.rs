//! `try` / `catch` / `finally` lowering.

use std::mem;

use super::{Ctx, End, Job, Scope, expr, expr::is_path, jump::Finally, synthetic};
use crate::{
    ast::{Function, PatBind, PatItem, Try, visit::Node},
    typeck::cfg::{BlockId, Collection, ExprKind, Item, Pattern, Step, Tag, Terminal, VarId},
};

impl<'u> Scope<'_, '_, 'u> {
    /// A `try`, inlined: its parts are lowered in the enclosing function. The body's
    /// handler dispatches to the catch clauses, and every way out of the body or a
    /// clause enters the `finally`.
    pub(super) fn try_(&mut self, node: &'u Try, dest: Option<VarId>) {
        let lower = self.lower;
        let graph = &lower.graph;
        let outer = self.ctx.clone();
        let (func, handler, depth) = (outer.func, outer.handler, outer.depth);
        let join = self.block();
        let finally = node.finally.as_ref().map(|(part, _)| {
            let entry = graph.alloc_block(func, handler, depth + 1);
            let ctx = Ctx {
                frame: self.block_frame(&part.body),
                depth: depth + 1,
                ..outer.clone()
            };
            self.queue(
                entry,
                ctx,
                Job::Block {
                    stmts: &part.body.stmts,
                    dest: None,
                    end: End::EndFinally,
                },
            );
            std::rc::Rc::new(Finally::new(
                entry,
                outer.finally.clone(),
                func,
                depth,
                handler,
            ))
        });
        // Raise the exception on the stack again, running the `finally` first
        let try_span = self.locate(node.try_span);
        let rethrow = || {
            let block = graph.alloc_block(func, handler, depth);
            let mut rethrow = graph.block_mut(block);
            match &finally {
                Some(finally) => {
                    rethrow.steps.push(Step::Pop);
                    rethrow.terminal = Terminal::Leave {
                        entry: finally.entry,
                        tag: Tag::Rethrow,
                    };
                }
                None => rethrow.terminal = Terminal::Throw(expr(ExprKind::Operand, try_span)),
            }
            block
        };
        let part_handler = finally.as_ref().map(|_| rethrow()).or(handler);
        let dispatch =
            (!node.handlers.is_empty()).then(|| graph.alloc_block(func, part_handler, depth));
        let part_ctx = |frame, handler| Ctx {
            frame,
            handler,
            finally: finally.clone().or_else(|| outer.finally.clone()),
            ..outer.clone()
        };

        let body = graph.alloc_block(func, dispatch.or(part_handler), depth);
        let ctx = part_ctx(self.block_frame(&node.body.body), dispatch.or(part_handler));
        self.queue_block(body, ctx, &node.body.body, dest, join);
        self.goto(body);

        let Some(mut dispatch) = dispatch else {
            self.switch(join);
            return;
        };
        let mut clauses = Vec::new();
        let mut otherwise = None;
        for clause in &node.handlers {
            let block = graph.alloc_block(func, part_handler, depth);
            let ctx = part_ctx(self.block_frame(&clause.func.body), part_handler);
            let body = self.catch_binding(block, &clause.func, ctx.clone());
            self.queue_block(body, ctx, &clause.func.body, dest, join);
            match &clause.class_expr {
                Some(class) => {
                    // A dispatch evaluates its classes as it tries them, so a class
                    // that may need blocks ends it and starts the next one
                    if !is_path(class) && !clauses.is_empty() {
                        let next = graph.alloc_block(func, part_handler, depth);
                        graph.block_mut(dispatch).terminal = Terminal::Catch {
                            clauses: mem::take(&mut clauses).into(),
                            otherwise: next,
                        };
                        dispatch = next;
                    }
                    let from = self.bb;
                    let caller =
                        mem::replace(&mut self.ctx, part_ctx(outer.frame.clone(), part_handler));
                    self.switch(dispatch);
                    let class = self.expr(class);
                    dispatch = self.bb;
                    self.ctx = caller;
                    self.switch(from);
                    clauses.push((class, block));
                }
                // A catch-all clause is tried last, wherever it's written
                None => otherwise = Some(block),
            }
        }
        let otherwise = otherwise.unwrap_or_else(rethrow);
        graph.block_mut(dispatch).terminal = Terminal::Catch {
            clauses: clauses.into(),
            otherwise,
        };
        self.switch(join);
    }

    /// Bind a catch clause's parameters in `block`, taking the exception on the
    /// stack. Returns the block the clause's body continues in, after any defaults.
    fn catch_binding(&mut self, block: BlockId, clause: &'u Function, ctx: Ctx<'u>) -> BlockId {
        let caller = mem::replace(&mut self.ctx, ctx);
        let from = self.bb;
        self.switch(block);
        let frame = self.ctx.frame.clone();
        let span = clause.span();
        let operand = expr(ExprKind::Operand, self.locate(span));
        match &clause.params[..] {
            [] => self.emit(Step::Pop),
            [
                PatItem::Pos {
                    bind: PatBind::Ident(ident),
                    ty,
                    default: None,
                },
            ] => {
                let var = self.in_frame(&frame, |scope| scope.binding(ident, ty.as_deref()));
                self.emit(Step::Let {
                    pattern: Pattern::Bind(var),
                    value: operand,
                    expected: None,
                });
            }
            // The clause is called with the exception as its one argument
            params => {
                let mut nested = Vec::new();
                let items = self.in_frame(&frame, |scope| scope.pattern_items(params, &mut nested));
                let args = ExprKind::Collection {
                    kind: Collection::Tuple,
                    items: [Item::Pos(operand)].into_iter().collect(),
                };
                let group = self.graph().alloc_group(self.ctx.func);
                self.emit(Step::Let {
                    pattern: Pattern::Unpack {
                        items: items.into(),
                        group,
                    },
                    value: synthetic(args, self.locate(span)),
                    expected: None,
                });
                self.nested_lets(nested, &frame);
                self.defaults(params, &frame, false);
            }
        }
        let body = self.bb;
        self.switch(from);
        self.ctx = caller;
        body
    }
}
