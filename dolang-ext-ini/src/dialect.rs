use std::borrow::Cow;

/// Supported INI dialects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Dialect {
    /// Windows INI (`GetPrivateProfileString` conventions).
    Windows,
}

/// Line-continuation behavior for a dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Continuation {
    /// Values end at the first newline.
    None,
}

/// Value quoting behavior for a dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Quoting {
    /// Trim surrounding horizontal whitespace, then strip at most one matching
    /// pair of outer `"` or `'` with no escape processing.
    Win32Outer,
}

/// Static lexer, parser, and emitter rules for a dialect.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DialectRules {
    pub(crate) comment_semicolon: bool,
    pub(crate) comment_hash: bool,
    pub(crate) inline_comments: bool,
    pub(crate) colon_delimiter: bool,
    pub(crate) case_insensitive_sections: bool,
    pub(crate) case_insensitive_keys: bool,
    pub(crate) allow_root_keys: bool,
    pub(crate) allow_bare_keys: bool,
    pub(crate) continuation: Continuation,
    pub(crate) quoting: Quoting,
    pub(crate) emit_comment_char: char,
    pub(crate) emit_spaced_delimiter: bool,
}

const WINDOWS_RULES: DialectRules = DialectRules {
    comment_semicolon: true,
    comment_hash: false,
    inline_comments: false,
    colon_delimiter: false,
    case_insensitive_sections: true,
    case_insensitive_keys: true,
    allow_root_keys: true,
    allow_bare_keys: false,
    continuation: Continuation::None,
    quoting: Quoting::Win32Outer,
    emit_comment_char: ';',
    emit_spaced_delimiter: false,
};

impl Dialect {
    pub(crate) const fn rules(self) -> &'static DialectRules {
        match self {
            Self::Windows => &WINDOWS_RULES,
        }
    }

    pub(crate) fn from_sym_name(name: &str) -> Option<Self> {
        match name {
            "WINDOWS" => Some(Self::Windows),
            _ => None,
        }
    }

    pub(crate) const fn sym_name(self) -> &'static str {
        match self {
            Self::Windows => "WINDOWS",
        }
    }

    pub(crate) fn fold_section<'a>(self, name: &'a str) -> Cow<'a, str> {
        if self.rules().case_insensitive_sections {
            fold_lower(name)
        } else {
            Cow::Borrowed(name)
        }
    }

    pub(crate) fn fold_key<'a>(self, key: &'a str) -> Cow<'a, str> {
        if self.rules().case_insensitive_keys {
            fold_lower(key)
        } else {
            Cow::Borrowed(key)
        }
    }

    pub(crate) fn sections_equal(self, a: &str, b: &str) -> bool {
        if self.rules().case_insensitive_sections {
            eq_case_insensitive(a, b)
        } else {
            a == b
        }
    }

    pub(crate) fn keys_equal(self, a: &str, b: &str) -> bool {
        if self.rules().case_insensitive_keys {
            eq_case_insensitive(a, b)
        } else {
            a == b
        }
    }
}

fn fold_lower(s: &str) -> Cow<'_, str> {
    if s.bytes().all(|b| !b.is_ascii_uppercase()) && s.is_ascii() {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.to_lowercase())
    }
}

fn eq_case_insensitive(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

pub(crate) fn is_hspace(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

pub(crate) fn validate_section_name(name: &str, _rules: &DialectRules) -> Result<(), String> {
    if name.is_empty() {
        return Err("INI section name cannot be empty".into());
    }
    if name.starts_with(is_hspace) || name.ends_with(is_hspace) {
        return Err(format!(
            "INI section name {name:?} cannot have leading or trailing whitespace"
        ));
    }
    if name.contains(['\r', '\n', ']']) {
        return Err(format!(
            "INI section name {name:?} cannot contain newlines or ']'"
        ));
    }
    Ok(())
}

pub(crate) fn validate_key(key: &str, rules: &DialectRules) -> Result<(), String> {
    if key.is_empty() {
        return Err("INI key cannot be empty".into());
    }
    if key.starts_with(is_hspace) || key.ends_with(is_hspace) {
        return Err(format!(
            "INI key {key:?} cannot have leading or trailing whitespace"
        ));
    }
    if key.starts_with('[') {
        return Err(format!("INI key {key:?} cannot start with '['"));
    }
    if rules.comment_semicolon && key.starts_with(';') {
        return Err(format!("INI key {key:?} cannot start with ';'"));
    }
    if rules.comment_hash && key.starts_with('#') {
        return Err(format!("INI key {key:?} cannot start with '#'"));
    }
    if key.contains(['\r', '\n', '=']) {
        return Err(format!("INI key {key:?} cannot contain newlines or '='"));
    }
    if rules.colon_delimiter && key.contains(':') {
        return Err(format!("INI key {key:?} cannot contain ':'"));
    }
    Ok(())
}

pub(crate) fn validate_value(value: &str, rules: &DialectRules) -> Result<(), String> {
    match rules.continuation {
        Continuation::None => {
            if value.contains(['\r', '\n']) {
                return Err("INI value cannot contain newlines".into());
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_comment(text: &str) -> Result<(), String> {
    if text.contains(['\r', '\n']) {
        return Err("INI comment cannot contain newlines".into());
    }
    Ok(())
}
