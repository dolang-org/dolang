#![deny(warnings)]

use std::{cell::RefCell, fs::File, io::Read, mem, ops::Range, path::Path};

use annotate_snippets::{AnnotationKind, Group, Level, Patch, Renderer, Snippet};

use dolang::{
    compile::{self, Config, Diag, Mode, SourceSpan, Unit, UnitId},
    extension::{CompilerExt, VmExt},
    runtime::{
        AllocExt, Arg, Args, Bytecode, Error, Frame, Slot, Strand, Sym, call, unpack,
        value::Nil,
        vm::{Builder, State, StateTag},
    },
};

use bstr::ByteSlice;

pub mod annotate;

/// Read a file into a byte vector.
pub fn read_file(path: &Path) -> Vec<u8> {
    let mut file = File::open(path).unwrap();
    let mut content = Vec::new();
    file.read_to_end(&mut content).unwrap();
    content
}

/// Compile a test file using all registered compiler extensions and the standard prelude.
///
/// Returns `(content, bytecode, diags, directives)` where `bytecode` is `None` if
/// compilation failed. The caller may augment the compile step (extra prelude, module
/// mode, etc.) by using `configure_compiler`/`apply_compiler_extensions` directly
/// instead of this convenience function.
pub fn compile_standard(
    path: &Path,
    module: Option<&str>,
) -> (Vec<u8>, Option<Bytecode>, Vec<Located>, Vec<Directive>) {
    let content = read_file(path);
    let mut config = Config::new();
    apply_compiler_extensions(&mut config);
    let directives = configure_compiler(&mut config, &content);
    if let Some(name) = module {
        config.mode(Mode::Module { name: name.into() });
    }
    let mut out = Vec::new();
    let source = content
        .to_str()
        .unwrap_or_else(|e| panic!("{}: not UTF-8: {e}", path.display()));
    let unit = config.unit(path, source);
    let diags: Vec<_> = (unit.diagnostics())
        .map(|diag| Located::new(diag, &unit))
        .collect();
    let res = unit.emit(&mut out);
    let bytecode = res
        .ok()
        .map(|_| Bytecode::new(out).expect("compiler output must verify"));
    (content, bytecode, diags, directives)
}

/// Run the standard test VM phase: match diagnostics, execute bytecode, check results.
///
/// Handles update mode (`DOLANG_TEST_UPDATE` env var), unexpected diagnostic reporting,
/// runtime error reporting, and panics on failure when not in update mode.
///
/// `bytecode` is `None` when compilation failed (compile errors are expected in that case).
#[allow(clippy::too_many_arguments)]
pub async fn vm_run<'v>(
    strand: &mut Strand<'v, '_>,
    path: &Path,
    content: &[u8],
    bytecode: Option<Bytecode>,
    diags: Vec<Located>,
    mut directives: Vec<Directive>,
    test_state: &TestState,
    mut retval: Slot<'v, '_>,
) {
    let update_mode = update_mode();
    let file = path.file_name().unwrap().to_str().unwrap();

    let unexpected_diag = match_diagnostics(path, content, file, &diags, &mut directives);

    let compile_failed = bytecode.is_none();
    let mut unexpected_err = false;

    if let Some(bc) = bytecode {
        match bc
            .run(strand, &mut retval)
            .await
            .and_then(|_| retval.to_string(strand))
        {
            Ok(res) => eprintln!("Result: {}", res),
            Err(e) => {
                print_error_backtrace(strand, &e);
                unexpected_err = true;
            }
        }
    }

    let passed = check_results(
        &directives,
        compile_failed,
        unexpected_diag,
        unexpected_err,
        test_state,
    );

    if !passed && !update_mode {
        panic!("test failed")
    }
}

/// Tracks test state including assertion failures and captured output.
pub struct TestState {
    failed: std::cell::Cell<bool>,
    output: RefCell<Vec<u8>>,
}

impl TestState {
    /// Create a new test state.
    pub fn new() -> Self {
        Self {
            failed: std::cell::Cell::new(false),
            output: RefCell::new(Vec::new()),
        }
    }

    /// Mark the test as having failed.
    pub fn mark_failed(&self) {
        self.failed.set(true);
    }

    /// Check if any assertions have failed.
    pub fn failed(&self) -> bool {
        self.failed.get()
    }
}

impl Default for TestState {
    fn default() -> Self {
        Self::new()
    }
}

