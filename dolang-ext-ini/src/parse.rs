use crate::{
    dialect::{Dialect, DialectRules, Quoting},
    lex::{LexError, Lexer, Mode, Token, TokenKind},
};

/// Parsed INI item (entry or comment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IniItem {
    Entry { key: String, value: String },
    Comment(String),
}

/// Parsed INI section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IniSection {
    pub(crate) name: String,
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
            kind: ParseErrorKind::Syntax,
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
    rules: &'static DialectRules,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, dialect: Dialect) -> Self {
        let rules = dialect.rules();
        Self {
            lexer: Lexer::new(src, rules),
            peek: None,
            rules,
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        debug_assert!(self.peek.is_none(), "mode changed with buffered lookahead");
        self.lexer.set_mode(mode);
    }

    fn peek(&mut self) -> Result<Token<'a>, ParseFault> {
        if let Some(tok) = self.peek {
            return Ok(tok);
        }
        let tok = self.lexer.next_token()?;
        self.peek = Some(tok);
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
                    let entry = self.parse_entry(!doc.sections.is_empty())?;
                    push_item(&mut doc, entry);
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
        let close = self.next()?;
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

        if name.is_empty() {
            return Err(ParseFault {
                kind: ParseErrorKind::InvalidSection,
                line: name_tok.line,
                col: name_tok.col,
                message: "section name cannot be empty".into(),
            });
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
            items: Vec::new(),
        })
    }

    fn parse_entry(&mut self, in_section: bool) -> Result<IniItem, ParseFault> {
        let key_tok = self.next()?;
        let TokenKind::Key(key) = key_tok.kind else {
            unreachable!("parse_entry called without Key token");
        };

        if !in_section && !self.rules.allow_root_keys {
            return Err(ParseFault {
                kind: ParseErrorKind::Syntax,
                line: key_tok.line,
                col: key_tok.col,
                message: "key-value entry before any section header".into(),
            });
        }

        if key.is_empty() {
            return Err(ParseFault {
                kind: ParseErrorKind::InvalidKey,
                line: key_tok.line,
                col: key_tok.col,
                message: "key cannot be empty".into(),
            });
        }

        self.set_mode(Mode::AfterKey);
        let delim = self.next()?;
        match delim.kind {
            TokenKind::Delimiter => {}
            TokenKind::Newline | TokenKind::Eof if self.rules.allow_bare_keys => {
                self.set_mode(Mode::LineStart);
                return Ok(IniItem::Entry {
                    key: key.to_owned(),
                    value: String::new(),
                });
            }
            TokenKind::Eof => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Eof,
                    line: delim.line,
                    col: delim.col,
                    message: format!("expected '=' after key {key:?}"),
                });
            }
            TokenKind::Newline => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: key_tok.line,
                    col: key_tok.col,
                    message: format!("expected '=' after key {key:?}"),
                });
            }
            _ => {
                return Err(ParseFault {
                    kind: ParseErrorKind::Syntax,
                    line: delim.line,
                    col: delim.col,
                    message: format!("expected '=' after key {key:?}"),
                });
            }
        }

        self.set_mode(Mode::Value);
        let val_tok = self.next()?;
        let TokenKind::Value(raw_val) = val_tok.kind else {
            unreachable!("Value mode only yields Value");
        };

        let value = apply_quoting(raw_val, self.rules.quoting);
        self.set_mode(Mode::LineStart);

        Ok(IniItem::Entry {
            key: key.to_owned(),
            value,
        })
    }
}

fn push_item(doc: &mut IniDoc, item: IniItem) {
    if let Some(section) = doc.sections.last_mut() {
        section.items.push(item);
    } else {
        doc.preamble.push(item);
    }
}

fn apply_quoting(raw: &str, quoting: Quoting) -> String {
    match quoting {
        Quoting::Win32Outer => {
            let bytes = raw.as_bytes();
            if bytes.len() >= 2
                && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                    || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
            {
                raw[1..raw.len() - 1].to_owned()
            } else {
                raw.to_owned()
            }
        }
    }
}

pub(crate) fn parse_ini(src: &str, dialect: Dialect) -> Result<IniDoc, ParseFault> {
    Parser::new(src, dialect).parse_doc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_ini() {
        let src = "\
; top comment
root = 1

[General]
; comment in section
Host = localhost
Port = 8080
Quoted = \"  padded  \"
Single = '  also padded  '
Mismatched = \"hello\" world
SingleQuoteOnly = \"
Empty =
Semicolon = a ; b
HashKey = #notcomment
#hash_as_key = yes
Equals = a=b=c
";
        let doc = parse_ini(src, Dialect::Windows).unwrap();
        assert_eq!(
            doc.preamble,
            vec![
                IniItem::Comment(" top comment".into()),
                IniItem::Entry {
                    key: "root".into(),
                    value: "1".into(),
                },
            ]
        );
        assert_eq!(doc.sections.len(), 1);
        assert_eq!(doc.sections[0].name, "General");
        assert_eq!(
            doc.sections[0].items,
            vec![
                IniItem::Comment(" comment in section".into()),
                IniItem::Entry {
                    key: "Host".into(),
                    value: "localhost".into(),
                },
                IniItem::Entry {
                    key: "Port".into(),
                    value: "8080".into(),
                },
                IniItem::Entry {
                    key: "Quoted".into(),
                    value: "  padded  ".into(),
                },
                IniItem::Entry {
                    key: "Single".into(),
                    value: "  also padded  ".into(),
                },
                IniItem::Entry {
                    key: "Mismatched".into(),
                    value: "\"hello\" world".into(),
                },
                IniItem::Entry {
                    key: "SingleQuoteOnly".into(),
                    value: "\"".into(),
                },
                IniItem::Entry {
                    key: "Empty".into(),
                    value: "".into(),
                },
                IniItem::Entry {
                    key: "Semicolon".into(),
                    value: "a ; b".into(),
                },
                IniItem::Entry {
                    key: "HashKey".into(),
                    value: "#notcomment".into(),
                },
                IniItem::Entry {
                    key: "#hash_as_key".into(),
                    value: "yes".into(),
                },
                IniItem::Entry {
                    key: "Equals".into(),
                    value: "a=b=c".into(),
                },
            ]
        );
    }

    #[test]
    fn errors_with_accurate_positions() {
        let err = parse_ini("[unclosed", Dialect::Windows).unwrap_err();
        assert_eq!(err.kind, ParseErrorKind::Eof);

        let err = parse_ini("[unclosed\n", Dialect::Windows).unwrap_err();
        assert_eq!(err.kind, ParseErrorKind::Syntax);
        assert_eq!((err.line, err.col), (1, 1));

        let err = parse_ini("[]\n", Dialect::Windows).unwrap_err();
        assert_eq!(err.kind, ParseErrorKind::InvalidSection);
        assert_eq!((err.line, err.col), (1, 2));

        let err = parse_ini("=value\n", Dialect::Windows).unwrap_err();
        assert_eq!(err.kind, ParseErrorKind::InvalidKey);
        assert_eq!((err.line, err.col), (1, 1));

        let err = parse_ini("bare_key\n", Dialect::Windows).unwrap_err();
        assert_eq!(err.kind, ParseErrorKind::Syntax);
        assert_eq!((err.line, err.col), (1, 1));

        let err = parse_ini("bare_key", Dialect::Windows).unwrap_err();
        assert_eq!(err.kind, ParseErrorKind::Eof);
    }
}
