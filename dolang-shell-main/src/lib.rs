#![deny(warnings)]

// Boot uses load.import_handler even in binaries that only link this crate.
extern crate dolang_ext_load;

use dolang::runtime::{redirect, with_slots};
use std::{
    cell::{Cell, OnceCell},
    rc::Rc,
};

use tokio::runtime::Builder;

use dolang::{
    extension::VmExt,
    resource,
    runtime::{self, Vm, error::ErrorKind, strand::InterruptToken, vm},
};

use dolang_ext_shell::{ExitRequest, ExitRequests};

use crate::terminal_state::TerminalRestoreGuard;

mod interactive;
mod load;
mod services;
mod syntax;
mod terminal_state;

/// A signal asking the script to stop.
#[derive(Clone, Copy, PartialEq)]
enum Signal {
    /// SIGINT or Ctrl-C, from the user at a terminal.
    Interrupt,
    #[cfg_attr(windows, allow(dead_code))]
    Quit,
    /// SIGTERM or Ctrl-Break, the request a parent process or supervisor
    /// sends to stop gracefully.
    Terminate,
}

impl Signal {
    /// Exit status for a script aborted by this signal, as a shell reports one
    /// killed by it.
    fn status(self) -> i32 {
        match self {
            Signal::Interrupt => 130,
            Signal::Quit => 131,
            #[cfg(unix)]
            Signal::Terminate => 143,
            // Windows has no signal statuses; report Ctrl-Break like Ctrl-C
            #[cfg(windows)]
            Signal::Terminate => 130,
        }
    }
}

#[cfg(unix)]
async fn interrupt_signal() -> std::io::Result<Signal> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.map(|()| Signal::Interrupt),
        _ = terminate.recv() => Ok(Signal::Terminate),
    }
}

#[cfg(windows)]
async fn interrupt_signal() -> std::io::Result<Signal> {
    use tokio::signal::windows::{ctrl_break, ctrl_c};

    let mut ctrl_c = ctrl_c()?;
    let mut ctrl_break = ctrl_break()?;
    tokio::select! {
        _ = ctrl_c.recv() => Ok(Signal::Interrupt),
        _ = ctrl_break.recv() => Ok(Signal::Terminate),
    }
}

/// Waits for `signal`, or forever if it can't be watched.
#[cfg(unix)]
async fn received(signal: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(signal) = signal
        && signal.recv().await.is_some()
    {
        return;
    }
    std::future::pending().await
}

/// Makes every SIGQUIT after the first kill the process from the signal handler,
/// so that one still works when the event loop is blocked.
#[cfg(unix)]
fn kill_on_second_quit() -> std::io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    static RECEIVED: AtomicBool = AtomicBool::new(false);

    // Safety: the action only uses an atomic and async-signal-safe functions
    unsafe {
        signal_hook_registry::register(libc::SIGQUIT, || {
            if RECEIVED.swap(true, Ordering::Relaxed) {
                // SIGQUIT is blocked while this runs, so it takes effect on return
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::raise(libc::SIGQUIT);
            }
        })?;
    }
    Ok(())
}

/// Writes every strand's backtrace to the console on each SIGUSR1, SIGINFO or
/// SIGQUIT, and then aborts the script for SIGQUIT. Never finishes.
#[cfg(unix)]
async fn dump_strands(signals: &Signals<'_>) {
    use tokio::signal::unix::{SignalKind, signal};

    let mut usr1 = signal(SignalKind::user_defined1()).ok();
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let mut info = signal(SignalKind::info()).ok();
    #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
    let mut info = None;
    // Without the second-signal handler, SIGQUIT keeps its default action
    let mut quit = kill_on_second_quit()
        .and_then(|()| signal(SignalKind::quit()))
        .ok();

    loop {
        let quitting = tokio::select! {
            () = received(&mut quit) => true,
            () = received(&mut usr1) => false,
            () = received(&mut info) => false,
        };
        if let Some(running) = signals.running.get()
            && let Ok(strands) = running.vm.snapshot().await
        {
            let _ = dolang_ext_shell::print_strands_stderr(running.vm, &strands).await;
        }
        if quitting {
            signals.abort(Signal::Quit);
        }
    }
}

