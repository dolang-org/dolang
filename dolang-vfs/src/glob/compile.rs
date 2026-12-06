//! Component tokens to regex source.

use super::parse::{Token, TokenKind};
use std::fmt::Write as _;

fn emit(tokens: &[Token], out: &mut String) {
    for token in tokens {
        match &token.kind {
            TokenKind::Lit(lit) => out.push_str(&regex::escape(lit)),
            TokenKind::Any => out.push('.'),
            TokenKind::Star => out.push_str(".*"),
            TokenKind::Class(class) => {
                out.push('[');
                if class.negated {
                    out.push('^');
                }
                for (low, high) in &class.ranges {
                    let (low, high) = (u32::from(*low), u32::from(*high));
                    write!(out, r"\x{{{low:x}}}-\x{{{high:x}}}").unwrap();
                }
                out.push(']');
            }
            TokenKind::Group(alternatives) => {
                out.push_str("(?:");
                for (index, alt) in alternatives.iter().enumerate() {
                    if index > 0 {
                        out.push('|');
                    }
                    emit(alt, out);
                }
                out.push(')');
            }
            TokenKind::Sep => unreachable!("separators are split out before compilation"),
        }
    }
}

/// Anchored regex source matching a name against any of `variants`.
pub(super) fn regex(variants: &[&[Token]]) -> String {
    let mut out = String::from(r"(?s)\A(?:");
    for (index, variant) in variants.iter().enumerate() {
        if index > 0 {
            out.push('|');
        }
        emit(variant, &mut out);
    }
    out.push_str(r")\z");
    out
}

/// The variants of a component that start with a literal `.`, found by
/// distributing the groups it starts with over what follows them.
pub(super) fn dotted(tokens: &[Token]) -> Vec<Vec<Token>> {
    match tokens.split_first() {
        Some((first, rest)) => match &first.kind {
            TokenKind::Lit(lit) if lit.starts_with('.') => vec![tokens.to_vec()],
            TokenKind::Group(alternatives) => alternatives
                .iter()
                .flat_map(|alt| {
                    let mut joined = alt.clone();
                    joined.extend(rest.iter().cloned());
                    dotted(&joined)
                })
                .collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}
