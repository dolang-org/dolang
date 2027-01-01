mod analysis;
mod host;
mod hover;
mod modules;
mod typelibs;

use dolang::{
    compile::Config,
    extension::Extension,
    runtime::{
        Bytecode, Error, Frame, Vm,
        error::ErrorKind,
        strand::StrandSnapshot,
        vm::{Builder, Span},
    },
};
use dolang_ext_shell::ExitRequest;
use dolang_util::utf16::Offsets;
use futures::{
    StreamExt,
    channel::{mpsc, oneshot},
    future::{self, Either},
};
use host::Stream;
use js_sys::Promise;
use serde::Serialize;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    pin::pin,
    rc::Rc,
};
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

/// A running strand, as a [`Probe`] reports it
#[derive(Serialize)]
struct StrandInfo {
    id: u64,
    /// The scoped parent's ID, `None` for a top-level strand
    parent: Option<u64>,
    /// Innermost first
    frames: Vec<RunFrame>,
}

impl StrandInfo {
    fn new(source: &str, offsets: &Offsets, strand: &StrandSnapshot) -> Self {
        Self {
            id: strand.id(),
            parent: strand.parent(),
            frames: (strand.backtrace().iter())
                .map(|frame| run_frame(source, offsets, frame))
                .collect(),
        }
    }
}

/// A request for a snapshot, answered with the running strands
type SnapshotRequest = oneshot::Sender<Vec<StrandInfo>>;

/// Snapshots of the strands of a run in progress.
///
/// Make one for each run and pass it to `run`.
#[wasm_bindgen]
pub struct Probe {
    requests: mpsc::UnboundedSender<SnapshotRequest>,
    /// Taken by the run that answers them
    receiver: RefCell<Option<mpsc::UnboundedReceiver<SnapshotRequest>>>,
}

#[wasm_bindgen]
impl Probe {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Probe {
        let (requests, receiver) = mpsc::unbounded();
        Probe {
            requests,
            receiver: RefCell::new(Some(receiver)),
        }
    }

    /// The strands running now, as `{ id, parent?, frames }`: `parent` is the
    /// scoped parent's ID, and `frames` the strand's backtrace, innermost first,
    /// as an error's. Resolves to `undefined` before the run starts and once it
    /// has ended.
    #[wasm_bindgen(unchecked_return_type = "Promise<any>")]
    pub fn snapshot(&self) -> Promise {
        let (reply, strands) = oneshot::channel();
        // Until a run takes the receiver, no one would answer
        if self.receiver.borrow().is_none() {
            let _ = self.requests.unbounded_send(reply);
        }
        wasm_bindgen_futures::future_to_promise(async move {
            match strands.await {
                Ok(strands) => serde_wasm_bindgen::to_value(&strands).map_err(Into::into),
                Err(_) => Ok(JsValue::UNDEFINED),
            }
        })
    }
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
    dolang_ext_extra::base64::Base64Ext
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_core::compile::CompileExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::digest::DigestExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::glob::GlobExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::http::HttpExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_core::load::LoadExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::rand::RandExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::regex::RegexExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::shlex::ShlexExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_shell::term::TermExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_core::time::TimeExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_shell::Shell.apply_compiler(&mut config).unwrap();
    dolang_ext_extra::compress::CompressExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::csv::CsvExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::filetype::FiletypeExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::mime::MimeExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::crypto::CryptoExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::patch::PatchExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::progress::IndicatifExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::tar::TarExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::zip::ZipExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::toml::TomlExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::url::UrlExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_core::uuid::UuidExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::net::NetExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::xml::XmlExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::ini::IniExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::json::JsonExt
        .apply_compiler(&mut config)
        .unwrap();
    dolang_ext_extra::yaml::YamlExt
        .apply_compiler(&mut config)
        .unwrap();
    config
}

/// Milliseconds of running between yields to the browser's event loop.
const MACROTASK_INTERVAL_MS: f64 = 10.0;