#[cfg(windows)]
async fn dump_strands(_signals: &Signals<'_>) {
    std::future::pending().await
}

/// What the signal handlers need from the running VM.
struct Running<'v> {
    #[cfg_attr(windows, allow(dead_code))]
    vm: &'v Vm<'v>,
    interrupt: InterruptToken<'v>,
    exits: ExitRequests,
}

/// Signal state shared between the handler and the main strand.
#[derive(Default)]
struct Signals<'v> {
    running: OnceCell<Running<'v>>,
    /// The last signal received.
    last: Cell<Option<Signal>>,
    /// Set once an interrupt has been received.
    interrupted: Cell<bool>,
    /// Set once the main strand has finished, when only background strands
    /// can still be running.
    finished: Cell<bool>,
    /// Set if signals can't be watched.
    failed: Cell<bool>,
}

impl Signals<'_> {
    /// Whether another signal can still have an effect.
    fn listening(&self) -> bool {
        !self.failed.get()
            && self
                .running
                .get()
                .is_none_or(|running| !running.interrupt.is_aborted())
    }

    /// A terminate request only ever cancels the script, as the process that
    /// sent it escalates on its own, often after signaling every process in
    /// the group. The first interrupt cancels the script. A second interrupt,
    /// or one after the script asked to exit or finished, aborts it.
    fn receive(&self, signal: Signal) {
        let repeated = signal == Signal::Interrupt && self.interrupted.replace(true);
        self.last.set(Some(signal));
        let Some(running) = self.running.get() else {
            return;
        };
        if signal == Signal::Interrupt
            && (repeated || self.finished.get() || running.exits.requested())
        {
            running.interrupt.abort();
        } else {
            running.interrupt.cancel();
        }
    }

    /// Aborts the script on behalf of `signal`, without canceling it first.
    #[cfg_attr(windows, allow(dead_code))]
    fn abort(&self, signal: Signal) {
        self.last.set(Some(signal));
        if let Some(running) = self.running.get() {
            running.interrupt.abort();
        }
    }
}

/// Run a `dolang`-compatible CLI and return its process exit code.
///
/// Custom binaries can call this after linking any additional extensions they
/// want to register via `dolang::extension!` and resource-producing crates.
/// Link exactly one `dolang.entrypoint/boot` resource to supply startup policy.
/// Boot receives the executable name in `shell.program` and raw arguments in
/// `shell.args`; the launcher installs no bundled-module or filesystem loader.
pub fn main() -> i32 {
    // Spawn a thread with a larger stack to avoid stack overflow in debug
    // builds, where deep call stacks of uninlined frames can exceed the
    // default stack size (particularly on Windows).
    const STACK_SIZE: usize = 8 * 1024 * 1024;

    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let terminal_restore = TerminalRestoreGuard::capture_if_terminal();
            let outcome = run();
            drop(terminal_restore);
            finish(outcome)
        })
        .expect("failed to spawn main thread")
        .join()
        .expect("main thread panicked")
}

enum Outcome {
    Exit(i32),
    Exec(Box<std::process::Command>),
}

fn finish(outcome: Outcome) -> i32 {
    match outcome {
        Outcome::Exit(code) => code,
        Outcome::Exec(mut command) => launch(&mut command),
    }
}

#[cfg(unix)]
fn launch(command: &mut std::process::Command) -> i32 {
    use std::os::unix::process::CommandExt as _;
    eprintln!("failed to execute replacement process: {}", command.exec());
    1
}

#[cfg(windows)]
fn launch(command: &mut std::process::Command) -> i32 {
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("failed to execute replacement process: {error}");
            1
        }
    }
}

