use std::{
    cell::{Cell, RefCell},
    pin::pin,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use dolang::runtime::AllocExt;
use dolang::runtime::value::fmt::Format;

use dolang::runtime::object::fmt;

use dolang::runtime::{
    Error, Instance, Object, Result, State, Strand, Sym, Value, call,
    error::ErrorKind,
    io::{self, IoCaps},
    method,
    object::TypeBuilder,
    strand::{self, Local},
    unpack,
    value::{DictPairs, Nil, RecordPairs, Root, Singleton, Slot, View},
    vm::Register,
    with_instance, with_slots,
};
use futures::future::{Either, select};

use crate::progress::{
    global::Global,
    plain::{self, PlainBar},
    style::{self, Attr, AttrKeys, Color, ColorKeys, DEFAULT_ICON, Style, StyleKeys, Units},
    track::{Activity, Position, Tally, track},
};

// The browser has no terminal for indicatif, so there stand-ins replace
// interactive scopes and every scope is plain.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod interactive;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "module/web.rs"]
mod interactive;

pub(crate) use interactive::SharedBar;

// --- Strand-local state ---

pub(crate) struct ProgressLocal {
    depth: Cell<u16>,
    parent_id: Cell<u64>,
    state: RefCell<Option<SharedState>>,
}

/// Shared state for the enclosing `progress.with` scope: either interactive
/// (indicatif `MultiProgress`) or plain (non-terminal, plain-text lines).
#[derive(Clone)]
enum SharedState {
    Interactive(Rc<interactive::Scope>),
    Plain(Rc<plain::PlainConfig>),
}

impl<'v> Local<'v> for ProgressLocal {
    fn init() -> Self {
        Self {
            depth: Cell::new(0),
            parent_id: Cell::new(0),
            state: RefCell::new(None),
        }
    }

    fn inherit(&self, _strand: &strand::Strand<'v, '_>, _kind: strand::InheritKind) -> Self {
        Self {
            depth: Cell::new(self.depth.get()),
            parent_id: Cell::new(self.parent_id.get()),
            state: RefCell::new(self.state.borrow().clone()),
        }
    }
}

// --- Helpers ---

fn check_closed<'v, 's>(strand: &mut Strand<'v, 's>, tally: &Tally) -> Result<'v, 's, ()> {
    if tally.is_closed() {
        Err(Error::state_error(strand, "closed"))
    } else {
        Ok(())
    }
}

fn parse_units<'v, 's>(
    strand: &mut Strand<'v, 's>,
    units_val: Option<&Value<'v>>,
    global: State<'v, Global<'v>>,
) -> Result<'v, 's, Option<Units>> {
    match units_val {
        Some(v) => {
            if let Some(sym) = v.as_sym(strand) {
                if sym == global.units.count {
                    Ok(Some(Units::Count))
                } else if sym == global.units.bytes {
                    Ok(Some(Units::Bytes))
                } else if sym == global.units.percent {
                    Ok(Some(Units::Percent))
                } else {
                    Err(Error::value(
                        strand,
                        "units: expected :COUNT:, :BYTES:, or :PERCENT:",
                    ))
                }
            } else {
                Err(Error::type_error(strand, "units: expected `Sym`"))
            }
        }
        None => Ok(None),
    }
}

fn parse_icon<'v, 's>(
    strand: &mut Strand<'v, 's>,
    icon_val: Option<&Value<'v>>,
) -> Result<'v, 's, String> {
    match icon_val {
        Some(v) => Ok(v
            .as_str(strand)
            .ok_or_else(|| Error::type_error(strand, "icon: expected `Str`"))?
            .into()),
        None => Ok(DEFAULT_ICON.to_owned()),
    }
}

fn parse_message<'v, 's>(
    strand: &mut Strand<'v, 's>,
    message: Option<&Value<'v>>,
) -> Result<'v, 's, Option<String>> {
    message
        .map(|msg| {
            Ok(msg
                .as_str(strand)
                .ok_or_else(|| Error::type_error(strand, "message: expected `Str`"))?
                .to_string())
        })
        .transpose()
}

fn parse_duration_secs<'v, 's>(
    strand: &mut Strand<'v, 's>,
    name: &str,
    val: Option<&Value<'v>>,
    default: Duration,
) -> Result<'v, 's, Duration> {
    match val {
        Some(v) => {
            let secs = v
                .as_f64(strand)
                .ok_or_else(|| Error::type_error(strand, format!("{name}: expected `Float`")))?;
            Ok(Duration::from_secs_f64(secs))
        }
        None => Ok(default),
    }
}

/// Whether the strand is inside a `progress.with` scope that is still open. A
/// background strand can inherit the state of a scope that has since closed.
fn context_active<'v>(strand: &Strand<'v, '_>, global: State<'v, Global<'v>>) -> bool {
    match &*global.local.get(strand).state.borrow() {
        None => false,
        Some(SharedState::Interactive(scope)) => scope.is_open(),
        Some(SharedState::Plain(_)) => global.plain_active.get(),
    }
}

