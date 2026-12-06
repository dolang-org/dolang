//! Pattern text to components: tokenizing, brace expansion and validation.

use super::{PatternErrorKind as Kind, compile};

/// The most patterns one pattern may expand to through brace groups that
/// contain a separator.
const EXPANSION_LIMIT: usize = 256;

pub(super) type Result<T> = std::result::Result<T, (Kind, usize)>;

#[derive(Clone, Debug)]
pub(super) struct Token {
    /// Byte offset in the pattern, for errors found after expansion.
    pub(super) at: usize,
    pub(super) kind: TokenKind,
}

#[derive(Clone, Debug)]
pub(super) enum TokenKind {
    Lit(String),
    /// `?`
    Any,
    /// `*`
    Star,
    Class(Class),
    /// `/`
    Sep,
    /// `{a,b}`
    Group(Vec<Vec<Token>>),
}

#[derive(Clone, Debug)]
pub(super) struct Class {
    pub(super) negated: bool,
    /// Inclusive ranges; a single character is a range of one.
    pub(super) ranges: Vec<(char, char)>,
}

/// One path component of a pattern, in the form the graph is keyed on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Component {
    Literal(String),
    /// `**`
    Globstar,
    Pattern {
        /// Anchored regex source for the whole component.
        regex: String,
        /// The regex never applies to a name that starts with `.`.
        dotless: bool,
        /// Anchored regex source for the variants of the component that
        /// start with a literal `.`, which match names `regex` may not.
        dotted: Option<String>,
    },
}

/// One pattern after brace expansion.
pub(super) struct Parsed {
    pub(super) rooted: bool,
    pub(super) components: Vec<Component>,
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// The character after a `\`, which is at `at`.
    fn escaped(&mut self, at: usize) -> Result<char> {
        match self.bump() {
            None => Err((Kind::TrailingEscape, at)),
            Some('/') => Err((Kind::EscapedSeparator, at)),
            Some(c) => Ok(c),
        }
    }

    /// A sequence of tokens, ending at the end of the pattern or, inside a
    /// group, before the `,` or `}` that ends the alternative.
    fn seq(&mut self, in_group: bool) -> Result<Vec<Token>> {
        let mut tokens: Vec<Token> = Vec::new();
        loop {
            let at = self.pos;
            let kind = match self.peek() {
                None => break,
                Some(',' | '}') if in_group => break,
                Some('}') => return Err((Kind::UnmatchedClose, at)),
                Some(c) => {
                    self.bump();
                    match c {
                        '*' => TokenKind::Star,
                        '?' => TokenKind::Any,
                        '/' => TokenKind::Sep,
                        '[' => TokenKind::Class(self.class(at)?),
                        '{' => TokenKind::Group(self.group(at)?),
                        _ => {
                            let c = if c == '\\' { self.escaped(at)? } else { c };
                            if let Some(Token {
                                kind: TokenKind::Lit(lit),
                                ..
                            }) = tokens.last_mut()
                            {
                                lit.push(c);
                                continue;
                            }
                            TokenKind::Lit(c.into())
                        }
                    }
                }
            };
            tokens.push(Token { at, kind });
        }
        Ok(tokens)
    }

    /// The alternatives of a group whose `{`, at `open`, has been consumed.
    fn group(&mut self, open: usize) -> Result<Vec<Vec<Token>>> {
        let mut alternatives = Vec::new();
        loop {
            alternatives.push(self.seq(true)?);
            match self.bump() {
                Some(',') => {}
                Some('}') => return Ok(alternatives),
                _ => return Err((Kind::UnmatchedOpen, open)),
            }
        }
    }

    /// One member of a class: a character that is not the closing `]`.
    fn class_char(&mut self, open: usize) -> Result<char> {
        let at = self.pos;
        match self.bump() {
            None => Err((Kind::UnclosedClass, open)),
            Some('/') => Err((Kind::SeparatorInClass, at)),
            Some('\\') => self.escaped(at),
            Some(c) => Ok(c),
        }
    }

    /// A class whose `[`, at `open`, has been consumed.
    fn class(&mut self, open: usize) -> Result<Class> {
        let negated = self.peek() == Some('!');
        if negated {
            self.bump();
        }
        let mut ranges = Vec::new();
        loop {
            // A `]` directly after the opening is a member.
            if self.peek() == Some(']') && !ranges.is_empty() {
                self.bump();
                return Ok(Class { negated, ranges });
            }
            let at = self.pos;
            let low = self.class_char(open)?;
            // A `-` directly before the closing `]` is a member.
            let rest = &self.src[self.pos..];
            let high = if rest.starts_with('-') && !rest.starts_with("-]") && rest.len() > 1 {
                self.bump();
                self.class_char(open)?
            } else {
                low
            };
            if high < low {
                return Err((Kind::InvalidRange, at));
            }
            ranges.push((low, high));
        }
    }
}

