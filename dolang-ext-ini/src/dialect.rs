use std::borrow::Cow;

/// Supported INI dialects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Dialect {
    /// Windows INI (`GetPrivateProfileString` conventions).
    Windows,
    /// Git configuration files (`.gitconfig`, `.git/config`, `.gitmodules`).
    Git,
    /// Python `configparser` / RFC 822-style config files.
    ConfigParser,
    /// systemd unit and configuration files (`systemd.syntax(7)`).
    Systemd,
    /// freedesktop.org Desktop Entry files (`.desktop`, `.directory`, `mimeapps.list`).
    Desktop,
}

/// Line-continuation behavior for a dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Continuation {
    /// Values end at the first newline.
    None,
    /// Trailing backslash continues a value across newlines (Git config).
    Backslash,
    /// Indented lines continue a value across newlines (`configparser` / RFC 822).
    Indented,
    /// Trailing unescaped backslash is replaced with a space and continues across
    /// newlines, skipping full-line comments inside the continuation (systemd).
    BackslashSkipComments,
}

/// Value quoting behavior for a dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Quoting {
    /// Trim surrounding horizontal whitespace with no quote stripping or escapes.
    None,
    /// Trim surrounding horizontal whitespace, then strip at most one matching
    /// pair of outer `"` or `'` with no escape processing.
    Win32Outer,
    /// Git double-quoted segments with C-style escapes (`\\`, `\"`, `\n`, `\t`,
    /// `\b`) and inline comments outside quotes.
    Git,
    /// freedesktop.org Desktop Entry string escapes (`\s`, `\n`, `\t`, `\r`,
    /// `\\`) with no quote stripping or inline comments.
    Desktop,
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
    pub(crate) bool_values: bool,
    pub(crate) subsections: bool,
    pub(crate) git_identifiers: bool,
    pub(crate) desktop_identifiers: bool,
    pub(crate) allow_duplicates: bool,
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
    bool_values: false,
    subsections: false,
    git_identifiers: false,
    desktop_identifiers: false,
    allow_duplicates: true,
    continuation: Continuation::None,
    quoting: Quoting::Win32Outer,
    emit_comment_char: ';',
    emit_spaced_delimiter: false,
};

const GIT_RULES: DialectRules = DialectRules {
    comment_semicolon: true,
    comment_hash: true,
    inline_comments: true,
    colon_delimiter: false,
    case_insensitive_sections: true,
    case_insensitive_keys: true,
    allow_root_keys: false,
    bool_values: true,
    subsections: true,
    git_identifiers: true,
    desktop_identifiers: false,
    allow_duplicates: true,
    continuation: Continuation::Backslash,
    quoting: Quoting::Git,
    emit_comment_char: '#',
    emit_spaced_delimiter: true,
};

const CONFIGPARSER_RULES: DialectRules = DialectRules {
    comment_semicolon: true,
    comment_hash: true,
    inline_comments: false,
    colon_delimiter: true,
    case_insensitive_sections: false,
    case_insensitive_keys: true,
    allow_root_keys: false,
    bool_values: false,
    subsections: false,
    git_identifiers: false,
    desktop_identifiers: false,
    allow_duplicates: true,
    continuation: Continuation::Indented,
    quoting: Quoting::None,
    emit_comment_char: '#',
    emit_spaced_delimiter: true,
};

const SYSTEMD_RULES: DialectRules = DialectRules {
    comment_semicolon: true,
    comment_hash: true,
    inline_comments: false,
    colon_delimiter: false,
    case_insensitive_sections: false,
    case_insensitive_keys: false,
    allow_root_keys: false,
    bool_values: false,
    subsections: false,
    git_identifiers: false,
    desktop_identifiers: false,
    allow_duplicates: true,
    continuation: Continuation::BackslashSkipComments,
    quoting: Quoting::None,
    emit_comment_char: '#',
    emit_spaced_delimiter: false,
};

const DESKTOP_RULES: DialectRules = DialectRules {
    comment_semicolon: false,
    comment_hash: true,
    inline_comments: false,
    colon_delimiter: false,
    case_insensitive_sections: false,
    case_insensitive_keys: false,
    allow_root_keys: false,
    bool_values: false,
    subsections: false,
    git_identifiers: false,
    desktop_identifiers: true,
    allow_duplicates: false,
    continuation: Continuation::None,
    quoting: Quoting::Desktop,
    emit_comment_char: '#',
    emit_spaced_delimiter: false,
};

