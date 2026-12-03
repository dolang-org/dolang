mod analysis;
mod host;
mod hover;
mod modules;
mod typelibs;

use dolang::{
    compile::Config,
    extension::Extension,
    runtime::{
        Bytecode, Error, Frame,
        error::ErrorKind,
        vm::{Builder, Span},
    },
};
use dolang_ext_shell::Exit;
use dolang_util::utf16::Offsets;
use futures::future::{self, Either};
use host::Stream;
use serde::Serialize;
use std::{error::Error as StdError, path::Path, pin::pin};
use wasm_bindgen::prelude::*;

pub use host::{AbortSignal, Host};

#[derive(Default, Serialize)]
struct RunResult {
    result: Option<String>,
    error: Option<RunError>,
    canceled: bool,
    /// The status the run passed to `exit`, which ends it without a result
    exit: Option<i32>,
}

/// How a run that raised no error ended
enum Ended {
    Value(String),
    Exit(i32),
}

/// An error a run raised, or its source's failure to compile
#[derive(Debug, Serialize)]
struct RunError {
    message: String,
    /// The backtrace, innermost frame first
    frames: Vec<RunFrame>,
}

#[derive(Debug, Serialize)]
struct RunFrame {
    /// `None` for the code of a script
    module: Option<String>,
    receiver: String,
    method: Option<String>,
    /// The code running in the frame, if it has any
    at: Option<FramePlace>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum FramePlace {
    /// In the source run, in UTF-16 offsets
    Here { from: usize, to: usize },
    Elsewhere {
        path: String,
        line: u32,
        column: u32,
    },
}

/// The path the source runs under
const SOURCE_PATH: &str = "playground.dol";

/// The UTF-16 offsets `span` covers in `source`, stopping short at its end
fn utf16_range(source: &str, offsets: &Offsets, span: Span) -> (usize, usize) {
    let start = span.start();
    let line: usize = (source.split_inclusive('\n'))
        .take(start.line_offset() as usize)
        .map(str::len)
        .sum();
    let advance = |from: usize, count: u32| {
        (source[from..].char_indices())
            .nth(count as usize)
            .map_or(source.len(), |(offset, _)| from + offset)
    };
    let begin = advance(line, start.column_offset());
    (
        offsets.utf16(begin),
        offsets.utf16(advance(begin, span.len())),
    )
}

fn run_frame(source: &str, offsets: &Offsets, frame: impl Frame) -> RunFrame {
    let at = frame.source().map(|(path, span)| {
        if path == SOURCE_PATH {
            let (from, to) = utf16_range(source, offsets, span);
            FramePlace::Here { from, to }
        } else {
            let start = span.start();
            FramePlace::Elsewhere {
                path: path.into_owned(),
                line: start.line_number(),
                column: start.column_number(),
            }
        }
    });
    RunFrame {
        module: frame.module().map(Into::into),
        receiver: frame.receiver().into_owned(),
        method: frame.method().map(Into::into),
        at,
    }
}

fn config() -> Config<'static> {
    let mut config = Config::new();
    dolang_ext_base64::Base64Ext
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_compile::CompileExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_digest::DigestExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_glob::GlobExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_http::HttpExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_load::LoadExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_rand::RandExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_regex::RegexExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_term::TermExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_time::TimeExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_shell::Shell.apply_compiler(&mut config).unwrap();
    dolang_ext_compress::CompressExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_patch::PatchExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_progress::IndicatifExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_tar::TarExt.apply_compiler(&mut config).unwrap();
    dolang_ext_zip::ZipExt.apply_compiler(&mut config).unwrap();
    dolang_ext_toml::TomlExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_url::UrlExt.apply_compiler(&mut config).unwrap();
    dolang_ext_uuid::UuidExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_xml::XmlExt.apply_compiler(&mut config).unwrap();
    dolang_ext_json::JsonExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_yaml::YamlExt
        .apply_compiler(&mut config)
        .unwrap();
    config
}

