use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs, io,
    ops::Range,
    path::Path,
};

use annotate_snippets::{AnnotationKind, Group, Level, Renderer, Snippet, renderer::DecorStyle};
use anstyle::{AnsiColor, Style};
use dolang::{
    compile::{Diag, Unit},
    runtime::{Error, Frame, Result, Strand, Value, Vm, strand::StrandSnapshot, vm::Span},
};
use tokio::io::AsyncWriteExt;

use crate::global::Tag;

#[derive(Clone)]
struct RenderedFrame {
    /// `None` for the code of a script or REPL turn
    module: Option<String>,
    receiver: String,
    method: Option<String>,
    source: Option<(String, Span)>,
}

/// A source file a backtrace shows code from
struct SourceFile {
    text: String,
    /// Where each line starts, in bytes
    line_starts: Vec<usize>,
}

impl SourceFile {
    fn open(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(offset, _)| offset + 1))
            .collect();
        Some(Self { text, line_starts })
    }

    /// Where `span` lies in the text, in bytes. A span past the end of the
    /// file, which may have changed since it ran, stops short.
    fn byte_range(&self, span: Span) -> Range<usize> {
        let start = span.start();
        let line = (self.line_starts.get(start.line_offset() as usize))
            .map_or(self.text.len(), |&line| line);
        let advance = |from: usize, count: u32| {
            (self.text[from..].char_indices())
                .nth(count as usize)
                .map_or(self.text.len(), |(offset, _)| from + offset)
        };
        let begin = advance(line, start.column_offset());
        begin..advance(begin, span.len())
    }
}

#[derive(Default)]
struct SourceCache {
    files: HashMap<String, Option<SourceFile>>,
}

impl SourceCache {
    /// The code `span` covers in the file at `path`, marked, in lines of at most
    /// `width` columns
    fn render_snippet(&mut self, path: &str, span: Span, width: Option<usize>) -> Option<String> {
        let file = self
            .files
            .entry(path.to_owned())
            .or_insert_with(|| SourceFile::open(Path::new(path)))
            .as_ref()?;
        let snippet = Snippet::source(file.text.as_str())
            .line_start(1)
            .annotation(AnnotationKind::Primary.span(file.byte_range(span)));
        let mut renderer = Renderer::styled().decor_style(DecorStyle::Unicode);
        if let Some(width) = width {
            renderer = renderer.term_width(width);
        }
        Some(renderer.render(&[Group::with_level(Level::NOTE).element(snippet)]))
    }
}

fn render_styled(style: Style, value: impl std::fmt::Display) -> String {
    format!("{style}{value}{}", style.render_reset())
}

fn collect_frames<I, F>(backtrace: I) -> Vec<RenderedFrame>
where
    I: IntoIterator<Item = F>,
    F: Frame,
{
    backtrace
        .into_iter()
        .map(|entry| RenderedFrame {
            module: entry.module().map(Cow::into_owned),
            receiver: entry.receiver().into_owned(),
            method: entry.method().map(Cow::into_owned),
            source: entry.source().map(|(path, span)| (path.into_owned(), span)),
        })
        .collect()
}

/// Append the header line of `entry`, and, when `code` gives an indent and
/// width, its code in lines of at most that width
fn render_frame_into(
    out: &mut String,
    entry: &RenderedFrame,
    cwd: Option<&Path>,
    source_cache: &mut SourceCache,
    code: Option<(&str, Option<usize>)>,
) {
    if let Some(module) = &entry.module {
        out.push_str(&render_styled(
            Style::new().fg_color(Some(AnsiColor::White.into())),
            module,
        ));
        out.push_str(&render_styled(Style::new().dimmed(), "."));
    }
    if let Some(method) = &entry.method {
        out.push_str(&render_styled(
            Style::new().fg_color(Some(AnsiColor::White.into())),
            &entry.receiver,
        ));
        out.push_str(&render_styled(Style::new().dimmed(), "."));
        out.push_str(&render_styled(
            Style::new().fg_color(Some(AnsiColor::Blue.into())),
            method,
        ));
    } else {
        out.push_str(&render_styled(
            Style::new().fg_color(Some(AnsiColor::Blue.into())),
            &entry.receiver,
        ));
    }
    let Some((source_path, span)) = &entry.source else {
        return;
    };
    let path = Path::new(source_path.as_str());
    let path = cwd
        .and_then(|cwd| path.strip_prefix(cwd).ok())
        .unwrap_or(path);
    let start = span.start();
    let colon = render_styled(Style::new().fg_color(Some(AnsiColor::Yellow.into())), ":");
    let number = |n: u32| render_styled(Style::new().fg_color(Some(AnsiColor::Magenta.into())), n);
    out.push(' ');
    out.push_str(&render_styled(Style::new().dimmed(), "at"));
    out.push(' ');
    out.push_str(&path.display().to_string());
    out.push_str(&colon);
    out.push_str(&number(start.line_number()));
    out.push_str(&colon);
    out.push_str(&number(start.column_number()));
    if let Some((indent, width)) = code
        && let Some(snippet) = source_cache.render_snippet(source_path, *span, width)
    {
        for line in snippet.lines() {
            out.push('\n');
            if !line.is_empty() {
                out.push_str(indent);
                out.push_str(line);
            }
        }
    }
}