/// How often an interactive indicator redraws by default.
const DEFAULT_TICK: Duration = Duration::from_millis(80);

struct ShowOptions {
    total: Option<u64>,
    message: Option<String>,
    icon: String,
    units: Option<Units>,
}

/// An indicator's progress and labels.
#[derive(Clone)]
enum IndicatorBar {
    /// Outside a scope, or in a plain one
    Plain(PlainBar),
    Interactive(interactive::Bar),
}

impl IndicatorBar {
    fn prefix(&self) -> String {
        match self {
            Self::Plain(bar) => bar.prefix(),
            Self::Interactive(bar) => bar.prefix(),
        }
    }

    fn set_prefix(&self, prefix: String) {
        match self {
            Self::Plain(bar) => bar.set_prefix(prefix),
            Self::Interactive(bar) => bar.set_prefix(prefix),
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Plain(bar) => bar.message(),
            Self::Interactive(bar) => bar.message(),
        }
    }

    fn set_message(&self, message: String) {
        match self {
            Self::Plain(bar) => bar.set_message(message),
            Self::Interactive(bar) => bar.set_message(message),
        }
    }

    fn length(&self) -> Option<u64> {
        match self {
            Self::Plain(bar) => bar.length(),
            Self::Interactive(bar) => bar.length(),
        }
    }

    fn set_total(&self, total: Option<u64>) {
        match self {
            Self::Plain(bar) => bar.set_length(total),
            Self::Interactive(bar) => bar.set_total(total),
        }
    }

    fn position(&self) -> u64 {
        match self {
            Self::Plain(bar) => bar.position(),
            Self::Interactive(bar) => bar.position(),
        }
    }

    fn set_position(&self, pos: u64, first: bool) {
        match self {
            Self::Plain(bar) => bar.set_position(pos),
            Self::Interactive(bar) => bar.set_position(pos, first),
        }
    }

    fn inc(&self, n: u64) {
        match self {
            Self::Plain(bar) => bar.inc(n),
            Self::Interactive(bar) => bar.inc(n),
        }
    }

    fn dec(&self, n: u64) {
        match self {
            Self::Plain(bar) => bar.dec(n),
            Self::Interactive(bar) => bar.dec(n),
        }
    }

    /// The position, for the streams that advance it.
    fn shared_position(&self) -> Position {
        match self {
            Self::Plain(bar) => Position::Plain(bar.shared_position()),
            Self::Interactive(bar) => Position::Interactive(bar.shared()),
        }
    }
}

/// How to take down an indicator when its block ends.
enum ShowKind {
    None,
    Interactive {
        bar: interactive::Bar,
        prev_depth: u16,
        prev_parent_id: u64,
    },
    Plain {
        bar: PlainBar,
        prev_depth: u16,
        prev_parent_id: u64,
        info: Rc<plain::PlainInfo>,
    },
}