async fn execute(source: String, host: Host, signal: AbortSignal) -> RunResult {
    let mut response = RunResult::default();
    let config = config();
    let unit = config.unit(Path::new(SOURCE_PATH), source.as_str());
    let mut bytes = Vec::new();
    if let Err(error) = unit.emit(&mut bytes) {
        response.error = Some(RunError {
            message: error.to_string(),
            frames: Vec::new(),
        });
        return response;
    }
    let source = source.as_str();
    let offsets = &Offsets::new(source);
    let result = Builder::build(async move |builder| {
        dolang_ext_base64::Base64Ext.apply_vm(builder).unwrap();
        dolang_ext_compile::CompileExt.apply_vm(builder).unwrap();
        dolang_ext_digest::DigestExt.apply_vm(builder).unwrap();
        dolang_ext_glob::GlobExt.apply_vm(builder).unwrap();
        dolang_ext_http::HttpExt.apply_vm(builder).unwrap();
        dolang_ext_load::LoadExt.apply_vm(builder).unwrap();
        dolang_ext_rand::RandExt.apply_vm(builder).unwrap();
        dolang_ext_regex::RegexExt.apply_vm(builder).unwrap();
        dolang_ext_term::TermExt.apply_vm(builder).unwrap();
        dolang_ext_time::TimeExt.apply_vm(builder).unwrap();
        dolang_ext_shell::Shell.apply_vm(builder).unwrap();
        dolang_ext_compress::CompressExt.apply_vm(builder).unwrap();
        dolang_ext_patch::PatchExt.apply_vm(builder).unwrap();
        dolang_ext_progress::IndicatifExt.apply_vm(builder).unwrap();
        dolang_ext_tar::TarExt.apply_vm(builder).unwrap();
        dolang_ext_zip::ZipExt.apply_vm(builder).unwrap();
        dolang_ext_toml::TomlExt.apply_vm(builder).unwrap();
        dolang_ext_url::UrlExt.apply_vm(builder).unwrap();
        dolang_ext_uuid::UuidExt.apply_vm(builder).unwrap();
        dolang_ext_xml::XmlExt.apply_vm(builder).unwrap();
        dolang_ext_json::JsonExt.apply_vm(builder).unwrap();
        dolang_ext_yaml::YamlExt.apply_vm(builder).unwrap();
        // The shell's console is the page's.
        let size: Host = host.clone().unchecked_into();
        dolang_ext_shell::install_terminal(
            builder,
            Box::pin(host::HostWriter::new(
                host.clone().unchecked_into(),
                Stream::Console,
            )),
            true,
            move || size.geometry(),
        );
        // So are its standard output and error.
        dolang_ext_shell::install_stdio(
            builder,
            Box::pin(host::HostWriter::new(
                host.clone().unchecked_into(),
                Stream::Stdout,
            )),
            Box::pin(host::HostWriter::new(host, Stream::Stderr)),
        );
        modules::configure(builder);
        builder
            .enter_with_slots(async move |strand, [mut out]| {
                let interrupt = strand.interrupt_token();
                let result = {
                    let run = pin!(async {
                        let bytecode =
                            Bytecode::new(bytes).map_err(|e| Error::runtime(strand, e))?;
                        bytecode
                            .run(strand, &mut out)
                            .await
                            .and_then(|_| out.to_string(strand))
                    });
                    // Cancel on abort, then let the run unwind normally.
                    match future::select(run, host::aborted(&signal)).await {
                        Either::Left((result, _)) => result,
                        Either::Right((_, run)) => {
                            interrupt.cancel();
                            run.await
                        }
                    }
                };
                match result {
                    Ok(value) => Ok(Ended::Value(value)),
                    Err(error) => {
                        // `exit` raises an abort carrying its status, as the
                        // shell's entry point expects
                        let exit = (error.kind() == ErrorKind::Abort)
                            .then(|| StdError::source(&error)?.downcast_ref::<Exit>())
                            .flatten();
                        if let Some(exit) = exit {
                            return Ok(Ended::Exit(exit.code));
                        }
                        let canceled = error.kind() == ErrorKind::Canceled;
                        let message = error.display(strand).to_string();
                        let frames = (error.backtrace(strand))
                            .map(|frame| run_frame(source, offsets, frame))
                            .collect();
                        Err((RunError { message, frames }, canceled))
                    }
                }
            })
            .await
    })
    .await;
    match result {
        Ok(Ended::Value(value)) => response.result = Some(value),
        Ok(Ended::Exit(code)) => response.exit = Some(code),
        Err((error, canceled)) => {
            response.error = Some(error);
            response.canceled = canceled;
        }
    }
    response
}