/// Append the frames of a backtrace, numbered, each frame's code shown once
/// in lines of at most `cols` columns
fn render_frames(
    out: &mut String,
    backtrace: &[RenderedFrame],
    cwd: Option<&Path>,
    cols: Option<u16>,
) {
    let width = backtrace.len().saturating_sub(1).to_string().len();
    let source_indent = " ".repeat(width + 4);
    let snippet_width = cols.map(|cols| usize::from(cols).saturating_sub(source_indent.len()));
    let mut source_cache = SourceCache::default();
    let mut rendered_sources = HashSet::new();
    for (i, entry) in backtrace.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str("  ");
        out.push_str(&format!(
            "{}{}",
            render_styled(
                Style::new().fg_color(Some(AnsiColor::Magenta.into())),
                format!("{i:>width$}")
            ),
            render_styled(Style::new().fg_color(Some(AnsiColor::Yellow.into())), ":")
        ));
        out.push(' ');
        let code = entry
            .source
            .as_ref()
            .filter(|source| rendered_sources.insert(*source))
            .map(|_| (source_indent.as_str(), snippet_width));
        render_frame_into(out, entry, cwd, &mut source_cache, code);
    }
}

/// Render `message` and the frames of its backtrace, each frame's code shown
/// once in lines of at most `cols` columns
fn render_message_backtrace_frames(
    message: &str,
    backtrace: &[RenderedFrame],
    cwd: Option<&Path>,
    cols: Option<u16>,
) -> String {
    let mut out = String::new();
    out.push_str(&render_styled(
        Style::new().fg_color(Some(AnsiColor::Red.into())).bold(),
        message,
    ));
    if !backtrace.is_empty() {
        out.push('\n');
        render_frames(&mut out, backtrace, cwd, cols);
    }
    out
}

/// Render `message` and its backtrace as an uncaught error is reported, in
/// lines of at most `cols` columns
pub fn render_message_backtrace<I, F>(message: &str, backtrace: I, cols: Option<u16>) -> String
where
    I: IntoIterator<Item = F>,
    F: Frame,
{
    let cwd = std::env::current_dir().ok();
    let frames = collect_frames(backtrace);
    render_message_backtrace_frames(message, &frames, cwd.as_deref(), cols)
}

/// Render `error` with `backtrace`: by default that of the active handled
/// exception, if any, and none for `nil`
pub(crate) fn render_error_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    error: &Value<'v>,
    backtrace: Option<&Value<'v>>,
) -> Result<'v, 's, String> {
    let message = error.to_string(strand)?;
    let frames = match backtrace {
        Some(backtrace) if backtrace.is_nil() => Vec::new(),
        Some(backtrace) => {
            let Some(backtrace) = backtrace.as_backtrace(strand) else {
                return Err(Error::type_error(strand, "expected inspect.Backtrace"));
            };
            collect_frames(backtrace)
        }
        None => strand
            .error_backtrace()
            .map_or_else(Vec::new, collect_frames),
    };
    let cwd = std::env::current_dir().ok();
    Ok(render_message_backtrace_frames(
        &message,
        &frames,
        cwd.as_deref(),
        crate::stderr_cols(strand),
    ))
}

/// Render `backtrace` as [`render_error_value`] renders the backtrace of an
/// error
pub(crate) fn render_backtrace_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    backtrace: &Value<'v>,
) -> Result<'v, 's, String> {
    let Some(backtrace) = backtrace.as_backtrace(strand) else {
        return Err(Error::type_error(strand, "expected inspect.Backtrace"));
    };
    let frames = collect_frames(backtrace);
    let cwd = std::env::current_dir().ok();
    let mut out = String::new();
    render_frames(
        &mut out,
        &frames,
        cwd.as_deref(),
        crate::stderr_cols(strand),
    );
    Ok(out)
}

