# Script Bundles

A script bundle packages a program and its modules as one file: a zip archive,
optionally preceded by a `#!` line, which `dolang` runs as it runs a script.

## Format

The archive holds:

- `manifest.json` -- the [manifest](#manifest), which a bundle may lack
- `main.dol` -- the program, unless the manifest names another
- `lib/` -- modules, unless the manifest names other directories; `foo.bar` is
  `lib/foo/bar.dol` or `lib/foo/bar/_.dol`
- `stub/` -- [stub modules](../tooling/index.md#layout), named the same way,
    unless the manifest names other directories; they are for checking and are
    never loaded
- `.dolc` files -- precompiled bytecode, used in place of a `.dol` source of
  the same name
- `.dolt` files -- typelibs of exported modules, beside their sources; they are
  a cache for checking against the exports, which the sources can always
  replace

Other members are ignored. Imports resolve inside the bundle first, then through
the [module search paths](../shell/modules.md#module-search-paths). Each module
in the bundle runs once. Bytecode for `main.dol` is compiled as a script, and
bytecode for a module in module mode under the module's name, as
`dolang -m compile bytecode --module` does. Bytecode that fails verification is
recompiled from its source when the bundle has one. Sources in a bundle compile
with no prelude, whatever the prelude options, `--diagnose`, and `--fail` say,
so a bundle runs the same however it is invoked.

### Manifest

`manifest.json` describes the bundle as a JSON object:

| Key           | Value                                                                |
| ------------- | -------------------------------------------------------------------- |
| `format`      | The manifest's format version, an integer; currently `1`             |
| `main`        | The program's source, relative to the archive; by default `main.dol` |
| `module_path` | Directories modules are found in, in order; by default `["lib"]`     |
| `stub_path`   | Directories stub modules are found in; by default `["stub"]`         |
| `name`        | The program's name                                                   |
| `version`     | The program's version                                                |
| `description` | A description of the program                                         |
| `authors`     | An array of the program's authors                                    |
| `license`     | The program's license                                                |
| `exports`     | An array of the names of the modules the program exports             |

An empty `module_path` or `stub_path` means the bundle has no modules or no stub
modules. Bundles built with `dolang` record `format` and `main`, and list in
`module_path` and `stub_path` only the directories that hold members;
[`doze`](../tooling/doze.md#bundling) fills in the rest from the project's
configuration. Paths use `/` and can't leave the archive. `dolang` refuses to
run a bundle whose `format` is newer than it reads, or whose manifest isn't an
object with an integer `format` and values of these types. Keys it doesn't know
are ignored, so `format` changes only when an older reader would misread a
bundle.

## Building

`dolang -m compile bundle` builds a bundle from a main module and the modules
named with `--module NAME=PATH`, writing each source beside its bytecode:

```bash
dolang -m compile bundle src/main.dol \
  --module util=src/util.dol \
  --module util.net=src/util/net.dol \
  --shebang '/usr/bin/env dolang' \
  -o app
```

With `--shebang`, the bundle starts with that `#!` line and is made executable
where the platform allows. An existing file at the output is replaced
atomically, so a program running from it keeps reading the old bundle. The
builder only compiles; run `dolang -m compile check` first to check types.
[`doze`](../tooling/doze.md#bundling) checks and bundles a project laid out by
convention instead.