/// Runs `source` in a fresh VM. Aborting `signal` cancels the run.
#[wasm_bindgen]
pub async fn run(source: String, host: Host, signal: AbortSignal) -> Result<JsValue, JsValue> {
    serde_wasm_bindgen::to_value(&execute(source, host, signal).await).map_err(Into::into)
}

/// A source compiled for highlighting and checking.
///
/// It lives in the wasm heap; JS should `free` one it no longer needs rather
/// than wait for it to be collected.
#[wasm_bindgen]
pub struct Analyzed(analysis::Analyzed);

#[wasm_bindgen]
impl Analyzed {
    #[wasm_bindgen(constructor)]
    pub fn new(source: String) -> Analyzed {
        Analyzed(analysis::Analyzed::new(source))
    }

    /// The source's tokens, classified for highlighting.
    pub fn tokens(&self) -> Result<JsValue, JsValue> {
        serde_wasm_bindgen::to_value(&self.0.tokens()).map_err(Into::into)
    }

    /// The compiler's diagnostics, each with its labels, notes and fixes.
    pub fn diagnostics(&self) -> Result<JsValue, JsValue> {
        serde_wasm_bindgen::to_value(&self.0.diagnostics()).map_err(Into::into)
    }

    /// Type checks the source, reporting the checker's diagnostics as
    /// `diagnostics` does, and keeps what it concluded for hover.
    pub fn check(&mut self) -> Result<JsValue, JsValue> {
        serde_wasm_bindgen::to_value(&self.0.check()).map_err(Into::into)
    }

    /// The type hints of the last check, as `{ at, label, tooltip?, edit? }`:
    /// `at` is the UTF-16 offset where an unannotated bound name ends,
    /// `tooltip` its type in full when `label` cuts it short, and `edit` the
    /// annotation inserted there, if its type can be written. None before
    /// `check`.
    pub fn hints(&self) -> Result<JsValue, JsValue> {
        serde_wasm_bindgen::to_value(&self.0.hints()).map_err(Into::into)
    }

    /// The UTF-16 ranges, as `{ from, to, write }`, of the names referring
    /// to the same declaration as the name at the UTF-16 offset `pos`, that
    /// one included; `write` marks the name the declaration binds. Empty when
    /// nothing there names a declaration.
    pub fn occurrences(&self, pos: usize) -> Result<JsValue, JsValue> {
        serde_wasm_bindgen::to_value(&self.0.occurrences(pos)).map_err(Into::into)
    }

    /// What hover shows at the UTF-16 offsets `from` to `to`, a position when
    /// they're equal, or `undefined` for nothing there. Before `check`, only
    /// what the source declares.
    pub fn hover(&self, from: usize, to: usize) -> Result<JsValue, JsValue> {
        serde_wasm_bindgen::to_value(&self.0.hover(from, to)).map_err(Into::into)
    }
}

#[cfg(all(test, target_family = "wasm"))]
pub mod tests {
    use super::*;
    use js_sys::{Array, Function, Reflect};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::wasm_bindgen_test;

    /// Evaluates a JavaScript function body.
    fn js<T: JsCast>(body: &str) -> T {
        Function::new_no_args(body)
            .call0(&JsValue::NULL)
            .unwrap()
            .unchecked_into()
    }

    fn field(object: &JsValue, name: &str) -> JsValue {
        Reflect::get(object, &name.into()).unwrap()
    }

