# Overview

`dolang` runs Do scripts and provides an interactive REPL. It extends the core
language with shell-oriented features like process spawning, environment
variable access, and file I/O.

## Running Scripts

Run a Do script from the command line:

```bash
dolang script.dol
```

Compiler diagnostics have three severities, from least to most severe: `lint`,
`warning`, and `error`. A lint flags a likely mistake that may also match
intended code. `--diagnose LEVEL` shows diagnostics at or above `LEVEL`
(`warning` by default), and `--fail LEVEL` fails the run on any at or above
`LEVEL` (`error` by default). A diagnostic that fails the run is always shown.
To treat warnings as errors:

```bash
dolang --fail warning script.dol
```

Other options:

- `-m`, `--main` -- run a bundled entrypoint or installed program instead of a
  script
- `--check` -- check a script and the modules it imports without executing
- `--module-path PATH` -- add a module search path (repeatable)
- `--import MODULE[=NAME]` -- add a module to the prelude (repeatable)
- `--import-item MODULE.ITEM[=NAME]` -- add a module item to the prelude
    (repeatable)
- `--no-cache` -- disable reading and writing the bytecode cache
- `--site-dir DIR` -- find installed programs in the site directory `DIR`
    before the default install root's (repeatable)
- `--no-history` -- disable loading and saving REPL history
- `--diagnose LEVEL` -- show diagnostics at or above `LEVEL`: `lint`,
    `warning` (default), or `error`
- `--fail LEVEL` -- fail on diagnostics at or above `LEVEL`: `lint`,
    `warning`, or `error` (default)
- `-h`, `--help` -- show command-line help

Explicit module paths are searched in command-line order before bundled
modules. See [Modules and Caching](./modules.md).

Prelude options supplement [the default](#shell-prelude). An alias after `=`
changes the name bound in the script:

```bash
dolang --import fs \
  --import-item fs.open \
  --import-item fs.append=append_file \
  script.dol
```

Scripts can use a shebang for direct execution:

```
#!/usr/bin/env -S dolang --fail warning
echo Hello from Do!
```

Arguments after the script path are available as `shell.args`.
The executed script path is available as `shell.program`.

A script may also be precompiled bytecode, recognized by its `.dolc` extension
or its header. `dolang -m compile bytecode` writes it:

```bash
dolang -m compile bytecode script.dol -o script.dolc
dolang script.dolc
```

### Checking Scripts

`--check` runs the [type checker](../types/index.md) on a
script's source without executing it:

```bash
dolang --check script.dol
```

The checker follows imports using the ordinary module search paths, including
any `--module-path` directories, and uses bundled type libraries when no source
module is found. `--diagnose` and `--fail` apply to the check's diagnostics too.

An import found in neither place is looked for among the
[exports](../tooling/index.md#exports) of the programs installed into the
default install root, as the
[language server](../tooling/lsp.md#installed-programs) does, so a plugin can
be checked against its host program. Programs installed with
`doze install --prefix` aren't seen. Running a script never finds these
modules: the host program supplies them to the plugins it loads.

### Script Bundles

A script bundle packages a program and its modules as one file. `dolang` runs a
bundle as it runs a script:

```bash
dolang app world
./app world
```

[`doze bundle`](../tooling/doze.md#bundling) builds one from a project.
[Script Bundles](../spec/bundles.md) describes the format and
`dolang -m compile bundle`.

### Bundled Entrypoints

`-m` runs an entrypoint bundled with `dolang`:

```bash
dolang -m dodo --list
dolang -m test -- test
```

`http.server` serves a directory over HTTP, logging each request
([HTTP Server](http-server.md#serving-files)):

```bash
dolang -m http.server 8080 -d site
```

When no entrypoint has the name, `-m` runs the program of that name installed by
[`doze install`](../tooling/doze.md#installing). It looks in the site
directories `--site-dir` gives, in command-line order, then in the default
install root's, and runs the first program it finds. A missing site directory
holds no programs. An entrypoint shadows an installed program of the same name,
with a note on stderr.

Symlink aliases such as `dodo` and `dolang-test` select the corresponding
entrypoint implicitly when available.
[Testing](testing.md#running-tests) describes the `test` entrypoint.

`transfer` runs the [`transfer`](transfer) module's `get`, `put`, `pack` and
`unpack` from the command line. `get` downloads several sources in parallel:

```bash
dolang -m transfer get -o downloads/ https://example.com/a.tar.gz https://example.com/b.zip
dolang -m transfer pack --format tar-zstd build dist/build.tar.zst
```

Several entrypoints run a local script, or another entrypoint, in a different
[VFS context](vfs.md): [`ssh`](ssh.md#running-a-script-over-ssh),
[`admin`](admin.md#running-a-script-elevated),
[`wsl`](wsl.md#running-a-script-across-wsl),
[`docker` and `podman`](containers.md#running-a-script-in-a-container), and
[`libvirt`](../vm/provisioning.md#running-a-script-in-a-guest). They chain, as
in `dolang -m ssh host -m admin build.dol`.

## REPL

Launch an interactive REPL with no arguments:

```bash
dolang
```

The REPL provides an interactive environment where you can evaluate Do
expressions and statements. Variables and definitions persist across lines
within a session.

`dolang -m repl` also starts the REPL. Use `dolang --no-history` to leave
history files untouched.

## Companion Programs

A complete installation contains three main executables:

- `dolang` -- script executor, bundled entrypoints, and REPL
- `dolang-lsp` -- language server
- `dolang-vfs` -- VFS server

## Shell Prelude

The shell prelude extends the
[core-language prelude](../language/prelude.md). Every core prelude value
remains available, and the shell additionally imports the following functions
and objects.

### `shell`

| Name                       | Description                                      |
| -------------------------- | ------------------------------------------------ |
| [`exit`](shell.exit)       | Exit with a status code (default: 0)             |
| [`cd`](shell.cd)           | Change directory; optionally run func in new dir |
| [`env`](shell.env)         | Access environment variables                     |
| [`sub`](shell.sub)         | Capture func's output as a string                |
| Module as [`shell`](shell) | Shell context and control                        |

### `term`

| Name                  | Description                                   |
| --------------------- | --------------------------------------------- |
| [`echo`](term.echo)   | Print sanitized arguments separated by spaces |
| [`print`](term.print) | Print concatenated terminal output            |

### `proc`

| Name              | Description           |
| ----------------- | --------------------- |
| [`run`](proc.run) | Run external programs |
