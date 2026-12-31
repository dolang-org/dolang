# Language Server

`dolang-lsp` is a Language Server Protocol server for Do, providing IDE
features in any LSP-compatible editor.

## Supported Features

- **Semantic tokens**: Syntax highlighting based on the compiler's
  understanding of the code (not just regex patterns). Tokens are marked with
  the `declaration`/`definition` modifiers where a name is introduced, the
  `defaultLibrary` modifier for prelude bindings, and the `static` modifier for
  a field a `#[class]` or `#[static]` decorator scopes to its class
- **Diagnostics**: Compile-time errors and warnings reported in real time
- **Quick fixes**: Code actions that apply a diagnostic's suggested fix
- **Hover**: The signature and doc comment of the name under the cursor,
  including imported and prelude names
- **Go to definition**: Jump to the definition of variables and functions,
  of an item of a module on the module path, by its import or by a path such
  as `a.f`, and of the member a use such as `x.size` reaches. A call of an
  overloaded function or method jumps to the `@def` it chose, and a member of a
  union lists the declaration in each class.
- **Document symbols**: The outline of a file — classes, functions, methods,
  fields, bindings and imports, nested under whatever declares them
- **Highlight**: Every use in the file of the name under the cursor,
  highlighted as the cursor moves
- **Inlay hints**: The checked type of each binding without an annotation,
  shown after its name, for `let`, `bind`, `for` and `if let` names and `do`
  block parameters. Applying a hint, as by double-clicking it in VS Code,
  inserts it as the annotation. A binding whose type is `Value`, `Unknown` or
  the literal it's bound to gets none, and neither does a parameter of a `def`.
  A hint shows the type where the name is bound, not one narrowed in a branch,
  as hover can. An edited file has no hints until its next check finishes. The
  editor's own setting turns them off, such as `editor.inlayHints.enabled` in
  VS Code.

Highlighting covers names the compiler resolves: a field access such as
`self.count` is dynamic, so only the field's declaration is highlighted. Go to
definition reaches members, overloads and other
modules once the file has been type checked.

## Running the LSP

Build `dolang-lsp` alongside `dolang` and `dolang-vfs` for a complete source
installation:

```bash
cargo build --release --bin dolang --bin dolang-lsp --bin dolang-vfs
```

Configure your editor to use `dolang-lsp` as the language server for `.dol`
files.

The [VS Code extension](vscode.md) starts `dolang-lsp` automatically.

## Projects

The server finds each file's [project](index.md#finding-the-root) by
convention. With no [configuration](lsp-config.md), a project has:

- `lib/` and then `stub/` under the root as its module path, followed by the
  bundled modules;
- the default prelude.

A file under `lib/` or `stub/` is checked as its [module](index.md#layout);
other files are scripts.

In a `doze` project (a root with `doze.toml`), if a resolved manifest exists
for the project in user-private cache storage (written by
[`doze fetch` / `doze update`](doze.md#dependencies)) and no `.dolang-lsp.toml`
sets `[modules]`, the server reads the project's resolved dependency
`module_path`, `stub_path`, `dev_module_path`, and `dev_stub_path` roots from
it in addition to the project's `lib/` and `stub/`, reloading when the manifest
changes. Before a project has been primed by `doze`, the server falls back to
`lib/`, `stub/`, and the bundled modules.

The VS Code extension runs scripts and starts the interactive shell with the
same module path, less `stub/`, whose [stub modules](index.md#layout) are
never loaded, passing each directory to `dolang` as `--module-path`. Other
editors can ask for it with the `dolang/modulePath` request. Its parameter is
`{uri}`, a file or a directory. Its result has the project's `root` and its
`modulePath`, the module path's directories that exist, in search order.

## Installed Programs

A file outside a project with a `doze.toml` can import the
[exports](index.md#exports) of the programs installed into the default
install root, such as a plugin under `~/.config` that its host program loads.
A file whose root has only a `.git`, or none, sees them. Inside a project with
a `doze.toml`, they aren't in scope.

An import looks on the module path first, then among the bundled modules, then
among the installed exports. The server reads each export's typelib from the
installed bundle, or checks its source when the bundle has no typelib that
this version reads. A reinstall takes effect at the next check, and so does an
edit to the exports of a program installed with
[`doze install --editable`](doze.md#installing). Programs
installed with `doze install --prefix` aren't seen.
[`dolang --check`](../shell/index.md#checking-scripts) resolves the same
exports.
