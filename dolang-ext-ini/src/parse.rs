use std::{borrow::Cow, collections::HashSet};

use crate::{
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
                    value: IniValue::Str("1".into()),
                },
            ]
        );
        assert_eq!(doc.sections.len(), 1);
        assert_eq!(doc.sections[0].name, "General");
        assert_eq!(doc.sections[0].subsection, None);
        assert_eq!(
            doc.sections[0].items,
            vec![
                IniItem::Comment(" comment in section".into()),
                IniItem::Entry {
                    key: "Host".into(),
                    value: IniValue::Str("localhost".into()),
                },
                IniItem::Entry {
                    key: "Port".into(),
                    value: IniValue::Str("8080".into()),
                },
                IniItem::Entry {
                    key: "Quoted".into(),
                    value: IniValue::Str("  padded  ".into()),
                },
                IniItem::Entry {
                    key: "Single".into(),
                    value: IniValue::Str("  also padded  ".into()),
                },
                IniItem::Entry {
                    key: "Mismatched".into(),
                    value: IniValue::Str("\"hello\" world".into()),
                },
                IniItem::Entry {
                    key: "SingleQuoteOnly".into(),
                    value: IniValue::Str("\"".into()),
                },
                IniItem::Entry {
                    key: "Empty".into(),
                    value: IniValue::Str("".into()),
                },
                IniItem::Entry {
                    key: "Semicolon".into(),
                    value: IniValue::Str("a ; b".into()),
                },
                IniItem::Entry {
                    key: "HashKey".into(),
                    value: IniValue::Str("#notcomment".into()),
                },
                IniItem::Entry {
                    key: "#hash_as_key".into(),
                    value: IniValue::Str("yes".into()),
                },
                IniItem::Entry {
                    key: "Equals".into(),
                    value: IniValue::Str("a=b=c".into()),
                },
            ]
        );
    }

    #[test]
    fn parses_git_config() {
        let src = "\
# global comment
; semicolon comment
[core]
\tbare
\tfilemode = false
\tsyms = TRUE
\tstrbool = \"true\"
\tempty =
\tmulti = hello \\
\tworld # inline
\tquoted = \"a\\nb\\tc\\b\\\\\\\" # ;\" ; trailing
[remote \"origin\"] # sub comment
\turl = https://example.com/repo.git
\tfetch = +refs/heads/*:refs/remotes/origin/*
[remote \"\"]
\turl = empty-sub
[foo.bar]
\tbaz = 1
";
        let doc = parse_ini(src, Dialect::Git).unwrap();
        assert_eq!(doc.preamble.len(), 2);
        assert_eq!(doc.sections.len(), 4);
        assert_eq!(doc.sections[0].name, "core");
        assert_eq!(doc.sections[0].subsection, None);
        assert_eq!(
            doc.sections[0].items,
            vec![
                IniItem::Entry {
                    key: "bare".into(),
                    value: IniValue::Bool(true),
                },
                IniItem::Entry {
                    key: "filemode".into(),
                    value: IniValue::Bool(false),
                },
                IniItem::Entry {
                    key: "syms".into(),
                    value: IniValue::Bool(true),
                },
                IniItem::Entry {
                    key: "strbool".into(),
                    value: IniValue::Str("true".into()),
                },
                IniItem::Entry {
                    key: "empty".into(),
                    value: IniValue::Str("".into()),
                },
                IniItem::Entry {
                    key: "multi".into(),
                    value: IniValue::Str("hello \tworld".into()),
                },
                IniItem::Entry {
                    key: "quoted".into(),
                    value: IniValue::Str("a\nb\tc\x08\\\" # ;".into()),
                },
            ]
        );
        assert_eq!(doc.sections[1].name, "remote");
        assert_eq!(doc.sections[1].subsection.as_deref(), Some("origin"));
        assert_eq!(doc.sections[2].subsection.as_deref(), Some(""));
        assert_eq!(doc.sections[3].name, "foo.bar");
        assert_eq!(doc.sections[3].subsection, None);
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

        // Git-specific errors
        assert_eq!(
            parse_ini("root = 1\n", Dialect::Git).unwrap_err().kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[bad sec]\n", Dialect::Git).unwrap_err().kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[bad_sec]\n", Dialect::Git).unwrap_err().kind,
            ParseErrorKind::InvalidSection
        );
        assert_eq!(
            parse_ini("[core]\n1bad = x\n", Dialect::Git)
                .unwrap_err()
                .kind,
            ParseErrorKind::InvalidKey
        );
        assert_eq!(
            parse_ini("[core]\na = \"unclosed", Dialect::Git)
                .unwrap_err()
                .kind,
            ParseErrorKind::Eof
        );
        assert_eq!(
            parse_ini("[core]\na = \"bad\\z\"", Dialect::Git)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[core]\na = cont\\", Dialect::Git)
                .unwrap_err()
                .kind,
            ParseErrorKind::Eof
        );

        // ConfigParser-specific errors
        assert_eq!(
            parse_ini("root = 1\n", Dialect::ConfigParser)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[sec]\nbare\n", Dialect::ConfigParser)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[sec]\nbare", Dialect::ConfigParser)
                .unwrap_err()
                .kind,
            ParseErrorKind::Eof
        );
    }

    #[test]
    fn parses_configparser() {
        let src = "\
# top comment
; semi comment
[options]
packages = find:
url: https://example.com:8443/app
quoted = \"keep quotes\" ; and semi # and hash
empty =
install_requires =
    requests>=2.0
    # disabled
    click>=8.0

[desc]
body = header
      indented

    base

    [still-value]

# trailing comment
[indented]
  first = a
      cont
  second = b
";
        let doc = parse_ini(src, Dialect::ConfigParser).unwrap();
        assert_eq!(doc.preamble.len(), 2);
        assert_eq!(doc.sections.len(), 3);
        assert_eq!(
            doc.sections[0].items,
            vec![
                IniItem::Entry {
                    key: "packages".into(),
                    value: IniValue::Str("find:".into()),
                },
                IniItem::Entry {
                    key: "url".into(),
                    value: IniValue::Str("https://example.com:8443/app".into()),
                },
                IniItem::Entry {
                    key: "quoted".into(),
                    value: IniValue::Str("\"keep quotes\" ; and semi # and hash".into()),
                },
                IniItem::Entry {
                    key: "empty".into(),
                    value: IniValue::Str("".into()),
                },
                IniItem::Entry {
                    key: "install_requires".into(),
                    value: IniValue::Str("requests>=2.0\nclick>=8.0".into()),
                },
                IniItem::Comment(" disabled".into()),
            ]
        );
        assert_eq!(
            doc.sections[1].items,
            vec![
                IniItem::Entry {
                    key: "body".into(),
                    value: IniValue::Str("header\n  indented\n\nbase\n\n[still-value]".into()),
                },
                IniItem::Comment(" trailing comment".into()),
            ]
        );
        assert_eq!(
            doc.sections[2].items,
            vec![
                IniItem::Entry {
                    key: "first".into(),
                    value: IniValue::Str("a\ncont".into()),
                },
                IniItem::Entry {
                    key: "second".into(),
                    value: IniValue::Str("b".into()),
                },
            ]
        );
    }

    #[test]
    fn parses_systemd() {
        let src = "\
# unit comment
; semi comment
[Unit]
Description=value 3\\
# skipped hash
; skipped semi
value 3 continued.
Wants=network.target
Wants=syslog.target

[Service]
ExecStart=
ExecStart=/usr/bin/app \\
    --flag=1 \\
    # inline continuation comment
    [NotASection] \\
    --flag=2
Environment=\"FOO=a # b; c\"
EvenSlash=foo\\\\
OddSlash=foo\\\\\\
bar
TrailingSpace=foo\\  
BlankStops=first\\
   
AfterBlank=ok
AtEof=end\\";
        let doc = parse_ini(src, Dialect::Systemd).unwrap();
        assert_eq!(doc.preamble.len(), 2);
        assert_eq!(doc.sections.len(), 2);
        assert_eq!(
            doc.sections[0].items,
            vec![
                IniItem::Entry {
                    key: "Description".into(),
                    value: IniValue::Str("value 3 value 3 continued.".into()),
                },
                IniItem::Comment(" skipped hash".into()),
                IniItem::Comment(" skipped semi".into()),
                IniItem::Entry {
                    key: "Wants".into(),
                    value: IniValue::Str("network.target".into()),
                },
                IniItem::Entry {
                    key: "Wants".into(),
                    value: IniValue::Str("syslog.target".into()),
                },
            ]
        );
        assert_eq!(
            doc.sections[1].items,
            vec![
                IniItem::Entry {
                    key: "ExecStart".into(),
                    value: IniValue::Str("".into()),
                },
                IniItem::Entry {
                    key: "ExecStart".into(),
                    value: IniValue::Str(
                        "/usr/bin/app      --flag=1      [NotASection]      --flag=2".into()
                    ),
                },
                IniItem::Comment(" inline continuation comment".into()),
                IniItem::Entry {
                    key: "Environment".into(),
                    value: IniValue::Str("\"FOO=a # b; c\"".into()),
                },
                IniItem::Entry {
                    key: "EvenSlash".into(),
                    value: IniValue::Str("foo\\\\".into()),
                },
                IniItem::Entry {
                    key: "OddSlash".into(),
                    value: IniValue::Str("foo\\\\ bar".into()),
                },
                IniItem::Entry {
                    key: "TrailingSpace".into(),
                    value: IniValue::Str("foo\\".into()),
                },
                IniItem::Entry {
                    key: "BlankStops".into(),
                    value: IniValue::Str("first".into()),
                },
                IniItem::Entry {
                    key: "AfterBlank".into(),
                    value: IniValue::Str("ok".into()),
                },
                IniItem::Entry {
                    key: "AtEof".into(),
                    value: IniValue::Str("end".into()),
                },
            ]
        );
    }

    #[test]
    fn systemd_errors() {
        assert_eq!(
            parse_ini("Key=value\n", Dialect::Systemd).unwrap_err().kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[Service]\nbare\n", Dialect::Systemd)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[Service]\nbare", Dialect::Systemd)
                .unwrap_err()
                .kind,
            ParseErrorKind::Eof
        );
    }

    #[test]
    fn parses_desktop_entry() {
        let src = "\
# desktop file
[Desktop Entry]
Type=Application
Name=My App
Name[de_DE]=Meine App
Name[sr@latin]=Moja Aplikacija
Name[zh_CN.UTF-8]=应用
Comment=Line1\\nLine2\\t#hash
MimeType=text/plain;image/png;
Exec=/usr/bin/app --flag=\"a b\"
Padded=\\slead and trail\\s

[Desktop Action new-window]
Name=New Window
";
        let doc = parse_ini(src, Dialect::Desktop).unwrap();
        assert_eq!(doc.preamble.len(), 1);
        assert_eq!(doc.sections.len(), 2);
        assert_eq!(doc.sections[0].name, "Desktop Entry");
        assert_eq!(
            doc.sections[0].items,
            vec![
                IniItem::Entry {
                    key: "Type".into(),
                    value: IniValue::Str("Application".into()),
                },
                IniItem::Entry {
                    key: "Name".into(),
                    value: IniValue::Str("My App".into()),
                },
                IniItem::Entry {
                    key: "Name[de_DE]".into(),
                    value: IniValue::Str("Meine App".into()),
                },
                IniItem::Entry {
                    key: "Name[sr@latin]".into(),
                    value: IniValue::Str("Moja Aplikacija".into()),
                },
                IniItem::Entry {
                    key: "Name[zh_CN.UTF-8]".into(),
                    value: IniValue::Str("应用".into()),
                },
                IniItem::Entry {
                    key: "Comment".into(),
                    value: IniValue::Str("Line1\nLine2\t#hash".into()),
                },
                IniItem::Entry {
                    key: "MimeType".into(),
                    value: IniValue::Str("text/plain;image/png;".into()),
                },
                IniItem::Entry {
                    key: "Exec".into(),
                    value: IniValue::Str("/usr/bin/app --flag=\"a b\"".into()),
                },
                IniItem::Entry {
                    key: "Padded".into(),
                    value: IniValue::Str(" lead and trail ".into()),
                },
            ]
        );
        assert_eq!(doc.sections[1].name, "Desktop Action new-window");
        assert_eq!(
            doc.sections[1].items,
            vec![IniItem::Entry {
                key: "Name".into(),
                value: IniValue::Str("New Window".into()),
            }]
        );
    }

    #[test]
    fn parses_desktop_mimeapps_and_case_sensitivity() {
        let src = "\
[Default Applications]
text/plain=editor.desktop;
image/svg+xml=inkscape.desktop;
application/vnd.oasis.opendocument.text=writer.desktop;

[default applications]
x-scheme-handler/http=browser.desktop;
";
        let doc = parse_ini(src, Dialect::Desktop).unwrap();
        assert_eq!(doc.sections.len(), 2);
        assert_eq!(doc.sections[0].name, "Default Applications");
        assert_eq!(doc.sections[1].name, "default applications");
    }

    #[test]
    fn desktop_errors() {
        assert_eq!(
            parse_ini("Name=root\n", Dialect::Desktop).unwrap_err().kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("; semi comment\n[Desktop Entry]\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[Desktop Entry]\n;k=v\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::InvalidKey
        );
        assert_eq!(
            parse_ini("[Desktop Entry]\n[Desktop Entry]\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::DuplicateSection
        );
        assert_eq!(
            parse_ini("[Desktop Entry]\nName=a\nName=b\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::DuplicateKey
        );
        assert_eq!(
            parse_ini(
                "[Desktop Entry]\nName[de_DE]=a\nName[de_DE]=b\n",
                Dialect::Desktop
            )
            .unwrap_err()
            .kind,
            ParseErrorKind::DuplicateKey
        );
        // Strict group name validation
        assert_eq!(
            parse_ini("[Bad[Name]\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::InvalidSection
        );
        assert_eq!(
            parse_ini("[Caf\u{00E9}]\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::InvalidSection
        );
        assert_eq!(
            parse_ini("[Bad\tName]\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::InvalidSection
        );
        // Strict key name validation
        for bad_key in [
            "Bad Key=v",
            "Bad_Key=v",
            "Bad:Key=v",
            "Name[]=v",
            "Name[de=v",
            "Name]de=v",
            "Name[de]x=v",
            "Name[a][b]=v",
            "Name[de DE]=v",
            "text/plain[de]=v",
            "text/a/b=v",
            "/plain=v",
            "text/=v",
            "a.b=v",
        ] {
            let src = format!("[Desktop Entry]\n{bad_key}\n");
            assert_eq!(
                parse_ini(&src, Dialect::Desktop).unwrap_err().kind,
                ParseErrorKind::InvalidKey,
                "expected InvalidKey for {bad_key:?}"
            );
        }
        // Continuation and escape errors
        assert_eq!(
            parse_ini("[Desktop Entry]\nExec=a\\\nb\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[Desktop Entry]\nExec=a\\q\n", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::Syntax
        );
        assert_eq!(
            parse_ini("[Desktop Entry]\nExec=a\\", Dialect::Desktop)
                .unwrap_err()
                .kind,
            ParseErrorKind::Eof
        );
    }
}
