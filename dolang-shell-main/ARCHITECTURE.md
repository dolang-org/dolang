# dolang-shell-main Architecture

Reusable process lifecycle for `dolang`-style binaries.

- **Startup**: validate UTF-8 argv, build a single-threaded Tokio runtime,
  register linked extensions, redirect stdio, and execute the linked
  `dolang.entrypoint/boot` resource. Boot receives argv[0] as `shell.program`
  and the remaining arguments unchanged as `shell.args`.
- **Lifecycle**: the large-stack thread restores terminal state before returning
  an exit status or replacing the process. Signals cancel the root strand;
  output is flushed before runtime shutdown. Unhandled errors are printed as
  a last resort.
- **Escalation**: only a repeated interrupt (SIGINT, Ctrl-C) aborts. A
  termination request (SIGTERM, Ctrl-Break) only cancels, as a child can get
  two at once: a terminal interrupt or group-wide SIGTERM reaches it along with
  its parent, whose cancel then sends its own. Whoever sends one escalates by
  killing. Windows children never see console Ctrl-C, since they run in new
  process groups.
- **Strand dump**: on Unix, SIGUSR1 prints every strand's backtrace, as does
  SIGINFO where it exists. The handler is a future polled beside the VM, so it
  needs no strand and still works while the VM waits for background strands. It
  is polled first, as an uncaught SIGUSR1 kills the process.
- **SIGQUIT**: handled by the same future, which dumps and then aborts the main
  strand, even if an earlier abort is stuck. A second SIGQUIT restores the
  default action from the signal handler itself, so it kills the process when
  the event loop is blocked.
- **Startup policy**: supplied entirely by boot. This crate installs no module
  search paths, bundled-module importer, CLI parser, or bytecode cache.
  Embedders link exactly one boot entrypoint; linked resource table order does
  not define portable duplicate precedence.
- **Resources**: `_shell.resource` exposes a linked resource to Do as a
  seekable `io.Stream` over its static bytes, which `load` borrows without
  copying.
- **Compiler service**: `_shell.compile` compiles supplied source or reads a
  source file, applies explicit prelude and strictness settings, prints
  diagnostics, and returns bytecode. It does no bytecode detection or caching.
- **REPL services**: `_shell.Editor` runs Do-aware editing/history under
  `spawn_blocking`; cancellation waits for readline to return.
