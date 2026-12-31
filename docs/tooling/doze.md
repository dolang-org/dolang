# doze

`doze` initializes, runs, checks, tests, bundles and installs a
[project](index.md). Run it as `dolang -m doze`, or through a `doze` symlink to
`dolang`, which an installation provides on Unix.

## Initializing

`doze init` scaffolds a project in the current directory (or the directory
given with `--project`), creating it if it does not exist. It writes `doze.toml`
if absent, with `[project]`, `name` (inferred from the directory name or given
with `--name`), and `version = "0.1.0"`. Optional keys and empty tables are
omitted. If the name matches a built-in `dolang` entrypoint, `init` prints a
warning because `doze install` rejects that name.

```bash
doze init
doze --project my-app init --lib
doze init --name helper
```

Existing files are never overwritten. If `main.dol` exists, `init` leaves it as
is. If `--lib` is passed, or `lib/` exists without `main.dol`, `init` treats the
project as a library and does not create `main.dol`; with `--lib` and no `lib/`,
it creates `lib/<module>.dol` using a sanitized identifier derived from the
project name (non-identifier runs become `_`, a leading digit gets a `_` prefix,
and an empty or `_` result becomes `lib`). Otherwise it creates a minimal
`main.dol`. It does not create `stub/` or `test/`.

`init` creates `.gitignore` if absent, or appends missing entries without
modifying existing lines, ensuring `build/` is ignored while leaving `doze.lock`
tracked. Equivalent patterns (`build`, `build/`, `/build`, `/build/`) count as
already covered.

## Running

`doze run` runs a project's `main.dol` with its `lib/` directory and resolved
`[dependencies]` on the module path.

```bash
doze run input.txt --verbose
```

## Checking

`doze check` checks the types of every source file together, including resolved
`[dependencies]` and `[dev-dependencies]` (`lib/` and `stub/`). It fails on
module-name collisions or conflicting dependency versions in the flat namespace,
and rejects runtime code importing `[dev-dependencies]`-only modules.
`--diagnose LEVEL` and `--fail LEVEL` choose which diagnostics are shown and
which fail the check, as for [`dolang`](../shell/index.md#running-scripts). By
default, warnings are shown and only errors fail.

```bash
doze check
```

## Testing

`doze test` runs tests with the [`test`
entrypoint](../shell/index.md#bundled-entrypoints), with the project's `lib/`
and resolved `[dependencies]` and `[dev-dependencies]` on the module path. It
always runs in the project's root.

```bash
doze test --filter 'test/util/*'
```

See [Running Tests](../shell/testing.md#running-tests) for the options.
`--list` lists the tests instead, and `--format` can select JSON output:

```bash
doze test --list --format json
```

## Bundling

`doze bundle` checks the project, then packs `main.dol` and every runtime module
and stub (including the transitive closure of `[dependencies]`, excluding
`[dev-dependencies]`) into a [script bundle](../spec/bundles.md) with
pre-compiled bytecode. `--no-check` skips the check.

A project's `project.exports` may name modules or stubs from the project itself
or explicitly re-exported from its runtime `[dependencies]`. Exported modules
may only import other exported modules or bundled `dolang` modules.

The bundle is written to `build/<name>.dolz` in the project, named after the
project: its configured [`name`](index.md#configuration), else its directory
name. `-o` writes the bundle elsewhere, and `--shebang` starts it with a `#!`
line and makes it executable where the platform allows:

```bash
doze bundle
dolang build/app.dolz
doze bundle -o app --shebang '/usr/bin/env dolang'
./app
```

The `.dolz` extension is only a convention; `dolang` recognizes a bundle by its
contents.

## Installing

`doze install` installs the project into the site directory (or an alternate
prefix) and places a shim in the corresponding `bin` directory:

- On Unix, the default root is `~/.local/bin` and the user local data
  directory; `--prefix DIR` uses `DIR/bin` and `DIR/share/dolang/site`. The
  shim script runs `dolang -m -- <name>` for the default root, or
  `dolang --site-dir <site> -m -- <name>` for `--prefix`.
- On Windows, the default root is `%LOCALAPPDATA%\dolang\bin` and
  `%LOCALAPPDATA%\dolang\data\site`; `--prefix DIR` uses `DIR\bin` and
  `DIR\site`. Installing copies `dolang-shim.exe` to `bin\<name>.exe`, which
  derives the program name from its own file name and passes `--site-dir` with
  `..\site` when outside the default `bin` directory.

```bash
doze install
doze install --prefix /opt/app
```

`dolang -m NAME` also runs the program `NAME` in the default site directory, and
`dolang --site-dir DIR -m NAME` runs the one in `DIR`, else the default one. A
program run from a shim finds other programs installed in the default site
directory too.

`doze install --editable` installs a link to the project instead of a bundle,
so edits to its sources (and local path dependencies) take effect without a
reinstall. The link manifest lists the project's and its runtime dependencies'
`lib/` and `stub/` directories. It checks the project first, as `install` does.
Installing either kind replaces the other. After moving the project, adding a
`lib/` or `stub/` directory to it, or changing its dependencies, install it
again.

```bash
doze install --editable
```

## Dependencies

When a project declares `[dependencies]` or `[dev-dependencies]` in
[`doze.toml`](index.md#dependencies), `run`, `test`, `check`, `bundle`, and
`install` resolve them automatically as needed.

`doze fetch` resolves `[dependencies]` and `[dev-dependencies]` from
[`doze.toml`](index.md#dependencies) and `doze.lock`, checks out any missing git
dependencies under `.doze/deps/`, updates `doze.lock`, and writes the resolved
manifest in user-private cache storage (`doze/manifests/` under the user's
`dolang` cache directory).

The top-level `--frozen` and `--offline` options apply to any subcommand:

```bash
doze fetch
doze --frozen fetch     # require an up-to-date doze.lock; fail instead of modifying it
doze --offline fetch    # do not access the network; fail if a checkout is missing
doze --frozen --offline check
doze --frozen run input.txt
```

`doze update` re-resolves git dependencies (all of them, or only the named ones)
to the latest commits for their configured branch, tag, or `HEAD`, updates
`doze.lock`, checks them out into `.doze/deps/`, and rewrites the resolved
manifest.

```bash
doze update
doze update http_kit
```