async fn install_indicator<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    options: ShowOptions,
    tick: Duration,
    mut slot: Slot<'v, '_>,
) -> Result<'v, 's, ShowKind> {
    let local = global.local.get(strand);
    let shared_state = local.state.borrow().clone();
    let depth = local.depth.get();
    let parent_id = local.parent_id.get();

    let (bar, kind) = match shared_state {
        None => {
            let bar = PlainBar::new(options.total);
            bar.set_prefix(options.icon);
            if let Some(message) = options.message {
                bar.set_message(message);
            }
            (IndicatorBar::Plain(bar), ShowKind::None)
        }
        Some(SharedState::Interactive(scope)) => {
            let bar = scope.show(strand, depth, parent_id, &options, tick)?;
            let local = global.local.get(strand);
            local.depth.set(depth + 1);
            local.parent_id.set(bar.id());
            (
                IndicatorBar::Interactive(bar.clone()),
                ShowKind::Interactive {
                    bar,
                    prev_depth: depth,
                    prev_parent_id: parent_id,
                },
            )
        }
        Some(SharedState::Plain(config)) => {
            let bar = PlainBar::new(options.total);
            bar.set_prefix(options.icon);
            if let Some(message) = options.message {
                bar.set_message(message);
            }
            let info = Rc::new(plain::PlainInfo::new(
                depth,
                options.units,
                config.ansi,
                config,
                parent_id,
            ));

            let local = global.local.get(strand);
            local.depth.set(depth + 1);
            local.parent_id.set(info.id());

            (
                IndicatorBar::Plain(bar.clone()),
                ShowKind::Plain {
                    bar,
                    prev_depth: depth,
                    prev_parent_id: parent_id,
                    info,
                },
            )
        }
    };

    let annex = IndicatorAnnex {
        global,
        tally: Arc::new(Tally::new(bar.shared_position())),
        bar,
        plain: match &kind {
            ShowKind::Plain { info, .. } => Some(info.clone()),
            _ => None,
        },
        reporter: RefCell::new(None),
    };
    global
        .types
        .indicator
        .create_with_annex(strand, Indicator, annex, &mut slot);

    if let ShowKind::Plain { bar, info, .. } = &kind
        && let Some(line) = plain::maybe_format(bar, info, true, plain::LineEvent::Start)
    {
        write_plain_line(strand, global, info, &line).await?;
    }

    Ok(kind)
}

async fn finish_indicator<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    active: ShowKind,
    slot: &Value<'v>,
) -> Result<'v, 's, ()> {
    let reporter = with_instance!(strand, global.types.indicator.cast(slot).unwrap(), |inst| {
        let annex = inst.annex();
        annex.tally.close();
        annex.reporter.take()
    });
    // A line the reporter has begun ends before the closing one starts.
    let reported = match reporter {
        Some(reporter) => {
            with_slots!(strand, |mut out| {
                method!(strand, &*reporter, global.join, &mut out)
            })
        }
        None => Ok(()),
    };

    match active {
        ShowKind::None => reported,
        ShowKind::Interactive {
            bar,
            prev_depth,
            prev_parent_id,
        } => {
            let local = global.local.get(strand);
            local.depth.set(prev_depth);
            local.parent_id.set(prev_parent_id);
            bar.finish();
            reported
        }
        ShowKind::Plain {
            bar,
            prev_depth,
            prev_parent_id,
            info,
        } => {
            let local = global.local.get(strand);
            local.depth.set(prev_depth);
            local.parent_id.set(prev_parent_id);

            let finished = match plain::maybe_format(&bar, &info, true, plain::LineEvent::End) {
                Some(line) => write_plain_line(strand, global, &info, &line).await,
                None => Ok(()),
            };
            reported.and(finished)
        }
    }
}

async fn write_plain_line<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    info: &plain::PlainInfo,
    line: &str,
) -> Result<'v, 's, ()> {
    with_slots!(strand, |mut output| {
        {
            let root = global.output.borrow();
            strand.store(&mut output, &*root);
        }
        dolang_ext_shell::term::write_terminal_line(strand, &output, info.line_ending(), line).await
    })
}

