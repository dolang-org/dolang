//! Interactive scopes, which draw their indicators below the terminal's
//! output with indicatif.

use std::{
    cell::RefCell,
    io,
    pin::Pin,
    rc::Rc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use dolang::runtime::{Error, Result, Strand};
use dolang_ext_shell::with_terminal;
use indicatif as ix;
use ix::MultiProgress;
use tokio::io::AsyncWrite;

use super::ShowOptions;
use crate::progress::style::{self, Style, Units};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Bar,
    Spinner,
}

struct Widget {
    id: u64,
    depth: u16,
    bar: ix::ProgressBar,
    mode: Mode,
    units: Option<Units>,
}

struct ProgressState {
    multi: Option<MultiProgress>,
    style: Style,
    /// Whether ANSI styling should be embedded in the `status` field's own
    /// hand-rendered text (see `style::write_status_text`) — computed once
    /// for the scope, mirroring `PlainInfo::ansi`, rather than re-queried on
    /// every restyle, since none of the restyle call sites below have a
    /// `Strand` handy.
    ansi: bool,
    widgets: Vec<Widget>,
    next_id: u64,
}

impl ProgressState {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn find_widget_idx(&self, id: u64) -> Option<usize> {
        self.widgets.iter().position(|w| w.id == id)
    }
}

// --- Leaf detection ---

fn is_leaf(widgets: &[Widget], idx: usize) -> bool {
    widgets
        .get(idx + 1)
        .map(|w| w.depth <= widgets[idx].depth)
        .unwrap_or(true)
}

// --- Depth map operations ---

/// Find the insertion index in the widget list for a new child of `parent_id`.
fn find_insert_index(widgets: &[Widget], parent_id: u64) -> usize {
    let parent_idx = widgets
        .iter()
        .position(|w| w.id == parent_id)
        .expect("parent not in widget list");
    let parent_depth = widgets[parent_idx].depth;
    let mut idx = parent_idx + 1;
    while idx < widgets.len() && widgets[idx].depth > parent_depth {
        idx += 1;
    }
    idx
}

/// Insert a new progress bar into the MultiProgress at the correct position.
/// If the parent was a leaf spinner, hides its spinner animation.
fn do_insert_bar(
    state: &mut ProgressState,
    multi: &MultiProgress,
    parent_id: u64,
    depth: u16,
    pb: ix::ProgressBar,
    mode: Mode,
    units: Option<Units>,
) -> (ix::ProgressBar, u64) {
    let id = state.alloc_id();
    let insert_idx = find_insert_index(&state.widgets, parent_id);

    // Check if parent was a leaf before insertion
    let parent_idx = state
        .widgets
        .iter()
        .position(|w| w.id == parent_id)
        .unwrap();
    let parent_was_leaf = is_leaf(&state.widgets, parent_idx);

    let multi_pos = insert_idx - 1;
    let pb = multi.insert(multi_pos, pb);
    state.widgets.insert(
        insert_idx,
        Widget {
            id,
            depth: depth + 1,
            bar: pb.clone(),
            mode,
            units,
        },
    );

    // If parent was a leaf spinner, it's now non-leaf — hide its spinner
    if parent_was_leaf && state.widgets[parent_idx].mode == Mode::Spinner {
        let pw = &state.widgets[parent_idx];
        style::apply_spinner_style(
            &pw.bar,
            &state.style,
            pw.depth - 1,
            pw.units,
            false,
            state.ansi,
        );
    }

    (pb, id)
}

/// Remove a widget and all its transitive descendants from the widget list
/// and MultiProgress display. If the parent becomes a leaf spinner, restores
/// its spinner animation.
fn do_remove(state: &mut ProgressState, multi: &MultiProgress, widget_id: u64) {
    if let Some(idx) = state.widgets.iter().position(|w| w.id == widget_id) {
        let widget_depth = state.widgets[idx].depth;

        // Find parent (widget with depth < widget_depth, scanning backward)
        let parent_idx = (0..idx)
            .rev()
            .find(|&i| state.widgets[i].depth < widget_depth);

        multi.remove(&state.widgets[idx].bar);
        state.widgets.remove(idx);
        // Remove transitive descendants (entries immediately following with depth > widget_depth)
        while idx < state.widgets.len() && state.widgets[idx].depth > widget_depth {
            multi.remove(&state.widgets[idx].bar);
            state.widgets.remove(idx);
        }

        // If parent became a leaf spinner, restore its spinner
        if let Some(pi) = parent_idx
            && is_leaf(&state.widgets, pi)
            && state.widgets[pi].mode == Mode::Spinner
        {
            let pw = &state.widgets[pi];
            style::apply_spinner_style(
                &pw.bar,
                &state.style,
                pw.depth - 1,
                pw.units,
                true,
                state.ansi,
            );
        }
    }
}

// --- MultiProgressWriter ---

struct MultiProgressWriter {
    multi: MultiProgress,
    buf: Vec<u8>,
}