async fn execute(
    source: String,
    host: Host,
    signal: AbortSignal,
    snapshots: Option<mpsc::UnboundedReceiver<SnapshotRequest>>,
) -> RunResult {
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
        dolang_ext_extra::base64::Base64Ext
            .apply_vm(builder)
            .unwrap();
        dolang_ext_core::compile::CompileExt
            .apply_vm(builder)
            .unwrap();
        dolang_ext_extra::digest::DigestExt
            .apply_vm(builder)
            .unwrap();
        dolang_ext_extra::glob::GlobExt.apply_vm(builder).unwrap();
        dolang_ext_extra::http::HttpExt.apply_vm(builder).unwrap();
        dolang_ext_core::load::LoadExt.apply_vm(builder).unwrap();
        dolang_ext_extra::rand::RandExt.apply_vm(builder).unwrap();
        dolang_ext_extra::regex::RegexExt.apply_vm(builder).unwrap();
        dolang_ext_extra::shlex::ShlexExt.apply_vm(builder).unwrap();
        dolang_ext_shell::term::TermExt.apply_vm(builder).unwrap();
        dolang_ext_core::time::TimeExt.apply_vm(builder).unwrap();
        dolang_ext_shell::Shell.apply_vm(builder).unwrap();
        dolang_ext_extra::compress::CompressExt
            .apply_vm(builder)
            .unwrap();
        dolang_ext_extra::csv::CsvExt.apply_vm(builder).unwrap();
        dolang_ext_extra::filetype::FiletypeExt
            .apply_vm(builder)
            .unwrap();
        dolang_ext_extra::mime::MimeExt.apply_vm(builder).unwrap();
        dolang_ext_extra::crypto::CryptoExt
            .apply_vm(builder)
            .unwrap();
        dolang_ext_extra::patch::PatchExt.apply_vm(builder).unwrap();
        dolang_ext_extra::progress::IndicatifExt
            .apply_vm(builder)
            .unwrap();
        dolang_ext_extra::tar::TarExt.apply_vm(builder).unwrap();
        dolang_ext_extra::zip::ZipExt.apply_vm(builder).unwrap();
        dolang_ext_extra::toml::TomlExt.apply_vm(builder).unwrap();
        dolang_ext_extra::url::UrlExt.apply_vm(builder).unwrap();
        dolang_ext_core::uuid::UuidExt.apply_vm(builder).unwrap();
        dolang_ext_extra::net::NetExt.apply_vm(builder).unwrap();
        dolang_ext_extra::xml::XmlExt.apply_vm(builder).unwrap();
        dolang_ext_extra::ini::IniExt.apply_vm(builder).unwrap();
        dolang_ext_extra::json::JsonExt.apply_vm(builder).unwrap();
        dolang_ext_extra::yaml::YamlExt.apply_vm(builder).unwrap();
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
        // The worker's `cancel` message is a macrotask, which a self-woken yield
        // never lets run, so yield to the event loop when a turn is due. Each yield
        // in between only wakes itself, which still observes an interrupt.
        let last_turn = Rc::new(Cell::new(host::now()));
        builder.yield_with(move |_| {
            let now = host::now();
            let turn = now - last_turn.get() >= MACROTASK_INTERVAL_MS;
            if turn {
                last_turn.set(now);
            }
            async move {
                if turn {
                    // The promise never rejects
                    let _ = host::macrotask().await;
                } else {
                    tokio::task::yield_now().await;
                }
            }
        });
        // The VM, once it runs, for snapshots
        let running = Rc::new(Cell::new(None::<&Vm>));
        let enter = builder.enter_with_slots({
            let running = running.clone();
            async move |strand, [mut out]| {
                running.set(Some(strand.vm()));
                let interrupt = strand.interrupt_token();
                let result = {
                    let run = pin!(async {
                        // The program sees the script's path, as `dolang` gives it.
                        dolang_ext_shell::set_program(strand, PathBuf::from(SOURCE_PATH)).await?;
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
                        // `exit` records its status, then raises an abort
                        if error.kind() == ErrorKind::Abort
                            && let Some(ExitRequest::Exit(code)) =
                                dolang_ext_shell::exit_requests(strand).take()
                        {
                            return Ok(Ended::Exit(code));
                        }
                        let canceled = error.kind() == ErrorKind::Canceled;
                        let message = error.display(strand).to_string();
                        let frames = (error.backtrace(strand))
                            .map(|frame| run_frame(source, offsets, frame))
                            .collect();
                        Err((RunError { message, frames }, canceled))
                    }
                }
            }
        });
        // Answers snapshots for as long as the VM runs, background strands
        // included. A request it can't answer resolves to nothing.
        let serve = async {
            if let Some(mut requests) = snapshots {
                while let Some(reply) = requests.next().await {
                    if let Some(vm) = running.get()
                        && let Ok(strands) = vm.snapshot().await
                    {
                        let strands = (strands.iter())
                            .map(|strand| StrandInfo::new(source, offsets, strand))
                            .collect();
                        let _ = reply.send(strands);
                    }
                }
            }
            future::pending().await
        };
        match future::select(pin!(enter), pin!(serve)).await {
            Either::Left((result, _)) => result,
            Either::Right((never, _)) => never,
        }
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

/// Runs `source` in a fresh VM. Aborting `signal` cancels the run, and `probe`
/// takes snapshots of its strands. A probe serves only the first run it's
/// passed to.
#[wasm_bindgen(unchecked_return_type = "Promise<any>")]
pub fn run(source: String, host: Host, signal: AbortSignal, probe: &Probe) -> Promise {
    let snapshots = probe.receiver.borrow_mut().take();
    wasm_bindgen_futures::future_to_promise(async move {
        serde_wasm_bindgen::to_value(&execute(source, host, signal, snapshots).await)
            .map_err(Into::into)
    })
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