struct StepMetadata {
    name: Option<String>,
    icon: Option<String>,
}

/// The pairs of a step specification, which is a dict or a record
enum StepPairs<'v, 'a> {
    Dict(DictPairs<'v, 'a>),
    Record(RecordPairs<'v, 'a>),
}

impl<'v> StepPairs<'v, '_> {
    fn next<'s>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        key: Slot<'v, '_>,
        value: Slot<'v, '_>,
    ) -> Result<'v, 's, bool> {
        match self {
            StepPairs::Dict(pairs) => pairs.next(strand, key, value),
            StepPairs::Record(pairs) => pairs.next(strand, key, value),
        }
    }
}

fn step_str<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    what: &str,
) -> Result<'v, 's, String> {
    Ok(value
        .as_str(strand)
        .ok_or_else(|| Error::type_error(strand, format!("step {what}: expected `Str`")))?
        .to_string())
}

fn parse_step<'v, 's>(
    strand: &mut Strand<'v, 's>,
    step: &Value<'v>,
    name_sym: Sym<'v, '_>,
    icon_sym: Sym<'v, '_>,
    mut callable: Slot<'v, '_>,
    mut key: Slot<'v, '_>,
    mut value: Slot<'v, '_>,
) -> Result<'v, 's, StepMetadata> {
    let mut pairs = match step.view(strand) {
        View::Dict(dict) => StepPairs::Dict(dict.pairs()),
        View::Record(record) => StepPairs::Record(record.pairs()),
        _ => {
            strand.store(callable, step);
            return Ok(StepMetadata {
                name: None,
                icon: None,
            });
        }
    };

    // Only a record has positional items; a dict's integer keys are keys
    let positional = matches!(pairs, StepPairs::Record(_));
    let (mut found, mut name, mut icon) = (false, None, None);
    while pairs.next(strand, Slot::reborrow(&mut key), Slot::reborrow(&mut value))? {
        match key.view(strand) {
            View::Int(0) if positional => {
                strand.store(Slot::reborrow(&mut callable), &*value);
                found = true;
            }
            View::Int(index) if positional && index >= 0 => {
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                return Err(Error::unexpected_positional(strand, index));
            }
            View::Sym(sym) if sym == name_sym => name = Some(step_str(strand, &value, "name")?),
            View::Sym(sym) if sym == icon_sym => icon = Some(step_str(strand, &value, "icon")?),
            _ => return Err(Error::unexpected_key(strand, &key)),
        }
    }
    if !found {
        return Err(Error::missing_positional(strand, 0));
    }

    Ok(StepMetadata { name, icon })
}

fn step_message(overall: Option<&str>, name: Option<&str>) -> String {
    match (overall, name) {
        (Some(overall), Some(name)) => format!("{overall}: {name}"),
        (Some(overall), None) => overall.to_owned(),
        (None, Some(name)) => name.to_owned(),
        (None, None) => String::new(),
    }
}