/// Tag type for TestState registration with the VM.
pub struct TestStateTag;

impl StateTag for TestStateTag {
    type State<'v> = TestState;
}

/// Directives parsed from test file comments.
#[derive(Debug)]
pub enum Directive {
    /// Expected output block
    Output(Vec<u8>),
    /// Expected diagnostic rendered block (verbatim annotate-snippets output with anonymized line numbers)
    DiagBlock {
        rendered: String,
        /// Zero-based source lines occupied by the block.
        lines: Range<usize>,
    },
}

const OUTPUT: &[u8] = b"# output:";

/// Returns true if stripped content starts a top-level diagnostic block.
/// error:, warning: and lint: are always top-level diagnostics.
/// note: and help: can also trigger blocks (e.g., standalone notes).
fn is_diag_start(stripped: &[u8]) -> bool {
    is_top_level_diag(stripped) || stripped.starts_with(b"note:") || stripped.starts_with(b"help:")
}

/// Returns true if stripped content starts a NEW top-level diagnostic,
/// meaning we should close the current block and start a fresh one.
/// Only error:, warning: and lint: can interrupt an existing block; note: and
/// help: are sub-elements of the current diagnostic's rendered output.
fn is_top_level_diag(stripped: &[u8]) -> bool {
    stripped.starts_with(b"error:")
        || stripped.starts_with(b"warning:")
        || stripped.starts_with(b"lint:")
}

/// Parse the directives written in a test file's comments.
pub fn directives(content: &[u8]) -> Vec<Directive> {
    scan_directives(content)
}

/// Parse the directives, recording the source lines of diagnostic blocks.
///
/// An annotation binding to the line above (`#   ^~~: ...`) ends a diagnostic block
/// rather than continuing it.
fn scan_directives(content: &[u8]) -> Vec<Directive> {
    let lines: Vec<&[u8]> = content.lines().collect();
    let mut res = Vec::new();
    let mut diag_start = 0;
    let mut marker: &[u8] = b"";
    let mut output = Vec::new();
    let mut in_diag = false;
    let mut diag_block = String::new();

    for (index, line) in lines.iter().enumerate() {
        // Strip leading whitespace to handle indented diagnostic blocks
        let trimmed = line.trim_ascii_start();
        let annotation = line.to_str().is_ok_and(annotate::is_up_annotation);

        if !marker.is_empty() {
            // Inside an output block (always at column 0)
            let stripped = line.strip_prefix(b"# ").expect("invalid output syntax");
            if stripped == marker {
                res.push(Directive::Output(mem::take(&mut output)));
                marker = b"";
            } else {
                output.extend_from_slice(stripped);
                output.push(b'\n');
            }
            continue;
        }
        if in_diag {
            // Inside a diagnostic block
            if let Some(rest) = trimmed.strip_prefix(OUTPUT) {
                // Output marker terminates the diagnostic block
                res.push(Directive::DiagBlock {
                    rendered: mem::take(&mut diag_block),
                    lines: diag_start..index,
                });
                in_diag = false;
                marker = rest.trim_ascii();
                continue;
            } else if let Some(stripped) = trimmed.strip_prefix(b"# ")
                && !annotation
            {
                if is_top_level_diag(stripped) {
                    // A new top-level diagnostic starts: close current block, begin new one
                    res.push(Directive::DiagBlock {
                        rendered: mem::take(&mut diag_block),
                        lines: diag_start..index,
                    });
                    diag_start = index;
                    diag_block = str::from_utf8(stripped).unwrap().to_string();
                } else {
                    diag_block.push_str(str::from_utf8(stripped).unwrap());
                }
                diag_block.push('\n');
                continue;
            }
            // Any other line terminates the block
            res.push(Directive::DiagBlock {
                rendered: mem::take(&mut diag_block),
                lines: diag_start..index,
            });
            in_diag = false;
        }
        if let Some(rest) = line.strip_prefix(OUTPUT) {
            marker = rest.trim_ascii();
        } else if let Some(stripped) = trimmed.strip_prefix(b"# ")
            && is_diag_start(stripped)
        {
            in_diag = true;
            diag_start = index;
            diag_block = str::from_utf8(stripped).unwrap().to_owned();
            diag_block.push('\n');
        }
    }

    // Finalize any open diagnostic block at end of file
    if in_diag && !diag_block.is_empty() {
        res.push(Directive::DiagBlock {
            rendered: diag_block,
            lines: diag_start..lines.len(),
        });
    }

    res
}