fn run() -> Outcome {
    let mut argv = Vec::new();
    for arg in std::env::args_os() {
        match arg.into_string() {
            Ok(arg) => argv.push(arg),
            Err(arg) => {
                eprintln!(
                    "error: argument '{}' is not valid UTF-8",
                    arg.to_string_lossy()
                );
                return Outcome::Exit(2);
            }
        }
    }
    let program = argv.first().cloned();

    let rt = Builder::new_current_thread().enable_all().build().unwrap();

    rt.block_on(async move {
        vm::Builder::build(async move |builder| {
            for ext in builder.extensions() {
                ext.apply(builder).unwrap();
            }

            services::register(builder);

            // Unlike the default yield, this lets Tokio poll I/O and timers first
            builder.yield_with(|_| tokio::task::yield_now());
            // High enough for large collection operations in code that can't suspend
            builder.work_budget(10_000_000);

            let signals = Rc::new(Signals::default());
            let enter = builder.enter_with_slots({
                let signals = signals.clone();
                async move |strand, [mut stdin, mut stdout]| {
                    dolang_ext_shell::stdin(strand, &mut stdin);
                    dolang_ext_shell::default_output(strand, &mut stdout);
                    let exits = dolang_ext_shell::exit_requests(strand);
                    let interrupt = strand.interrupt_token();
                    match signals.last.get() {
                        Some(Signal::Quit) => interrupt.abort(),
                        Some(_) => interrupt.cancel(),
                        None => {}
                    }
                    let _ = signals.running.set(Running {
                        vm: strand.vm(),
                        interrupt,
                        exits: exits.clone(),
                    });
                    let res = async {
                        redirect!(
                        strand,
                        input: stdin,
                        output: &stdout,
                        {
                            dolang_ext_shell::set_args(strand, argv.into_iter().skip(1)).await?;
                            if let Some(program) = program {
                                dolang_ext_shell::set_program(strand, program).await?;
                            }
                            let boot = resource::get(resource::ENTRYPOINT, "boot").ok_or_else(
                                || runtime::Error::runtime(strand, "missing bundled boot entrypoint"),
                            )?;
                            with_slots!(strand, |out| {
                                let boot = runtime::Bytecode::new(boot.as_bytes()).map_err(|e| {
                                    runtime::Error::runtime(
                                        strand,
                                        format!("invalid bundled boot entrypoint: {e}"),
                                    )
                                })?;
                                boot.run(strand, out).await
                            })
                        }
                    )
                    }
                    .await;

                    // Tokio stdio handles can retain buffered output when the
                    // runtime shuts down, so flush the process's standard
                    // streams and the console writer while they are still alive.
                    let flush = dolang_ext_shell::flush(strand).await;
                    let res = match (res, flush) {
                        (result @ Err(_), _) => result,
                        (Ok(()), flush) => flush,
                    };
                    signals.finished.set(true);

                    match res {
                        Ok(()) => Outcome::Exit(0),
                        Err(e) => {
                            // An abort can leave an earlier error, such as the
                            // cancellation it escalated, still propagating
                            let aborted = e.kind() == ErrorKind::Abort
                                || signals
                                    .running
                                    .get()
                                    .is_some_and(|running| running.interrupt.is_aborted());
                            match aborted.then(|| exits.take()).flatten() {
                                Some(ExitRequest::Exec(exec)) => {
                                    Outcome::Exec(Box::new(exec.command()))
                                }
                                Some(ExitRequest::Exit(code)) => Outcome::Exit(code),
                                None => {
                                    let _ = dolang_ext_shell::print_error_stderr(strand, e).await;
                                    let signal = signals.last.get().filter(|_| aborted);
                                    Outcome::Exit(signal.map_or(1, Signal::status))
                                }
                            }
                        }
                    }
                }
            });
            tokio::pin!(enter);
            let dump = dump_strands(&signals);
            tokio::pin!(dump);

            // Signals are watched until the VM returns, background strands
            // included
            loop {
                tokio::select! {
                    // Register Tokio's SIGINT handler before a readline
                    // worker can save and later restore that handler.
                    biased;
                    signal = interrupt_signal(), if signals.listening() => {
                        match signal {
                            Ok(signal) => signals.receive(signal),
                            Err(_) => signals.failed.set(true),
                        }
                    }
                    () = &mut dump => {}
                    outcome = &mut enter => break outcome,
                }
            }
        })
        .await
    })
}