    /// A host whose `write` records decoded chunks synchronously, each
    /// stream's but the console's labeled with its name.
    fn recording_host() -> Host {
        js(r#"
            const chunks = [];
            const decoders = {};
            return {
              chunks,
              size: undefined,
              write(stream, data) {
                const text = (decoders[stream] ??= new TextDecoder()).decode(data, { stream: true });
                chunks.push(stream === 'console' ? text : `${stream}: ${text}`);
              },
              geometry() { return this.size; },
            };
        "#)
    }

    fn chunks(host: &Host) -> Vec<String> {
        Array::from(&field(host, "chunks"))
            .iter()
            .map(|chunk| chunk.as_string().unwrap())
            .collect()
    }

    fn never_aborted() -> AbortSignal {
        host::AbortController::new().signal()
    }

    async fn run_with(source: &str, host: &Host, signal: AbortSignal) -> (RunResult, String) {
        let owned = host.unchecked_ref::<JsValue>().clone().unchecked_into();
        let result = execute(source.into(), owned, signal).await;
        (result, chunks(host).concat())
    }

    async fn run_source(source: &str) -> (RunResult, String) {
        run_with(source, &recording_host(), never_aborted()).await
    }

    #[wasm_bindgen_test]
    async fn results_and_fresh_state() {
        assert_eq!(run_source("(1 + 2)").await.0.result.as_deref(), Some("3"));
        assert_eq!(
            run_source("let x = 9\nx").await.0.result.as_deref(),
            Some("9")
        );
        assert!(run_source("x").await.0.error.is_some());
        assert_eq!(
            run_source("(1.25 + 2.5)").await.0.result.as_deref(),
            Some("3.75")
        );
        assert_eq!(
            run_source("(1099511627776 + 1)").await.0.result.as_deref(),
            Some("1099511627777")
        );
    }

    #[wasm_bindgen_test]
    async fn echo_prints_key_arguments() {
        let (result, output) = run_source("echo status: ready count: 3").await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(output, "status: ready count: 3\n");
    }

    #[wasm_bindgen_test]
    async fn echo_calls_host_per_line() {
        let host = recording_host();
        let (result, _) = run_with("echo one\necho two", &host, never_aborted()).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(chunks(&host), ["one\n", "two\n"]);
    }

    /// `shell.stdout` and `shell.stderr` write through the host, in order
    /// with the console, each stream decoded on its own.
    #[wasm_bindgen_test]
    async fn standard_streams_write_to_host() {
        let host = recording_host();
        let (result, _) = run_with(
            r#"shell.stderr.write b"\xe2\x82"
echo one
shell.stdout.write "two\n"
shell.stderr.write b"\xac\n"
shell.stdin.read()"#,
            &host,
            never_aborted(),
        )
        .await;
        assert!(
            result
                .error
                .unwrap()
                .message
                .contains("no standard streams"),
            "stdin stays unsupported"
        );
        assert_eq!(
            chunks(&host),
            ["stderr: ", "one\n", "stdout: two\n", "stderr: \u{20ac}\n"]
        );
    }

    #[wasm_bindgen_test]
    async fn term_console_styles_output() {
        let (result, output) = run_source(
            r#"import term
let warning = term.text warning bold: true
echo $warning
print a b
term.console.write c b"d\n"
[term.console.can_style, term.console.is_tty, term.console.geometry().cols, term.output() == term.console]"#,
        )
        .await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.result.as_deref(), Some("[true, false, nil, true]"));
        assert_eq!(output, "\x1b[1mwarning\x1b[0m\nabcd\n");
    }

