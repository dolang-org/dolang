# doze

`doze` runs, checks, tests, bundles and installs a [project](./index.md). Run it
as `dolang -m doze`, or through a `doze` symlink to `dolang`, which an
installation provides on Unix.

Each command works on the project given with `--project`, before the command,
or else on the current directory.

## Running

`doze run` runs `main.dol` with `lib/` on the module path, so it imports the
project's modules. It needs `main.dol`. Every argument after `run` goes to the
program unchanged, as `shell.args`, and its exit status is `doze`'s. It runs in
the current directory, so relative paths among the arguments mean what they
would to `dolang`. For a project in `app`, these are the same:

```bash
doze --project app run input.txt --verbose
dolang --module-path app/lib app/main.dol input.txt --verbose
```

## Checking

`doze check` checks the types of every module under `lib/` and `stub/`, of
`main.dol`, and of the tests, together. Imports resolve to the project's
modules, then to the bundled modules. Once the types check, an
[export](./index.md#exports) that imports a module the project doesn't export
is an error. `--diagnose LEVEL` and `--fail LEVEL`
choose which diagnostics are shown and which fail the check, as for
[`dolang`](../shell/index.md#running-scripts). By default, warnings are shown
and only errors fail.

```bash
doze check
doze --project path/to/app check
```

## Testing

`doze test` runs the tests with the
[`test` entrypoint](../shell/index.md#bundled-entrypoints), with `lib/` on the
module path so the tests import the project's modules. Every argument after
`test` goes to it unchanged, and its exit status is `doze`'s. It runs in the
project's directory, so test IDs such as `test/util/parses` are the same
wherever `doze` was run from. For a project in `app`, these are the same:

```bash
doze --project app test --filter 'util/*'
(cd app && dolang --module-path lib -m test test --filter 'util/*')
```

See [Running Tests](../shell/testing.md#running-tests) for the options.
`--list` lists the tests instead, and `--format` gives JSON for tools:

```bash
doze test --list --format json
```

## Bundling

`doze bundle` checks the project, then packs `main.dol` and every module under
`lib/` into a [script bundle](./bundles.md), each source beside its bytecode,
and the stub modules under `stub/` as sources alone, with a
[manifest](./bundles.md#manifest) recording the project's name and its other
`[project]` settings. Each [export](./index.md#exports) has its typelib beside
its source. It needs `main.dol`, and writes nothing unless the check passes and
every source compiles. `--no-check` skips the check, so only compile errors stop
the bundle, and it writes no typelibs.

The bundle is written to `build/<name>.dolz` in the project, named after the
project: its configured [`name`](./index.md#configuration), else its directory.
`build/` holds only build output, so a repository can ignore it. `-o` writes the
bundle elsewhere, and `--shebang` starts it with a `#!` line and makes it
executable where the platform allows:

```bash
doze bundle
dolang build/app.dolz
doze bundle -o app --shebang '/usr/bin/env dolang'
./app
```

The `.dolz` extension is only a convention; `dolang` recognizes a bundle by its
contents.

## Installing

`doze install` checks and bundles the project as `doze bundle` does, then
installs the bundle into an install root, named after the project. It takes
`bundle`'s `--diagnose`, `--fail`, `--no-check` and `--json`, and installs
nothing unless the check passes.

```bash
doze install
doze install --prefix /opt/app
```

An install root is a site directory, which holds the installed bundles as
`pkg/<name>.dolz`, and a `bin` directory, which holds a shim for each program.
On Unix, the shim is a shell script that runs the bundle with the `dolang` found
on `PATH`; put the root's `bin` on `PATH` to run the program by name. The
default root is `~/.local/bin` with the site directory in the user data
directory, `~/.local/share/dolang/site` on Linux. `--prefix DIR` selects the
root with shims in `DIR/bin` and bundles in `DIR/share/dolang/site`. A site
directory is never searched for modules.

A bundle carries its sources, and bytecode that a newer `dolang` rejects is
compiled again from them, so an installed program keeps working after `dolang`
is upgraded.

Installing again replaces the bundle and the shim. Each new file is written
beside the old one and renamed over it, so a copy that is running keeps reading
the old file. A symbolic link at either path is replaced itself, not the file it
points to. `doze install` refuses to replace a file at the shim's path that it
didn't write, such as another tool's program, unless given `--force`. It also
refuses a program that [exports](./index.md#exports) a module that another
installed program exports, unless it replaces that program.

`dolang -m NAME` runs the program `NAME` installed into the default root,
whether or not its `bin` is on `PATH`. A program can't be named like an
entrypoint bundled with `dolang`, such as `test`, which `-m` would run instead.

On Windows, `doze install` installs the bundle but writes no shim; run it with
`dolang -m NAME`, or with `dolang` and the bundle's path when it was installed
with `--prefix`.

A bundle made with `doze bundle --shebang` still runs as a program on its own,
wherever it is copied.

## Reports

`--json FILE` writes the check's report to `FILE` as JSON, besides rendering it
on stderr. `doze check`, `doze bundle` and `doze install` take it. The report is
written whenever the sources were compiled, whether or not they passed. Nothing
is written if the project can't be read, such as for an invalid module path or,
when bundling or installing, a missing `main.dol`.

```bash
doze check --json build/report.json
```

The report is an object:

| Key           | Value                                                                   |
| ------------- | ----------------------------------------------------------------------- |
| `sources`     | How many sources were compiled                                          |
| `checked`     | Whether their types were checked                                        |
| `errors`      | The number of errors                                                    |
| `warnings`    | The number of warnings                                                  |
| `passed`      | Whether the report passed: no diagnostic at or above the `--fail` level |
| `diagnostics` | An array of diagnostics                                                 |

Each diagnostic has:

| Key           | Value                                                                                            |
| ------------- | ------------------------------------------------------------------------------------------------ |
| `path`        | The path of the source                                                                           |
| `severity`    | `error`, `warning`, or `lint`                                                                    |
| `message`     | The message                                                                                      |
| `span`        | The span the message is about                                                                    |
| `annotations` | Other highlighted spans, each with `kind` (`primary` or `context`), `message`, `path` and `span` |
| `notes`       | Each with `kind` (`info` or `help`) and `message`                                                |
| `patches`     | Suggested edits, each with `message`, `path`, `span`, and `sub`, the replacement text            |

A span is as `compile.Span` describes it: a `start` with zero-based `line` and
`column`, and a `len`, both in characters. It doesn't give an end; find one from
the source text.

```json
{"start": {"line": 1, "column": 4}, "len": 3}
```
