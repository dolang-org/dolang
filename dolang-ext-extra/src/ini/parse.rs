use std::{borrow::Cow, collections::HashSet};

use crate::ini::{
    dialect::{
        Continuation, Dialect, DialectRules, Quoting, ends_with_unescaped_backslash, is_hspace,
        validate_key, validate_section_name,
    },
    lex::{LexError, Lexer, Mode, Token, TokenKind},
};

/// Parsed INI entry value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IniValue {
    Str(String),
    Bool(bool),
}

/// Parsed INI item (entry or comment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IniItem {
    Entry { key: String, value: IniValue },
    Comment(String),
}

/// Parsed INI section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IniSection {
    pub(crate) name: String,
    pub(crate) subsection: Option<String>,
    pub(crate) items: Vec<IniItem>,
}

/// Parsed INI document IR, shared by `decode` and `parse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IniDoc {
    pub(crate) preamble: Vec<IniItem>,
    pub(crate) sections: Vec<IniSection>,
}

/// Kind of parse error exposed via `ini.ParseError.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParseErrorKind {
    Syntax,
    Eof,
    InvalidSection,
    InvalidKey,
    DuplicateSection,
    DuplicateKey,
}

/// Parse failure with 1-based line and character column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParseFault {
    pub(crate) kind: ParseErrorKind,
    pub(crate) line: usize,
    pub(crate) col: usize,
    pub(crate) message: String,
}

impl From<LexError> for ParseFault {
    fn from(err: LexError) -> Self {
        Self {
            kind: if err.is_eof {
                ParseErrorKind::Eof
            } else {
                ParseErrorKind::Syntax
            },
            line: err.line,
            col: err.col,
            message: err.message,
        }
    }
}

