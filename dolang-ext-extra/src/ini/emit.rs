use std::{collections::HashSet, fmt::Write};

use crate::ini::{
    dialect::{
        Continuation, Dialect, DialectRules, Quoting, is_hspace, validate_comment, validate_key,
        validate_section_name, validate_subsection_name, validate_value,
    },
    parse::{IniDoc, IniItem, IniValue},
};

/// Kind of emit/encode error exposed via `ini.EmitError.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmitErrorKind {
    Cycle,
    InvalidSection,
    InvalidKey,
    InvalidValue,
    DuplicateSection,
    DuplicateKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EmitFault {
    pub(crate) kind: EmitErrorKind,
    pub(crate) message: String,
}

/// Formats a string value according to dialect quoting rules so it round-trips cleanly.
pub(crate) fn format_value(value: &str, rules: &DialectRules) -> Result<String, EmitFault> {
    validate_value(value, rules).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidValue,
        message,
    })?;

    match rules.quoting {
        Quoting::None => Ok(value.to_owned()),
        Quoting::Win32Outer => {
            let needs_padding_quote = value.starts_with(is_hspace) || value.ends_with(is_hspace);
            let wrapped_double = value.len() >= 2 && value.starts_with('"') && value.ends_with('"');
            let wrapped_single =
                value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'');

            if wrapped_double {
                Ok(format!("'{value}'"))
            } else if wrapped_single || needs_padding_quote {
                Ok(format!("\"{value}\""))
            } else {
                Ok(value.to_owned())
            }
        }
        Quoting::Git => {
            let needs_quotes = value.starts_with(is_hspace)
                || value.ends_with(is_hspace)
                || value.contains(['#', ';', '"'])
                || (rules.bool_values
                    && (value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false")));

            let mut out = String::with_capacity(value.len() + if needs_quotes { 2 } else { 0 });
            if needs_quotes {
                out.push('"');
            }
            for ch in value.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\t' => out.push_str("\\t"),
                    '\x08' => out.push_str("\\b"),
                    _ => out.push(ch),
                }
            }
            if needs_quotes {
                out.push('"');
            }
            Ok(out)
        }
        Quoting::Desktop => {
            let lead_end = value.len() - value.trim_start_matches(' ').len();
            let trail_start = value.trim_end_matches(' ').len();
            let mut out = String::with_capacity(value.len());
            for (idx, ch) in value.char_indices() {
                if ch == ' ' && (idx < lead_end || idx >= trail_start) {
                    out.push_str("\\s");
                } else {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\t' => out.push_str("\\t"),
                        '\r' => out.push_str("\\r"),
                        _ => out.push(ch),
                    }
                }
            }
            Ok(out)
        }
    }
}

pub(crate) fn write_entry(
    out: &mut String,
    key: &str,
    value: &IniValue,
    rules: &DialectRules,
) -> Result<(), EmitFault> {
    validate_key(key, rules).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidKey,
        message,
    })?;
    let formatted = match value {
        IniValue::Str(s) => format_value(s, rules)?,
        IniValue::Bool(b) => {
            if !rules.bool_values {
                return Err(EmitFault {
                    kind: EmitErrorKind::InvalidValue,
                    message: "this INI dialect does not support boolean values".into(),
                });
            }
            if *b { "true" } else { "false" }.to_owned()
        }
    };
    if rules.continuation == Continuation::Indented && formatted.contains('\n') {
        let _ = writeln!(out, "{key} =");
        for line in formatted.split('\n') {
            if line.is_empty() {
                out.push('\n');
            } else {
                let _ = writeln!(out, "    {line}");
            }
        }
    } else if rules.emit_spaced_delimiter {
        if formatted.is_empty() {
            let _ = writeln!(out, "{key} =");
        } else {
            let _ = writeln!(out, "{key} = {formatted}");
        }
    } else {
        let _ = writeln!(out, "{key}={formatted}");
    }
    Ok(())
}

pub(crate) fn write_comment(
    out: &mut String,
    text: &str,
    rules: &DialectRules,
) -> Result<(), EmitFault> {
    validate_comment(text).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidValue,
        message,
    })?;
    let _ = writeln!(out, "{}{text}", rules.emit_comment_char);
    Ok(())
}

pub(crate) fn write_section_header(
    out: &mut String,
    name: &str,
    subsection: Option<&str>,
    rules: &DialectRules,
) -> Result<(), EmitFault> {
    validate_section_name(name, rules).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidSection,
        message,
    })?;
    if let Some(sub) = subsection {
        validate_subsection_name(sub, rules).map_err(|message| EmitFault {
            kind: EmitErrorKind::InvalidSection,
            message,
        })?;
        let mut escaped = String::with_capacity(sub.len());
        for ch in sub.chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                _ => escaped.push(ch),
            }
        }
        let _ = writeln!(out, "[{name} \"{escaped}\"]");
    } else {
        let _ = writeln!(out, "[{name}]");
    }
    Ok(())
}

pub(crate) fn emit_ini(doc: &IniDoc, dialect: Dialect) -> Result<String, EmitFault> {
    let rules = dialect.rules();
    let mut out = String::new();
    let mut wrote_anything = false;

    let mut seen = HashSet::new();
    for item in &doc.preamble {
        match item {
            IniItem::Entry { key, value } => {
                if !rules.allow_root_keys {
                    return Err(EmitFault {
                        kind: EmitErrorKind::InvalidKey,
                        message: "this INI dialect does not allow root-level keys".into(),
                    });
                }
                if !rules.allow_duplicates {
                    let folded = dialect.fold_key(key).into_owned();
                    if !seen.insert(folded) {
                        return Err(EmitFault {
                            kind: EmitErrorKind::DuplicateKey,
                            message: format!("duplicate key {key:?}"),
                        });
                    }
                }
                write_entry(&mut out, key, value, rules)?;
            }
            IniItem::Comment(text) => write_comment(&mut out, text, rules)?,
        }
        wrote_anything = true;
    }

    seen.clear();
    let mut seen_keys = HashSet::new();
    for section in &doc.sections {
        if !rules.allow_duplicates {
            let folded = dialect.fold_section(&section.name).into_owned();
            if !seen.insert(folded) {
                return Err(EmitFault {
                    kind: EmitErrorKind::DuplicateSection,
                    message: format!("duplicate section {:?}", section.name),
                });
            }
            seen_keys.clear();
        }
        if wrote_anything {
            out.push('\n');
        }
        write_section_header(
            &mut out,
            &section.name,
            section.subsection.as_deref(),
            rules,
        )?;
        for item in &section.items {
            match item {
                IniItem::Entry { key, value } => {
                    if !rules.allow_duplicates {
                        let folded = dialect.fold_key(key).into_owned();
                        if !seen_keys.insert(folded) {
                            return Err(EmitFault {
                                kind: EmitErrorKind::DuplicateKey,
                                message: format!(
                                    "duplicate key {key:?} in section {:?}",
                                    section.name
                                ),
                            });
                        }
                    }
                    write_entry(&mut out, key, value, rules)?;
                }
                IniItem::Comment(text) => write_comment(&mut out, text, rules)?,
            }
        }
        wrote_anything = true;
    }

    Ok(out)
}
