//! indicatif's template mini-language, which renders interactive scopes.

use indicatif as ix;

use super::{Attr, BAR_CHARS, Color, ElementStyle, Style, Units, cap_status, effective_indent};

impl Color {
    fn fg_fmt(self, s: &mut String) {
        use Color::*;
        s.push('.');
        match self {
            Black => s.push_str("black"),
            Red => s.push_str("red"),
            Green => s.push_str("green"),
            Yellow => s.push_str("yellow"),
            Blue => s.push_str("blue"),
            Magenta => s.push_str("magenta"),
            Cyan => s.push_str("cyan"),
            White => s.push_str("white"),
            BrightBlack => s.push_str("bright.black"),
            BrightRed => s.push_str("bright.red"),
            BrightGreen => s.push_str("bright.green"),
            BrightYellow => s.push_str("bright.yellow"),
            BrightBlue => s.push_str("bright.blue"),
            BrightMagenta => s.push_str("bright.magenta"),
            BrightCyan => s.push_str("bright.cyan"),
            BrightWhite => s.push_str("bright.white"),
            Bright => s.push_str("bright"),
        }
    }

    fn bg_fmt(self, s: &mut String) {
        use Color::*;
        match self {
            Black => s.push_str(".on_black"),
            Red => s.push_str(".on_red"),
            Green => s.push_str(".on_green"),
            Yellow => s.push_str(".on_yellow"),
            Blue => s.push_str(".on_blue"),
            Magenta => s.push_str(".on_magenta"),
            Cyan => s.push_str(".on_cyan"),
            White => s.push_str(".on_white"),
            BrightBlack => s.push_str(".on_bright.on_black"),
            BrightRed => s.push_str(".on_bright.on_red"),
            BrightGreen => s.push_str(".on_bright.on_green"),
            BrightYellow => s.push_str(".on_bright.on_yellow"),
            BrightBlue => s.push_str(".on_bright.on_blue"),
            BrightMagenta => s.push_str(".on_bright.on_magenta"),
            BrightCyan => s.push_str(".on_bright.on_cyan"),
            BrightWhite => s.push_str(".on_bright.on_white"),
            Bright => s.push_str(".on_bright"),
        }
    }
}

impl Attr {
    fn fmt(self, s: &mut String) {
        use Attr::*;
        s.push('.');
        match self {
            Bold => s.push_str("bold"),
            Dim => s.push_str("dim"),
            Italic => s.push_str("italic"),
            Underlined => s.push_str("underlined"),
            Blink => s.push_str("blink"),
            Reverse => s.push_str("reverse"),
            Hidden => s.push_str("hidden"),
            Strikethrough => s.push_str("strikethrough"),
        }
    }
}

impl ElementStyle {
    fn to_template_suffix(&self) -> String {
        let mut s = String::new();
        for attr in &self.attrs {
            attr.fmt(&mut s);
        }
        if let Some(fg) = self.fg {
            fg.fg_fmt(&mut s);
        }
        if let Some(bg) = self.bg {
            bg.bg_fmt(&mut s);
        }
        s
    }

    fn to_template_suffix_with_alt(&self, alt: &ElementStyle) -> String {
        let mut s = self.to_template_suffix();
        let alt_s = alt.to_template_suffix();
        if !alt_s.is_empty() {
            s.push('/');
            // Strip leading '.' from alt since '/' already separates
            s.push_str(&alt_s[1..]);
        }
        s
    }
}

fn bar_template(style: &Style, depth: u16) -> String {
    let indent = effective_indent(style, depth);
    let iw = style.icon_width + indent;
    let mw = style.message_width - indent;
    let bw = style.bar_width;
    let ic = style.icon.to_template_suffix();
    let mc = style.message.to_template_suffix();
    let bc = style.bar.to_template_suffix_with_alt(&style.bar_alt);
    let ec = style.elapsed.to_template_suffix();
    // `status` deliberately carries no width here — see `cap_status` for
    // why it isn't padded to a fixed column the way `msg` is.
    format!("{{prefix:>{iw}{ic}}} {{msg:{mw}!{mc}}} {{bar:{bw}{bc}}} {{status}} {{elapsed:{ec}}}")
}

fn spinner_template(style: &Style, depth: u16, units: Option<Units>, leaf: bool) -> String {
    let indent = effective_indent(style, depth);
    let iw = style.icon_width + indent;
    let ic = style.icon.to_template_suffix();
    let mc = style.message.to_template_suffix();
    let ec = style.elapsed.to_template_suffix();
    const SW: usize = 1;

    // Leaf nodes show a spinner; non-leaf nodes hide it and give the space to the message.
    let (spinner_part, mw_extra) = if leaf {
        let sc = style.spinner.to_template_suffix();
        (format!(" {{spinner:>{sc}}}"), style.bar_width - SW as u16)
    } else {
        (format!("{:<SW$}", ""), style.bar_width)
    };
    let mw = style.message_width - indent + mw_extra;

    // A spinner has no total, so there's nothing for `status` to show
    // unless the caller at least declared units (a bare running count or
    // byte tally). No width here either — same reasoning as `bar_template`.
    let status_part = if units.is_some() {
        " {status}".to_string()
    } else {
        String::new()
    };

    format!("{{prefix:>{iw}{ic}}} {{msg:{mw}!{mc}}}{spinner_part}{status_part} {{elapsed:{ec}}}")
}

// --- Style application helpers ---

/// Registers the `status` custom template key shared by [`apply_bar_style`]
/// and [`apply_spinner_style`] — harmless to attach even when the template
/// string doesn't reference `{status}` (spinner with no units).
fn with_status_key(
    s: ix::ProgressStyle,
    style: &Style,
    units: Option<Units>,
    ansi: bool,
) -> ix::ProgressStyle {
    let style = style.clone();
    let status_width = style.status_width as usize;
    s.with_key(
        "status",
        move |state: &ix::ProgressState, w: &mut dyn std::fmt::Write| {
            let text = cap_status(
                units,
                state.pos(),
                state.len(),
                Some(state.per_sec()),
                status_width,
                ansi,
                &style,
            );
            let _ = w.write_str(&text);
        },
    )
}

pub(crate) fn apply_bar_style(
    bar: &ix::ProgressBar,
    style: &Style,
    depth: u16,
    units: Option<Units>,
    ansi: bool,
) {
    let tmpl = bar_template(style, depth);
    let s = ix::ProgressStyle::with_template(&tmpl)
        .expect("valid bar template")
        .progress_chars(BAR_CHARS);
    let s = with_status_key(s, style, units, ansi);
    bar.set_style(s);
}

pub(crate) fn apply_spinner_style(
    bar: &ix::ProgressBar,
    style: &Style,
    depth: u16,
    units: Option<Units>,
    leaf: bool,
    ansi: bool,
) {
    let tmpl = spinner_template(style, depth, units, leaf);
    let s = ix::ProgressStyle::with_template(&tmpl).expect("valid spinner template");
    let s = with_status_key(s, style, units, ansi);
    bar.set_style(s);
}