/// Render the `inspect.Frame` `frame` on its own, and its code if `code`
pub(crate) fn render_frame_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    frame: &Value<'v>,
    code: bool,
) -> Result<'v, 's, String> {
    let Some(frame) = frame.as_backtrace_frame(strand) else {
        return Err(Error::type_error(strand, "expected inspect.Frame"));
    };
    let frames = collect_frames([frame]);
    let cwd = std::env::current_dir().ok();
    const INDENT: &str = "  ";
    let width =
        crate::stderr_cols(strand).map(|cols| usize::from(cols).saturating_sub(INDENT.len()));
    let mut out = String::new();
    render_frame_into(
        &mut out,
        &frames[0],
        cwd.as_deref(),
        &mut SourceCache::default(),
        code.then_some((INDENT, width)),
    );
    Ok(out)
}

/// A strand's place in a [`StrandTree`]
struct RenderedStrand {
    id: u64,
    parent: Option<u64>,
    /// Outermost first, without the boundary that links a scoped strand to its
    /// parent
    frames: Vec<RenderedFrame>,
}

impl RenderedStrand {
    fn new(strand: &StrandSnapshot) -> Self {
        let mut frames = collect_frames(strand.backtrace());
        if strand.parent().is_some() {
            frames.pop();
        }
        frames.reverse();
        Self {
            id: strand.id(),
            parent: strand.parent(),
            frames,
        }
    }
}

/// Renders strands as a tree, outermost frame first.
///
/// A parent can't make calls while it has scoped children, so they all branch from
/// its innermost frame.
struct StrandTree<'a> {
    children: HashMap<Option<u64>, Vec<&'a RenderedStrand>>,
    cwd: Option<&'a Path>,
    cols: Option<u16>,
    source_cache: SourceCache,
    out: String,
}

impl<'a> StrandTree<'a> {
    fn render(strands: &'a [RenderedStrand], cwd: Option<&'a Path>, cols: Option<u16>) -> String {
        let mut children: HashMap<_, Vec<_>> = HashMap::new();
        for strand in strands {
            children.entry(strand.parent).or_default().push(strand);
        }
        let mut tree = Self {
            children,
            cwd,
            cols,
            source_cache: SourceCache::default(),
            out: String::new(),
        };
        for (i, strand) in tree.take_children(None).into_iter().enumerate() {
            if i > 0 {
                tree.out.push('\n');
            }
            tree.strand(strand, "", "");
        }
        tree.out
    }

    fn take_children(&mut self, parent: Option<u64>) -> Vec<&'a RenderedStrand> {
        self.children.remove(&parent).unwrap_or_default()
    }

    /// Append the tree lines that start an output line
    fn lines(&mut self, lines: &str) {
        if !lines.is_empty() {
            self.out
                .push_str(&render_styled(Style::new().dimmed(), lines));
        }
    }

    /// Append `strand` and its descendants, the first line after `first` and the
    /// others after `rest`
    fn strand(&mut self, strand: &RenderedStrand, first: &str, rest: &str) {
        self.lines(first);
        self.out.push_str(&render_styled(
            Style::new().bold(),
            format_args!("strand {}", strand.id),
        ));
        self.out.push('\n');

        let mut code = self.innermost_code(strand, rest);
        let last = strand.frames.len().saturating_sub(1);
        for (i, frame) in strand.frames.iter().enumerate() {
            let (corner, line) = if i == last {
                ("╰ ", "  ")
            } else {
                ("│ ", "│ ")
            };
            self.lines(&format!("{rest}{corner}"));
            render_frame_into(&mut self.out, frame, self.cwd, &mut self.source_cache, None);
            self.out.push('\n');
            if let Some((_, code)) = code.take_if(|(index, _)| *index == i) {
                for code in code.lines() {
                    self.lines(&format!("{rest}{line}"));
                    self.out.push_str(code);
                    self.out.push('\n');
                }
            }
        }

        let rest = if strand.frames.is_empty() {
            rest.to_owned()
        } else {
            format!("{rest}  ")
        };
        let mut children = self.take_children(Some(strand.id)).into_iter().peekable();
        while let Some(child) = children.next() {
            let (branch, line) = if children.peek().is_some() {
                ("├─ ", "│  ")
            } else {
                ("╰─ ", "   ")
            };
            self.strand(child, &format!("{rest}{branch}"), &format!("{rest}{line}"));
        }
    }

    /// The innermost frame of `strand` whose source can be read, and its code, to
    /// go after `rest` and the strand's own line
    fn innermost_code(&mut self, strand: &RenderedStrand, rest: &str) -> Option<(usize, String)> {
        /// Columns code gets however deep the tree is
        const MIN_WIDTH: usize = 20;
        let used = rest.chars().count() + 2;
        let width = (self.cols).map(|cols| usize::from(cols).saturating_sub(used).max(MIN_WIDTH));
        strand
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, frame)| {
                let (path, span) = frame.source.as_ref()?;
                Some((i, self.source_cache.render_snippet(path, *span, width)?))
            })
    }
}

