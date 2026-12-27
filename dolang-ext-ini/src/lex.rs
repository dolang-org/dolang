use crate::dialect::DialectRules;

/// Parser-driven lexer mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Start of a logical line: blank line, comment, `[` section start, or key.
    LineStart,
    /// Inside `[...]`, scanning the section name up to `]` or end of line.
    SectionHeader,
    /// Expecting `]` and then end of line after a section header.
    AfterSection,
    /// After a key, expecting the key-value delimiter (`=` or `:`).
    AfterKey,
    /// After a delimiter, scanning the value to end of line.
    Value,
}

/// Token kind produced by [`Lexer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind<'a> {
    Eof,
    Newline,
    Comment(&'a str),
    LBracket,
    SectionName(&'a str),
    RBracket,
    Key(&'a str),
    Delimiter,
    Value(&'a str),
}

/// A lexed token with 1-based line and character column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    pub(crate) message: String,
}

/// Hand-written DFA lexer with parser-driven modes and no backtracking.
pub(crate) struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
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
            mode: Mode::LineStart,
            rules,
        }
    }

    pub(crate) fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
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
        }
    }

    fn lex_line_start(&mut self) -> Result<Token<'a>, LexError> {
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
            emit!(line, col, TokenKind::Comment(text));
        }

        if b == b'[' {
            self.bump_ascii();
            emit!(line, col, TokenKind::LBracket);
        }

        // Scan key up to delimiter, newline, or EOF, tracking trimmed end without backtracking.
        let start = self.pos;
        let mut trimmed_end = start;
        while let Some(b) = self.peek_byte() {
            if b == b'\r' || b == b'\n' || self.is_delimiter(b) {
                break;
            }
            let ch = self.bump_char();
            if ch != ' ' && ch != '\t' {
                trimmed_end = self.pos;
            }
        }
        emit!(line, col, TokenKind::Key(&self.src[start..trimmed_end]));
    }

    fn lex_section_header(&mut self) -> Result<Token<'a>, LexError> {
        self.skip_hspace();
        let line = self.line;
        let col = self.col;

        let start = self.pos;
        let mut trimmed_end = start;
        while let Some(b) = self.peek_byte() {
            if b == b']' || b == b'\r' || b == b'\n' {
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
            message: format!("unexpected trailing text after section header: {rest:?}"),
        })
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

        let rest = self.consume_to_eol();
        Err(LexError {
            line,
            col,
            message: format!("expected '=' after key, found {rest:?}"),
        })
    }

    fn lex_value(&mut self) -> Result<Token<'a>, LexError> {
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
        emit!(line, col, TokenKind::Value(&self.src[start..trimmed_end]));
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
        assert_eq!(t.kind, TokenKind::Value("val ; keep"));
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
        assert_eq!(t.kind, TokenKind::Value("naïve"));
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
}