fn has_sep(tokens: &[Token]) -> bool {
    tokens.iter().any(|token| match &token.kind {
        TokenKind::Sep => true,
        TokenKind::Group(alternatives) => alternatives.iter().any(|alt| has_sep(alt)),
        _ => false,
    })
}

/// Expands every group that contains a separator, so that the groups left
/// in each result stay within one component.
fn expand(tokens: &[Token]) -> Result<Vec<Vec<Token>>> {
    let mut out = vec![Vec::new()];
    for token in tokens {
        match &token.kind {
            TokenKind::Group(alternatives) if alternatives.iter().any(|alt| has_sep(alt)) => {
                let mut variants = Vec::new();
                for alt in alternatives {
                    variants.extend(expand(alt)?);
                }
                if out.len() * variants.len() > EXPANSION_LIMIT {
                    return Err((Kind::TooManyAlternatives, token.at));
                }
                out = out
                    .iter()
                    .flat_map(|head| {
                        variants.iter().map(move |tail| {
                            let mut joined = head.clone();
                            joined.extend(tail.iter().cloned());
                            joined
                        })
                    })
                    .collect();
            }
            _ => out.iter_mut().for_each(|seq| seq.push(token.clone())),
        }
    }
    Ok(out)
}

/// The offset of a `*` that directly follows another, searching groups too.
fn adjacent_stars(tokens: &[Token]) -> Option<usize> {
    let pair = tokens.windows(2).find_map(|pair| {
        matches!(
            (&pair[0].kind, &pair[1].kind),
            (TokenKind::Star, TokenKind::Star)
        )
        .then_some(pair[1].at)
    });
    pair.or_else(|| {
        tokens.iter().find_map(|token| match &token.kind {
            TokenKind::Group(alternatives) => {
                alternatives.iter().find_map(|alt| adjacent_stars(alt))
            }
            _ => None,
        })
    })
}

/// Whether a sequence can only be made of groups that each have an
/// alternative matching nothing, so that it can stand for no name at all.
fn can_be_empty(tokens: &[Token]) -> bool {
    tokens.iter().all(|token| match &token.kind {
        TokenKind::Group(alternatives) => alternatives.iter().any(|alt| can_be_empty(alt)),
        _ => false,
    })
}

fn component(tokens: &[Token], hidden: bool) -> Result<Component> {
    if can_be_empty(tokens) {
        return Err((Kind::EmptyComponent, tokens[0].at));
    }
    if let [
        Token {
            kind: TokenKind::Star,
            ..
        },
        Token {
            kind: TokenKind::Star,
            ..
        },
    ] = tokens
    {
        return Ok(Component::Globstar);
    }
    if let Some(at) = adjacent_stars(tokens) {
        return Err((Kind::Globstar, at));
    }
    let literal: Option<String> = tokens
        .iter()
        .map(|token| match &token.kind {
            TokenKind::Lit(lit) => Some(lit.as_str()),
            _ => None,
        })
        .collect();
    if let Some(literal) = literal {
        return Ok(Component::Literal(literal));
    }
    let regex = compile::regex(&[tokens]);
    let starts_dotted = matches!(
        tokens.first(),
        Some(Token { kind: TokenKind::Lit(lit), .. }) if lit.starts_with('.')
    );
    if hidden || starts_dotted {
        return Ok(Component::Pattern {
            regex,
            dotless: false,
            dotted: None,
        });
    }
    let variants = compile::dotted(tokens);
    let variants: Vec<&[Token]> = variants.iter().map(Vec::as_slice).collect();
    Ok(Component::Pattern {
        regex,
        dotless: true,
        dotted: (!variants.is_empty()).then(|| compile::regex(&variants)),
    })
}

/// Parses one pattern into the patterns it expands to.
pub(super) fn parse(src: &str, hidden: bool) -> Result<Vec<Parsed>> {
    let tokens = Parser { src, pos: 0 }.seq(false)?;
    expand(&tokens)?
        .iter()
        .map(|tokens| {
            let (rooted, tokens) = match tokens.split_first() {
                Some((
                    Token {
                        kind: TokenKind::Sep,
                        ..
                    },
                    rest,
                )) => (true, rest),
                _ => (false, tokens.as_slice()),
            };
            if tokens.is_empty() {
                let kind = if rooted {
                    return Ok(Parsed {
                        rooted,
                        components: Vec::new(),
                    });
                } else {
                    Kind::Empty
                };
                return Err((kind, 0));
            }
            let mut components = Vec::new();
            let mut start = 0;
            for end in 0..=tokens.len() {
                let sep = tokens.get(end);
                if sep.is_some_and(|token| !matches!(token.kind, TokenKind::Sep)) {
                    continue;
                }
                if start == end {
                    return Err((
                        Kind::EmptyComponent,
                        sep.map_or(src.len(), |token| token.at),
                    ));
                }
                components.push(component(&tokens[start..end], hidden)?);
                start = end + 1;
            }
            Ok(Parsed { rooted, components })
        })
        .collect()
}