/// Write a tree of strands and their backtraces to the host console, or through
/// the extension that has taken the terminal over.
///
/// This needs no strand, so a host can report on a VM that is busy or stuck, with
/// what [`Vm::snapshot`] captured.
pub async fn print_strands_stderr(vm: &Vm<'_>, strands: &[StrandSnapshot]) -> io::Result<()> {
    let terminal = &vm.state::<Tag>().terminal;
    let cwd = std::env::current_dir().ok();
    let strands: Vec<_> = strands.iter().map(RenderedStrand::new).collect();
    let mut out = StrandTree::render(&strands, cwd.as_deref(), terminal.geometry().1);
    if !terminal.ansi.get() {
        out = console::strip_ansi_codes(&out).into_owned();
    }
    let mut writer = terminal.writer.lock().await;
    writer.write_all(out.as_bytes()).await?;
    writer.flush().await
}

async fn write_preformatted_stderr<'v, 's>(
    strand: &mut Strand<'v, 's>,
    rendered: &str,
) -> Result<'v, 's, ()> {
    let ansi = crate::term::ansi_enabled(strand);
    let rendered = crate::term::filter_preformatted(strand, rendered, ansi)?;
    crate::term::writeln(strand, rendered.as_bytes()).await?;
    crate::term::flush(strand).await
}

pub async fn print_error_stderr<'v, 's>(
    strand: &mut Strand<'v, 's>,
    error: Error<'v, 's>,
) -> Result<'v, 's, ()> {
    let message = error.display(strand).to_string();
    let rendered = render_message_backtrace(
        &message,
        error.backtrace(strand),
        crate::stderr_cols(strand),
    );
    drop(error);
    write_preformatted_stderr(strand, &rendered).await
}

pub async fn print_compile_diag_stderr<'v, 's>(
    strand: &mut Strand<'v, 's>,
    file: &str,
    unit: &Unit<'_>,
    diag: &Diag,
) -> Result<'v, 's, ()> {
    let rendered = dolang_ext_core::compile::render_compile_diag(
        file,
        unit,
        diag,
        dolang_ext_core::compile::ColorMode::Always,
    );
    write_preformatted_stderr(strand, &rendered).await
}

/// Print a diagnostic from a check to stderr, as
/// [`render_check_diag`](dolang_ext_core::compile::render_check_diag) renders it.
pub async fn print_check_diag_stderr<'v, 's>(
    strand: &mut Strand<'v, 's>,
    paths: &[&str],
    units: &[Option<&Unit<'_>>],
    diag: &Diag,
) -> Result<'v, 's, ()> {
    let rendered = dolang_ext_core::compile::render_check_diag(
        paths,
        units,
        diag,
        dolang_ext_core::compile::ColorMode::Always,
    );
    write_preformatted_stderr(strand, &rendered).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strand(id: u64, parent: Option<u64>, frames: &[&str]) -> RenderedStrand {
        let frames = frames
            .iter()
            .map(|receiver| RenderedFrame {
                module: None,
                receiver: (*receiver).to_owned(),
                method: None,
                source: None,
            })
            .collect();
        RenderedStrand { id, parent, frames }
    }

    fn render(strands: &[RenderedStrand]) -> String {
        console::strip_ansi_codes(&StrandTree::render(strands, None, None)).into_owned()
    }

    #[test]
    fn strand_tree_branches_from_innermost_frame() {
        let rendered = render(&[
            strand(1, None, &["main", "fork"]),
            strand(2, Some(1), &["outer", "fork"]),
            strand(3, Some(2), &["inner"]),
            strand(4, Some(1), &["sleep"]),
            strand(5, None, &["work"]),
        ]);
        let expected = "\
strand 1
│ main
╰ fork
  ├─ strand 2
  │  │ outer
  │  ╰ fork
  │    ╰─ strand 3
  │       ╰ inner
  ╰─ strand 4
     ╰ sleep

strand 5
╰ work
";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn strand_tree_keeps_children_of_strand_without_frames() {
        let rendered = render(&[strand(1, None, &[]), strand(2, Some(1), &["sleep"])]);
        assert_eq!(rendered, "strand 1\n╰─ strand 2\n   ╰ sleep\n");
    }
}