// --- VM configuration ---

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    let style_kw = builder.sym("style");
    let interval_kw = builder.sym("interval");
    let total_kw = builder.sym("total");
    let message_kw = builder.sym("message");
    let icon_kw = builder.sym("icon");
    let units_kw = builder.sym("units");
    let tick_kw = builder.sym("tick");
    let name_sym = builder.sym("name");
    let update_sym = builder.sym("update");
    let delta_sym = builder.sym("delta");
    let mut colors = [
        ("BLACK", Color::Black),
        ("RED", Color::Red),
        ("GREEN", Color::Green),
        ("YELLOW", Color::Yellow),
        ("BLUE", Color::Blue),
        ("MAGENTA", Color::Magenta),
        ("CYAN", Color::Cyan),
        ("WHITE", Color::White),
        ("BRIGHT_BLACK", Color::BrightBlack),
        ("BRIGHT_RED", Color::BrightRed),
        ("BRIGHT_GREEN", Color::BrightGreen),
        ("BRIGHT_YELLOW", Color::BrightYellow),
        ("BRIGHT_BLUE", Color::BrightBlue),
        ("BRIGHT_MAGENTA", Color::BrightMagenta),
        ("BRIGHT_CYAN", Color::BrightCyan),
        ("BRIGHT_WHITE", Color::BrightWhite),
        ("BRIGHT", Color::Bright),
    ]
    .map(|(name, color)| (builder.sym(name), color));
    colors.sort_unstable_by_key(|(symbol, _)| *symbol);
    let mut attributes = [
        ("BOLD", Attr::Bold),
        ("DIM", Attr::Dim),
        ("ITALIC", Attr::Italic),
        ("UNDERLINED", Attr::Underlined),
        ("BLINK", Attr::Blink),
        ("REVERSE", Attr::Reverse),
        ("HIDDEN", Attr::Hidden),
        ("STRIKETHROUGH", Attr::Strikethrough),
    ]
    .map(|(name, attribute)| (builder.sym(name), attribute));
    attributes.sort_unstable_by_key(|(symbol, _)| *symbol);
    let style_keys = StyleKeys {
        bar: builder.sym("bar"),
        spinner: builder.sym("spinner"),
        message: message_kw,
        icon: icon_kw,
        elapsed: builder.sym("elapsed"),
        position: builder.sym("position"),
        total: total_kw,
        status: builder.sym("status"),
        width: builder.sym("width"),
        fg: builder.sym("fg"),
        bg: builder.sym("bg"),
        attrs: builder.sym("attrs"),
        alt: builder.sym("alt"),
        colors: ColorKeys { values: colors },
        attributes: AttrKeys { values: attributes },
    };

    builder
        .module("progress")
        .value("Indicator", global.types.indicator)
        .function("with", async move |strand, args, mut out| {
            unpack!(strand, args => func, ?style_kw: style_val, ?interval_kw: interval_val);

            let style = style_val
                .map(|sv| style::parse_style(strand, &sv, &style_keys))
                .transpose()?;
            let interval = parse_duration_secs(
                strand,
                "interval",
                interval_val.as_deref(),
                plain::DEFAULT_INTERVAL,
            )?;

            // Nested inside a live context: indicators already nest beneath
            // the enclosing one, so run the block within it. Scoped
            // overrides aren't supported yet, so they are ignored.
            if context_active(strand, global) {
                return call!(strand, &func, &mut out);
            }

            let style = match style {
                Some(style) => style,
                // No explicit `style:` kwarg: size the message column to
                // the terminal's actual width instead of the fixed
                // built-in default, so the common case makes good use of
                // whatever room is available.
                None => Style::default_for_cols(dolang_ext_shell::stderr_cols(strand)),
            };

            if let Some(scope) = interactive::Scope::open(strand, &style) {
                let local = global.local.get(strand);
                let prev_depth = local.depth.replace(0);
                let prev_parent_id = local.parent_id.replace(0);
                let prev_state = local
                    .state
                    .replace(Some(SharedState::Interactive(scope.clone())));

                let result = scope
                    .run(strand, async |strand| call!(strand, &func, &mut out))
                    .await;

                // Restore previous local state
                let local = global.local.get(strand);
                local.depth.replace(prev_depth);
                local.parent_id.replace(prev_parent_id);
                local.state.replace(prev_state);

                return result;
            }

            // Otherwise print plain (non-interactive) status lines.
            if global.plain_active.replace(true) {
                return Err(Error::state_error(
                    strand,
                    "progress context already active",
                ));
            }
            let line_ending = dolang_ext_shell::term::terminal_line_ending(strand)?;
            let ansi = dolang_ext_shell::term::ansi_enabled(strand);
            {
                let mut output = global.output.borrow_mut();
                dolang_ext_shell::term::terminal_output(strand, &mut *output);
            }
            let config = plain::PlainConfig::new(style, interval, line_ending, ansi);

            let local = global.local.get(strand);
            let prev_depth = local.depth.replace(0);
            let prev_parent_id = local.parent_id.replace(0);
            let prev_state = local
                .state
                .replace(Some(SharedState::Plain(Rc::new(config))));

            let result = call!(strand, &func, &mut out);

            let local = global.local.get(strand);
            local.depth.replace(prev_depth);
            local.parent_id.replace(prev_parent_id);
            local.state.replace(prev_state);
            strand.store(&mut *global.output.borrow_mut(), Singleton::Null);
            global.plain_active.set(false);

            result
        })
        .function_with_slots("show", async move |strand, args, mut out, [mut slot]| {
            unpack!(strand, args =>
                func,
                ?total_kw: total_val,
                ?message_kw: msg_val,
                ?icon_kw: icon_val,
                ?units_kw: units_val,
                ?tick_kw: tick_ms
            );

            let options = ShowOptions {
                total: total_val
                    .as_deref()
                    .map(|value| value.to_u64(strand))
                    .transpose()?,
                message: parse_message(strand, msg_val.as_deref())?,
                icon: parse_icon(strand, icon_val.as_deref())?,
                units: parse_units(strand, units_val.as_deref(), global)?,
            };
            let tick = parse_duration_secs(strand, "tick", tick_ms.as_deref(), DEFAULT_TICK)?;
            let active =
                install_indicator(strand, global, options, tick, Slot::reborrow(&mut slot)).await?;
            let res = call!(strand, &func, &slot, &mut out);
            res.and(finish_indicator(strand, global, active, &slot).await)
        })
        .function_with_slots(
            "steps",
            async move |strand,
                        args,
                        mut out,
                        [
                mut indicator,
                mut callable,
                mut key,
                mut value,
                mut result,
                mut tmp,
            ]| {
                unpack!(strand, args => ?message_kw: message_val, ?icon_kw: icon_val, *mut steps);

                let overall_message = parse_message(strand, message_val.as_deref())?;
                let default_icon = parse_icon(strand, icon_val.as_deref())?;
                if steps.len() == 0 {
                    strand.new_array(out);
                    return Ok(());
                }

                let total = u64::try_from(steps.len()).expect("argument count fits in u64");
                let options = ShowOptions {
                    total: Some(total),
                    message: overall_message.clone(),
                    icon: default_icon.clone(),
                    units: None,
                };
                let active = install_indicator(
                    strand,
                    global,
                    options,
                    DEFAULT_TICK,
                    Slot::reborrow(&mut indicator),
                )
                .await?;

                let res = async {
                    strand.new_array(&mut out);
                    for step in &mut steps {
                        let metadata = parse_step(
                            strand,
                            &step,
                            name_sym,
                            icon_kw,
                            Slot::reborrow(&mut callable),
                            Slot::reborrow(&mut key),
                            Slot::reborrow(&mut value),
                        )?;
                        let message =
                            step_message(overall_message.as_deref(), metadata.name.as_deref());
                        let icon = metadata.icon.as_deref().unwrap_or(&default_icon);

                        method!(
                            strand,
                            &indicator,
                            update_sym,
                            message_kw: message.as_str(),
                            icon_kw: icon,
                            &mut tmp
                        )?;
                        call!(strand, &callable, &mut result)?;
                        out.as_array(strand)
                            .expect("steps output is an array")
                            .push(strand, &result)?;
                        method!(strand, &indicator, delta_sym, &mut tmp)?;
                    }
                    Ok(())
                }
                .await;

                res.and(finish_indicator(strand, global, active, &indicator).await)
            },
        )
        .commit();
}

