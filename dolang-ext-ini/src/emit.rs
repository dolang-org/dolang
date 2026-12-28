use std::{collections::HashSet, fmt::Write};

use crate::{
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
                    value: IniValue::Str("  spaced  ".into()),
                },
            ],
            sections: vec![
                IniSection {
                    name: "App".into(),
                    subsection: None,
                    items: vec![
                        IniItem::Entry {
                            key: "plain".into(),
                            value: IniValue::Str("hello".into()),
                        },
                        IniItem::Entry {
                            key: "double_quoted".into(),
                            value: IniValue::Str("\"inner\"".into()),
                        },
                        IniItem::Entry {
                            key: "single_quoted".into(),
                            value: IniValue::Str("'inner'".into()),
                        },
                        IniItem::Entry {
                            key: "semi".into(),
                            value: IniValue::Str("a ; b".into()),
                        },
                    ],
                },
                IniSection {
                    name: "Other".into(),
                    subsection: None,
                    items: vec![IniItem::Comment(" empty section".into())],
                },
            ],
        };

        let emitted = emit_ini(&doc, Dialect::Windows).unwrap();
        let reparsed = parse_ini(&emitted, Dialect::Windows).unwrap();
        assert_eq!(reparsed, doc);
    }

    #[test]
    fn round_trips_git_values_and_subsections() {
        let doc = IniDoc {
            preamble: vec![IniItem::Comment(" git config".into())],
            sections: vec![
                IniSection {
                    name: "core".into(),
                    subsection: None,
                    items: vec![
                        IniItem::Entry {
                            key: "bare".into(),
                            value: IniValue::Bool(true),
                        },
                        IniItem::Entry {
                            key: "filemode".into(),
                            value: IniValue::Bool(false),
                        },
                        IniItem::Entry {
                            key: "str-true".into(),
                            value: IniValue::Str("true".into()),
                        },
                        IniItem::Entry {
                            key: "str-false".into(),
                            value: IniValue::Str("FALSE".into()),
                        },
                        IniItem::Entry {
                            key: "empty".into(),
                            value: IniValue::Str("".into()),
                        },
                        IniItem::Entry {
                            key: "escapes".into(),
                            value: IniValue::Str("a\nb\tc\x08d\\e\"f # ;".into()),
                        },
                        IniItem::Entry {
                            key: "padded".into(),
                            value: IniValue::Str("  hi  ".into()),
                        },
                    ],
                },
                IniSection {
                    name: "remote".into(),
                    subsection: Some("ori\"g\\in".into()),
                    items: vec![IniItem::Entry {
                        key: "url".into(),
                        value: IniValue::Str("https://example.com/repo.git".into()),
                    }],
                },
            ],
        };

        let emitted = emit_ini(&doc, Dialect::Git).unwrap();
        assert!(emitted.contains("bare = true\n"));
        assert!(emitted.contains("str-true = \"true\"\n"));
        assert!(emitted.contains("empty =\n"));
        assert!(emitted.contains("[remote \"ori\\\"g\\\\in\"]\n"));
        let reparsed = parse_ini(&emitted, Dialect::Git).unwrap();
        assert_eq!(reparsed, doc);
    }

    #[test]
    fn rejects_invalid_emit_inputs() {
        let rules = Dialect::Windows.rules();
        assert_eq!(
            write_section_header(&mut String::new(), "bad]name", None, rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidSection
        );
        assert_eq!(
            write_section_header(&mut String::new(), "sec", Some("sub"), rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidSection
        );
        assert_eq!(
            write_entry(&mut String::new(), "a=b", &IniValue::Str("v".into()), rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidKey
        );
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("line1\nline2".into()),
                rules
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(&mut String::new(), "k", &IniValue::Bool(true), rules)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidValue
        );

        let git = Dialect::Git.rules();
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("bad\rval".into()),
                git
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(&mut String::new(), "1bad", &IniValue::Str("v".into()), git)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidKey
        );
        assert_eq!(
            write_section_header(&mut String::new(), "bad sec", None, git)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidSection
        );

        let cp = Dialect::ConfigParser.rules();
        assert_eq!(
            write_entry(&mut String::new(), "a:b", &IniValue::Str("v".into()), cp)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidKey
        );
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("bad\rval".into()),
                cp
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("first\n# comment".into()),
                cp
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("first\n  ; comment".into()),
                cp
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
    }

    #[test]
    fn round_trips_configparser_values() {
        let doc = IniDoc {
            preamble: vec![IniItem::Comment(" config".into())],
            sections: vec![IniSection {
                name: "options".into(),
                subsection: None,
                items: vec![
                    IniItem::Entry {
                        key: "empty".into(),
                        value: IniValue::Str("".into()),
                    },
                    IniItem::Entry {
                        key: "quoted".into(),
                        value: IniValue::Str("\"hi\" # not comment ; literal".into()),
                    },
                    IniItem::Entry {
                        key: "install_requires".into(),
                        value: IniValue::Str("requests>=2.0\n\nclick>=8.0".into()),
                    },
                    IniItem::Entry {
                        key: "indented_first".into(),
                        value: IniValue::Str("  indented\nbase".into()),
                    },
                ],
            }],
        };

        let emitted = emit_ini(&doc, Dialect::ConfigParser).unwrap();
        assert!(emitted.contains("empty =\n"));
        assert!(emitted.contains("install_requires =\n    requests>=2.0\n\n    click>=8.0\n"));
        assert!(emitted.contains("indented_first =\n      indented\n    base\n"));
        let reparsed = parse_ini(&emitted, Dialect::ConfigParser).unwrap();
        assert_eq!(reparsed, doc);
    }

    #[test]
    fn round_trips_systemd_values_and_rejects_invalid() {
        let doc = IniDoc {
            preamble: vec![IniItem::Comment(" unit file".into())],
            sections: vec![
                IniSection {
                    name: "Service".into(),
                    subsection: None,
                    items: vec![
                        IniItem::Entry {
                            key: "ExecStart".into(),
                            value: IniValue::Str("".into()),
                        },
                        IniItem::Entry {
                            key: "ExecStart".into(),
                            value: IniValue::Str("/usr/bin/app --flag=1".into()),
                        },
                        IniItem::Entry {
                            key: "Environment".into(),
                            value: IniValue::Str("\"FOO=a # b; c\"".into()),
                        },
                        IniItem::Entry {
                            key: "EvenBackslash".into(),
                            value: IniValue::Str("foo\\\\".into()),
                        },
                    ],
                },
                IniSection {
                    name: "service".into(),
                    subsection: None,
                    items: vec![IniItem::Entry {
                        key: "key".into(),
                        value: IniValue::Str("distinct".into()),
                    }],
                },
            ],
        };

        let emitted = emit_ini(&doc, Dialect::Systemd).unwrap();
        assert_eq!(
            emitted,
            "# unit file\n\n[Service]\nExecStart=\nExecStart=/usr/bin/app --flag=1\nEnvironment=\"FOO=a # b; c\"\nEvenBackslash=foo\\\\\n\n[service]\nkey=distinct\n"
        );
        let reparsed = parse_ini(&emitted, Dialect::Systemd).unwrap();
        assert_eq!(reparsed, doc);

        let sys = Dialect::Systemd.rules();
        assert_eq!(
            write_entry(&mut String::new(), "k", &IniValue::Str("a\nb".into()), sys)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(&mut String::new(), "k", &IniValue::Str("a\rb".into()), sys)
                .unwrap_err()
                .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("trailing\\".into()),
                sys
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
        assert_eq!(
            write_entry(
                &mut String::new(),
                "k",
                &IniValue::Str("three\\\\\\".into()),
                sys
            )
            .unwrap_err()
            .kind,
            EmitErrorKind::InvalidValue
        );
    }

    #[test]
    fn round_trips_desktop_values_and_rejects_invalid() {
        let doc = IniDoc {
            preamble: vec![IniItem::Comment(" desktop entry".into())],
            sections: vec![
                IniSection {
                    name: "Desktop Entry".into(),
                    subsection: None,
                    items: vec![
                        IniItem::Entry {
                            key: "Name".into(),
                            value: IniValue::Str("My App".into()),
                        },
                        IniItem::Entry {
                            key: "Name[de_DE]".into(),
                            value: IniValue::Str("Meine App".into()),
                        },
                        IniItem::Entry {
                            key: "Padded".into(),
                            value: IniValue::Str("  hi  ".into()),
                        },
                        IniItem::Entry {
                            key: "AllSpaces".into(),
                            value: IniValue::Str("   ".into()),
                        },
                        IniItem::Entry {
                            key: "Escaped".into(),
                            value: IniValue::Str("a\nb\tc\rd\\e;f # g \"h\"".into()),
                        },
                        IniItem::Entry {
                            key: "Empty".into(),
                            value: IniValue::Str("".into()),
                        },
                    ],
                },
                IniSection {
                    name: "Default Applications".into(),
                    subsection: None,
                    items: vec![IniItem::Entry {
                        key: "text/plain".into(),
                        value: IniValue::Str("editor.desktop;".into()),
                    }],
                },
            ],
        };

        let emitted = emit_ini(&doc, Dialect::Desktop).unwrap();
        assert_eq!(
            emitted,
            "# desktop entry\n\n[Desktop Entry]\nName=My App\nName[de_DE]=Meine App\nPadded=\\s\\shi\\s\\s\nAllSpaces=\\s\\s\\s\nEscaped=a\\nb\\tc\\rd\\\\e;f # g \"h\"\nEmpty=\n\n[Default Applications]\ntext/plain=editor.desktop;\n"
        );
        let reparsed = parse_ini(&emitted, Dialect::Desktop).unwrap();
        assert_eq!(reparsed, doc);

        // Reject duplicate group
        let dup_sec = IniDoc {
            preamble: vec![],
            sections: vec![
                IniSection {
                    name: "Desktop Entry".into(),
                    subsection: None,
                    items: vec![],
                },
                IniSection {
                    name: "Desktop Entry".into(),
                    subsection: None,
                    items: vec![],
                },
            ],
        };
        assert_eq!(
            emit_ini(&dup_sec, Dialect::Desktop).unwrap_err().kind,
            EmitErrorKind::DuplicateSection
        );

        // Reject duplicate key
        let dup_key = IniDoc {
            preamble: vec![],
            sections: vec![IniSection {
                name: "Desktop Entry".into(),
                subsection: None,
                items: vec![
                    IniItem::Entry {
                        key: "Name".into(),
                        value: IniValue::Str("a".into()),
                    },
                    IniItem::Entry {
                        key: "Name".into(),
                        value: IniValue::Str("b".into()),
                    },
                ],
            }],
        };
        assert_eq!(
            emit_ini(&dup_key, Dialect::Desktop).unwrap_err().kind,
            EmitErrorKind::DuplicateKey
        );

        // Reject root-level preamble entry for every dialect where allow_root_keys == false
        let with_preamble_entry = IniDoc {
            preamble: vec![IniItem::Entry {
                key: "Root".into(),
                value: IniValue::Str("val".into()),
            }],
            sections: vec![],
        };
        for d in [
            Dialect::Git,
            Dialect::ConfigParser,
            Dialect::Systemd,
            Dialect::Desktop,
        ] {
            assert_eq!(
                emit_ini(&with_preamble_entry, d).unwrap_err().kind,
                EmitErrorKind::InvalidKey,
                "expected InvalidKey for preamble entry in {d:?}"
            );
        }
    }
}