/// Replace `:DIGITS` in `-->` and `:::` header lines with `:LL` for stability across
/// file edits.
fn anonymize_origin_lines(rendered: String) -> String {
    let mut result = String::with_capacity(rendered.len());
    for line in rendered.split('\n') {
        // Match "  --> " or "  ::: " with any leading whitespace (the origin header
        // line of a diagnostic's first file or another's)
        let trimmed = line.trim_start_matches(' ');
        let origin = ["--> ", "::: "]
            .into_iter()
            .find_map(|prefix| Some((prefix, trimmed.strip_prefix(prefix)?)));
        if let Some((prefix, path_part)) = origin {
            // Replace colon-prefixed digit sequences with :LL in the path part
            let indent_len = line.len() - trimmed.len();
            result.push_str(&line[..indent_len]);
            result.push_str(prefix);
            let mut i = 0;
            let bytes = path_part.as_bytes();
            while i < bytes.len() {
                if bytes[i] == b':' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()) {
                    result.push(':');
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    result.push_str("LL");
                } else {
                    result.push(bytes[i] as char);
                    i += 1;
                }
            }
        } else {
            result.push_str(line);
        }
        result.push('\n');
    }
    result
}

/// A diagnostic with where its locations lie in the sources of its units, found
/// while the units were at hand
pub struct Located {
    pub diag: Diag,
    ranges: Vec<(SourceSpan, Range<usize>)>,
    /// The files other than its own that its locations lie in, by unit, each with
    /// its name and source
    others: Vec<(Option<UnitId>, String, String)>,
    /// The line number its span ends on
    end_line: u32,
}

impl Located {
    /// Locate `diag`, all of whose locations are in `unit`.
    pub fn new(diag: Diag, unit: &Unit<'_>) -> Self {
        Self::across(diag, unit, |_| None)
    }

    /// Locate `diag`, whose own span is in `unit`, finding each other unit a
    /// location lies in, with the name it renders by, with `other`. A location
    /// in a unit `other` doesn't find is left out.
    pub fn across<'a>(
        diag: Diag,
        unit: &Unit<'_>,
        other: impl Fn(UnitId) -> Option<(&'a str, &'a Unit<'a>)>,
    ) -> Self {
        let own = diag.span().unit();
        let locations = [diag.span()]
            .into_iter()
            .chain(diag.annotations().map(|annotation| annotation.span()))
            .chain(diag.patches().map(|patch| patch.span()));
        let mut ranges = Vec::new();
        let mut others: Vec<(Option<UnitId>, String, String)> = Vec::new();
        for location in locations {
            let range = match location.unit() {
                at if at == own => unit.byte_range(location.span()),
                at => {
                    let Some((file, found)) = at.and_then(&other) else {
                        continue;
                    };
                    if !others.iter().any(|(unit, ..)| *unit == at) {
                        others.push((at, file.to_owned(), found.source().to_owned()));
                    }
                    found.byte_range(location.span())
                }
            };
            ranges.push((location, range));
        }
        let end_line = unit.end(diag.span().span()).line_number();
        Self {
            diag,
            ranges,
            others,
            end_line,
        }
    }

    fn located(&self, location: &SourceSpan) -> bool {
        self.ranges.iter().any(|(located, _)| located == location)
    }

    fn range(&self, location: &SourceSpan) -> Range<usize> {
        (self.ranges.iter())
            .find(|(located, _)| located == location)
            .map(|(_, range)| range.clone())
            .expect("each location is located")
    }
}

