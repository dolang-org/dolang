# Do playground

A static browser host for Do. The main thread owns CodeMirror. Two module
workers load the same Wasm adapter: one analyzes source, and the other executes
one fresh VM per run. Compiler byte offsets are converted to UTF-16 in Rust.
Token classification is a local adaptation of the LSP mapping, without an
additional grammar.

Included extensions: `base64`, `compile`, `compress`, `digest`, `glob`, `http`,
`json`, `load`, `patch`, `progress`, `rand`, `regex`, the shell's modules (`fs`,
`proc`, `shell`, `sys` and the like), `tar`, `term`, `time`, `toml`, `url`,
`uuid`, `xml`, `yaml`, and `zip`. `fs` keeps files in the browser's origin
private file system, which persists across runs and reloads; it has no links,
ownership or attributes, so `fs.metadata` and `fs.entries` give the base
`fs.Metadata` and `fs.DirEntry`, and renames a directory by copying it and then
removing it, which isn't atomic. The home and data directories are the root;
`fs.temp_dir()` is `/tmp`, which the run worker empties when it starts, on load
and when it is replaced, and `fs.cache_dir()` is `/cache`. `fs.fs_metadata`
reports the origin's quota and usage from `navigator.storage.estimate()`, the
same for every path. `sys.os_info()` reports `:WEB:` as both the OS and its
family. Patch paths are strings on Wasm. Randomness uses the browser's crypto
API, and timers use the host's `setTimeout`. HTTP requests use the browser's
`fetch`, so cross-origin requests need CORS and request bodies are buffered.
Dynamic modules can be supplied as source strings through `compile` and `load`.

The library modules that need no real OS, `args` and `test`, run from their
bundled bytecode, so documentation examples that use `test`'s assertions run
unchanged.

The adapter carries the typelibs of exactly these modules: std, `io`, `math`,
`packed`, `strand`, the extensions above, and the library modules. They come
from `dolang-shell-modules`, whose features select them; its `wasm` feature
leaves out the modules that need a real OS. Analysis type checks the source
against the typelibs of the modules it imports, as the LSP does; an import of
any other module is unknown to the checker.

Hover shows checked types and doc comments as the LSP does. Docs of bundled
items come from the doc JSON that `dodo` extracts into `docs/` beside the page,
fetched a module at a time as hovers need them. Their cross-references link to
`../api/`, where the documentation site serves its API pages beside the
playground.

Type hints show the checked type of each unannotated binding after its name,
from the same `dolang_ide::hints` as the LSP's inlay hints. Clicking one whose
type can be written inserts it as the annotation. An edit drops them until the
next check, and a toolbar checkbox, kept in `localStorage`, hides them.

