use std::fmt::Write;

use crate::{
    dialect::{
        Dialect, DialectRules, Quoting, is_hspace, validate_comment, validate_key,
        validate_section_name, validate_value,
    },
    parse::{IniDoc, IniItem},
};

/// Kind of emit/encode error exposed via `ini.EmitError.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmitErrorKind {
    Cycle,
    InvalidSection,
    InvalidKey,
    InvalidValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EmitFault {
    pub(crate) kind: EmitErrorKind,
    pub(crate) message: String,
}

/// Formats a value according to dialect quoting rules so it round-trips cleanly.
pub(crate) fn format_value(value: &str, rules: &DialectRules) -> Result<String, EmitFault> {
    validate_value(value, rules).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidValue,
        message,
    })?;

    match rules.quoting {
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
    }
}

pub(crate) fn write_entry(
    out: &mut String,
    key: &str,
    value: &str,
    rules: &DialectRules,
) -> Result<(), EmitFault> {
    validate_key(key, rules).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidKey,
        message,
    })?;
    let formatted = format_value(value, rules)?;
    if rules.emit_spaced_delimiter {
        let _ = writeln!(out, "{key} = {formatted}");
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
    rules: &DialectRules,
) -> Result<(), EmitFault> {
    validate_section_name(name, rules).map_err(|message| EmitFault {
        kind: EmitErrorKind::InvalidSection,
        message,
    })?;
    let _ = writeln!(out, "[{name}]");
    Ok(())
}

pub(crate) fn emit_ini(doc: &IniDoc, dialect: Dialect) -> Result<String, EmitFault> {
    let rules = dialect.rules();
    let mut out = String::new();
    let mut wrote_anything = false;

    for item in &doc.preamble {
        match item {
            IniItem::Entry { key, value } => write_entry(&mut out, key, value, rules)?,
            IniItem::Comment(text) => write_comment(&mut out, text, rules)?,
        }
        wrote_anything = true;
    }

    for section in &doc.sections {
        if wrote_anything {
            out.push('\n');
        }
        write_section_header(&mut out, &section.name, rules)?;
        for item in &section.items {
            match item {
                IniItem::Entry { key, value } => write_entry(&mut out, key, value, rules)?,
                IniItem::Comment(text) => write_comment(&mut out, text, rules)?,
            }
        }
        wrote_anything = true;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{IniSection, parse_ini};

    #[test]
    fn round_trips_windows_values() {
        let doc = IniDoc {
            preamble: vec![
                IniItem::Comment(" header".into()),
                IniItem::Entry {
                    key: "root".into(),
                    value: "  spaced  ".into(),
                },
            ],
            sections: vec![
                IniSection {
                    name: "App".into(),
                    items: vec![
                        IniItem::Entry {
                            key: "plain".into(),
                            value: "hello".into(),
                        },
                        IniItem::Entry {
                            key: "double_quoted".into(),
                            value: "\"inner\"".into(),
                        },
                        IniItem::Entry {
                            key: "single_quoted".into(),
                            value: "'inner'".into(),
                        },
                        IniItem::Entry {
                            key: "semi".into(),
                            value: "a ; b".into(),
                        },
                    ],
                },
                IniSection {
                    name: "Other".into(),
                    items: vec![IniItem::Comment(" empty section".into())],
                },
            ],
        };

        let emitted = emit_ini(&doc, Dialect::Windows).unwrap();
        let reparsed = parse_ini(&emitted, Dialect::Windows).unwrap();
        assert_eq!(reparsed, doc);
    }

    #[test]
    fn rejects_invalid_emit_inputs() {
        let rules = Dialect::Windows.rules();
        assert_eq!(
            write_section_header(&mut String::new(), "bad]name", rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidSection
        );
        assert_eq!(
            write_entry(&mut String::new(), "a=b", "v", rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidKey
        );
        assert_eq!(
            write_entry(&mut String::new(), "k", "line1\nline2", rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidValue
        );
    }
}