impl Dialect {
    pub(crate) const fn rules(self) -> &'static DialectRules {
        match self {
            Self::Windows => &WINDOWS_RULES,
            Self::Git => &GIT_RULES,
            Self::ConfigParser => &CONFIGPARSER_RULES,
            Self::Systemd => &SYSTEMD_RULES,
            Self::Desktop => &DESKTOP_RULES,
        }
    }

    pub(crate) fn from_sym_name(name: &str) -> Option<Self> {
        match name {
            "WINDOWS" => Some(Self::Windows),
            "GIT" => Some(Self::Git),
            "CONFIGPARSER" => Some(Self::ConfigParser),
            "SYSTEMD" => Some(Self::Systemd),
            "DESKTOP" => Some(Self::Desktop),
            _ => None,
        }
    }

    pub(crate) const fn sym_name(self) -> &'static str {
        match self {
            Self::Windows => "WINDOWS",
            Self::Git => "GIT",
            Self::ConfigParser => "CONFIGPARSER",
            Self::Systemd => "SYSTEMD",
            Self::Desktop => "DESKTOP",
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

    pub(crate) fn section_headers_equal(
        self,
        a_name: &str,
        a_sub: Option<&str>,
        b_name: &str,
        b_sub: Option<&str>,
    ) -> bool {
        self.sections_equal(a_name, b_name) && a_sub == b_sub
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

/// Returns true if `s` ends with an odd number of consecutive backslashes.
pub(crate) fn ends_with_unescaped_backslash(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

pub(crate) fn validate_section_name(name: &str, rules: &DialectRules) -> Result<(), String> {
    if name.is_empty() {
        return Err("INI section name cannot be empty".into());
    }
    if rules.git_identifiers {
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        {
            return Err(format!(
                "Git config section name {name:?} may only contain ASCII letters, digits, '-' and '.'"
            ));
        }
        return Ok(());
    }
    if rules.desktop_identifiers {
        if name.starts_with(is_hspace) || name.ends_with(is_hspace) {
            return Err(format!(
                "Desktop Entry group name {name:?} cannot have leading or trailing whitespace"
            ));
        }
        if !name
            .chars()
            .all(|c| matches!(c, ' '..='~') && c != '[' && c != ']')
        {
            return Err(format!(
                "Desktop Entry group name {name:?} may only contain printable ASCII characters except '[' and ']'"
            ));
        }
        return Ok(());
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

pub(crate) fn validate_subsection_name(
    subsection: &str,
    rules: &DialectRules,
) -> Result<(), String> {
    if !rules.subsections {
        return Err("this INI dialect does not support subsections".into());
    }
    if subsection.contains(['\r', '\n']) {
        return Err(format!(
            "INI subsection name {subsection:?} cannot contain newlines"
        ));
    }
    Ok(())
}

pub(crate) fn validate_key(key: &str, rules: &DialectRules) -> Result<(), String> {
    if key.is_empty() {
        return Err("INI key cannot be empty".into());
    }
    if rules.git_identifiers {
        let mut chars = key.chars();
        let first = chars.next().unwrap();
        if !first.is_ascii_alphabetic() {
            return Err(format!(
                "Git config key {key:?} must start with an ASCII letter"
            ));
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!(
                "Git config key {key:?} may only contain ASCII letters, digits, and '-'"
            ));
        }
        return Ok(());
    }
    if rules.desktop_identifiers {
        if let Some((base, rest)) = key.split_once('[') {
            let Some(locale) = rest.strip_suffix(']') else {
                return Err(format!(
                    "Desktop Entry key {key:?} has malformed locale suffix"
                ));
            };
            if base.is_empty() || !base.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Err(format!(
                    "Desktop Entry key {key:?} base name may only contain ASCII letters, digits, and '-'"
                ));
            }
            if locale.is_empty()
                || !locale
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
            {
                return Err(format!(
                    "Desktop Entry key {key:?} has invalid locale suffix {locale:?}"
                ));
            }
            return Ok(());
        }
        if key.contains(']') {
            return Err(format!("Desktop Entry key {key:?} contains unmatched ']'"));
        }
        if let Some((media_type, subtype)) = key.split_once('/') {
            let is_mime_part = |s: &str| {
                !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '+' | '_'))
            };
            if !is_mime_part(media_type) || !is_mime_part(subtype) {
                return Err(format!(
                    "Desktop Entry MIME key {key:?} must be of the form type/subtype"
                ));
            }
            return Ok(());
        }
        if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!(
                "Desktop Entry key {key:?} may only contain ASCII letters, digits, and '-'"
            ));
        }
        return Ok(());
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
            if rules.quoting != Quoting::Desktop && value.contains(['\r', '\n']) {
                return Err("INI value cannot contain newlines".into());
            }
        }
        Continuation::Backslash => {
            if value.contains('\r') {
                return Err("Git config value cannot contain carriage return".into());
            }
        }
        Continuation::Indented => {
            if value.contains('\r') {
                return Err("configparser value cannot contain carriage return".into());
            }
            for line in value.split('\n').skip(1) {
                let trimmed = line.trim_start_matches(is_hspace);
                if trimmed.starts_with('#') || trimmed.starts_with(';') {
                    return Err(
                        "configparser continuation line cannot start with '#' or ';'".into(),
                    );
                }
            }
        }
        Continuation::BackslashSkipComments => {
            if value.contains(['\r', '\n']) {
                return Err("systemd value cannot contain newlines".into());
            }
            if ends_with_unescaped_backslash(value) {
                return Err("systemd value cannot end with an unescaped backslash".into());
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