The adapter installs the host console for `term`, so `echo`, `print`, and
`term.console` write to the output panel. The console reports `can_style` as
`true` and `is_tty` as `false`. Its geometry is the output panel's size in
character cells, which the page measures when a run starts and whenever the
panel is resized, so lines fitted to the console, such as `progress`'s, fit
the panel. The page renders SGR
styling with [ansi_up](https://github.com/drudru/ansi_up): colors, bold, dim,
italic, and underline are shown; blink, reverse, hidden, and strikethrough are
not.

`shell.stdout` and `shell.stderr` also write to the output panel, in order with
the console and with the same rendering. `shell.stdin` raises
`UnsupportedError`.

The Files tab shows the origin private file system as a tree, on the main
thread with the asynchronous OPFS API. It uploads files, from a file picker or
dropped from the desktop, downloads them, creates folders, deletes entries, and
moves them by dragging or from the keyboard. A file moves with
`FileSystemHandle.move()` where the browser has it; a directory, and a file
without it, is copied and then removed. The
tree is [`@headless-tree/core`](https://headless-tree.lukasbach.com/), which
keeps its state, keyboard navigation and ARIA attributes, bound to the DOM by
`src/tree.ts` in place of its React binding. Nothing reports changes to the
file system, so the tab lists it again when it is shown, after each run, after
its own operations, and from its Refresh button. A running script's open files
are locked, so the tab only reads while a run is in progress; the worker closes
them when the run ends. The examples that write files keep them under
`/examples/`, in a directory of their own.

The Strands tab shows the running script's strands as a tree, as `dolang`'s
SIGUSR1 dump does: each strand's frames outermost first, with its scoped
children under its innermost frame. While a run is in progress and the tab is
visible, the page asks the run worker for a snapshot 250 ms after the last one
arrived, and marks the tree stale while a reply is more than a second late. The
worker answers through a `Probe` that it passes to `run`, without waiting for
the run queue. `Vm::snapshot` captures the strands between strand polls, and
the VM's yield hook gives the worker's event loop a turn about every 10 ms, so
a script that never suspends still answers, but a long native call delays the
reply. Rows are keyed by strand ID and by frame position counted from the
outermost frame, so expansion and focus survive updates. Strands that start
and finish between two snapshots never show. The tree empties when the run
ends, except when a stuck run's worker is replaced, which keeps the last
snapshot to show where it was stuck.

## Build

Install Node 24 and the `wasm32-unknown-unknown` Rust target:

```sh
rustup target add wasm32-unknown-unknown
dodo playground
python3 -m http.server 8080 --directory target/playground
```

The build reads the locked `wasm-bindgen` version from `Cargo.lock` and installs
the matching CLI into `target/wasm-bindgen/<version>/`. Cargo reuses that
installation on subsequent builds. The build also installs the locked npm
dependencies and writes static assets to `target/playground/`. `dodo pages`
assembles documentation, Rustdoc, and the playground in `site/`. Generated
bindings are written to `playground/pkg/`.

For frontend development, run `dodo playground` once, then
`npm --prefix playground run dev`. Rebuild with `dodo wasm-build` after Rust
changes. No application server, CDN, or additional runtime service is needed.

## Tests

Tests run Chromium headlessly; no display server is needed. On Fedora, install
`nodejs24-full-i18n` alongside Node 24 for its ICU support.

```sh
npm --prefix playground exec -- playwright install --only-shell chromium
dodo playground-test
```

The task builds production assets and tests the browser UI with Chromium.
Arguments after `--` go to `playwright test`, as in
`dodo playground-test -- -g "examples drawer"`.
Specs without a page, such as `run.spec.ts` and `analysis.spec.ts`, load the
shipped module in Node to test the adapter and analysis directly.
`dodo wasm-lint` checks the adapter with Clippy.
Browser tests serve the same assets at both `/` and `/repo/playground/` to check
relative worker and Wasm URLs.

## Protocol

`src/protocol.ts` declares requests and replies separately for each worker.
`analyze` and `run` requests carry an ID, source version, and complete source.
The analysis worker replies to `analyze` with tokens and compiler diagnostics at
once, then with `checked` type diagnostics and hints once the source has gone
300 ms without another request, as the LSP delays its checks. A newer request
cancels a pending check, and an unchanged source reuses its last check. The page
tracks readiness and generation per worker and ignores obsolete analysis and
replies from replaced workers. Analysis continues during execution, and
replacing the run worker leaves the analysis worker alone. If analysis makes its
worker fail, the worker is replaced and analysis resumes at the next edit.
Loading failures are displayed and can be retried by reloading the page.

### Host

`run(source, host, signal, probe)` executes with a `Host` object, an
`AbortSignal` and a `Probe`, whose `snapshot()` resolves to the run's strands,
or to `undefined` before the run starts and after it ends.
`Host` is declared in `dolang-wasm/src/host.rs` and emitted into the generated
TypeScript bindings, so the worker's implementation is type-checked. Host
methods may return a `Promise`, which the VM awaits. Each call also receives an
`AbortSignal` that aborts if the VM abandons the call before it settles, for
example when the run is canceled. Exceptions and rejections become Do runtime
errors.

The run worker's host is a table. Capabilities available in a worker are
implemented there directly; capabilities that need the page are forwarded as
messages. `write` is forwarded, and the page decodes its bytes. Its first
argument names the stream: `'console'`, `'stdout'`, or `'stderr'`. The page
keeps a decoder for each stream, so a write that ends partway through a
character or escape sequence is continued by the next write to the same
stream.

| Message     | Direction     | Purpose                                                 |
| ----------- | ------------- | ------------------------------------------------------- |
| `call`      | worker → page | Invokes `method` with `args` for run `id` as `callId`   |
| `return`    | page → worker | Settles `callId`, rejecting it if `error` is present    |
| `abortCall` | worker → page | Reports that the VM abandoned `callId`                  |
| `cancel`    | page → worker | Aborts the signal of run `id`                           |

The run worker handles `cancel` and `return` on arrival instead of queuing them
behind pending requests.

To add a capability, declare the method in both the extern block and the
TypeScript interface in `host.rs`, bind it to a Do function in `configure`, and
add an entry to the run worker's host table. A forwarded method is also added to
`PageMethod` in `src/protocol.ts` and handled by `hostCall` in `src/main.ts`.

### Stopping

Stop sends `cancel`. The VM cancels the run's strand and waits for it to unwind,
so `finally` blocks run and the result reports the `Canceled` error with its
backtrace. Streamed output is kept. Code that never suspends cannot observe
cancellation (#679), so Stop replaces the run worker if the run has not
finished after one second.

Apart from the host object and signals, only owned strings and serializable
records cross the Wasm boundary. VM values, errors, and GC roots remain inside
`Builder::build` and `enter_with_slots`.