fn build_diag_report<'s>(file: &'s str, source: &'s str, located: &'s Located) -> Vec<Group<'s>> {
    let diag = &located.diag;
    let level = match diag.severity() {
        compile::Severity::Error => Level::ERROR,
        compile::Severity::Warning => Level::WARNING,
        other => Level::INFO.with_name(other.to_string()),
    };
    let own = diag.span().unit();
    let mut snippet = Snippet::source(source).path(file).line_start(1);
    // Another file's annotations, each file's in a snippet of its own
    let mut others: Vec<_> = (located.others.iter())
        .map(|(unit, file, source)| {
            let snippet = Snippet::source(source.as_str())
                .path(file.as_str())
                .line_start(1);
            (*unit, snippet)
        })
        .collect();
    let mut have_primary = false;
    for ann in diag.annotations() {
        let location = ann.span();
        if location.unit() != own {
            let Some((_, other)) = (others.iter_mut()).find(|(unit, _)| *unit == location.unit())
            else {
                continue;
            };
            if located.located(&location) {
                let snippet = mem::replace(other, Snippet::source(""));
                *other = snippet.annotation(
                    AnnotationKind::Context
                        .span(located.range(&location))
                        .label(ann.message().to_string()),
                );
            }
            continue;
        }
        snippet = snippet.annotation(
            match ann.kind() {
                compile::AnnotationKind::Primary => {
                    have_primary = true;
                    AnnotationKind::Primary
                }
                _ => AnnotationKind::Context,
            }
            .span(located.range(&ann.span()))
            .label(ann.message().to_string()),
        );
    }
    if !have_primary {
        snippet = snippet.annotation(AnnotationKind::Primary.span(located.range(&diag.span())));
    }
    let mut primary = level
        .primary_title(diag.message().to_string())
        .element(snippet);
    for (_, snippet) in others {
        primary = primary.element(snippet);
    }
    for note in diag.notes() {
        match note.kind() {
            compile::NoteKind::Help => {
                primary = primary.element(Level::HELP.message(note.message().to_string()))
            }
            _ => primary = primary.element(Level::NOTE.message(note.message().to_string())),
        }
    }
    let mut report = vec![primary];
    for patch in diag.patches() {
        report.push(
            Group::with_title(Level::HELP.secondary_title(patch.message().to_string())).element(
                Snippet::source(source).path(file).patch(Patch::new(
                    located.range(&patch.span()),
                    patch.sub().to_owned(),
                )),
            ),
        );
    }
    report
}

/// Render a diagnostic to a plain-text string with anonymized line numbers.
///
/// The output matches what would appear in the test file comment blocks.
pub fn render_diag(file: &str, source: &str, diag: &Located) -> String {
    let report = build_diag_report(file, source, diag);
    let renderer = Renderer::plain().anonymized_snippet_line_numbers(true);
    anonymize_origin_lines(renderer.render(&report))
}

/// Render a diagnostic with real line numbers, for human-readable display.
pub fn render_diag_display(file: &str, source: &str, diag: &Located) -> String {
    let report = build_diag_report(file, source, diag);
    let renderer = Renderer::plain();
    renderer.render(&report)
}

pub fn expect_compile_error(directives: &[Directive]) -> bool {
    directives.iter().any(
        |d| matches!(d, Directive::DiagBlock { rendered, .. } if rendered.starts_with("error:")),
    )
}

/// Try to match a diagnostic against pending directives.
///
/// Returns `None` if matched (and removes the matching directive).
/// Returns `Some(rendered)` if unmatched, where `rendered` is the diagnostic's
/// rendered string — useful for update mode.
pub fn match_diagnostic(
    directives: &mut Vec<Directive>,
    diag: &Located,
    file: &str,
    source: &str,
) -> Option<String> {
    let rendered = render_diag(file, source, diag);
    if let Some(i) = directives
        .iter()
        .position(|d| matches!(d, Directive::DiagBlock { rendered: expected, .. } if expected.trim() == rendered.trim()))
    {
        directives.remove(i);
        return None; // matched
    }
    Some(rendered)
}

/// Whether expectations should be rewritten rather than checked
/// (`DOLANG_TEST_UPDATE`).
pub fn update_mode() -> bool {
    std::env::var("DOLANG_TEST_UPDATE").is_ok()
}

/// Match a file's diagnostics against its directives, rendering locations as `file`.
///
/// In update mode, matched blocks are preserved, stale blocks are removed, and
/// unexpected diagnostics are inserted. Returns whether a diagnostic was
/// unexpected, which is never the case in update mode.
pub fn match_diagnostics(
    path: &Path,
    content: &[u8],
    file: &str,
    diags: &[Located],
    directives: &mut Vec<Directive>,
) -> bool {
    let source = str::from_utf8(content).unwrap();
    let update_mode = update_mode();
    let mut unexpected = false;
    let mut blocks = Vec::new();
    for d in diags {
        let line = d.end_line;
        match match_diagnostic(directives, d, file, source) {
            None => {}
            Some(rendered) if update_mode => blocks.push((line, rendered)),
            Some(_) => {
                let display = render_diag_display(file, source, d);
                eprintln!("unexpected diagnostic:\n{display}");
                unexpected = true;
            }
        }
    }
    if update_mode {
        rewrite_diagnostics(path, content, directives, blocks);
        // Stale blocks are gone from the file, so they are not missing either
        directives.retain(|d| !matches!(d, Directive::DiagBlock { .. }));
    }
    unexpected
}

