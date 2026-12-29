# doze

`doze` runs, checks, tests, bundles and installs a [project](index.md). Run
it as `dolang -m doze`, or through a `doze` symlink to `dolang`, which an
installation provides on Unix.

## Running

`doze run` runs a project's `main.dol` with appropriate module paths.

```bash
doze run input.txt --verbose
```

## Checking

`doze check` checks the types of every source file together. `--diagnose LEVEL`
and `--fail LEVEL` choose which diagnostics are shown and which fail the check,
as for [`dolang`](../shell/index.md#running-scripts). By default, warnings are
shown and only errors fail.

```bash
doze check
```

## Testing

`doze test` runs tests with the [`test`
entrypoint](../shell/index.md#bundled-entrypoints). It always runs in the
project's root.

```bash
doze test --filter 'test/util/*'
```

See [Running Tests](../shell/testing.md#running-tests) for the options.
`--list` lists the tests instead, and `--format` can select JSON output:

```bash
doze test --list --format json
```

## Bundling

`doze bundle` checks the project, then packs `main.dol` and every module into a
[script bundle](../spec/bundles.md) with pre-compiled bytecode. `--no-check`
skips the check.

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
prefix). On Unix it also creates a shim script to run it, which runs
`dolang --site-dir <site> -m -- <name>`.

```bash
doze install
doze install --prefix /opt/app
```

`dolang -m NAME` also runs the program `NAME` in the default site directory, and
`dolang --site-dir DIR -m NAME` runs the one in `DIR`, else the default one. A
program run from a shim finds other programs installed in the default site
directory too.

`doze install --editable` installs a link to the project instead of a bundle,
so edits to its sources take effect without a reinstall. It checks the project
first, as `install` does. Installing either kind replaces the other. After
moving the project, or adding a `lib/` or `stub/` directory to it, install it
again.

```bash
doze install --editable
```

## Dependencies

`doze fetch` resolves `[dependencies]` and `[dev-dependencies]` from
[`doze.toml`](index.md#dependencies) and `doze.lock`, checks out any missing git
dependencies under `.doze/deps/`, updates `doze.lock`, and writes
`.doze/manifest.json`.

```bash
doze fetch
doze fetch --frozen     # require an up-to-date doze.lock; fail instead of modifying it
doze fetch --offline    # do not access the network; fail if a checkout is missing
```

`doze update` re-resolves git dependencies (all of them, or only the named ones)
to the latest commits for their configured branch, tag, or `HEAD`, updates
`doze.lock`, checks them out into `.doze/deps/`, and rewrites
`.doze/manifest.json`.

```bash
doze update
doze update http_kit
```
