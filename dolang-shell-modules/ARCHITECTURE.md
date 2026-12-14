# dolang-shell-modules Architecture

Owns the stock Do modules bundled into the shell binary, and the typelibs of
every bundled module, native or not.

- **Source ownership**: `lib/` contains the standard Do modules previously
  embedded by `dolang-shell`. `stub/` declares the native modules of `dolang`
  and the extensions.
- **Build-time compilation**: `build.rs` compiles `lib/` sources into bytecode
  and typelibs, and stubs into typelibs, and generates a public resource
  table. A table there selects sources by feature: each optional extension has
  one, and a source is bundled only when the features of everything it imports
  are enabled, so a build that leaves an extension out bundles no types for it.
  Extensions that every consumer links have no feature. The shell extension's
  modules (`fs`, `proc`, `shell`, `sys` and the like) come with the `shell`
  feature, which both the native shell and the playground enable; `lib/`
  compiles under the shell's prelude. `zip` has a feature too, though the
  native shell always links it. `args` and `test` are bundled wherever their
  imports are, the playground included; the rest of `lib/`, which needs a real
  OS, and the shell's private `_shell` stub are bundled unless `wasm` is
  enabled. The selected
  modules are checked together, and each typelib is written from that check.
  The build fails if the check reports an error or warning, a bundled module
  imports one that isn't bundled, or two sources are the same module.
- **Shell-core integration**: the crate registers its public `RESOURCES` table
  with `dolang::resources!`. The shell links this crate to include stock
  modules.
- **Checking policy**: `_compile` shares source/typelib discovery and checking
  between boot's `--check` and the `compile` entrypoint, whose `typelib`
  command checks its sources with the modules they import. It is imported only
  when checking or writing typelibs.
- **Program loading**: `_script` is the engine behind the public `exec`
  module, which boot and the remote entrypoints use: it turns a path into a
  program (source through the bytecode cache, bytecode, or a bundle) and
  resolves entrypoints, installed programs and modules by name. `load` reads
  the path in the caller's VFS up front and returns a program that runs once,
  in whatever context runs it. The cache is on the host, keyed on the compile
  options and the source's identity: path, size and mtime on the host,
  content hash elsewhere. `--no-cache` disables it process-wide. It isn't
  shared with tooling.