/// Single-token-lookahead recursive-descent parser driving [`Lexer`].
struct Parser<'a> {
    lexer: Lexer<'a>,
    peek: Option<Token<'a>>,
    dialect: Dialect,
    rules: &'static DialectRules,
    seen_sections: HashSet<String>,
    seen_keys: HashSet<String>,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, dialect: Dialect) -> Self {
        let rules = dialect.rules();
        Self {
            lexer: Lexer::new(src, rules),
            peek: None,
            dialect,
            rules,
            seen_sections: HashSet::new(),
            seen_keys: HashSet::new(),
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        debug_assert!(self.peek.is_none(), "mode changed with buffered lookahead");
        self.lexer.set_mode(mode);
    }

    fn unread(&mut self, tok: Token<'a>) {
        debug_assert!(self.peek.is_none(), "unread with buffered lookahead");
        self.peek = Some(tok);
        self.lexer.set_mode(Mode::LineStart);
    }

    fn peek(&mut self) -> Result<Token<'a>, ParseFault> {
        if let Some(ref tok) = self.peek {
            return Ok(tok.clone());
        }
        let tok = self.lexer.next_token()?;
        self.peek = Some(tok.clone());
        Ok(tok)
    }

    fn next(&mut self) -> Result<Token<'a>, ParseFault> {
        if let Some(tok) = self.peek.take() {
            return Ok(tok);
        }
        Ok(self.lexer.next_token()?)
    }

    fn parse_doc(&mut self) -> Result<IniDoc, ParseFault> {
        let mut doc = IniDoc {
            preamble: Vec::new(),
            sections: Vec::new(),
        };

        loop {
            let tok = self.peek()?;
            match tok.kind {
                TokenKind::Eof => {
                    self.next()?;
                    return Ok(doc);
                }
                TokenKind::Newline => {
                    self.next()?;
                }
                TokenKind::Comment(text) => {
                    self.next()?;
                    let item = IniItem::Comment(text.to_owned());
                    push_item(&mut doc, item);
                }
                TokenKind::LBracket => {
                    let section = self.parse_section_header()?;
                    doc.sections.push(section);
                }
                TokenKind::Key(_) => {
                    let current_section = doc.sections.last().map(|s| s.name.as_str());
                    let (entry, deferred_comments) = self.parse_entry(current_section)?;
                    push_item(&mut doc, entry);
                    for comment in deferred_comments {
                        push_item(&mut doc, comment);
                    }
                }
                _ => {
                    return Err(ParseFault {
                        kind: ParseErrorKind::Syntax,
                        line: tok.line,
                        col: tok.col,
                        message: "unexpected token at start of line".into(),
                    });
                }
            }
        }
    }

    fn parse_section_header(&mut self) -> Result<IniSection, ParseFault> {
        let lbracket = self.next()?;
        debug_assert_eq!(lbracket.kind, TokenKind::LBracket);

        self.set_mode(Mode::SectionHeader);
        let name_tok = self.next()?;
        let TokenKind::SectionName(name) = name_tok.kind else {
            unreachable!("SectionHeader mode only yields SectionName");
        };

        self.set_mode(Mode::AfterSection);
        let mut close = self.next()?;
        let mut subsection = None;
        if self.rules.subsections
            && let TokenKind::Subsection(sub) = close.kind
        {
            subsection = Some(sub.into_owned());
            close = self.next()?;
        }
        match close.kind {
            TokenKind::RBracket => {}
            TokenKind::Eof => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Eof,
                    line: close.line,
                    col: close.col,
                    message: "unclosed section header (expected ']')".into(),
                });
            }
            TokenKind::Newline => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: lbracket.line,
                    col: lbracket.col,
                    message: "unclosed section header (expected ']')".into(),
                });
            }
            _ => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: close.line,
                    col: close.col,
                    message: "expected ']' to close section header".into(),
                });
            }
        }

        if let Err(message) = validate_section_name(name, self.rules) {
            return Err(ParseFault {
                kind: ParseErrorKind::InvalidSection,
                line: name_tok.line,
                col: name_tok.col,
                message,
            });
        }

        if !self.rules.allow_duplicates {
            let folded = self.dialect.fold_section(name).into_owned();
            if !self.seen_sections.insert(folded) {
                return Err(ParseFault {
                    kind: ParseErrorKind::DuplicateSection,
                    line: name_tok.line,
                    col: name_tok.col,
                    message: format!("duplicate section {name:?}"),
                });
            }
            self.seen_keys.clear();
        }

        // Expect end of line (or optional inline comment if enabled) after `]`.
        let after = self.next()?;
        match after.kind {
            TokenKind::Newline | TokenKind::Eof => {}
            TokenKind::Comment(_) if self.rules.inline_comments => {
                // Consume trailing newline if present on next LineStart iteration.
            }
            _ => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: after.line,
                    col: after.col,
                    message: "unexpected token after section header".into(),
                });
            }
        }

        self.set_mode(Mode::LineStart);
        Ok(IniSection {
            name: name.to_owned(),
            subsection,
            items: Vec::new(),
        })
    }

    fn parse_entry(
        &mut self,
        current_section: Option<&str>,
    ) -> Result<(IniItem, Vec<IniItem>), ParseFault> {
        let key_tok = self.next()?;
        let key_indent = self.lexer.last_indent();
        let TokenKind::Key(key) = key_tok.kind else {
            unreachable!("parse_entry called without Key token");
        };

        if current_section.is_none() && !self.rules.allow_root_keys {
            return Err(ParseFault {
                kind: ParseErrorKind::Syntax,
                line: key_tok.line,
                col: key_tok.col,
                message: "key-value entry before any section header".into(),
            });
        }

        if let Err(message) = validate_key(key, self.rules) {
            return Err(ParseFault {
                kind: ParseErrorKind::InvalidKey,
                line: key_tok.line,
                col: key_tok.col,
                message,
            });
        }

        if !self.rules.allow_duplicates {
            let folded = self.dialect.fold_key(key).into_owned();
            if !self.seen_keys.insert(folded) {
                let message = match current_section {
                    Some(sec) => format!("duplicate key {key:?} in section {sec:?}"),
                    None => format!("duplicate key {key:?}"),
                };
                return Err(ParseFault {
                    kind: ParseErrorKind::DuplicateKey,
                    line: key_tok.line,
                    col: key_tok.col,
                    message,
                });
            }
        }

        self.set_mode(Mode::AfterKey);
        let delim = self.next()?;
        match delim.kind {
            TokenKind::Delimiter => {}
            TokenKind::Newline | TokenKind::Eof | TokenKind::Comment(_)
                if self.rules.bool_values =>
            {
                self.set_mode(Mode::LineStart);
                return Ok((
                    IniItem::Entry {
                        key: key.to_owned(),
                        value: IniValue::Bool(true),
                    },
                    Vec::new(),
                ));
            }
            TokenKind::Eof => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Eof,
                    line: delim.line,
                    col: delim.col,
                    message: expected_delimiter_msg(self.rules, key),
                });
            }
            TokenKind::Newline => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: key_tok.line,
                    col: key_tok.col,
                    message: expected_delimiter_msg(self.rules, key),
                });
            }
            _ => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: delim.line,
                    col: delim.col,
                    message: expected_delimiter_msg(self.rules, key),
                });
            }
        }

        self.set_mode(Mode::Value);
        let val_tok = self.next()?;
        let mut deferred_comments = Vec::new();
        let value = if self.rules.continuation == Continuation::Indented {
            let TokenKind::Value(first_raw) = val_tok.kind else {
                unreachable!("Value mode only yields Value for indented continuation dialects");
            };
            let first = apply_quoting(first_raw, self.rules.quoting);
            self.set_mode(Mode::LineStart);
            let next_tok = self.next()?;
            let mut cont_lines: Vec<(Option<&'a str>, &'a str)> = Vec::new();
            match next_tok.kind {
                TokenKind::Newline => {
                    self.set_mode(Mode::Continuation(key_indent));
                    let mut pending_blanks = 0usize;
                    loop {
                        let tok = self.next()?;
                        match tok.kind {
                            TokenKind::Newline => {
                                pending_blanks += 1;
                            }
                            TokenKind::Continuation { indent, text } => {
                                cont_lines.extend(std::iter::repeat_n((None, ""), pending_blanks));
                                pending_blanks = 0;
                                cont_lines.push((Some(indent), text));
                            }
                            TokenKind::Comment(text) if self.lexer.last_indent() > key_indent => {
                                deferred_comments.push(IniItem::Comment(text.to_owned()));
                            }
                            _ => {
                                self.unread(tok);
                                break;
                            }
                        }
                    }
                }
                _ => {
                    self.unread(next_tok);
                }
            }
            IniValue::Str(normalize_indented_value(&first, &cont_lines))
        } else if self.rules.continuation == Continuation::BackslashSkipComments {
            let TokenKind::Value(first_raw) = val_tok.kind else {
                unreachable!("Value mode only yields Value for systemd continuation dialects");
            };
            let mut buf = first_raw.into_owned();
            if ends_with_unescaped_backslash(&buf) {
                buf.pop();
                buf.push(' ');
                self.set_mode(Mode::LineStart);
                let next_tok = self.next()?;
                match next_tok.kind {
                    TokenKind::Newline => {
                        self.set_mode(Mode::BackslashContinuation);
                        loop {
                            let tok = self.next()?;
                            match tok.kind {
                                TokenKind::Comment(text) => {
                                    deferred_comments.push(IniItem::Comment(text.to_owned()));
                                }
                                TokenKind::ContinuationLine(raw) => {
                                    buf.push_str(raw);
                                    if ends_with_unescaped_backslash(&buf) {
                                        buf.pop();
                                        buf.push(' ');
                                    } else {
                                        break;
                                    }
                                }
                                TokenKind::Newline | TokenKind::Eof => {
                                    break;
                                }
                                _ => unreachable!("unexpected token in BackslashContinuation mode"),
                            }
                        }
                        self.set_mode(Mode::LineStart);
                    }
                    TokenKind::Eof => {
                        self.set_mode(Mode::LineStart);
                    }
                    _ => {
                        self.unread(next_tok);
                    }
                }
            } else {
                self.set_mode(Mode::LineStart);
            }
            let trimmed = buf.trim_end_matches(is_hspace).len();
            buf.truncate(trimmed);
            IniValue::Str(buf)
        } else {
            let value = match val_tok.kind {
                TokenKind::BoolValue(b) => IniValue::Bool(b),
                TokenKind::Value(raw_val) => {
                    IniValue::Str(apply_quoting(raw_val, self.rules.quoting))
                }
                _ => unreachable!("Value mode only yields Value or BoolValue"),
            };
            self.set_mode(Mode::LineStart);
            value
        };

        Ok((
            IniItem::Entry {
                key: key.to_owned(),
                value,
            },
            deferred_comments,
        ))
    }
}