// --- Indicator ---

pub(crate) struct Indicator;

pub(crate) struct IndicatorAnnex<'v> {
    global: State<'v, Global<'v>>,
    bar: IndicatorBar,
    plain: Option<Rc<plain::PlainInfo>>,
    tally: Arc<Tally>,
    /// The task of the strand that writes status lines for the indicator's
    /// streams, once a plain indicator has one.
    reporter: RefCell<Option<Root<'v>>>,
}

/// Ends the reporter of an indicator whose block never finished.
impl Drop for IndicatorAnnex<'_> {
    fn drop(&mut self) {
        self.tally.close();
    }
}

impl IndicatorAnnex<'_> {
    /// Moves the indicator to an absolute position.
    ///
    /// The first position an indicator is given is where it *starts*, not
    /// ground it just covered, so it isn't counted toward the throughput
    /// estimate.
    fn set_position(&self, pos: u64) {
        let first = !self.tally.progress();
        self.bar.set_position(pos, first);
        if first && let Some(info) = &self.plain {
            info.reset_rate();
        }
    }

    /// Advances the indicator by `n` steps, which may be negative. Unlike
    /// [`set_position`](Self::set_position), this is always real observed
    /// progress.
    fn advance(&self, n: i64) {
        if n >= 0 {
            self.bar.inc(n as u64); // safe: n >= 0
        } else {
            self.bar.dec(n.unsigned_abs());
        }
        self.tally.progress();
    }
}

