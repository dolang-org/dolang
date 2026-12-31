# Projects

A project is a directory holding a program, its modules and its tests.
[`doze`](doze.md) initializes, runs, checks, tests, bundles and installs one,
and the [language server](lsp.md) and [VS Code extension](vscode.md) find the
project of each file they open.

## Layout

A project is laid out by convention:

```text
app/
  doze.toml      # configuration
  main.dol       # the program
  lib/
    util.dol     # module util
    util/
      net.dol    # module util.net
    store/
      _.dol      # module store
  stub/
    host.dol     # stub module host
  test/
    util.dol     # tests
```

Each `.dol` file under `lib/` is a module, named by its path: `lib/a/b.dol` or
`lib/a/b/_.dol` is `a.b`. A path that isn't a module name, such as
`lib/my-thing.dol`, is an error, and so are two files naming the same module.

Each `.dol` file under `stub/` is a stub module, named the same way. A stub
module describes a module that a host program provides at run time, with `...`
for its bodies. Imports of it are checked, but it is never loaded, so running
code that imports it fails unless the host provides it. A stub module can't
share a name with a module under `lib/`.

`main.dol` is the program, and is optional for a library. The `.dol` files under
`test/`, at any depth, are the tests.

An import resolves to the project's modules first, then to the bundled modules,
so a module under `lib/` takes the place of a bundled module of the same name.

[`example/eol`](https://github.com/dolang-org/dolang/tree/master/example/eol) is
a complete project: a client for the endoflife.date API, with a program, a
module and its submodule, and tests that run against a mock server.

## Finding the Root

`doze` works on the project given with `--project`, or else on the current
directory. It doesn't search parent directories for one.

Editors find a file's project by convention. Its root is the nearest directory
above the file that contains a `doze.toml` or `.git`, or else the file's own
directory. So a project nested in a repository is a root of its own, and so is a
submodule or worktree, whose `.git` is a file.

## Configuration

A `doze.toml` file at the root describes the project and its dependencies. It is
optional: without it, the project is its layout alone.
[`doze init`](doze.md#initializing) creates a minimal `doze.toml`, starter
source file, and `.gitignore`.

```toml
[project]
name = "app"
version = "0.1.0"
authors = ["A. Developer <dev@example.com>"]
license = "MIT"
description = "Deploys the app."
exports = ["store"]

[dependencies]
utils = { path = "../utils" }
http_kit = { git = "https://example.com/http-kit.git", tag = "v0.2.0" }

[dev-dependencies]
fixtures = { path = "../fixtures" }
```

Every table and key in `doze.toml` is optional:

| Key           | Value                                                                   |
| ------------- | ----------------------------------------------------------------------- |
| `name`        | The project's name, which names its bundle; by default, its directory's |
| `version`     | A string                                                                |
| `authors`     | An array of strings                                                     |
| `license`     | A string                                                                |
| `description` | A string                                                                |
| `exports`     | An array of the modules the program [exports](#exports)                 |

Only `name` and `exports` are used so far. A key or table `doze` doesn't know, a
value of the wrong type, and a `name` that can't name a file, such as one with a
`/`, are errors, so a misspelled key doesn't go unnoticed.

### Dependencies

`[dependencies]` declares packages the project depends on, and
`[dev-dependencies]` declares packages needed only for tests (transitive
`[dev-dependencies]` of dependencies are ignored). Each entry is a table with
either `path` or `git`:

- **Path dependency**: `{ path = "../utils" }`, resolved relative to the
  directory containing the declaring `doze.toml` and referenced in place.
- **Git dependency**:
  `{ git = "https://...", rev / tag / branch, subdir = "..." }`. At most one
  of `rev`, `tag`, or `branch` may be specified (omitting all three tracks the
  remote's default branch `HEAD`). An optional `subdir` selects a package
  nested inside a repository.

Dependencies are resolved transitively by reading each dependency's `doze.toml`
(which is optional for leaf libraries). Resolved git commit SHAs and the
dependency graph are recorded in `doze.lock`, git checkouts are placed under
`.doze/deps/`, and a versioned manifest in user-private cache storage records
the resolved `module_path` and `stub_path` entries. See
[`doze fetch`](doze.md#dependencies).

### Exports

`exports` names the modules that the program provides to the plugins it loads,
so that plugins can be checked against them. Each is a module under `lib/` or
`stub/`, named in full; exporting a module doesn't export its submodules. An
exported module keeps its name. A project exports nothing unless it lists
modules, and an export that names no module of the project is an error.
[`doze bundle`](doze.md#bundling) records the exports in the bundle's
[manifest](../spec/bundles.md#manifest).

An export can import bundled modules and the project's other exports, but no
other module of the project, which a plugin couldn't be checked against. To
keep a module's internals out of the exports, export a stub module that
declares the interface instead.

Once the program is [installed](doze.md#installing), the
[language server](lsp.md#installed-programs) checks plugin files outside a
project against its exports.
