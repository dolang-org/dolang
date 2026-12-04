//! Bash-style brace expansion.
//!
//! A word is parsed once into a product of parts, each a literal, an
//! alternation or a sequence. Alternations and sequences each hold the
//! position of their current value, and the parts are advanced like an
//! odometer, so words are produced lazily and memory stays proportional to the
//! input.
//!
//! The group expanded is the first `{` with a balanced `}` whose contents hold
//! a top-level comma or form a valid sequence; any other brace is literal, and
//! the search goes on inside and after it. Bash differs in one corner: a group
//! with two or more top-level `..` and a nested group, such as
//! `{a..c..{1,2}}`, stays literal there, while here the nested group expands.

/// A sequence expression, `{X..Y}` or `{X..Y..N}`.
struct Seq {
    start: i128,
    end: i128,
    /// Signed toward `end`.
    step: i128,
    /// Zero-padded width; 0 for none.
    width: usize,
    chars: bool,
}

impl Seq {
    fn parse(text: &str) -> Option<Seq> {
        let mut pieces = text.split("..");
        let (lhs, rhs) = (pieces.next()?, pieces.next()?);
        let step = match pieces.next() {
            Some(step) => int(step)?.abs().max(1),
            None => 1,
        };
        if pieces.next().is_some() {
            return None;
        }
        let (start, end, width, chars) = match (letter(lhs), letter(rhs)) {
            (Some(start), Some(end)) => (start, end, 0, true),
            _ => (int(lhs)?, int(rhs)?, width(lhs).max(width(rhs)), false),
        };
        let step = if start <= end { step } else { -step };
        Some(Seq {
            start,
            end,
            step,
            width,
            chars,
        })
    }

    fn contains(&self, value: i128) -> bool {
        if self.step > 0 {
            value <= self.end
        } else {
            value >= self.end
        }
    }

    fn render(&self, value: i128, out: &mut String) {
        use std::fmt::Write;

        if self.chars {
            // Both endpoints are ASCII letters, and every value lies between them.
            out.push(char::from(value as u8));
        } else {
            let _ = write!(out, "{value:0width$}", width = self.width);
        }
    }
}

/// An integer endpoint or step: `[+-]?[0-9]+`, within `i64`.
fn int(text: &str) -> Option<i128> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok().map(i128::from)
}

fn letter(text: &str) -> Option<i128> {
    match text.as_bytes() {
        [b] if b.is_ascii_alphabetic() => Some(i128::from(*b)),
        _ => None,
    }
}

/// The width an endpoint written with a leading zero pads to.
fn width(text: &str) -> usize {
    let padded =
        (text.len() > 1 && text.starts_with('0')) || (text.len() > 2 && text.starts_with("-0"));
    if padded { text.len() } else { 0 }
}

enum Part {
    Lit(String),
    /// Alternatives other than the current one stay at their first word.
    Alt {
        alts: Vec<Vec<Part>>,
        index: usize,
    },
    Seq {
        seq: Seq,
        value: i128,
    },
}

impl Part {
    /// Moves to the next value, or back to the first and returns false.
    fn advance(&mut self) -> bool {
        match self {
            Part::Lit(_) => false,
            Part::Alt { alts, index } => {
                if advance(&mut alts[*index]) {
                    return true;
                }
                *index = (*index + 1) % alts.len();
                *index != 0
            }
            Part::Seq { seq, value } => {
                let next = *value + seq.step;
                if seq.contains(next) {
                    *value = next;
                    true
                } else {
                    *value = seq.start;
                    false
                }
            }
        }
    }

    fn render(&self, out: &mut String) {
        match self {
            Part::Lit(text) => out.push_str(text),
            Part::Alt { alts, index } => render(&alts[*index], out),
            Part::Seq { seq, value } => seq.render(*value, out),
        }
    }
}

/// Advances a product, rightmost part fastest.
fn advance(parts: &mut [Part]) -> bool {
    parts.iter_mut().rev().any(Part::advance)
}

fn render(parts: &[Part], out: &mut String) {
    for part in parts {
        part.render(out);
    }
}

/// Byte indices of the unescaped occurrences of the ASCII characters in `set`.
fn unescaped(text: &str, set: &[u8]) -> impl Iterator<Item = (usize, u8)> {
    let mut escaped = false;
    text.bytes().enumerate().filter(move |&(_, b)| {
        let hit = !escaped && set.contains(&b);
        escaped = !escaped && b == b'\\';
        hit
    })
}

/// The index of the `}` closing the `{` at `open`.
fn close(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, b) in unescaped(&text[open + 1..], b"{}") {
        if b == b'{' {
            depth += 1;
        } else if depth == 0 {
            return Some(open + 1 + i);
        } else {
            depth -= 1;
        }
    }
    None
}

/// Splits a group's contents at top-level commas, if it has any.
fn alternatives(text: &str) -> Option<Vec<&str>> {
    let mut depth = 0usize;
    let mut alts = Vec::new();
    let mut start = 0;
    for (i, b) in unescaped(text, b"{},") {
        match b {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ if depth == 0 => {
                alts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if alts.is_empty() {
        return None;
    }
    alts.push(&text[start..]);
    Some(alts)
}

/// Finds the group to expand: its braces' indices and the part it becomes.
fn group(text: &str) -> Option<(usize, usize, Part)> {
    unescaped(text, b"{").find_map(|(open, _)| {
        let close = close(text, open)?;
        let inner = &text[open + 1..close];
        let part = if let Some(alts) = alternatives(inner) {
            Part::Alt {
                alts: alts.into_iter().map(parse).collect(),
                index: 0,
            }
        } else {
            let seq = Seq::parse(inner)?;
            Part::Seq {
                value: seq.start,
                seq,
            }
        };
        Some((open, close, part))
    })
}

/// Removes escaping backslashes; a trailing one stays.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    out
}

fn parse(mut text: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    while let Some((open, close, part)) = group(text) {
        if open > 0 {
            parts.push(Part::Lit(unescape(&text[..open])));
        }
        parts.push(part);
        text = &text[close + 1..];
    }
    if !text.is_empty() {
        parts.push(Part::Lit(unescape(text)));
    }
    parts
}

/// The words a brace expansion produces, in order.
pub(crate) struct Words {
    parts: Vec<Part>,
    started: bool,
    done: bool,
}

impl Iterator for Words {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        if self.done {
            return None;
        }
        if self.started && !advance(&mut self.parts) {
            self.done = true;
            return None;
        }
        self.started = true;
        let mut word = String::new();
        render(&self.parts, &mut word);
        Some(word)
    }
}

/// Expands the braces in an unquoted word as Bash does.
pub(crate) fn expand(word: &str) -> Words {
    Words {
        parts: parse(word),
        started: false,
        done: false,
    }
}