/// Plain-mode emit checkpoint shared by `update` and `delta`: writes a
/// rate-limited (or, if `force`, unconditional) status line if this
/// indicator belongs to a non-interactive `progress.with` scope.
async fn maybe_emit_plain<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    bar: &IndicatorBar,
    plain_info: &Option<Rc<plain::PlainInfo>>,
    force: bool,
) -> Result<'v, 's, ()> {
    let (Some(info), IndicatorBar::Plain(bar)) = (plain_info, bar) else {
        return Ok(());
    };
    // Skip a routine (non-forced) update that just completed the bar — the
    // indicator's scope is almost certainly about to exit, which prints a
    // `finished` line anyway, so a "100%" line right before that would just
    // be redundant. A forced update (icon/message change) still goes
    // through even at completion, since that's a real content change.
    let completed = matches!(bar.length(), Some(len) if bar.position() >= len);
    if !force && completed {
        return Ok(());
    }
    if let Some(line) = plain::maybe_format(bar, info, force, plain::LineEvent::Update) {
        write_plain_line(strand, global, info, &line).await?;
    }
    Ok(())
}

/// Writes rate-limited status lines as an indicator's streams move bytes, until
/// the indicator closes.
async fn report<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    bar: &IndicatorBar,
    info: Rc<plain::PlainInfo>,
    tally: &Tally,
) -> Result<'v, 's, ()> {
    let info = Some(info);
    while tally.activity().await == Activity::Moved {
        let due = info
            .as_ref()
            .map_or(Duration::ZERO, |info| info.until_due());
        if !due.is_zero() {
            let sleep = pin!(dolang_ext_core::time::sleep(due));
            if let Either::Left(_) = select(pin!(tally.closed()), sleep).await {
                break;
            }
        }
        maybe_emit_plain(strand, global, bar, &info, false).await?;
    }
    Ok(())
}

/// Starts the reporter of a plain indicator that has none.
fn start_reporter<'v, 's>(
    strand: &mut Strand<'v, 's>,
    annex: &IndicatorAnnex<'v>,
) -> Result<'v, 's, ()> {
    let Some(info) = annex.plain.clone() else {
        return Ok(());
    };
    if annex.reporter.borrow().is_some() {
        return Ok(());
    }
    let (global, bar, tally) = (annex.global, annex.bar.clone(), annex.tally.clone());
    let mut task = Root::new(strand);
    strand.spawn_background(Nil, None, &mut task, async move |strand, _, _| {
        report(strand, global, &bar, info, &tally).await
    })?;
    annex.reporter.replace(Some(task));
    Ok(())
}

