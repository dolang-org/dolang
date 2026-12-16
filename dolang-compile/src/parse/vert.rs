use super::{
    ExprMode, Parser, Result, Scope,
    cmd::StmtContext,
    cmd::UnquotedMode,
    diag::{ImplicitDelimitedConcat, SyntaxDiag},
    stmt::{BodyMode, arm_expected_inline, lead_name},
    stream::ExpectKind,
};
use crate::{
    ast::{Arg, ArrayElem, DictElem, Expr, ExprBody, For, Key, Pair, Single, visit::Node},
    lex::{Keyword, Op, Token, TokenInfo},
    source::Span,
};

/// Bodies are runs of vertical arguments, bin-packed or not
struct VertBody {
    bin_pack: bool,
}

impl BodyMode for VertBody {
    type Body = ExprBody<Arg>;

    fn parse_body(&self, parser: &mut Parser<'_>, scope: &mut Scope) -> Result<ExprBody<Arg>> {
        parser.parse_cmd_vert_body(scope, self.bin_pack)
    }

    fn parse_inline(
        &self,
        parser: &mut Parser<'_>,
        scope: &mut Scope,
        lead: &Token,
        ctx: StmtContext,
    ) -> Result<ExprBody<Arg>> {
        // A nested `for`, `if` or `match` after `=>` is a single element, so
        // it needs no bin-packing
        if lead.info == TokenInfo::FatArrow {
            match parser.peek()? {
                Some(token!(TokenInfo::Keyword(Keyword::For))) => {
                    let node = parser.parse_for_with(scope, self, ctx)?;
                    return Ok(ExprBody {
                        elems: vec![Arg::For(node)],
                        vars: Vec::new(),
                    });
                }
                Some(token!(TokenInfo::Keyword(Keyword::Match))) => {
                    let node = parser.parse_match_with(scope, self)?;
                    return Ok(ExprBody {
                        elems: vec![Arg::Match(node)],
                        vars: Vec::new(),
                    });
                }
                Some(token!(TokenInfo::Keyword(Keyword::If), span)) => {
                    if !ctx.continues() {
                        parser.fail = true;
                        parser.diags.push(SyntaxDiag::new(
                            span,
                            "same-line items can't hold `if` here, since the lines after them \
                             would be ambiguous; put the items in an indented block",
                        ));
                    }
                    let node = parser.parse_if_with(scope, self, ctx)?;
                    return Ok(ExprBody {
                        elems: vec![Arg::If(node)],
                        vars: Vec::new(),
                    });
                }
                _ => {}
            }
        }
        if !self.bin_pack {
            // Only a context that bin-packs items can take a line of them
            let msg = if lead.info == TokenInfo::FatArrow {
                "`=>` needs a context that allows bin-packing, or a `for`, `if` or `match` after it; \
                 drop it and put the items in an indented block"
            } else {
                "`else` takes same-line items only where bin-packing is allowed; put the items in \
                 an indented block under `else`"
            };
            return Err(parser.syntax_error(scope, Some(lead.clone()), msg));
        }
        parser.parse_vert_inline(scope, lead)
    }

    fn inline_noun(&self) -> (&'static str, &'static str) {
        ("its items", "items")
    }

    fn arm_expected(&self, group: bool) -> &'static str {
        match (self.bin_pack, group) {
            (true, _) => arm_expected_inline(group),
            (false, true) => "expected `do` or `if` after an arm's `|` group",
            (false, false) => "expected `if` or an indented block after an arm's pattern",
        }
    }
}