    #[wasm_bindgen_test]
    async fn echo_awaits_host_promise() {
        // The first call settles last; awaiting keeps the output in order.
        let host: Host = js(r#"
            const chunks = [];
            let delay = 20;
            return {
              chunks,
              write(_stream, data) {
                const text = new TextDecoder().decode(data);
                const ms = delay;
                delay = 0;
                return new Promise(resolve => setTimeout(() => { chunks.push(text); resolve(); }, ms));
              },
            };
        "#);
        let (result, output) = run_with("echo one\necho two", &host, never_aborted()).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(output, "one\ntwo\n");
    }

    #[wasm_bindgen_test]
    async fn host_rejection_is_do_error() {
        let host: Host = js(
            "return { chunks: [], write() { return Promise.reject(new Error('host refused')); } };",
        );
        let (result, _) = run_with("echo hi", &host, never_aborted()).await;
        assert!(result.error.unwrap().message.contains("host refused"));
        let (result, _) = run_with(
            "try\n  echo hi\n  false\ncatch _\n  true",
            &host,
            never_aborted(),
        )
        .await;
        assert_eq!(result.result.as_deref(), Some("true"));
    }

    #[wasm_bindgen_test]
    async fn errors_preserve_output() {
        let (result, output) = run_source("echo hello 42\nthrow std.RuntimeError \"oops\"").await;
        assert_eq!(output, "hello 42\n");
        assert!(result.error.unwrap().message.contains("oops"));
        assert!(!result.canceled);
        let (result, _) = run_source("let =").await;
        assert!(result.error.is_some());
    }

    #[wasm_bindgen_test]
    async fn errors_carry_their_backtrace() {
        let source = "def fail x\n  throw std.RuntimeError \"bad $x\"\necho \"é😀\" (fail 1)\n";
        let utf16: Vec<u16> = source.encode_utf16().collect();
        let error = run_source(source).await.0.error.unwrap();
        assert_eq!(error.message, "bad 1");
        let frames: Vec<_> = (error.frames.iter())
            .map(|frame| {
                let Some(FramePlace::Here { from, to }) = frame.at else {
                    panic!("{frame:?}");
                };
                (
                    frame.receiver.as_str(),
                    String::from_utf16(&utf16[from..to]).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            frames,
            [
                ("fail", "throw std.RuntimeError \"bad $x\"".into()),
                ("<main>", "fail 1".into())
            ]
        );
    }

    #[wasm_bindgen_test]
    async fn abort_cancels_and_unwinds() {
        let host = recording_host();
        let (result, output) = run_with(
            "import time\ntry\n  time.sleep 10000\nfinally\n  echo cleanup",
            &host,
            js("const c = new AbortController(); setTimeout(() => c.abort(), 50); return c.signal;"),
        )
        .await;
        assert!(result.canceled, "{:?}", result.error);
        assert!(result.error.unwrap().message.contains("canceled"));
        assert_eq!(output, "cleanup\n");
    }

    #[wasm_bindgen_test]
    async fn abort_signals_pending_upcall() {
        let host: Host = js(r#"
            const state = { chunks: [], aborted: false };
            state.write = (_stream, data, signal) => {
              signal.addEventListener('abort', () => { state.aborted = true; });
              return new Promise(() => {});
            };
            return state;
        "#);
        let (result, _) = run_with("echo hang", &host, js("const c = new AbortController(); setTimeout(() => c.abort(), 50); return c.signal;")).await;
        assert!(result.canceled, "{:?}", result.error);
        assert_eq!(field(&host, "aborted"), JsValue::TRUE);
    }

    /// The console's size is the host's, for scripts and for the width
    /// progress lines are fitted to.
    #[wasm_bindgen_test]
    async fn console_geometry_from_host() {
        let source = "import term\nlet g = term.console.geometry()\n\"$(g.rows)x$(g.cols)\"";
        let host = recording_host();
        let (result, _) = run_with(source, &host, never_aborted()).await;
        assert_eq!(result.result.as_deref(), Some("nilxnil"));
        let size = js::<JsValue>("return { rows: 30, cols: 72 };");
        Reflect::set(&host, &"size".into(), &size).unwrap();
        let (result, _) = run_with(source, &host, never_aborted()).await;
        assert_eq!(result.result.as_deref(), Some("30x72"));
    }

    /// `exit` ends a run with its status, neither a result nor an error.
    #[wasm_bindgen_test]
    async fn exit_ends_the_run() {
        let (result, output) = run_source("echo before\nexit 3\necho after").await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!((result.result, result.exit), (None, Some(3)));
        assert_eq!(output, "before\n");
        let (result, _) = run_source("exit()").await;
        assert_eq!(result.exit, Some(0));
    }

    #[wasm_bindgen_test]
    async fn shell_extension() {
        let (result, output) = run_source(include_str!("../../playground/tests/shell.dol")).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(
            output,
            "one\nstdout: two\nstderr: three\nstdout: four\nshell passed\n"
        );
    }

    #[wasm_bindgen_test]
    async fn archive_extensions() {
        let (result, output) =
            run_source(include_str!("../../playground/tests/archives.dol")).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        // Progress's status lines come first.
        assert!(output.ends_with("archives passed\n"), "{output}");
    }

    #[wasm_bindgen_test]
    async fn library_modules() {
        let (result, output) = run_source(include_str!("../../playground/tests/library.dol")).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(output, "library passed\n");
    }

    #[wasm_bindgen_test]
    async fn browser_extensions() {
        let (result, _) = run_source(include_str!("../../playground/tests/extensions.dol")).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.result.as_deref(), Some("extensions passed"));
    }

    #[wasm_bindgen_test]
    async fn http_rejects_unsupported_client_options() {
        for option in [
            "unix_socket",
            "proxy",
            "cookies",
            "ca_cert",
            "identity",
            "password",
            "invalid_certs",
        ] {
            let (result, _) = run_source(&format!("import http\nhttp.Client {option}: nil")).await;
            let error = result.error.expect(option);
            assert!(
                error
                    .message
                    .contains(&format!("unsupported operation: `{option}` in the browser")),
                "{error:?}"
            );
        }
    }

    #[wasm_bindgen_test]
    async fn test_module_asserts() {
        let (result, _) = run_source(
            "import test\ntest.assert_ne 1 2\ntest.assert_type $std.Int 1\ntest.assert_throws $std.RuntimeError str: \"assertion failed: 1 == 2\" do\n  test.assert_eq 1 2\n\"ok\"",
        )
        .await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.result.as_deref(), Some("ok"));
        let (result, _) = run_source("import test\ntest.assert_eq 1 2 oops").await;
        assert!(
            result
                .error
                .as_ref()
                .is_some_and(|error| error.message.contains("assertion failed: 1 == 2: oops")),
            "{:?}",
            result.error
        );
    }

    #[wasm_bindgen_test]
    async fn time_extension() {
        let (result, _) = run_source(
            r#"import time
def check ok message
  if (!ok)
    throw std.RuntimeError $message
let start = time.DateTime.now()
time.sleep 0.05
let elapsed = (time.DateTime.now() - start)
check (elapsed.nanos >= 40000000) "sleep returned after $elapsed"
check (time.timeout(1, do :done:) == :done:) "timeout did not return the block result"
let timed_out = try
  time.timeout 0.01 do
    time.sleep 10000
    false
catch std.TimedOutError: _
  true
check $timed_out "timeout did not interrupt sleep"
check (time.DateTime.from_unix(1).rfc() == "1970-01-01T00:00:01Z") "from_unix"
check (time.DateTime.now().unix_secs > 1700000000) "DateTime.now"
check (time.Date.today().year >= 2024) "Date.today"
check (time.Date.from_ymd(2024, 2, 29).rfc() == "2024-02-29") "Date.from_ymd"
"time passed""#,
        )
        .await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.result.as_deref(), Some("time passed"));
    }

    #[wasm_bindgen_test]
    async fn extensions_and_pipeline() {
        for module in ["json", "yaml"] {
            let (result, _) = run_source(&format!(
                "import {module}\n{module}.decode ({module}.encode [1, 2, 3])"
            ))
            .await;
            assert!(result.error.is_none(), "{:?}", result.error);
            assert_eq!(result.result.as_deref(), Some("[1, 2, 3]"));
        }
        let (result, _) = run_source(
            "import strand:\n  - from\n  - each\n  - collect\npipeline\n  do from [1, 2, 3]\n  do each do |x| (x * 2)\n  do collect()",
        ).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.result.as_deref(), Some("[2, 4, 6]"));
    }

    /// The bundled typelibs check together, and the VM provides each of their
    /// modules.
    #[wasm_bindgen_test]
    async fn bundled_typelibs() {
        use dolang::compile::{Severity, typeck};

        let bundled: Vec<_> = typelibs::typelibs().collect();
        let names: Vec<_> = bundled.iter().map(|(name, _)| *name).collect();
        let typelibs: Vec<_> = bundled
            .iter()
            .map(|(name, bytes)| {
                let typelib = typeck::Typelib::read(bytes).unwrap();
                assert_eq!(typelib.module(), *name);
                typelib
            })
            .collect();
        let mut builder = typeck::Check::new();
        typelibs::nominate(&mut builder);
        for typelib in &typelibs {
            builder.typelib(typelib).unwrap();
        }
        let check = builder.run();
        let errors: Vec<_> = check
            .diagnostics()
            .filter(|diag| diag.severity() == Severity::Error)
            .map(|diag| diag.message().to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");
        for name in names {
            let (result, _) = run_source(&format!("import {name}\nnil")).await;
            assert!(result.error.is_none(), "{name}: {:?}", result.error);
        }
    }
}