impl<'v> Object<'v> for Indicator {
    const NAME: &'v str = "Indicator";
    const MODULE: &'v str = "progress";
    type Annex = IndicatorAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn debug<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<progress.Indicator>")
    }

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let icon = builder.sym("icon");
        let message = builder.sym("message");
        let total = builder.sym("total");
        let position = builder.sym("position");
        let delta = builder.sym("delta");
        let units = builder.sym("units");
        builder
            // --- Getters (read-only; see `update` for writes) ---
            .get("message", |this, strand, out| {
                check_closed(strand, &this.annex().tally)?;
                strand.store(out, this.annex().bar.message().as_str());
                Ok(())
            })
            .get("icon", |this, strand, out| {
                check_closed(strand, &this.annex().tally)?;
                strand.store(out, this.annex().bar.prefix().as_str());
                Ok(())
            })
            .get("total", |this, strand, out| {
                check_closed(strand, &this.annex().tally)?;
                if let Some(n) = this.annex().bar.length() {
                    strand.store(out, n);
                }
                Ok(())
            })
            .get("position", |this, strand, out| {
                check_closed(strand, &this.annex().tally)?;
                strand.store(out, this.annex().bar.position());
                Ok(())
            })
            // --- Methods ---
            .method("delta", async move |this, strand, args, _out| {
                check_closed(strand, &this.annex().tally)?;
                unpack!(strand, args => ?amount);
                let n = match amount {
                    Some(v) => v
                        .to_i64(strand)
                        .map_err(|_| Error::type_error(strand, "expected `Int`"))?,
                    None => 1,
                };
                let annex = this.annex();
                annex.advance(n);
                maybe_emit_plain(strand, annex.global, &annex.bar, &annex.plain, false).await
            })
            .method("track", async move |this, strand, args, out| {
                let annex = this.annex();
                check_closed(strand, &annex.tally)?;
                unpack!(strand, args => stream);
                let handle = io::get(strand, &stream, |strand, caps| {
                    if caps.intersects(IoCaps::READ | IoCaps::WRITE) {
                        Ok(())
                    } else {
                        Err(Error::value(strand, "stream must be readable or writable"))
                    }
                })
                .map_err(|err| {
                    if err.kind() == ErrorKind::Unsupported {
                        Error::type_error(strand, "expected `io.Io`")
                    } else {
                        err
                    }
                })?;
                let Ok(tracked) = track(handle, annex.tally.clone()) else {
                    return Err(Error::value(strand, "stream must be readable or writable"));
                };
                start_reporter(strand, &annex)?;
                strand.store(out, tracked);
                Ok(())
            })
            .method("update", async move |this, strand, args, _out| {
                check_closed(strand, &this.annex().tally)?;
                unpack!(strand, args => ?:icon, ?:message, ?:total, ?:position, ?:delta, ?:units);

                if position.is_some() && delta.is_some() {
                    return Err(Error::value(strand, "position: and delta: are exclusive"));
                }

                // Message/icon/units changes always go through immediately
                // in plain mode, even mid-debounce — they change what is
                // being displayed, not just its progress. Position/delta/
                // total stay rate-limited.
                let force = icon.is_some() || message.is_some() || units.is_some();

                if let Some(v) = icon {
                    let icon = v
                        .as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "icon: expected `Str`"))?
                        .to_string();
                    this.annex().bar.set_prefix(icon);
                }
                if let Some(v) = message {
                    let msg = v
                        .as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "message: expected `Str`"))?
                        .to_string();
                    this.annex().bar.set_message(msg);
                }
                if let Some(v) = total {
                    // `nil` makes the indicator a spinner
                    let total = if v.is_nil() {
                        None
                    } else {
                        Some(v.to_u64(strand)?)
                    };
                    this.annex().bar.set_total(total);
                }
                if let Some(v) = position {
                    let pos = v.to_u64(strand)?;
                    this.annex().set_position(pos);
                }
                if let Some(v) = delta {
                    let n = v
                        .to_i64(strand)
                        .map_err(|_| Error::type_error(strand, "delta: expected `Int`"))?;
                    this.annex().advance(n);
                }
                if let Some(v) = units {
                    let units = parse_units(strand, Some(&v), this.annex().global)?;
                    let annex = this.annex();
                    if let IndicatorBar::Interactive(bar) = &annex.bar {
                        bar.set_units(units);
                    }
                    if let Some(info) = &annex.plain {
                        info.set_units(units);
                    }
                }

                let annex = this.annex();
                maybe_emit_plain(strand, annex.global, &annex.bar, &annex.plain, force).await
            })
    }
}