impl Parser<'_> {
    /// Parse same-line items after `lead`, a `=>` or `else`, and its
    /// separator: one line of bin-packed positional items
    fn parse_vert_inline(&mut self, scope: &mut Scope, lead: &Token) -> Result<ExprBody<Arg>> {
        use self::Op;
        use TokenInfo::*;

        let mut elems = Vec::new();
        if let Some(token!(Op(Op::Minus))) = self.peek()? {
            let minus_span = self.advance();
            if let Some(token!(ArgSep)) = self.peek()? {
                let token = Token {
                    info: Op(Op::Minus),
                    span: minus_span,
                };
                return Err(self.syntax_error(scope, Some(token), "a `-` item heads its own line"));
            }
            elems.push(Arg::Pos(Single {
                expr: self.parse_implicit_concat(
                    scope,
                    Some(Expr::Literal(minus_span)),
                    UnquotedMode::Shell,
                )?,
                delim_span: None,
            }));
        }
        self.parse_vert_line_args(scope, &mut elems)?;
        if let Some(token!(Indent)) = self.peek()? {
            let name = lead_name(lead);
            return Err(self.syntax_error(
                scope,
                Some(lead.clone()),
                format!("`{name}` takes its items on the same line"),
            ));
        }
        Ok(ExprBody {
            elems,
            vars: Vec::new(),
        })
    }

    /// Parse the value of a line item. `UnquotedMode::DashData` is a dash
    /// item's value, which may be a dynamic key, and `UnquotedMode::KeyData`
    /// a key item's; a text-like value in either may continue onto later
    /// lines.
    fn parse_cmd_vert_item_expr(&mut self, scope: &mut Scope, mode: UnquotedMode) -> Result<Expr> {
        use self::Keyword;
        use self::Op;
        use TokenInfo::*;
        match self.peek()? {
            Some(token!(expr_start!())) => {
                let delimited = matches!(
                    self.peek()?,
                    Some(token!(
                        LeftParen | LeftBracket | LeftBrace | DQuote | RawQuote | BQuote | TQuote
                    ))
                );
                let expr = self.parse_expr(scope, ExprMode::Shell)?;
                if let UnquotedMode::DashData(column) = mode
                    && let Some(token!(Colon)) = self.peek()?
                {
                    let colon_span = self.advance();
                    self.expect(scope, &[ExpectKind::ArgSep])?;
                    // The dict's further items line up with this one, at the
                    // dash item's content column
                    self.add_indent(column);
                    let arg = Arg::DynamicKey(Pair {
                        key: expr,
                        value: self.parse_cmd_vert_item_expr(
                            scope,
                            UnquotedMode::KeyData { bin_pack: false },
                        )?,
                        colon_span: Some(colon_span),
                        delim_span: None,
                    });
                    // Parse any trailer
                    self.parse_data(scope, vec![arg], false)
                } else {
                    // Whitespace, which ends the value or joins it to text
                    let mut ws: Option<Span> = None;
                    while let Some(token!(ArgSep, span)) = self.peek()? {
                        self.advance();
                        ws = Some(ws.map_or(span, |ws| ws | span));
                    }
                    let token = self.peek()?;
                    let line_end = matches!(token, None | Some(token!(StmtSep | Indent | Dedent)));
                    if line_end && !mode.folds_at(&token) {
                        Ok(expr)
                    } else if delimited {
                        // A delimited value is the whole value: anything joined
                        // to it, by whitespace or a fold, is an error. The
                        // trailer is text, parsed only to recover.
                        let trailer = self.parse_implicit_concat(scope, None, mode)?;
                        let span = match &trailer {
                            Expr::Concat { exprs, .. } => exprs
                                .iter()
                                .filter(|expr| !matches!(expr, Expr::Fold(..)))
                                .map(Node::span)
                                .reduce(|a, b| a | b),
                            other => Some(other.span()),
                        };
                        self.fail = true;
                        self.diags.push(ImplicitDelimitedConcat {
                            span: span.unwrap_or_else(|| trailer.span()),
                            insert: expr.span(),
                        });
                        Ok(expr)
                    } else {
                        // A constant starts text, keeping its verbatim spelling
                        let head = match ws {
                            Some(ws) if !line_end => Expr::Concat {
                                exprs: vec![expr, Expr::Literal(ws)],
                                delim_span: None,
                                verbatim: true,
                            },
                            _ => expr,
                        };
                        self.parse_implicit_concat(scope, Some(head), mode)
                    }
                }
            }
            Some(token!(Keyword(Keyword::Do))) => self.parse_cmd_or_expr(scope, StmtContext::Block),
            Some(token!(Dollar)) => {
                let span = self.advance();
                match self.peek()? {
                    Some(token!(ArgSep)) => {
                        self.advance();
                        let expr = self.parse_cmd_or_expr(scope, StmtContext::Block)?;
                        Ok(Self::dollar_group(expr, span))
                    }
                    Some(token!(Indent)) => {
                        self.advance();
                        let expr = self.parse_data(scope, vec![], true)?;
                        Ok(Self::dollar_group(expr, span))
                    }
                    _ => {
                        let expr = self.parse_expr(scope, ExprMode::Compact)?;
                        let expr = Self::dollar_group(expr, span);
                        match self.peek()? {
                            token @ (None | Some(token!(StmtSep | Indent | Dedent)))
                                if !mode.folds_at(&token) =>
                            {
                                Ok(expr)
                            }
                            _ => self.parse_implicit_concat(scope, Some(expr), mode),
                        }
                    }
                }
            }
            Some(
                token!(
                    TokenInfo::Op(Op::Bar | Op::Gt)
                        | TokenInfo::RBar
                        | TokenInfo::RGt
                        | TokenInfo::TBar
                        | TokenInfo::TGt
                ),
            ) => {
                let (kind, fold) = self.heredoc_kind()?;
                let open_span = self.advance();
                let (intro_span, strip) = self.parse_heredoc_intro(open_span)?;
                if let Some(token!(Indent)) = self.peek()? {
                    self.advance();
                    self.parse_heredoc(scope, intro_span, strip, kind, fold)
                } else {
                    self.parse_implicit_concat(
                        scope,
                        Some(Expr::Literal(intro_span)),
                        UnquotedMode::Data,
                    )
                }
            }
            _ => self.parse_implicit_concat(scope, None, mode),
        }
    }

    /// Parse an indented run of vertical arguments through its closing `Dedent`.
    ///
    /// The opening `Indent` has already been consumed by the caller.
    fn parse_cmd_vert_body(&mut self, scope: &mut Scope, bin_pack: bool) -> Result<ExprBody<Arg>> {
        use TokenInfo::*;
        let mut dedents = 1;

        let mut elems = Vec::new();
        loop {
            let res = (|| -> Result<bool> {
                match self.peek()? {
                    None | Some(token!(Dedent)) => return Ok(true),
                    token @ Some(token!(Indent)) => {
                        dedents += 1;
                        return Err(self.syntax_error(
                            scope,
                            token,
                            "unexpected indent in vertical data",
                        ));
                    }
                    Some(token!(StmtSep)) => {
                        self.advance();
                    }
                    _ => self.parse_cmd_vert_arg(scope, &mut elems, bin_pack)?,
                }
                Ok(false)
            })();
            match res {
                Ok(true) => break,
                Ok(false) => continue,
                Err(_) => {
                    self.resync_eol()?;
                }
            }
        }
        for _ in 0..dedents {
            self.expect(scope, &[ExpectKind::Dedent])?;
        }
        Ok(ExprBody {
            elems,
            vars: Vec::new(),
        })
    }

    fn parse_cmd_vert_dynamic_or_pos(
        &mut self,
        scope: &mut Scope,
        args: &mut Vec<Arg>,
        key: Expr,
        bin_pack: bool,
    ) -> Result<()> {
        if let Some(token!(TokenInfo::Colon)) = self.peek()? {
            let colon_span = self.advance();
            let value = if let Some(token!(TokenInfo::Indent)) = self.peek()? {
                self.advance();
                self.parse_data(scope, vec![], false)?
            } else {
                self.expect(scope, &[ExpectKind::ArgSep])?;
                self.parse_cmd_vert_item_expr(scope, UnquotedMode::KeyData { bin_pack })?
            };
            args.push(Arg::DynamicKey(Pair {
                key,
                value,
                colon_span: Some(colon_span),
                delim_span: None,
            }));
        } else {
            let expr = self.parse_implicit_concat(scope, Some(key), UnquotedMode::Shell)?;
            args.push(Self::positional_arg(expr));
            self.parse_vert_line_args(scope, args)?;
        }
        Ok(())
    }

    fn parse_cmd_vert_arg(
        &mut self,
        scope: &mut Scope,
        args: &mut Vec<Arg>,
        bin_pack: bool,
    ) -> Result<()> {
        use self::{Key, Keyword, Op};
        use TokenInfo::*;

        match self.peek()? {
            Some(token!(Op(Op::Minus))) => {
                let minus_span = self.advance();
                if let Some(token!(ArgSep)) = self.peek()? {
                    args.push(self.parse_cmd_vert_dash_arg(scope, minus_span)?);
                } else {
                    args.push(Arg::Pos(Single {
                        expr: self.parse_implicit_concat(
                            scope,
                            Some(Expr::Literal(minus_span)),
                            UnquotedMode::Shell,
                        )?,
                        delim_span: None,
                    }));
                    self.parse_vert_line_args(scope, args)?;
                }
                Ok(())
            }
            Some(token!(Key)) => {
                let span = self.advance();
                match self.peek()? {
                    Some(token!(Indent)) => {
                        self.advance();
                        args.push(Arg::Key(Key {
                            key_span: span,
                            colon_span: span.after_right_char(),
                            expr: self.parse_data(scope, vec![], false)?,
                            delim_span: None,
                        }));
                    }
                    Some(token!(ArgSep)) => {
                        self.advance();
                        let expr = if let Some(token!(Keyword(Keyword::Do))) = self.peek()? {
                            self.parse_do_block(scope, StmtContext::Block)?
                        } else {
                            self.parse_cmd_vert_item_expr(
                                scope,
                                UnquotedMode::KeyData { bin_pack },
                            )?
                        };
                        args.push(Arg::Key(Key {
                            key_span: span,
                            colon_span: span.after_right_char(),
                            expr,
                            delim_span: None,
                        }));
                    }
                    // Not a key item after all: nothing separates the colon
                    // from what follows it, so this is one token that happens
                    // to contain a colon, as in a `https://...` URL. The same
                    // fallback the non-vertical argument parser makes, and the
                    // same one the `-` case above makes for a bare `-`.
                    _ => {
                        args.push(Arg::Pos(Single {
                            expr: self.parse_implicit_concat(
                                scope,
                                Some(Expr::Concat {
                                    exprs: vec![Expr::Literal(span | span.after_right_char())],
                                    delim_span: None,
                                    verbatim: true,
                                }),
                                UnquotedMode::Shell,
                            )?,
                            delim_span: None,
                        }));
                        self.parse_vert_line_args(scope, args)?;
                    }
                }
                Ok(())
            }
            Some(token!(DittoKey)) => {
                let span = self.advance();
                args.push(Arg::Key(Self::ditto_key(span, None)));
                Ok(())
            }
            Some(token!(Ellipsis)) => {
                let ellipsis_span = self.advance();
                let expr = self.parse_expr(scope, ExprMode::Compact)?;
                let expr = self.compact_range(scope, expr)?;
                args.push(Arg::Expand(Self::expansion(expr, ellipsis_span, None)));
                Ok(())
            }
            Some(token!(Keyword(Keyword::If))) => {
                args.push(Arg::If(self.parse_if_with(
                    scope,
                    &VertBody { bin_pack },
                    StmtContext::Block,
                )?));
                Ok(())
            }
            Some(token!(Keyword(Keyword::For))) => {
                args.push(Arg::For(self.parse_for_with(
                    scope,
                    &VertBody { bin_pack },
                    StmtContext::Block,
                )?));
                Ok(())
            }
            Some(token!(Keyword(Keyword::Match))) => {
                args.push(Arg::Match(
                    self.parse_match_with(scope, &VertBody { bin_pack })?,
                ));
                Ok(())
            }
            Some(token!(expr_start!())) => {
                let key = self.parse_expr(scope, ExprMode::Shell)?;
                self.parse_cmd_vert_dynamic_or_pos(scope, args, key, bin_pack)
            }
            Some(token!(Dollar)) => {
                let span = self.advance();
                match self.peek()? {
                    Some(token!(ArgSep)) => {
                        self.advance();
                        let expr = self.parse_cmd_or_expr(scope, StmtContext::Block)?;
                        args.push(Self::positional_arg(Self::dollar_group(expr, span)));
                        return Ok(());
                    }
                    Some(token!(Indent)) => {
                        self.advance();
                        let expr = self.parse_data(scope, vec![], true)?;
                        args.push(Self::positional_arg(Self::dollar_group(expr, span)));
                        return Ok(());
                    }
                    _ => (),
                }
                let expr = self.parse_expr(scope, ExprMode::Compact)?;
                let key = Self::dollar_group(expr, span);
                self.parse_cmd_vert_dynamic_or_pos(scope, args, key, bin_pack)
            }
            Some(token!(Keyword(Keyword::Do))) => {
                let expr = self.parse_do_block(scope, StmtContext::Block)?;
                args.push(Self::positional_arg(expr));
                Ok(())
            }
            other => {
                if bin_pack {
                    self.parse_vert_line_args(scope, args)
                } else {
                    Err(self.syntax_error(
                        scope,
                        other,
                        "expected `-` item, key item, or `do` block",
                    ))
                }
            }
        }
    }

    fn parse_cmd_vert_dash_arg(&mut self, scope: &mut Scope<'_>, minus_span: Span) -> Result<Arg> {
        let sep = self.expect(scope, &[ExpectKind::ArgSep])?;
        self.add_indent(sep.end);
        let depth = self.indent_depth();
        match self.parse_cmd_vert_dash_body(scope, minus_span, sep) {
            Ok(arg) => Ok(arg),
            Err(_) => {
                // Discard the item through the end of its indentation
                self.resync_indent(depth);
                Ok(Arg::Pos(Single {
                    expr: Expr::Error,
                    delim_span: Some(minus_span),
                }))
            }
        }
    }

    /// The item's indentation has already been added.
    fn parse_cmd_vert_dash_body(
        &mut self,
        scope: &mut Scope<'_>,
        minus_span: Span,
        sep: Span,
    ) -> Result<Arg> {
        use self::{Key, Op};
        use TokenInfo::*;
        let expr = match self.peek()? {
            Some(token!(Op(Op::Minus))) => {
                let inner_span = self.advance();
                // Decide if this is actually a sub-list
                match self.peek()? {
                    Some(token!(ArgSep)) => {
                        // Yep
                        let args = vec![self.parse_cmd_vert_dash_arg(scope, inner_span)?];
                        let expr = self.parse_data(scope, args, false)?;
                        // This consumed remainder of this indentation scope, so exit early
                        return Ok(Arg::Pos(Single {
                            expr,
                            delim_span: Some(minus_span),
                        }));
                    }
                    _ => {
                        // Nevermind
                        self.parse_implicit_concat(
                            scope,
                            Some(Expr::Literal(inner_span)),
                            UnquotedMode::Data,
                        )?
                    }
                }
            }
            Some(token!(Key)) => {
                let span = self.advance();
                match self.peek()? {
                    Some(token!(Indent)) => {
                        // Starting a dict and then immediately defining a vertical data value for the
                        // key
                        self.advance();
                        let arg = Arg::Key(Key {
                            key_span: span,
                            colon_span: span.after_right_char(),
                            expr: self.parse_data(scope, vec![], false)?,
                            delim_span: None,
                        });
                        // Parse any trailer
                        let expr = self.parse_data(scope, vec![arg], false)?;
                        // This consumed remainder of this indentation scope, so exit early
                        return Ok(Arg::Pos(Single {
                            expr,
                            delim_span: Some(minus_span),
                        }));
                    }
                    Some(token!(ArgSep)) => {
                        self.advance();
                        // Parse first item on this line
                        let arg = Arg::Key(Key {
                            expr: self.parse_cmd_vert_item_expr(
                                scope,
                                UnquotedMode::KeyData { bin_pack: false },
                            )?,
                            key_span: span,
                            colon_span: span.after_right_char(),
                            delim_span: None,
                        });
                        // Parse any trailer
                        let expr = self.parse_data(scope, vec![arg], false)?;
                        // This consumed remainder of this indentation scope, so exit early
                        return Ok(Arg::Pos(Single {
                            expr,
                            delim_span: Some(minus_span),
                        }));
                    }
                    _ => self.parse_implicit_concat(
                        scope,
                        Some(Expr::Literal(span | span.after_right_char())),
                        UnquotedMode::Data,
                    )?,
                }
            }
            _ => self.parse_cmd_vert_item_expr(scope, UnquotedMode::DashData(sep.end))?,
        };
        self.expect(scope, &[ExpectKind::Dedent])?;
        Ok(Arg::Pos(Single {
            expr,
            delim_span: Some(minus_span),
        }))
    }

    pub(super) fn parse_cmd_vert_args(
        &mut self,
        scope: &mut Scope,
        args: &mut Vec<Arg>,
        bin_pack: bool,
    ) -> Result<()> {
        use TokenInfo::*;
        let mut dedents = 1;

        loop {
            let res = (|| -> Result<bool> {
                match self.peek()? {
                    None | Some(token!(Dedent)) => return Ok(true),
                    token @ Some(token!(Indent)) => {
                        dedents += 1;
                        return Err(self.syntax_error(
                            scope,
                            token,
                            "unexpected indent in vertical data",
                        ));
                    }
                    Some(token!(StmtSep)) => {
                        self.advance();
                    }
                    _ => self.parse_cmd_vert_arg(scope, args, bin_pack)?,
                }
                Ok(false)
            })();
            match res {
                Ok(true) => break,
                Ok(false) => continue,
                Err(_) => {
                    self.resync_eol()?;
                }
            }
        }

        for _ in 0..dedents {
            self.expect(scope, &[ExpectKind::Dedent, ExpectKind::End])?;
        }

        Ok(())
    }

    pub(super) fn parse_data(
        &mut self,
        scope: &mut Scope,
        mut args: Vec<Arg>,
        bin_pack: bool,
    ) -> Result<Expr> {
        self.parse_cmd_vert_args(scope, &mut args, bin_pack)?;

        // Decide what to emit by recursively analyzing the args
        if Self::args_have_key(&args) {
            // Has keys somewhere, build a dict
            Ok(Expr::Dict {
                elems: args.into_iter().map(Self::arg_to_dict_elem).collect(),
                brace_span: None,
            })
        } else {
            // All positional (or for-loops that only contain positional), build an array
            Ok(Expr::Array {
                elems: args.into_iter().map(Self::arg_to_array_elem).collect(),
                bracket_span: None,
            })
        }
    }

    /// Report each key in a call's vertical arguments that isn't an
    /// identifier, looking through `for`, `if` and `match`. Such a key, as in
    /// `"a-b": 1`, makes a dict item in vertical data, but a key argument is
    /// named by an identifier.
    pub(super) fn reject_dynamic_keys(&mut self, args: &[Arg]) {
        for arg in args {
            match arg {
                Arg::Pos(..) | Arg::Expand(..) | Arg::Key(..) => {}
                Arg::DynamicKey(Pair { key, .. }) => {
                    self.fail = true;
                    self.diags.push(SyntaxDiag::new(
                        key.span(),
                        "a key argument is named by an identifier; for a dict with this key, \
                         pass vertical data after `$`",
                    ));
                }
                Arg::For(For { body, .. }) => self.reject_dynamic_keys(&body.elems),
                Arg::If(node) => {
                    self.reject_dynamic_keys(&node.tbranch.body.elems);
                    for (branch, _) in &node.elif_branches {
                        self.reject_dynamic_keys(&branch.body.elems);
                    }
                    if let Some((body, _)) = &node.else_branch {
                        self.reject_dynamic_keys(&body.elems);
                    }
                }
                Arg::Match(node) => {
                    for body in node.branches() {
                        self.reject_dynamic_keys(&body.elems);
                    }
                }
            }
        }
    }

    /// Whether `args` have a key, looking through `for`, `if` and `match`
    pub(super) fn args_have_key(args: &[Arg]) -> bool {
        for arg in args {
            match arg {
                Arg::Pos(..) | Arg::Expand { .. } => continue, // array elements
                Arg::Key(Key { .. }) | Arg::DynamicKey { .. } => return true, // dict elements
                Arg::For(For { body, .. }) => {
                    // Recursively analyze the for-body
                    if Self::args_have_key(&body.elems) {
                        return true;
                    }
                }
                Arg::If(node) => {
                    // Check first if branch
                    if Self::args_have_key(&node.tbranch.body.elems) {
                        return true;
                    }

                    // Check elif branches
                    for (elif_branch, _) in &node.elif_branches {
                        if Self::args_have_key(&elif_branch.body.elems) {
                            return true;
                        }
                    }

                    // Check final else branch
                    if let Some((else_body, _)) = &node.else_branch
                        && Self::args_have_key(&else_body.elems)
                    {
                        return true;
                    }
                }
                Arg::Match(node) => {
                    if node.branches().any(|body| Self::args_have_key(&body.elems)) {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(super) fn arg_to_array_elem(arg: Arg) -> ArrayElem {
        match arg {
            Arg::Pos(single) => ArrayElem::Single(single),
            Arg::Expand(expand) => ArrayElem::Expand(expand),
            Arg::If(node) => {
                ArrayElem::If(node.map(&mut |body| body.map(&mut Self::arg_to_array_elem)))
            }
            Arg::For(node) => {
                ArrayElem::For(node.map(&mut |body| body.map(&mut Self::arg_to_array_elem)))
            }
            Arg::Match(node) => {
                ArrayElem::Match(node.map(&mut |body| body.map(&mut Self::arg_to_array_elem)))
            }
            _ => unreachable!("Unexpected arg type in array conversion"),
        }
    }

    fn arg_to_dict_elem(arg: Arg) -> DictElem {
        match arg {
            Arg::Pos(single) => DictElem::Single(single),
            Arg::Key(node) => DictElem::Key(node),
            Arg::DynamicKey(node) => DictElem::Pair(node),
            Arg::Expand(node) => DictElem::Expand(node),
            Arg::If(node) => {
                DictElem::If(node.map(&mut |body| body.map(&mut Self::arg_to_dict_elem)))
            }
            Arg::For(node) => {
                DictElem::For(node.map(&mut |body| body.map(&mut Self::arg_to_dict_elem)))
            }
            Arg::Match(node) => {
                DictElem::Match(node.map(&mut |body| body.map(&mut Self::arg_to_dict_elem)))
            }
        }
    }
}
