# dolang-shell Architecture

Stock `dolang` binary. Process lifecycle lives in `dolang-shell-main`, bundled
modules in `dolang-shell-modules`, and stock entrypoints here.

- **Boot**: `entrypoint/boot.dol` parses CLI arguments and selects script,
  check, or bundled-entrypoint execution. With no target it selects
  `repl`, using the same entrypoint dispatch as `-m`. Help and usage errors go
  to stderr. Non-UTF-8 argv is rejected by the Rust launcher with status 2.
- **Importer**: boot registers one import handler, using native modules
  alone, before importing any Do module. It supplies `_boot_options` once the
  arguments are parsed, then, once boot has loaded `exec`, searches the
  ordered `--module-path` roots with `exec.find` (`foo.dol` before
  `foo/mod.dol`, either also as `.dolc`), and falls back to bundled modules.
  Bootstrap modules therefore resolve only to bundled ones, and since the
  handler is never unregistered, boot and programs share their instances.
  Module resolution, source compilation, and cache IO run under
  `vfs.with_host`; imported bytecode executes in the caller's VFS. Modules
  receive no CLI prelude.
- **Invocation identity**: `exec.Program.run` scopes script arguments and
  identity through `shell.with_override`. Script identities are paths,
  entrypoint identities are strings (the implicit REPL is `repl`), and an
  installed program's is its bundle.
- **REPL**: `repl.dol` owns the loop, bindings, and per-turn `$dynamic$`
  importer. Boot supplies prelude, strictness, and history through the internal
  `_boot_options` import handler. History uses `fs.state_dir`, falling back to
  `fs.data_local_dir` in the host context; `--no-history` skips directory
  lookup and persistence.
- **Programs**: `exec.load` and `exec.find` read a program up front and
  return one that runs once in the caller's VFS. Boot runs scripts and
  modules through them, and the `ssh`, `docker`, `podman`, `wsl`, `libvirt`
  and `admin` entrypoints load a target before switching context and run it
  there.
- **Bytecode**: `_script` recognizes `.dolc` or the magic header. Its versioned
  Blake3 cache keys include mode/module name, strictness, ordered prelude
  bindings, injected names, and the source's identity: absolute path, size and
  mtime when `vfs.is_host()`, else a content hash. A changed source therefore
  misses, and stale entries stay behind. Entries are written with
  `fs.replace`; bytecode verification errors trigger recompilation.
  `--no-cache` bypasses the cache. The stock shell always links `digest`.
- **Script bundles**: in script mode `_script` recognizes a zip signature at
  the start or after a `#!` line. A bundle's `main.dol[c]` and `lib/` members
  are read up front, then run by a program-bound importer: bundle modules
  first, memoized and guarded per module by a `strand.Resource`, then
  the caller's `import:` modules, then `load.import`. Modules run without
  strand I/O. A bundle outside the host is copied to a host temporary file
  first, removed after it runs. Stale `.dolc` is recompiled
  from its source with default options, ignoring the CLI prelude and
  strictness, and without a disk cache.
- **Checking**: boot lazily imports `_compile`, shared with `compile check`,
  and checks the path as source without `_script`. `--check` retains quiet
  success and permits partial verification; the tooling entrypoint retains
  summaries and fails partial verification.
- **Building**: `compile bytecode` and `compile bundle` compile with the
  `compile` extension's defaults and import no bootstrap module. They write
  bytecode without running it, so `_shell.compile`, which spares runtime
  loading that extension, isn't needed. `bundle` takes every module as
  `NAME=PATH` and doesn't search or type check.
- **Build**: `build.rs` compiles stock entrypoints and a separate boot resource
  table for the `custom_main` example. Custom boot tables do not overlap the
  stock table in one binary.
