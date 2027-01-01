# AGENTS.md - Development Guidelines for the Do Language Project

This file contains essential information for AI coding agents working on the Do
programming language project.

## Project Overview

Do is a Rust-implemented scripting language for DevOps automation. Source files
use the `.dol` extension. The implementation is organized as a Cargo workspace
of multiple crates.

### Workspace Structure

Core crates:

- **dolang**: Public API facade for embedding Do in Rust applications
- **dolang-bytecode**: Bytecode format, instruction set, and verification
- **dolang-compile**: Lexer, parser, name resolution, and bytecode emitter
- **dolang-runtime**: VM, garbage collector, strand concurrency, standard
  library
- **dolang-private-util**: Shared utilities (string interning, arena allocator,
  etc.)

Tooling: **dolang-shell** (CLI/REPL), **dolang-lsp** (LSP server),
**dolang-private-ide** (hover, lookup and highlighting shared by the LSP and
the playground's `dolang-wasm`)

Internal support crates: **dolang-private-build**, **dolang-private-test**

Extensions: `dolang-ext-*` crates, registered via the `extension!` macro.

Tests: `language-regression/tests/` (core language), `test/` (shell and
extension integration tests).

Crates may have `ARCHITECTURE.md` files with design notes. Before writing or
editing one, read
[`agents/ARCHITECTURE_STYLE.md`](./agents/ARCHITECTURE_STYLE.md).

## Writing Do Code

Before writing, editing, or debugging `.dol` files (or running `dolang`), use
the `dolang` skill if it is installed via a plugin (`dolang-claude/` or
`dolang-agy/`), or read
[`agents/skills/dolang/SKILL.md`](./agents/skills/dolang/SKILL.md) directly. It
covers Do's three parsing levels, common pitfalls, syntax summary, checking
commands, and reference map.

When editing or inspecting Do code, you **must** use the configured `dolang-lsp`
MCP/LSP bridge tools (e.g., `get_diagnostics`, `get_hover`, `get_definition`,
`get_references`, `get_completions`) to verify types, signatures, and
diagnostics rather than relying on text search or visual inspection alone.

## Build and Development

`dodo` is the **only** permissible way to interact with the build system and
run builds, lints, formatting, and tests (including cross-targets via
`--target`). If the `dodo` alias or symlink is not available, run
`dolang -m dodo` instead. The task definitions and routing logic live in
[`dodo.dol`](./dodo.dol) at the workspace root.
**DO NOT** run raw `cargo`, `rustfmt`, `dolang`, `wine`, or other build/test
tool invocations directly unless `dodo` genuinely cannot perform the operation.
Running tools manually skips required environment setup and flags, and
invalidates/unmerges artifact caches.

```bash
dodo build                 # debug build
dodo fmt                   # format Rust
dodo lint                  # check for clippy and formatting warnings
dodo cargo-test            # (cargo test, use `--` to pass arbitrary additional arguments to cargo)
dodo shell-test            # (shell integration tests, use `--` to specify alternate arguments to `dolang -m test`)
dodo lsp-test              # dolang-lsp tests against the bundled typelibs (not in cargo-test)
dodo typecheck             # type check specified Do sources
dodo typecheck-test        # type check provisioning script, shell entrypoints, and shell tests (zero diagnostics)
dodo test                  # cargo, LSP, shell, and typecheck tests
dodo mkdocs                # build language docs (MkDocs site in site/)
dodo fmt-docs              # Format Markdown with rumdl
dodo lint-docs             # check for Markdown errors with rumdl
```

After changes:

- Run `dodo fmt` → `dodo lint` (address warnings, consider if they indicate
  logic bugs).
- You **must** run the covering tests for any code you modify (e.g.,
  `dodo cargo-test`, `dodo shell-test -- <test>`, `dodo lsp-test`) rather than
  leaving basic errors to be caught by CI.
- If you change Windows code or Windows-gated test paths, you **must** at least
  attempt to run the covering tests under Wine using `dodo`'s cross-target
  support (e.g., `dodo shell-test --target x86_64-windows -- <test>`).
- When editing `.dol` files or stubs, you **must** run type checking (e.g.,
  `dodo typecheck-test`, which CI also runs, or `dodo typecheck <path>`).
- **Rust edition**: 2024, **MSRV**: 1.93+
- **Extension tests**: Do extension and shell crates (`dolang-ext-*`,
  `dolang-shell*`, `dolang-wasm`, etc.) set `test = false` and `doctest = false`
  in `Cargo.toml` so builds and `cargo test` do not compile and link extra Rust
  test harnesses. Do **not** add Rust unit tests (`#[cfg(test)]`) to Do
  extensions unless there is simply no way to adequately test the behavior
  through Do (`test/` or `language-regression/tests/`).
- **Lifetimes**: prefer anonymous lifetimes (`&Foo`, `Bar<'_>`) unless a
  lifetime *must* be repeated or referencecd (e.g. it appears in both argument
  and return position, it comes from an ambient trait/impl bound/binder, or two
  parameters must agree because data transfers between them). Overconstrained
  lifetimes cause cascading borrow-checker problems. In particular, invariant
  brand lifetimes like `'v` and `'s` in this codebase (see
  `dolang-runtime/ARCHITECTURE.md`) will cause hard errors if unnecessarily
  repeated — e.g. `fn foo(s: &'s Strand<'v, 's>)` is wrong because `'s` is
  invariant in `Strand`; use `fn foo(s: &Strand<'v, 's>)`.

## Documentation and Extensions

Before writing or editing anything under `docs/`, or doc comments in Do sources
and `stub/` files, read [`agents/DOC_STYLE.md`](./agents/DOC_STYLE.md).

Before writing or changing a `dolang-ext-*` crate, or other Rust code that
registers native types or modules, read
[`agents/EXTENSIONS.md`](./agents/EXTENSIONS.md).

## Commit Messages

Every commit message must include:

1. A concise, imperative subject line (optionally scoped as `area: summary`).
   Do **not** include issue references such as `(fixes #123)` in the subject
   line.
2. A blank line followed by a body describing what changed and why — summarize
   the key components, behavior, tests, and notable trade-offs or constraints.
   Title-only commit messages are not acceptable.
3. When closing an issue, a blank line followed by `Closes #<number>` on its
   own line at the end of the message (not in the title).
