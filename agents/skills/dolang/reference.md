# Do Reference Map

Read only what the task needs. Online docs are at
<https://dolang-org.github.io/dolang/>; the paths below are relative to the
`dolang` repository root.

**Language reference** — `docs/language/`:

| Topic                                                                         | File                                   |
| ----------------------------------------------------------------------------- | -------------------------------------- |
| Variables, destructuring                                                      | `variables.md`                         |
| Expressions, operators, ranges, `$` call                                      | `expressions.md`                       |
| Strings, here/folded strings, interpolation, `str`/`dbg`/`verbatim`, `t"..."` | `strings.md`                           |
| Commands, calls, key args                                                     | `commands.md`                          |
| Vertical layout                                                               | `vertical-layout.md`                   |
| `if`/`while`/`for`/`match`                                                    | `flow-control.md`, `patterns.md`       |
| Functions, `do` blocks                                                        | `functions.md`                         |
| Classes                                                                       | `classes.md`, `decorators.md`          |
| Errors, custom error classes                                                  | `error-handling.md`                    |
| Modules, imports                                                              | `modules.md`                           |
| Strands, concurrency                                                          | `concurrency.md`                       |
| Arrays, dicts, records, tuples, packs, structs, sets, spreading               | `data-structures.md`, `basic-types.md` |
| Prelude contents                                                              | `prelude.md`                           |

**Type checker** — `docs/types/`: overview (`index.md`), syntax (`syntax.md`),
annotations and casts (`annotations.md`), schemas (`schemas.md`), generics
(`generics.md`), function types (`functions.md`), classes and protocols
(`classes.md`), aliases and checker-only imports (`aliases.md`), schema
families (`families.md`), standard types (`standard.md`), narrowing and
diagnostics (`checking.md`), strict mode (`strict.md`).

**Shell environment** — `docs/shell/`: CLI (`index.md`), running programs
(`external-programs.md`), building CLI tools (`cli-tools.md`), tests
(`testing.md`), filesystem/VFS (`vfs.md`), SSH, containers, WSL, admin,
security, terminal output, system errors, modules and caching.

**Tooling** — `docs/tooling/`: projects (`index.md`), `doze` (`doze.md`), the
language server and VS Code extension (`lsp.md`, `lsp-config.md`, `vscode.md`).
Script bundles: `docs/spec/bundles.md`. VM provisioning: `docs/vm/`.

**API stubs (authoritative signatures and doc comments)** — prefer these to
guessing. They are Do source with type annotations:

All stubs live in `dolang-shell-modules/stub/`, one `<module>.dol` each (plus a
directory for submodules such as `fs/`, `proc/`, `http/`):

- Core: `std.dol`, `io.dol`, `math.dol`, `strand.dol`
- Shell: `fs`, `proc`, `sys`, `shell`, `shlex`, `security`
- Extensions: e.g. `http`, `json`, `yaml`, `toml`, `regex`, `glob`, `time`,
  `term`, `tar`, `zip`, `sqlite`, `url`, `uuid`, `digest`, `compress`,
  `progress`, `rand`, `xml`, `base64`, `patch`, `inspect`, `load`
  — `ls dolang-shell-modules/stub` to list them all.

**Bundled Do modules (source is the reference, and good idiomatic examples)**
— `dolang-shell-modules/lib/`: `test.dol` (test framework), `args.dol` (CLI
argument parsing), `dodo.dol` (task runner), `transfer.dol`, and others.

**Real-world examples**: `dodo.dol`, `example/` (e.g. `download.dol`, and
`eol/`, a complete `doze` project), and tests under
`language-regression/tests/` and `dolang-ext-*/tests/`.