/// Remove unmatched diagnostic directives and insert `blocks` in a test file.
///
/// Matched blocks are preserved verbatim. Each of `blocks` is inserted
/// after the line it references and any annotations binding to that line.
/// `blocks` is a list of `(line_number, rendered_block)` pairs where `line_number`
/// is 1-indexed in `source` (the line a diagnostic's span ends on), so a
/// block follows the last source line its span covers.
pub fn rewrite_diagnostics(
    path: &Path,
    source: &[u8],
    unmatched: &[Directive],
    mut blocks: Vec<(u32, String)>,
) {
    // Sort ascending so we process from top to bottom; same-line items keep order
    blocks.sort_by_key(|(line, _)| *line);
    let mut in_block = vec![false; source.lines().count()];
    for directive in unmatched {
        if let Directive::DiagBlock { lines, .. } = directive {
            in_block[lines.clone()].fill(true);
        }
    }

    // Split into lines, keeping terminators, and drop stale blocks
    let mut lines: Vec<(u32, &[u8])> = Vec::new();
    let mut p = 0;
    let mut index = 0;
    while p < source.len() {
        let nl = source[p..].iter().position(|&b| b == b'\n');
        let end = nl.map(|i| p + i + 1).unwrap_or(source.len());
        if !in_block.get(index).copied().unwrap_or(false) {
            lines.push(((index + 1) as u32, &source[p..end]));
        }
        index += 1;
        p = end;
    }

    let is_blank = |l: &[u8]| l.iter().all(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    let is_annotation = |l: &[u8]| l.to_str().is_ok_and(annotate::is_up_annotation);

    let mut result = Vec::with_capacity(source.len() * 2);
    let mut next = 0;
    let mut carried: Vec<&str> = Vec::new();
    for (idx, &(line_num, line)) in lines.iter().enumerate() {
        result.extend_from_slice(line);
        while next < blocks.len() && blocks[next].0 <= line_num {
            carried.push(&blocks[next].1);
            next += 1;
        }
        // Annotations of the line stay directly under it
        if carried.is_empty() || lines.get(idx + 1).is_some_and(|(_, l)| is_annotation(l)) {
            continue;
        }
        // Ensure line ends with newline before inserting blocks
        if !line.ends_with(b"\n") {
            result.push(b'\n');
        }
        // Indent to match the next non-empty line
        let indent: &[u8] = lines[idx + 1..]
            .iter()
            .find(|(_, l)| !is_blank(l))
            .map(|(_, l)| {
                let n = l.iter().take_while(|&&b| b == b' ' || b == b'\t').count();
                &l[..n]
            })
            .unwrap_or(b"");
        for rendered in carried.drain(..) {
            for bl in rendered.trim_end_matches('\n').lines() {
                result.extend_from_slice(indent);
                result.extend_from_slice(b"# ");
                result.extend_from_slice(bl.as_bytes());
                result.push(b'\n');
            }
        }
    }

    if result != source {
        std::fs::write(path, &result).unwrap();
    }
}

pub fn report_unmatched(directives: &[Directive]) -> bool {
    let mut failed = false;
    for directive in directives {
        match directive {
            Directive::DiagBlock { rendered, .. } => {
                failed = true;
                eprintln!("missing diagnostic block:\n{rendered}");
            }
            Directive::Output(_) => {
                // Output mismatches are reported separately in check_results
            }
        }
    }
    failed
}

pub fn check_results(
    directives: &[Directive],
    compile_failed: bool,
    unexpected_diag: bool,
    unexpected_err: bool,
    test_state: &TestState,
) -> bool {
    // Check output if not a compile error
    let mut incorrect_output = false;
    if !compile_failed {
        let output = &*test_state.output.borrow();
        for directive in directives.iter() {
            if let Directive::Output(expect) = directive {
                if expect.as_slice() != output {
                    eprintln!("unexpected output.  Expected:");
                    eprintln!("{}", str::from_utf8(expect).unwrap());
                    eprintln!("Got:");
                    eprintln!("{}", str::from_utf8(output).unwrap());
                    incorrect_output = true;
                }
                break; // Only check first output directive
            }
        }
    }

    // Report any unmatched directives (excluding output which we already checked)
    let missing_directives = report_unmatched(directives);

    // Check assertion failures
    let assertions_failed = test_state.failed();

    !unexpected_diag
        && !missing_directives
        && !unexpected_err
        && !incorrect_output
        && !assertions_failed
}

/// Prints the Do backtrace, then panics with the formatted message.
macro_rules! assertion_failed {
    ($strand:expr, $($arg:tt)*) => {{
        let message = format!($($arg)*);
        print_backtrace($strand);
        panic!("{message}")
    }};
}

pub fn print_backtrace(strand: &Strand) {
    for (i, frame) in strand.backtrace().enumerate() {
        let module = frame.module();
        let receiver = frame.receiver();
        let method = frame.method();
        let module = module
            .map(|module| format!("{module}."))
            .unwrap_or_default();
        let name = if let Some(method) = method {
            format!("{module}{receiver}::{method}")
        } else {
            format!("{module}{receiver}")
        };
        if let Some((path, span)) = frame.source() {
            let path: &str = path.as_ref();
            eprintln!(
                "  #{}: {} at {}:{}",
                i,
                name,
                Path::new(path).file_name().unwrap().display(),
                span.start().line_number()
            );
        } else {
            eprintln!("  #{}: {}", i, name)
        }
    }
}

pub fn print_error_backtrace<'v, 's>(strand: &mut Strand<'v, 's>, error: &Error<'v, 's>) {
    eprintln!("error: {}", error.display(strand));

    for (i, entry) in error.backtrace(strand).enumerate() {
        let module = entry.module();
        let receiver = entry.receiver();
        let method = entry.method();
        let module = module
            .map(|module| format!("{module}."))
            .unwrap_or_default();
        let name = if let Some(method) = method {
            format!("{module}{receiver}.{method}")
        } else {
            format!("{module}{receiver}")
        };
        if let Some((path, span)) = entry.source() {
            let path: &str = path.as_ref();
            eprintln!(
                "  #{}: {} at {}:{}",
                i,
                name,
                Path::new(path).file_name().unwrap().display(),
                span.start().line_number()
            );
        } else {
            eprintln!("  #{}: {}", i, name)
        }
    }
}

pub fn apply_compiler_extensions(config: &mut Config) {
    for ext in config.extensions() {
        ext.apply(config).unwrap();
    }
}

pub fn configure_compiler(config: &mut Config, content: &[u8]) -> Vec<Directive> {
    // Parse directives from source
    let directives = directives(content);

    // A `# document` line near the top compiles the file as documentation tools do
    if content
        .lines()
        .take(10)
        .any(|line| line.trim_ascii_end() == b"# document")
    {
        config.document(true);
    }

    // Set up standard regression prelude
    config
        .prelude()
        .import_module("regression")
        .import_items("regression")
        .items([
            "log",
            "echo",
            "fail",
            "assert",
            "assert_eq",
            "assert_ne",
            "assert_not",
            "assert_throws",
            "assert_catch",
            "assert_some",
            "assert_type",
            "assert_cast",
        ])
        .commit();

    directives
}

fn take_msg<'v, 's, 'a>(
    strand: &mut Strand<'v, 's>,
    args: Args<'v, 'a>,
    pos_index: usize,
) -> dolang::runtime::Result<'v, 's, Option<Slot<'v, 'a>>> {
    let mut msg = None;
    let mut extra_pos = pos_index;
    for arg in args {
        match arg {
            Arg::Pos(slot) if msg.is_none() => {
                msg = Some(slot);
                extra_pos += 1;
            }
            Arg::Pos(_) => return Err(Error::unexpected_positional(strand, extra_pos)),
            Arg::Key(sym, slot) if sym.as_str(strand) == "msg" => {
                if msg.is_some() {
                    return Err(Error::duplicate_key(strand, sym));
                }
                msg = Some(slot);
            }
            Arg::Key(sym, _) => return Err(Error::unexpected_key(strand, sym)),
        }
    }
    Ok(msg.filter(|slot| !slot.is_nil()))
}