impl MultiProgressWriter {
    fn new(multi: MultiProgress) -> Self {
        Self {
            multi,
            buf: Vec::new(),
        }
    }

    fn flush_lines(&mut self) -> io::Result<()> {
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
            self.buf.drain(..=pos);
            self.multi.println(&line).map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl AsyncWrite for MultiProgressWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.buf.extend_from_slice(buf);
        if let Err(e) = self.flush_lines() {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf).into_owned();
            self.buf.clear();
            if let Err(e) = self.multi.println(&line) {
                return Poll::Ready(Err(io::Error::other(e)));
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

// --- Scope ---

/// The state of an interactive `progress.with` scope.
pub(super) struct Scope(RefCell<ProgressState>);

impl Scope {
    /// Opens a scope with `style` if stderr is a terminal that indicatif can
    /// draw on, which shows the scope's indicators below its output.
    pub(super) fn open(strand: &mut Strand<'_, '_>, style: &Style) -> Option<Rc<Self>> {
        if !dolang_ext_shell::stderr_is_tty(strand) {
            return None;
        }
        let multi = MultiProgress::new();
        // `ProgressDrawTarget::stderr` silently produces a hidden target when
        // `console` considers stderr non-interactive or uncolored (e.g. `TERM`
        // unset or `dumb`, or `NO_COLOR` set). Calling `MultiProgress::println`
        // on a hidden target drops every line written to the host console
        // instead of printing it, so fall back to plain mode here.
        if multi.is_hidden() {
            return None;
        }
        Some(Rc::new(Self(RefCell::new(ProgressState {
            multi: Some(multi),
            style: style.clone(),
            ansi: dolang_ext_shell::term::ansi_enabled(strand),
            widgets: vec![Widget {
                id: 0,
                depth: 0,
                bar: ix::ProgressBar::hidden(),
                mode: Mode::Bar,
                units: None,
            }],
            next_id: 1,
        }))))
    }

    /// Whether the scope is still open. A background strand can inherit a
    /// scope that has since closed.
    pub(super) fn is_open(&self) -> bool {
        self.0.borrow().multi.is_some()
    }

    /// Runs `f` with the terminal's output drawn above the indicators, then
    /// closes the scope.
    pub(super) async fn run<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        f: impl AsyncFnOnce(&mut Strand<'v, 's>) -> Result<'v, 's, ()>,
    ) -> Result<'v, 's, ()> {
        let multi = self.0.borrow().multi.clone().expect("a new scope is open");
        let writer: Pin<Box<dyn AsyncWrite>> = Box::pin(MultiProgressWriter::new(multi.clone()));
        let result = with_terminal(strand, writer, async |strand| {
            let res = f(strand).await;
            let _ = multi.clear();
            res
        })
        .await;

        // Invalidate shared state so background strands see the closure
        self.0.borrow_mut().multi = None;
        result
    }

    /// Shows a new indicator beneath `parent_id`, which is at `depth`.
    pub(super) fn show<'v, 's>(
        self: &Rc<Self>,
        strand: &mut Strand<'v, 's>,
        depth: u16,
        parent_id: u64,
        options: &ShowOptions,
        tick: Duration,
    ) -> Result<'v, 's, Bar> {
        // Get the multi from shared state, returning an error if the
        // progress context has been closed (e.g. background strand outlived
        // progress.with).
        let Some(multi) = self.0.borrow().multi.clone() else {
            return Err(Error::state_error(strand, "progress context closed"));
        };
        let (mode, pb_init) = match options.total {
            Some(n) => (Mode::Bar, ix::ProgressBar::new(n)),
            None => (Mode::Spinner, ix::ProgressBar::new_spinner()),
        };

        let mut state = self.0.borrow_mut();
        let (pb, id) = do_insert_bar(
            &mut state,
            &multi,
            parent_id,
            depth,
            pb_init,
            mode,
            options.units,
        );
        match mode {
            Mode::Bar => {
                style::apply_bar_style(&pb, &state.style, depth, options.units, state.ansi);
            }
            Mode::Spinner => {
                style::apply_spinner_style(
                    &pb,
                    &state.style,
                    depth,
                    options.units,
                    true,
                    state.ansi,
                );
            }
        }
        drop(state);

        pb.set_prefix(options.icon.clone());
        pb.enable_steady_tick(tick);
        if let Some(message) = &options.message {
            pb.set_message(message.clone());
        }
        Ok(Bar {
            bar: pb,
            scope: self.clone(),
            multi,
            id,
            tick,
        })
    }
}

// --- Bar ---

/// What a stream holds to advance an interactive indicator, possibly off the
/// VM's thread.
pub(crate) type SharedBar = ix::ProgressBar;

/// An indicator shown in an interactive scope.
#[derive(Clone)]
pub(super) struct Bar {
    bar: ix::ProgressBar,
    scope: Rc<Scope>,
    multi: MultiProgress,
    id: u64,
    /// Steady-tick interval this indicator's bar was installed with, so
    /// [`set_position`](Bar::set_position) can put the ticker back after
    /// re-baselining. Zero means none was installed, which
    /// `enable_steady_tick` treats as a no-op.
    tick: Duration,
}

impl Bar {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn prefix(&self) -> String {
        self.bar.prefix()
    }

    pub(super) fn set_prefix(&self, prefix: String) {
        self.bar.set_prefix(prefix);
    }

    pub(super) fn message(&self) -> String {
        self.bar.message()
    }

    pub(super) fn set_message(&self, message: String) {
        self.bar.set_message(message);
    }

    pub(super) fn length(&self) -> Option<u64> {
        self.bar.length()
    }

    pub(super) fn position(&self) -> u64 {
        self.bar.position()
    }

    pub(super) fn inc(&self, n: u64) {
        self.bar.inc(n);
    }

    pub(super) fn dec(&self, n: u64) {
        self.bar.dec(n);
    }

    /// The bar, for a stream that advances it.
    pub(super) fn shared(&self) -> SharedBar {
        self.bar.clone()
    }

    /// Sets the total, or with `None` makes the indicator a spinner,
    /// restyling it when its mode changes.
    pub(super) fn set_total(&self, total: Option<u64>) {
        let mode = match total {
            Some(n) => {
                self.bar.set_length(n);
                Mode::Bar
            }
            None => {
                self.bar.unset_length();
                Mode::Spinner
            }
        };
        let mut state = self.scope.0.borrow_mut();
        if let Some(idx) = state.find_widget_idx(self.id)
            && state.widgets[idx].mode != mode
        {
            state.widgets[idx].mode = mode;
            let leaf = is_leaf(&state.widgets, idx);
            let w = &state.widgets[idx];
            match mode {
                Mode::Bar => {
                    style::apply_bar_style(&w.bar, &state.style, w.depth - 1, w.units, state.ansi);
                }
                Mode::Spinner => style::apply_spinner_style(
                    &w.bar,
                    &state.style,
                    w.depth - 1,
                    w.units,
                    leaf,
                    state.ansi,
                ),
            }
        }
    }

    /// Changes the display units, restyling the indicator.
    pub(super) fn set_units(&self, units: Option<Units>) {
        let mut state = self.scope.0.borrow_mut();
        if let Some(idx) = state.find_widget_idx(self.id) {
            let leaf = is_leaf(&state.widgets, idx);
            let style = state.style.clone();
            let ansi = state.ansi;
            let widget = &mut state.widgets[idx];
            widget.units = units;
            match widget.mode {
                Mode::Bar => {
                    style::apply_bar_style(&widget.bar, &style, widget.depth - 1, units, ansi);
                }
                Mode::Spinner => style::apply_spinner_style(
                    &widget.bar,
                    &style,
                    widget.depth - 1,
                    units,
                    leaf,
                    ansi,
                ),
            }
        }
    }

    /// Moves the indicator to an absolute position; `first` is whether the
    /// indicator had no progress yet.
    ///
    /// The first position an indicator is given is where it *starts*, not
    /// ground it just covered: a resumed download that opens at 5 MB did
    /// not transfer those 5 MB in the millisecond since its bar appeared.
    /// indicatif cannot tell the two apart — every forward jump goes into
    /// its throughput estimator as `delta_steps / delta_t`, and against a
    /// `delta_t` of microseconds that reads as an enormous rate, which then
    /// decays away over the following seconds instead of being simply
    /// absent. Re-baselining the estimator here drops the jump while
    /// leaving the position, elapsed time, and total alone.
    ///
    /// Taking the steady ticker down around the reset is what makes it
    /// stick. `set_position` only stores the position — the estimator is
    /// fed from a tick, and `ProgressBar::tick` is ignored outright while a
    /// steady ticker is installed. So the jump would be recorded by the
    /// ticker thread on its own schedule, *after* the reset here and
    /// against a stale baseline, which is the artifact all over again.
    /// With the ticker off, the explicit tick records it now, the reset
    /// discards that sample, and the estimator's reference point is left at
    /// `pos` for the ticker to resume from.
    ///
    /// Later position changes are recorded normally: by then the indicator
    /// has a history, and a caller driving one with absolute positions
    /// rather than `delta` is reporting real progress.
    pub(super) fn set_position(&self, pos: u64, first: bool) {
        self.bar.set_position(pos);
        if first {
            self.bar.disable_steady_tick();
            self.bar.tick();
            self.bar.reset_eta();
            self.bar.enable_steady_tick(self.tick);
        }
    }

    /// Clears the indicator and removes it and its descendants from the
    /// display.
    pub(super) fn finish(&self) {
        if !self.bar.is_finished() {
            self.bar.finish_and_clear();
        }
        let mut state = self.scope.0.borrow_mut();
        do_remove(&mut state, &self.multi, self.id);
    }
}