fn expected_delimiter_msg(rules: &DialectRules, key: &str) -> String {
    if rules.colon_delimiter {
        format!("expected '=' or ':' after key {key:?}")
    } else {
        format!("expected '=' after key {key:?}")
    }
}

fn common_ws_prefix<'a>(lines: &[(Option<&'a str>, &'a str)]) -> &'a str {
    let mut iter = lines
        .iter()
        .filter_map(|(indent, text)| if text.is_empty() { None } else { *indent });
    let Some(mut prefix) = iter.next() else {
        return "";
    };
    for ws in iter {
        let len = prefix
            .bytes()
            .zip(ws.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        prefix = &prefix[..len];
        if prefix.is_empty() {
            break;
        }
    }
    prefix
}

fn normalize_indented_value(first: &str, lines: &[(Option<&str>, &str)]) -> String {
    if lines.is_empty() {
        return first.to_owned();
    }
    let prefix_len = common_ws_prefix(lines).len();
    let mut out = String::new();
    let mut started = false;

    if !first.is_empty() {
        out.push_str(first);
        started = true;
    }

    for &(indent, text) in lines {
        match indent {
            None => {
                if started {
                    out.push('\n');
                }
            }
            Some(ws) => {
                if started {
                    out.push('\n');
                }
                out.push_str(&ws[prefix_len..]);
                out.push_str(text);
                started = true;
            }
        }
    }
    out
}

fn push_item(doc: &mut IniDoc, item: IniItem) {
    if let Some(section) = doc.sections.last_mut() {
        section.items.push(item);
    } else {
        doc.preamble.push(item);
    }
}

fn apply_quoting(raw: Cow<'_, str>, quoting: Quoting) -> String {
    match quoting {
        Quoting::Win32Outer => {
            let bytes = raw.as_bytes();
            if bytes.len() >= 2
                && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                    || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
            {
                raw[1..raw.len() - 1].to_owned()
            } else {
                raw.into_owned()
            }
        }
        Quoting::None | Quoting::Git | Quoting::Desktop => raw.into_owned(),
    }
}

pub(crate) fn parse_ini(src: &str, dialect: Dialect) -> Result<IniDoc, ParseFault> {
    Parser::new(src, dialect).parse_doc()
}
