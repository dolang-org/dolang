use std::borrow::Cow;

use crate::dialect::{Continuation, DialectRules, Quoting};

/// Parser-driven lexer mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Start of a logical line: blank line, comment, `[` section start, or key.
    LineStart,
    /// Inside `[...]`, scanning the section name up to `]` or end of line.
    SectionHeader,
    /// Expecting optional subsection string, `]`, and then end of line after a section header.
    AfterSection,
    /// After a key, expecting the key-value delimiter (`=` or `:`), inline comment, or end of line.
    AfterKey,
    /// After a delimiter, scanning the value to end of line.
    Value,
    /// After a value line in an indented-continuation dialect; carries the key's indent.
    Continuation(usize),
    /// After a trailing-backslash continuation line in a systemd-style dialect.
    BackslashContinuation,
}

/// Token kind produced by [`Lexer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind<'a> {
    Eof,
    Newline,
    Comment(&'a str),
    LBracket,
    SectionName(&'a str),
    Subsection(Cow<'a, str>),
    RBracket,
    Key(&'a str),
    Delimiter,
    Value(Cow<'a, str>),
    BoolValue(bool),
    Continuation { indent: &'a str, text: &'a str },
    ContinuationLine(&'a str),
}

/// A lexed token with 1-based line and character column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token<'a> {
    pub(crate) kind: TokenKind<'a>,
    pub(crate) line: usize,
    pub(crate) col: usize,
}

/// Lexer error with 1-based line and character column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LexError {
    pub(crate) line: usize,
    pub(crate) col: usize,
    pub(crate) is_eof: bool,
    pub(crate) message: String,
}

/// Hand-written DFA lexer with parser-driven modes and no backtracking.
pub(crate) struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
    last_indent: usize,
    mode: Mode,
    rules: &'static DialectRules,
}

macro_rules! emit {
    ($line:expr, $col:expr, $kind:expr) => {
        return Ok(Token {
            kind: $kind,
            line: $line,
            col: $col,
        })
    };
}

impl<'a> Lexer<'a> {
    pub(crate) fn new(src: &'a str, rules: &'static DialectRules) -> Self {
        let pos = if src.starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        Self {
            src,
            bytes: src.as_bytes(),
            pos,
            line: 1,
            col: 1,
            last_indent: 0,
            mode: Mode::LineStart,
            rules,
        }
    }

    pub(crate) fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub(crate) fn last_indent(&self) -> usize {
        self.last_indent
    }

    #[inline]
    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Consumes a single ASCII byte (caller guarantees it is not `\n` or `\r`
    /// unless updating line/col itself).
    #[inline]
    fn bump_ascii(&mut self) -> u8 {
        let b = self.bytes[self.pos];
        self.pos += 1;
        self.col += 1;
        b
    }

    /// Consumes one UTF-8 scalar value, advancing `pos` and `col`.
    /// Caller guarantees `self.pos < self.bytes.len()` and next byte is not `\n`/`\r`.
    #[inline]
    fn bump_char(&mut self) -> char {
        let b = self.bytes[self.pos];
        if b < 0x80 {
            self.pos += 1;
            self.col += 1;
            b as char
        } else {
            let ch = self.src[self.pos..].chars().next().unwrap();
            self.pos += ch.len_utf8();
            self.col += 1;
            ch
        }
    }

    /// Consumes `\n` or `\r\n` or `\r`, updating `line` and `col`.
    #[inline]
    fn bump_newline(&mut self) {
        let b = self.bytes[self.pos];
        self.pos += 1;
        if b == b'\r' && self.peek_byte() == Some(b'\n') {
            self.pos += 1;
        }
        self.line += 1;
        self.col = 1;
    }

    /// Skips horizontal whitespace (`' '` and `'\t'`).
    #[inline]
    fn skip_hspace(&mut self) {
        while let Some(b' ' | b'\t') = self.peek_byte() {
            self.bump_ascii();
        }
    }

    /// Consumes characters until `\r`, `\n`, or EOF. Returns slice from `start` to `end`.
    fn consume_to_eol(&mut self) -> &'a str {
        let start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b == b'\r' || b == b'\n' {
                break;
            }
            self.bump_char();
        }
        &self.src[start..self.pos]
    }

    fn is_comment_start(&self, b: u8) -> bool {
        (self.rules.comment_semicolon && b == b';') || (self.rules.comment_hash && b == b'#')
    }

    fn is_delimiter(&self, b: u8) -> bool {
        b == b'=' || (self.rules.colon_delimiter && b == b':')
    }

    pub(crate) fn next_token(&mut self) -> Result<Token<'a>, LexError> {
        match self.mode {
            Mode::LineStart => self.lex_line_start(),
            Mode::SectionHeader => self.lex_section_header(),
            Mode::AfterSection => self.lex_after_section(),
            Mode::AfterKey => self.lex_after_key(),
            Mode::Value => self.lex_value(),
            Mode::Continuation(key_indent) => self.lex_continuation(key_indent),
            Mode::BackslashContinuation => self.lex_backslash_continuation(),
        }
    }

    fn lex_line_start(&mut self) -> Result<Token<'a>, LexError> {
        let indent_start = self.pos;
        self.skip_hspace();
        self.last_indent = self.pos - indent_start;
        let line = self.line;
        let col = self.col;

        let Some(b) = self.peek_byte() else {
            emit!(line, col, TokenKind::Eof);
        };

        if b == b'\n' || b == b'\r' {
            self.bump_newline();
            emit!(line, col, TokenKind::Newline);
        }

        self.lex_line_start_after_indent(line, col, b)
    }

    fn lex_line_start_after_indent(
        &mut self,
        line: usize,
        col: usize,
        b: u8,
    ) -> Result<Token<'a>, LexError> {
        if self.is_comment_start(b) {
            self.bump_ascii();
            let text = self.consume_to_eol();
            emit!(line, col, TokenKind::Comment(text));
        }

        if b == b'[' {
            self.bump_ascii();
            emit!(line, col, TokenKind::LBracket);
        }

        // Scan key up to delimiter, newline, EOF (or inline comment start), tracking trimmed end without backtracking.
        let start = self.pos;
        let mut trimmed_end = start;
        while let Some(b) = self.peek_byte() {
            if b == b'\r'
                || b == b'\n'
                || self.is_delimiter(b)
                || (self.rules.inline_comments && self.is_comment_start(b))
            {
                break;
            }
            let ch = self.bump_char();
            if ch != ' ' && ch != '\t' {
                trimmed_end = self.pos;
            }
        }
        emit!(line, col, TokenKind::Key(&self.src[start..trimmed_end]));
    }

    fn lex_continuation(&mut self, key_indent: usize) -> Result<Token<'a>, LexError> {
        let indent_start = self.pos;
        self.skip_hspace();
        let indent_len = self.pos - indent_start;
        self.last_indent = indent_len;
        let line = self.line;
        let col = self.col;

        let Some(b) = self.peek_byte() else {
            emit!(line, col, TokenKind::Eof);
        };

        if b == b'\n' || b == b'\r' {
            self.bump_newline();
            emit!(line, col, TokenKind::Newline);
        }

        if self.is_comment_start(b) {
            self.bump_ascii();
            let text = self.consume_to_eol();
            if indent_len > key_indent && matches!(self.peek_byte(), Some(b'\r' | b'\n')) {
                self.bump_newline();
            }
            emit!(line, col, TokenKind::Comment(text));
        }

        if indent_len > key_indent {
            let content_start = self.pos;
            let mut trimmed_end = content_start;
            while let Some(ch_b) = self.peek_byte() {
                if ch_b == b'\r' || ch_b == b'\n' {
                    break;
                }
                let ch = self.bump_char();
                if ch != ' ' && ch != '\t' {
                    trimmed_end = self.pos;
                }
            }
            if matches!(self.peek_byte(), Some(b'\r' | b'\n')) {
                self.bump_newline();
            }
            emit!(
                line,
                col,
                TokenKind::Continuation {
                    indent: &self.src[indent_start..content_start],
                    text: &self.src[content_start..trimmed_end],
                }
            );
        }

        self.lex_line_start_after_indent(line, col, b)
    }

    fn lex_backslash_continuation(&mut self) -> Result<Token<'a>, LexError> {
        let line_start = self.pos;
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let Some(b) = self.peek_byte() else {
            emit!(line, col, TokenKind::Eof);
        };

        if b == b'\n' || b == b'\r' {
            self.bump_newline();
            emit!(line, col, TokenKind::Newline);
        }

        if self.is_comment_start(b) {
            self.bump_ascii();
            let text = self.consume_to_eol();
            if matches!(self.peek_byte(), Some(b'\r' | b'\n')) {
                self.bump_newline();
            }
            emit!(line, col, TokenKind::Comment(text));
        }

        self.consume_to_eol();
        let raw = &self.src[line_start..self.pos];
        if matches!(self.peek_byte(), Some(b'\r' | b'\n')) {
            self.bump_newline();
        }
        emit!(line, col, TokenKind::ContinuationLine(raw));
    }

    fn lex_section_header(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let start = self.pos;
        let mut trimmed_end = start;
        while let Some(b) = self.peek_byte() {
            if b == b']'
                || b == b'\r'
                || b == b'\n'
                || (self.rules.subsections && (b == b' ' || b == b'\t'))
            {
                break;
            }
            let ch = self.bump_char();
            if ch != ' ' && ch != '\t' {
                trimmed_end = self.pos;
            }
        }
        emit!(
            line,
            col,
            TokenKind::SectionName(&self.src[start..trimmed_end])
        );
    }

    fn lex_after_section(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let Some(b) = self.peek_byte() else {
            emit!(line, col, TokenKind::Eof);
        };

        if self.rules.subsections && b == b'"' {
            return self.lex_subsection(line, col);
        }

        if b == b']' {
            self.bump_ascii();
            emit!(line, col, TokenKind::RBracket);
        }

        if b == b'\n' || b == b'\r' {
            self.bump_newline();
            emit!(line, col, TokenKind::Newline);
        }

        if self.rules.inline_comments && self.is_comment_start(b) {
            self.bump_ascii();
            let text = self.consume_to_eol();
            emit!(line, col, TokenKind::Comment(text));
        }

        // Consumed-input recovery: consume unexpected trailing characters on this line.
        let rest = self.consume_to_eol();
        Err(LexError {
            line,
            col,
            is_eof: false,
            message: format!("unexpected trailing text after section header: {rest:?}"),
        })
    }

    fn lex_subsection(&mut self, line: usize, col: usize) -> Result<Token<'a>, LexError> {
        self.bump_ascii(); // opening '"'
        let mut sub = String::new();
        loop {
            let Some(b) = self.peek_byte() else {
                return Err(LexError {
                    line: self.line,
                    col: self.col,
                    is_eof: true,
                    message: "unclosed subsection string".into(),
                });
            };
            match b {
                b'"' => {
                    self.bump_ascii();
                    emit!(line, col, TokenKind::Subsection(Cow::Owned(sub)));
                }
                b'\r' | b'\n' => {
                    return Err(LexError {
                        line: self.line,
                        col: self.col,
                        is_eof: false,
                        message: "newline inside subsection string".into(),
                    });
                }
                b'\\' => {
                    let esc_line = self.line;
                    let esc_col = self.col;
                    self.bump_ascii();
                    let Some(next) = self.peek_byte() else {
                        return Err(LexError {
                            line: self.line,
                            col: self.col,
                            is_eof: true,
                            message: "unterminated escape in subsection string".into(),
                        });
                    };
                    if next == b'\r' || next == b'\n' {
                        return Err(LexError {
                            line: esc_line,
                            col: esc_col,
                            is_eof: false,
                            message: "newline inside subsection string escape".into(),
                        });
                    }
                    let ch = self.bump_char();
                    sub.push(ch);
                }
                _ => {
                    let ch = self.bump_char();
                    sub.push(ch);
                }
            }
        }
    }

    fn lex_after_key(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let Some(b) = self.peek_byte() else {
            emit!(line, col, TokenKind::Eof);
        };

        if self.is_delimiter(b) {
            self.bump_ascii();
            emit!(line, col, TokenKind::Delimiter);
        }

        if b == b'\n' || b == b'\r' {
            self.bump_newline();
            emit!(line, col, TokenKind::Newline);
        }

        if self.rules.inline_comments && self.is_comment_start(b) {
            self.bump_ascii();
            let text = self.consume_to_eol();
            emit!(line, col, TokenKind::Comment(text));
        }

        let expected = if self.rules.colon_delimiter {
            "'=' or ':'"
        } else {
            "'='"
        };
        let rest = self.consume_to_eol();
        Err(LexError {
            line,
            col,
            is_eof: false,
            message: format!("expected {expected} after key, found {rest:?}"),
        })
    }

    fn lex_value(&mut self) -> Result<Token<'a>, LexError> {
        match self.rules.quoting {
            Quoting::None | Quoting::Win32Outer
                if self.rules.continuation == Continuation::BackslashSkipComments =>
            {
                self.lex_value_raw()
            }
            Quoting::None | Quoting::Win32Outer => self.lex_value_trimmed(),
            Quoting::Git => self.lex_value_git(),
            Quoting::Desktop => self.lex_value_desktop(),
        }
    }

    fn lex_value_raw(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;
        let raw = self.consume_to_eol();
        emit!(line, col, TokenKind::Value(Cow::Borrowed(raw)));
    }

    fn lex_value_trimmed(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let start = self.pos;
        let mut trimmed_end = start;
        while let Some(b) = self.peek_byte() {
            if b == b'\r' || b == b'\n' {
                break;
            }
            let ch = self.bump_char();
            if ch != ' ' && ch != '\t' {
                trimmed_end = self.pos;
            }
        }
        emit!(
            line,
            col,
            TokenKind::Value(Cow::Borrowed(&self.src[start..trimmed_end]))
        );
    }

    fn lex_value_git(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let mut out = String::new();
        let mut trimmed_len = 0;
        let mut in_quotes = false;
        let mut saw_quote = false;

        loop {
            let Some(b) = self.peek_byte() else {
                if in_quotes {
                    return Err(LexError {
                        line: self.line,
                        col: self.col,
                        is_eof: true,
                        message: "unclosed quote in Git config value".into(),
                    });
                }
                break;
            };

            match b {
                b'"' => {
                    self.bump_ascii();
                    in_quotes = !in_quotes;
                    saw_quote = true;
                    trimmed_len = out.len();
                }
                b'\\' => {
                    let esc_line = self.line;
                    let esc_col = self.col;
                    self.bump_ascii();
                    let Some(next) = self.peek_byte() else {
                        return Err(LexError {
                            line: self.line,
                            col: self.col,
                            is_eof: true,
                            message: "trailing backslash at end of file".into(),
                        });
                    };
                    match next {
                        b'\n' | b'\r' => {
                            self.bump_newline();
                        }
                        b'\\' => {
                            self.bump_ascii();
                            out.push('\\');
                            trimmed_len = out.len();
                        }
                        b'"' => {
                            self.bump_ascii();
                            out.push('"');
                            trimmed_len = out.len();
                        }
                        b'n' => {
                            self.bump_ascii();
                            out.push('\n');
                            trimmed_len = out.len();
                        }
                        b't' => {
                            self.bump_ascii();
                            out.push('\t');
                            trimmed_len = out.len();
                        }
                        b'b' => {
                            self.bump_ascii();
                            out.push('\x08');
                            trimmed_len = out.len();
                        }
                        _ => {
                            let ch = self.bump_char();
                            return Err(LexError {
                                line: esc_line,
                                col: esc_col,
                                is_eof: false,
                                message: format!("unknown escape sequence '\\{ch}'"),
                            });
                        }
                    }
                }
                b'\r' | b'\n' => {
                    if in_quotes {
                        return Err(LexError {
                            line: self.line,
                            col: self.col,
                            is_eof: false,
                            message: "unclosed quote in Git config value".into(),
                        });
                    }
                    break;
                }
                b'#' | b';' if !in_quotes => {
                    self.consume_to_eol();
                    break;
                }
                _ => {
                    let ch = self.bump_char();
                    out.push(ch);
                    if in_quotes || (ch != ' ' && ch != '\t') {
                        trimmed_len = out.len();
                    }
                }
            }
        }

        out.truncate(trimmed_len);
        if !saw_quote && self.rules.bool_values {
            if out.eq_ignore_ascii_case("true") {
                emit!(line, col, TokenKind::BoolValue(true));
            }
            if out.eq_ignore_ascii_case("false") {
                emit!(line, col, TokenKind::BoolValue(false));
            }
        }
        emit!(line, col, TokenKind::Value(Cow::Owned(out)));
    }

    fn lex_value_desktop(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let mut out = String::new();
        let mut trimmed_len = 0;

        while let Some(b) = self.peek_byte() {
            match b {
                b'\\' => {
                    let esc_line = self.line;
                    let esc_col = self.col;
                    self.bump_ascii();
                    let Some(next) = self.peek_byte() else {
                        return Err(LexError {
                            line: self.line,
                            col: self.col,
                            is_eof: true,
                            message: "trailing backslash at end of file".into(),
                        });
                    };
                    match next {
                        b'\n' | b'\r' => {
                            return Err(LexError {
                                line: esc_line,
                                col: esc_col,
                                is_eof: false,
                                message:
                                    "line continuations are not supported in Desktop Entry values"
                                        .into(),
                            });
                        }
                        b's' => {
                            self.bump_ascii();
                            out.push(' ');
                            trimmed_len = out.len();
                        }
                        b'n' => {
                            self.bump_ascii();
                            out.push('\n');
                            trimmed_len = out.len();
                        }
                        b't' => {
                            self.bump_ascii();
                            out.push('\t');
                            trimmed_len = out.len();
                        }
                        b'r' => {
                            self.bump_ascii();
                            out.push('\r');
                            trimmed_len = out.len();
                        }
                        b'\\' => {
                            self.bump_ascii();
                            out.push('\\');
                            trimmed_len = out.len();
                        }
                        _ => {
                            let ch = self.bump_char();
                            return Err(LexError {
                                line: esc_line,
                                col: esc_col,
                                is_eof: false,
                                message: format!("unknown escape sequence '\\{ch}'"),
                            });
                        }
                    }
                }
                b'\r' | b'\n' => break,
                _ => {
                    let ch = self.bump_char();
                    out.push(ch);
                    if ch != ' ' && ch != '\t' {
                        trimmed_len = out.len();
                    }
                }
            }
        }

        out.truncate(trimmed_len);
        emit!(line, col, TokenKind::Value(Cow::Owned(out)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Dialect;

    #[test]
    fn skips_utf8_bom() {
        let mut lex = Lexer::new("\u{FEFF}[sec]\n", Dialect::Windows.rules());
        let tok = lex.next_token().unwrap();
        assert_eq!(tok.kind, TokenKind::LBracket);
        assert_eq!((tok.line, tok.col), (1, 1));
    }

    #[test]
    fn lexes_section_and_key_value() {
        let mut lex = Lexer::new(
            "  [ My Section ]  \r\n  key  =  val ; keep  \n",
            Dialect::Windows.rules(),
        );

        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::LBracket);
        assert_eq!((t.line, t.col), (1, 3));

        lex.set_mode(Mode::SectionHeader);
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::SectionName("My Section"));
        assert_eq!((t.line, t.col), (1, 5));

        lex.set_mode(Mode::AfterSection);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::RBracket);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::LineStart);
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::Key("key"));
        assert_eq!((t.line, t.col), (2, 3));

        lex.set_mode(Mode::AfterKey);
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::Delimiter);
        assert_eq!((t.line, t.col), (2, 8));

        lex.set_mode(Mode::Value);
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::Value(Cow::Borrowed("val ; keep")));
        assert_eq!((t.line, t.col), (2, 11));

        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Eof);
    }

    #[test]
    fn tracks_utf8_columns() {
        let mut lex = Lexer::new("café = naïve\n", Dialect::Windows.rules());
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::Key("café"));
        assert_eq!((t.line, t.col), (1, 1));

        lex.set_mode(Mode::AfterKey);
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::Delimiter);
        assert_eq!((t.line, t.col), (1, 6));

        lex.set_mode(Mode::Value);
        let t = lex.next_token().unwrap();
        assert_eq!(t.kind, TokenKind::Value(Cow::Borrowed("naïve")));
        assert_eq!((t.line, t.col), (1, 8));
    }

    #[test]
    fn rejects_trailing_text_after_section() {
        let mut lex = Lexer::new("[sec] extra\n", Dialect::Windows.rules());
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::LBracket);
        lex.set_mode(Mode::SectionHeader);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::SectionName("sec")
        );
        lex.set_mode(Mode::AfterSection);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::RBracket);
        let err = lex.next_token().unwrap_err();
        assert_eq!((err.line, err.col), (1, 7));
    }

    #[test]
    fn lexes_git_subsection_and_values() {
        let mut lex = Lexer::new(
            "[remote \"ori\\\"g\\\\in\"] # hdr\n\tval = foo \"a # b\" \\\n\tbar ; cmt\n\tflag = TRUE\n\tqflag = \"true\"\n\tbare # ok\n",
            Dialect::Git.rules(),
        );
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::LBracket);
        lex.set_mode(Mode::SectionHeader);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::SectionName("remote")
        );
        lex.set_mode(Mode::AfterSection);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Subsection(Cow::Owned("ori\"g\\in".into()))
        );
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::RBracket);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Comment(" hdr"));
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("val"));
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Delimiter);
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Owned("foo a # b \tbar".into()))
        );
        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("flag"));
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Delimiter);
        lex.set_mode(Mode::Value);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::BoolValue(true));
        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("qflag"));
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Delimiter);
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Owned("true".into()))
        );
        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("bare"));
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Comment(" ok"));
    }

    #[test]
    fn lexes_git_eof_errors() {
        let mut lex = Lexer::new("\"unclosed", Dialect::Git.rules());
        lex.set_mode(Mode::Value);
        assert!(lex.next_token().unwrap_err().is_eof);

        let mut lex = Lexer::new("abc\\", Dialect::Git.rules());
        lex.set_mode(Mode::Value);
        assert!(lex.next_token().unwrap_err().is_eof);

        let mut lex = Lexer::new("\"bad\\q\"", Dialect::Git.rules());
        lex.set_mode(Mode::Value);
        let err = lex.next_token().unwrap_err();
        assert!(!err.is_eof);
    }

    #[test]
    fn lexes_configparser_delimiters_and_continuations() {
        let src = "\
[options]
install_requires:
    requests>=2.0
    # skipped comment

    [not-a-section]
# section comment
next = \"quoted\" ; literal
";
        let mut lex = Lexer::new(src, Dialect::ConfigParser.rules());
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::LBracket);
        lex.set_mode(Mode::SectionHeader);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::SectionName("options")
        );
        lex.set_mode(Mode::AfterSection);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::RBracket);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::LineStart);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Key("install_requires")
        );
        assert_eq!(lex.last_indent(), 0);
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Delimiter);
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Borrowed(""))
        );
        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::Continuation(0));
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Continuation {
                indent: "    ",
                text: "requests>=2.0",
            }
        );
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Comment(" skipped comment")
        );
        assert_eq!(lex.last_indent(), 4);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Continuation {
                indent: "    ",
                text: "[not-a-section]",
            }
        );
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Comment(" section comment")
        );
        assert_eq!(lex.last_indent(), 0);

        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("next"));
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Delimiter);
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Borrowed("\"quoted\" ; literal"))
        );
    }

    #[test]
    fn lexes_systemd_continuations() {
        let src = "\
[Service]
ExecStart=/usr/bin/app \\
# ignored hash comment
  ; ignored semi comment
    --flag=1 \\
    --flag=2

Next=val
";
        let mut lex = Lexer::new(src, Dialect::Systemd.rules());
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::LBracket);
        lex.set_mode(Mode::SectionHeader);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::SectionName("Service")
        );
        lex.set_mode(Mode::AfterSection);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::RBracket);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("ExecStart"));
        lex.set_mode(Mode::AfterKey);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Delimiter);
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Borrowed("/usr/bin/app \\"))
        );
        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::BackslashContinuation);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Comment(" ignored hash comment")
        );
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Comment(" ignored semi comment")
        );
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::ContinuationLine("    --flag=1 \\")
        );
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::ContinuationLine("    --flag=2")
        );
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Newline);

        lex.set_mode(Mode::LineStart);
        assert_eq!(lex.next_token().unwrap().kind, TokenKind::Key("Next"));
    }

    #[test]
    fn lexes_desktop_escapes_and_errors() {
        let mut lex = Lexer::new(
            r#"\slead\s\n\t\r\\;a;b # c "q"  "#,
            Dialect::Desktop.rules(),
        );
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Owned(" lead \n\t\r\\;a;b # c \"q\"".into()))
        );

        let mut lex = Lexer::new("foo\\s  ", Dialect::Desktop.rules());
        lex.set_mode(Mode::Value);
        assert_eq!(
            lex.next_token().unwrap().kind,
            TokenKind::Value(Cow::Owned("foo ".into()))
        );

        let mut lex = Lexer::new("cont\\\nnext", Dialect::Desktop.rules());
        lex.set_mode(Mode::Value);
        let err = lex.next_token().unwrap_err();
        assert!(!err.is_eof);

        let mut lex = Lexer::new("bad\\x", Dialect::Desktop.rules());
        lex.set_mode(Mode::Value);
        let err = lex.next_token().unwrap_err();
        assert!(!err.is_eof);

        let mut lex = Lexer::new("bad\\;", Dialect::Desktop.rules());
        lex.set_mode(Mode::Value);
        let err = lex.next_token().unwrap_err();
        assert!(!err.is_eof);

        let mut lex = Lexer::new("eof\\", Dialect::Desktop.rules());
        lex.set_mode(Mode::Value);
        assert!(lex.next_token().unwrap_err().is_eof);
    }
}