async fn catch_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    args: Args<'v, '_>,
    str_sym: Sym<'v, '_>,
    msg_sym: Sym<'v, '_>,
    mut out: Slot<'v, '_>,
    return_error: bool,
) -> dolang::runtime::Result<'v, 's, ()> {
    unpack!(strand, args => ty, block, ?str_sym: expected_str, ?msg_sym: msg);
    let expected_str = expected_str.filter(|slot| !slot.is_nil());
    let msg = msg.filter(|slot| !slot.is_nil());
    match call!(strand, &block, &mut out) {
        Ok(()) => {
            if let Some(msg) = msg {
                assertion_failed!(
                    strand,
                    "assertion failed: {} ({} thrown)",
                    msg.to_string(strand)?,
                    ty.to_debug(strand)?
                );
            } else {
                assertion_failed!(strand, "assertion failed: {} thrown", ty.to_debug(strand)?);
            }
        }
        Err(mut err) if err.catchable() => {
            err.get_value(strand, &mut out);
            if !out.is_instance_of(strand, &ty) {
                if let Some(msg) = msg {
                    assertion_failed!(
                        strand,
                        "assertion failed: {} ({} is not an instance of {})",
                        msg.to_string(strand)?,
                        out.to_debug(strand)?,
                        ty.to_debug(strand)?
                    );
                } else {
                    assertion_failed!(
                        strand,
                        "assertion failed: {} is not an instance of {}",
                        out.to_debug(strand)?,
                        ty.to_debug(strand)?
                    );
                }
            }
            if let Some(expected) = expected_str {
                let actual = out.to_string(strand)?;
                let expected = expected.to_string(strand)?;
                if actual != expected {
                    if let Some(msg) = msg {
                        assertion_failed!(
                            strand,
                            "assertion failed: {} (error str {:?} != {:?})",
                            msg.to_string(strand)?,
                            actual,
                            expected
                        );
                    } else {
                        assertion_failed!(
                            strand,
                            "assertion failed: error str {:?} != {:?}",
                            actual,
                            expected
                        );
                    }
                }
            }
            if !return_error {
                strand.store(out, Nil);
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn configure_vm<'v>(vm: &mut Builder<'v>) -> State<'v, TestState> {
    let msg_sym: Sym<'v, 'v> = vm.sym("msg");
    let str_sym: Sym<'v, 'v> = vm.sym("str");
    let state = vm.register_state::<TestStateTag>(TestState::new());

    vm.module("regression")
        .function(
            "log",
            async move |strand: &mut Strand<'v, '_>, args: Args<'v, '_>, _out: Slot<'v, '_>| {
                let mut space = false;
                for arg in args {
                    if space {
                        eprint!(" ")
                    }
                    space = true;
                    match arg {
                        Arg::Pos(value) => {
                            eprint!("{}", value.to_string(strand).unwrap())
                        }
                        Arg::Key(sym, value) => {
                            let s = value.to_string(strand).unwrap();
                            eprint!("{}: {}", sym.as_str(strand), s)
                        }
                    }
                }
                eprintln!();
                Ok(())
            },
        )
        .function("echo", async move |strand, args, _| {
            use std::io::Write;
            let test_state = strand.vm().state::<TestStateTag>();
            let mut buf = test_state.output.borrow_mut();
            let mut space = false;
            for arg in args {
                if space {
                    write!(buf, " ").unwrap();
                }
                space = true;
                match arg {
                    Arg::Pos(value) => {
                        write!(buf, "{}", value.to_verbatim(strand).unwrap()).unwrap()
                    }
                    Arg::Key(sym, value) => {
                        let str = value.to_verbatim(strand).unwrap();
                        write!(buf, "{}: {}", sym.as_str(strand), str).unwrap()
                    }
                }
            }
            writeln!(buf).unwrap();
            Ok(())
        })
        .function("fail", async move |strand, args, _| {
            let msg = take_msg(strand, args, 0)?;
            if let Some(msg) = msg {
                assertion_failed!(strand, "assertion failed: {}", msg.to_string(strand)?);
            } else {
                assertion_failed!(strand, "assertion failed");
            }
        })
        .function("assert", {
            async move |strand, args, _| {
                unpack!(strand, args => cond, ...rest);
                let msg = take_msg(strand, rest, 1)?;
                if !cond.to_bool(strand)? {
                    if let Some(msg) = msg {
                        assertion_failed!(strand, "assertion failed: {}", msg.to_string(strand)?);
                    } else {
                        assertion_failed!(strand, "assertion failed");
                    }
                }
                Ok(())
            }
        })
        .function("assert_not", {
            async move |strand, args, _| {
                unpack!(strand, args => cond, ...rest);
                let msg = take_msg(strand, rest, 1)?;
                if cond.to_bool(strand)? {
                    if let Some(msg) = msg {
                        assertion_failed!(strand, "assertion failed: {}", msg.to_string(strand)?);
                    } else {
                        assertion_failed!(strand, "assertion failed");
                    }
                }
                Ok(())
            }
        })
        .function("assert_eq", {
            async move |strand, args, _| {
                unpack!(strand, args => left, right, ...rest);
                let msg = take_msg(strand, rest, 2)?;
                if !left.eq(strand, &right)? {
                    if let Some(msg) = msg {
                        assertion_failed!(
                            strand,
                            "assertion failed: {} ({} != {})",
                            msg.to_string(strand)?,
                            left.to_debug(strand)?,
                            right.to_debug(strand)?
                        );
                    } else {
                        assertion_failed!(
                            strand,
                            "assertion failed: {} != {}",
                            left.to_debug(strand)?,
                            right.to_debug(strand)?
                        );
                    }
                }
                Ok(())
            }
        })
        .function("assert_ne", {
            async move |strand, args, _| {
                unpack!(strand, args => left, right, ...rest);
                let msg = take_msg(strand, rest, 2)?;
                if !left.ne(strand, &right)? {
                    if let Some(msg) = msg {
                        assertion_failed!(
                            strand,
                            "assertion failed: {} ({} == {})",
                            msg.to_string(strand)?,
                            left.to_debug(strand)?,
                            right.to_debug(strand)?
                        );
                    } else {
                        assertion_failed!(
                            strand,
                            "assertion failed: {} == {}",
                            left.to_debug(strand)?,
                            right.to_debug(strand)?
                        );
                    }
                }
                Ok(())
            }
        })
        .function("assert_throws", async move |strand, args, out| {
            catch_error(strand, args, str_sym, msg_sym, out, false).await
        })
        .function("assert_catch", async move |strand, args, out| {
            catch_error(strand, args, str_sym, msg_sym, out, true).await
        })
        .function("assert_some", async move |strand, args, mut out| {
            unpack!(strand, args => mut value, ...rest);
            let msg = take_msg(strand, rest, 1)?;
            if value.is_nil() {
                if let Some(msg) = msg {
                    assertion_failed!(strand, "assertion failed: {} (nil)", msg.to_string(strand)?);
                } else {
                    assertion_failed!(strand, "assertion failed: nil");
                }
            }
            strand.swap(&mut out, &mut value);
            Ok(())
        })
        .function("assert_type", async move |strand, args, _| {
            unpack!(strand, args => expected, value, ...rest);
            let msg = take_msg(strand, rest, 2)?;
            if !value.is_instance_of(strand, &expected) {
                if let Some(msg) = msg {
                    assertion_failed!(
                        strand,
                        "assertion failed: {} ({} is not an instance of {})",
                        msg.to_string(strand)?,
                        value.to_debug(strand)?,
                        expected.to_debug(strand)?
                    );
                } else {
                    assertion_failed!(
                        strand,
                        "assertion failed: {} is not an instance of {}",
                        value.to_debug(strand)?,
                        expected.to_debug(strand)?
                    );
                }
            }
            Ok(())
        })
        .function("assert_cast", async move |strand, args, mut out| {
            unpack!(strand, args => expected, mut value, ...rest);
            let msg = take_msg(strand, rest, 2)?;
            if !value.is_instance_of(strand, &expected) {
                if let Some(msg) = msg {
                    assertion_failed!(
                        strand,
                        "assertion failed: {} ({} is not an instance of {})",
                        msg.to_string(strand)?,
                        value.to_debug(strand)?,
                        expected.to_debug(strand)?
                    );
                } else {
                    assertion_failed!(
                        strand,
                        "assertion failed: {} is not an instance of {}",
                        value.to_debug(strand)?,
                        expected.to_debug(strand)?
                    );
                }
            }
            strand.swap(&mut out, &mut value);
            Ok(())
        })
        .commit();

    state
}

pub fn apply_vm_extensions(vm: &mut Builder) {
    for ext in vm.extensions() {
        ext.apply(vm).unwrap();
    }
}
