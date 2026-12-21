use super::{
    ExprMode, Parser, Result, Scope,
    cmd::StmtContext,
    diag::{SpecialMethodOutsideClass, SyntaxDiag},
    pattern::PatMode,
    stmt::StmtBody,
    stream::ExpectKind,
};
use crate::{
    ast::{
        Binders, Block, Decorator, Def, Expr, Function, Ident, Implicits, MemberScope, Method,
        PatItem, PrimStmt, RetType, SpecialMethod, Stmt,
    },
    lex::{self, Keyword, Op, Token, TokenInfo},
    source::Span,
};

/// A `do` block's parameter list
#[derive(Default)]
struct LambdaParams {
    items: Vec<PatItem>,
    implicits: Implicits,
    /// From the opening `|` through the closing one, if the list is written
    bars: Option<Span>,
}

/// What precedes a `do` block's body
#[derive(Default)]
struct DoHead {
    binders: Option<(Span, Box<Binders>)>,
    params: LambdaParams,
    ret: Option<Box<RetType>>,
}

impl Parser<'_> {
    fn parse_lambda_params(&mut self, scope: &mut Scope) -> Result<LambdaParams> {
        match self.peek()? {
            Some(token!(TokenInfo::Op(Op::Bar))) => {
                let open = self.advance();
                self.with_inline_shell(|this| {
                    let (items, implicits) = this.parse_pat_items(scope, PatMode::Lambda)?;
                    let close = this.expect(scope, &[ExpectKind::Op(Op::Bar)])?;
                    Ok(LambdaParams {
                        items,
                        implicits,
                        bars: Some(open | close),
                    })
                })
            }
            _ => Ok(LambdaParams::default()),
        }
    }

    /// Parse a `do` block's `@[...]` binders if they are next. Only an `@` directly
    /// before `[` starts them, since a block's one statement may begin with `@`.
    fn parse_do_binders(&mut self, scope: &mut Scope) -> Result<Option<(Span, Box<Binders>)>> {
        match self.peek()? {
            Some(token!(TokenInfo::At, span))
                if self.file.content().as_bytes().get(span.end as usize) == Some(&b'[') => {}
            _ => return Ok(None),
        }
        let at_span = self.advance();
        let Some(binders) = self.parse_binders(scope)? else {
            let token = self.peek()?;
            return Err(self.syntax_error(scope, token, "expected `[` after `@` in a `do` block"));
        };
        Ok(Some((at_span, binders)))
    }

    pub(super) fn parse_lambda(&mut self, scope: &mut Scope, do_span: Span) -> Result<Expr> {
        let binders = self.parse_do_binders(scope)?;
        let params = self.parse_lambda_params(scope)?;
        let ret = self.parse_ret_type(scope)?;
        let expr = self.parse_expr(scope, ExprMode::Full)?;
        Ok(Expr::Lambda {
            func: Box::new(Function {
                params: params.items,
                input: params.implicits.input,
                output: params.implicits.output,
                ret,
                bars: params.bars,
                stub_span: None,
                body: Block {
                    check: None,
                    stmts: vec![Stmt::Prim(PrimStmt::Expr(expr))],
                    vars: Default::default(),
                    repl: None,
                },
            }),
            binders,
            do_span: Some(do_span),
        })
    }

    fn parse_do_params(&mut self, scope: &mut Scope) -> Result<DoHead> {
        match self.peek()? {
            Some(token!(TokenInfo::Indent)) => return Ok(DoHead::default()),
            Some(token!(TokenInfo::ArgSep)) => self.advance(),
            _ => {
                let token = self.next()?;
                return Err(self.syntax_error(
                    scope,
                    token,
                    "expected parameters, statement or indent after `do`",
                ));
            }
        };
        let binders = self.parse_do_binders(scope)?;
        if binders.is_some()
            && let Some(token!(TokenInfo::ArgSep)) = self.peek()?
        {
            self.advance();
        }
        let params = match self.peek()? {
            Some(token!(TokenInfo::Op(Op::Bar))) => {
                let open = self.advance();
                let (items, implicits) = self.parse_pat_items(scope, PatMode::Lambda)?;
                let close = self.expect(scope, &[ExpectKind::Op(Op::Bar)])?;
                if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
                    self.advance();
                }
                LambdaParams {
                    items,
                    implicits,
                    bars: Some(open | close),
                }
            }
            _ => LambdaParams::default(),
        };
        let ret = self.parse_ret_type(scope)?;
        if ret.is_some()
            && let Some(token!(TokenInfo::ArgSep)) = self.peek()?
        {
            self.advance();
        }
        Ok(DoHead {
            binders,
            params,
            ret,
        })
    }

    pub(super) fn parse_do_block(&mut self, scope: &mut Scope, ctx: StmtContext) -> Result<Expr> {
        let do_span = self.expect(scope, &[ExpectKind::Keyword(Keyword::Do)])?;
        let DoHead {
            binders,
            params,
            ret,
        } = self.parse_do_params(scope)?;
        match self.peek()? {
            Some(token!(TokenInfo::Indent)) if ctx.allows_trailing() => {
                self.advance();
                let function = Function {
                    params: params.items,
                    input: params.implicits.input,
                    output: params.implicits.output,
                    ret,
                    bars: params.bars,
                    stub_span: None,
                    body: self.parse_block_through_dedent(scope)?,
                };
                Ok(Expr::Lambda {
                    func: Box::new(function),
                    binders,
                    do_span: Some(do_span),
                })
            }
            _ => Ok(Expr::Lambda {
                func: Box::new(Function {
                    params: params.items,
                    input: params.implicits.input,
                    output: params.implicits.output,
                    ret,
                    bars: params.bars,
                    stub_span: None,
                    body: Block {
                        check: None,
                        stmts: vec![if ctx.allows_trailing() {
                            self.parse_stmt(scope, ctx)?
                        } else {
                            Stmt::Prim(self.parse_cmd(scope, ctx)?)
                        }],
                        vars: Default::default(),
                        repl: None,
                    },
                }),
                binders,
                do_span: Some(do_span),
            }),
        }
    }

    pub(super) fn parse_decorators(&mut self, scope: &mut Scope) -> Result<Vec<Decorator>> {
        let mut decorators = Vec::new();
        while let Some(token!(TokenInfo::DecoratorOpen)) = self.peek()? {
            let open_span = self.expect(scope, &[ExpectKind::DecoratorOpen])?;
            let first = decorators.len();
            self.with_mode(lex::Mode::FullExpr, |this| {
                let close_span = loop {
                    if let Some(token!(TokenInfo::RightBracket)) = this.peek()? {
                        break this.advance();
                    }
                    match this.peek()? {
                        None => {
                            break this.expect_matching(scope, ExpectKind::RightBracket, open_span);
                        }
                        // Each decorator is written out, for the checker and the doc
                        // extractor
                        Some(
                            token @ token!(
                                TokenInfo::Ellipsis
                                    | TokenInfo::Keyword(Keyword::For | Keyword::If)
                            ),
                        ) => {
                            this.advance();
                            return Err(this.syntax_error(
                                scope,
                                Some(token),
                                "a decorator can't be a spread or a `for` or `if` element",
                            ));
                        }
                        _ => {}
                    }
                    let expr = this.parse_expr(scope, ExprMode::Full)?;
                    let comma_span = this.consume_comma()?;
                    decorators.push(Decorator {
                        open_span: None,
                        expr,
                        comma_span,
                        close_span: None,
                    });
                    if comma_span.is_none() {
                        break this.expect_matching(scope, ExpectKind::RightBracket, open_span);
                    }
                };
                match &mut decorators[first..] {
                    [] => {
                        this.fail = true;
                        this.diags.push(SyntaxDiag::new(
                            open_span | close_span,
                            "expected a decorator",
                        ));
                    }
                    [only] => {
                        only.open_span = Some(open_span);
                        only.close_span = Some(close_span);
                    }
                    [first, .., last] => {
                        first.open_span = Some(open_span);
                        last.close_span = Some(close_span);
                    }
                }
                Ok(())
            })?;
            self.expect(scope, &[ExpectKind::StmtSep])?;
        }
        Ok(decorators)
    }

    /// Reject decorators on an `@def`. An overload describes its implementation,
    /// which its decorators would be on, and has nothing of its own to decorate.
    fn overload_decorators(&mut self, decorators: &[Decorator], at_span: Option<Span>) {
        if let (Some(at_span), false) = (at_span, decorators.is_empty()) {
            self.fail = true;
            self.diags
                .push(SyntaxDiag::new(at_span, "an `@def` can't be decorated"));
        }
    }

    /// Parse a `def`, which has no body when it is type-only: marked with `@`, or a
    /// protocol member. In a protocol, `@` marks an overload of a member.
    ///
    /// A same-line body is in `ctx`, the context of the declaration.
    fn parse_def_common(
        &mut self,
        scope: &mut Scope,
        protocol: bool,
        at_span: Option<Span>,
        ctx: StmtContext,
    ) -> Result<DefCommon> {
        let def_span = self.expect(scope, &[ExpectKind::Keyword(Keyword::Def)])?;
        self.expect(scope, &[ExpectKind::ArgSep])?;
        let type_only = protocol || at_span.is_some();
        // A declaration names what it defines; nothing after `def` is read as
        // the keyword it spells, so a function may take the name of one.
        let (name_span, special) = match decay_ident!(self.next()?) {
            Some(token!(TokenInfo::LeftParen)) => {
                let span = self.expect(scope, &[ExpectKind::Ident])?;
                self.expect(scope, &[ExpectKind::RightParen])?;
                (span, Some(self.special_method(scope, span)?))
            }
            Some(token!(TokenInfo::Ident, span)) => (span, None),
            token => {
                return Err(self.syntax_error(scope, token, "expected function or special method"));
            }
        };
        let binders = self.parse_binders(scope)?;
        // The `do` ending vertical parameters
        let mut do_span = None;
        let (params, implicits) = match self.peek()? {
            Some(token!(TokenInfo::Indent)) => {
                let mode = if type_only {
                    PatMode::VertSig
                } else {
                    PatMode::VertFunc
                };
                let params = self.parse_pat_items(scope, mode)?;
                do_span = Some(self.expect(scope, &[ExpectKind::Keyword(Keyword::Do)])?);
                params
            }
            Some(token!(TokenInfo::LeftParen)) => {
                let left = self.advance();
                let _right = self.expect_matching(scope, ExpectKind::RightParen, left);
                // FIXME: include paren spans somewhere
                (vec![], Implicits::default())
            }
            _ if type_only => self.parse_pat_items(scope, PatMode::HorizSig)?,
            _ => self.parse_pat_items(scope, PatMode::HorizFunc)?,
        };
        // The return type follows the parameters, or the `do` ending vertical ones
        if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
            self.advance();
        }
        let ret = self.parse_ret_type(scope)?;
        if ret.is_some()
            && let Some(token!(TokenInfo::ArgSep)) = self.peek()?
        {
            self.advance();
        }
        let mut arrow_span = None;
        let (stub_span, body) = if type_only {
            match self.peek()? {
                None | Some(token!(TokenInfo::StmtSep | TokenInfo::Dedent)) => (
                    None,
                    Block {
                        check: None,
                        stmts: vec![],
                        vars: Default::default(),
                        repl: None,
                    },
                ),
                other => {
                    return Err(self.syntax_error(
                        scope,
                        other,
                        "a checker-only declaration has no body",
                    ));
                }
            }
        } else if let Some(body) = self.parse_def_inline(scope, do_span, &mut arrow_span, ctx)? {
            (None, body)
        } else {
            // A comment line before the body leaves only its newline
            while let Some(token!(TokenInfo::StmtSep)) = self.peek()? {
                self.advance();
            }
            if let Some(token!(TokenInfo::Ellipsis, span)) = self.peek()? {
                self.advance();
                while let Some(token!(TokenInfo::StmtSep)) = self.peek()? {
                    self.advance();
                }
                match self.peek()? {
                    Some(token!(TokenInfo::Dedent)) => {
                        self.advance();
                    }
                    other => {
                        return Err(self.syntax_error(
                            scope,
                            other,
                            "`...` must be the sole statement in a stub function body",
                        ));
                    }
                }
                (
                    Some(span),
                    Block {
                        check: None,
                        stmts: vec![],
                        vars: Default::default(),
                        repl: None,
                    },
                )
            } else {
                (None, self.parse_block_through_dedent(scope)?)
            }
        };
        Ok(DefCommon {
            def_span,
            at_span,
            name_span,
            special,
            binders,
            arrow_span,
            do_span,
            func: Function {
                params,
                input: implicits.input,
                output: implicits.output,
                ret,
                bars: None,
                stub_span,
                body,
            },
        })
    }

    pub(super) fn parse_def(
        &mut self,
        scope: &mut Scope,
        pub_span: Option<Span>,
        decorators: Vec<Decorator>,
        at_span: Option<Span>,
        ctx: StmtContext,
    ) -> Result<Def> {
        let DefCommon {
            def_span,
            at_span,
            name_span,
            special,
            binders,
            arrow_span,
            do_span,
            func,
        } = self.parse_def_common(scope, false, at_span, ctx)?;
        self.overload_decorators(&decorators, at_span);

        if special.is_some() {
            self.fail = true;
            self.diags.push(SpecialMethodOutsideClass(name_span));
        }

        Ok(Def {
            def_span,
            decorators,
            at_span,
            ident: Ident::new(name_span),
            binders,
            func,
            arrow_span,
            do_span,
            pub_span,
            node: None,
        })
    }

    pub(super) fn parse_method(
        &mut self,
        scope: &mut Scope,
        pub_span: Option<Span>,
        decorators: Vec<Decorator>,
        protocol: bool,
        at_span: Option<Span>,
    ) -> Result<Method> {
        let DefCommon {
            def_span,
            at_span,
            name_span,
            special,
            binders,
            arrow_span,
            do_span,
            func,
        } = self.parse_def_common(scope, protocol, at_span, StmtContext::Block)?;
        self.overload_decorators(&decorators, at_span);
        Ok(Method {
            def_span,
            decorators,
            at_span,
            type_only: protocol || at_span.is_some(),
            name_span,
            special,
            scope: MemberScope::Instance,
            node: None,
            private_sym: None,
            binders,
            func,
            arrow_span,
            do_span,
            pub_span,
        })
    }

    /// Parse a `def`'s same-line body, if it has one: after `=>` following
    /// horizontal parameters, or directly after `do_span`, the `do` ending
    /// vertical ones. Otherwise, consume the `Indent` opening its block.
    fn parse_def_inline(
        &mut self,
        scope: &mut Scope,
        do_span: Option<Span>,
        arrow_span: &mut Option<Span>,
        ctx: StmtContext,
    ) -> Result<Option<Block>> {
        match (self.peek()?, do_span) {
            (Some(token!(TokenInfo::Indent)), _) => {
                self.advance();
                Ok(None)
            }
            (Some(token!(TokenInfo::FatArrow)), None) => {
                let arrow = self.consume();
                *arrow_span = Some(arrow.span);
                Ok(Some(self.parse_inline_body(scope, &StmtBody, &arrow, ctx)?))
            }
            (token @ Some(token!(TokenInfo::FatArrow)), Some(_)) => Err(self.syntax_error(
                scope,
                token,
                "a body on the same line follows `do` directly, without `=>`",
            )),
            (None | Some(token!(TokenInfo::StmtSep | TokenInfo::Dedent)), Some(span)) => Err(self
                .syntax_error(
                    scope,
                    Some(Token {
                        info: TokenInfo::Keyword(Keyword::Do),
                        span,
                    }),
                    "`do` needs a body on the same line or in an indented block",
                )),
            (_, Some(_)) => Ok(Some(Block {
                check: None,
                stmts: vec![self.parse_stmt(scope, ctx)?],
                vars: Default::default(),
                repl: None,
            })),
            (_, None) => {
                self.expect(scope, &[ExpectKind::Indent, ExpectKind::FatArrow])?;
                Ok(None)
            }
        }
    }
}

/// What a function and a method declaration share
struct DefCommon {
    def_span: Span,
    at_span: Option<Span>,
    name_span: Span,
    special: Option<SpecialMethod>,
    binders: Option<Box<Binders>>,
    arrow_span: Option<Span>,
    /// The `do` ending vertical parameters
    do_span: Option<Span>,
    func: Function,
}
