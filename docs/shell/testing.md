# Testing

A test module is a `.dol` file, conventionally under `test/`, that registers
tests with the [`test`](test) module as it loads. `dolang -m test` loads each
module and runs the tests it registered.

## Writing Tests

The [`test`](test.test) decorator registers a function taking no arguments:

```
import test: {assert_eq, assert_throws, test}

#[test]
def adds()
  assert_eq (1 + 2) 3

#[test name: "rejects mixed types"]
def rejects_mixed()
  assert_throws $std.TypeError do (1 + "a")
```

A test is named after its function unless `name:` gives another name. Its
[ID](test.TestInfo.id) is `module/name`, where `module` is the file's path
without its extension: `test/math/adds` for the first test above in
`test/math.dol`.

A test fails when it throws an error. The assertion functions throw
[`Assert`](test.Assert):

| Function                                 | Asserts                               |
| ---------------------------------------- | ------------------------------------- |
| [`assert`](test.assert)                  | A value is truthy                     |
| [`assert_not`](test.assert_not)          | A value is falsy                      |
| [`assert_eq`](test.assert_eq)            | Two values are equal                  |
| [`assert_ne`](test.assert_ne)            | Two values are not equal              |
| [`assert_throws`](test.assert_throws)    | A block throws an error of a type     |
| [`assert_catch`](test.assert_catch)      | The same, and returns the error       |
| [`assert_type`](test.assert_type)        | A value has a type                    |
| [`assert_some`](test.assert_some)        | A value is not `nil`                  |
| [`assert_cast`](test.assert_cast)        | A value has a type                    |

[`fail`](test.fail) throws `Assert` unconditionally, as in a `let` pattern's
`else`.

`assert_some` returns the value without `nil` in its type, and `assert_cast`
returns it as the type it asserts.

Modules load concurrently, and so do tests. A test or module runs with the
script's input and output, so it can run scripts with
[`load.run`](load.run) or [`exec.run`](exec.run). Its input is empty, and its
output is captured and shown when it fails. By default, a module that
compiles with warnings fails like one with errors; `--fail error` lets it load.

### Skipping Tests

[`skip`](test.skip) ends a test and reports it as skipped.
[`ignore`](test.ignore) ends it and leaves it out of the report, for tests that
don't apply where they run. Called while the module loads, either one applies to
the whole module:

```
if (shell.env.get("DATABASE_URL") == nil)
  skip "set DATABASE_URL to run database tests"
```

### Tags

Tags label tests for [selection](#selecting-tests). `test` takes
them with `tags:`, and [`tags`](test.tags) adds tags to every test the module
registers after it:

```
tags "integration"

#[test tags: ["slow"]]
def migrates()
  migrate()
```

## Fixtures

[`fixture`](test.fixture) turns a function into a decorator that wraps a test
with setup and teardown. The function receives the test and the arguments left
for it, and calls the test with those arguments and any keys it adds. The test
takes the added keys as key parameters:

```
import fs: {with_temp_dir}
import test: {assert_eq, fixture, test}

#[fixture]
def temp_dir block ...rest
  with_temp_dir do |dir|
    block dir: $dir ...rest

#[test]
#[temp_dir]
def writes_file :dir
  let path = (dir / "out.txt")
  path.write "hello"
  assert_eq $path.read_str() hello
```

Decorators apply from the bottom up, each wrapping the result of the one below,
so `test` goes on top. A fixture can call `skip` or `ignore` before the test
runs.

## Test Matrices

[`matrix`](test.matrix) runs a test once for each value of an axis,
passing the value as the key argument of the axis's name. Stacked
`matrix` decorators run every combination of their axes:

```
#[test]
#[matrix size: [1, tagged(1000, "slow")]]
#[matrix mode: ["text", "binary"]]
def round_trips :mode :size
  check_round_trip $mode $size
```

Each case's name adds its axes to the test's name, those closest to the `def`
first: `round_trips/mode=text/size=1`, `round_trips/mode=text/size=1000`, and
so on. [`tagged`](test.tagged) tags a single value, so only the cases with
`size=1000` are tagged `slow`.

A fixture below a `matrix` receives its axes among the arguments it passes
on:

```
#[test]
#[matrix mode: ["text", "binary"]]
#[temp_dir]
def writes_in_mode :dir :mode
  write_file (dir / "out") $mode
```

A fixture can also take an axis for itself and leave it out of what it passes
on, so the test doesn't take it:

```
#[fixture]
def in_mode block :mode ...rest
  with_mode $mode do block(...rest)

#[test]
#[matrix mode: ["text", "binary"]]
#[in_mode]
def round_trips()
  check_round_trip()
```

## Shared Setup and Teardown

[`shared`](test.shared) memoizes a setup function across the tests in a module,
keyed by its arguments. The first test that calls it runs the setup once; other
tests calling it with the same arguments wait for that setup to finish without
holding their `--jobs` slot idle, then receive the same value. Passing
`teardown:` registers a cleanup to run once all tests in the module finish:

```
import test: {assert_eq, fixture, matrix, shared, test}

#[shared teardown: (do |db| db.stop())]
def database :backend
  start_db $backend

#[fixture]
def with_db block :backend ...rest
  block db: $(database :backend) ...rest

#[test]
#[matrix backend: ["sqlite", "postgres"]]
#[with_db]
def queries :db
  assert_eq $db.ping() ok
```

Because setup runs lazily on first use, filtering out tests (or running
`--list`) avoids starting resources that no selected test needs.

For custom lazy setups or ad-hoc cleanup, [`teardown`](test.teardown) registers
a function to run in reverse (LIFO) order after all tests in the module finish,
and [`without_job`](test.without_job) temporarily releases the current test's
`--jobs` slot around a wait.

## Running Tests

`dolang -m test`, or its alias `dolang-test`, runs the tests in the given files
and directories, searching directories recursively for `.dol` files:

```bash
dolang -m test test
dolang -m test --filter 'test/math/*' test/math.dol
```

It runs them with [`test.run`](test.run), or lists them with
[`test.list`](test.list) under `--list`. In a project,
[`doze test`](../tooling/doze.md#testing) runs it with the project's `lib/` on
the module path.

### Options

| Option                 | Default | Description                                       |
| ---------------------- | ------- | ------------------------------------------------- |
| `-j`, `--jobs N`       | 8       | Maximum concurrent tests across all modules       |
| `--module-jobs N`      | 4       | Maximum concurrent modules                        |
| `--timeout SECS`       | 600     | Time limit for each test and each module load     |
| `--diagnose LEVEL`     | warning | Show compiler diagnostics at or above `LEVEL`     |
| `--fail LEVEL`         | warning | Fail a module on a diagnostic at or above `LEVEL` |
| `--no-capture`         |         | Print output as it is written                     |
| `--filter GLOB`        | `**`    | Select tests whose ID matches                     |
| `--tags TAGS`          |         | Select tests by tag; repeatable                   |
| `--id ID`              |         | Select a test by exact ID; repeatable             |
| `--list`               |         | List the selected tests without running them      |
| `--format json\|jsonl` |         | Write a JSON listing or JSONL progress events     |
| `-o`, `--output FILE`  |         | Write `--format` output to `FILE`                 |

`LEVEL` is `lint`, `warning` or `error`. A failed module's report shows the
diagnostics at or above either level; a module that loads lists those at or
above `--diagnose`.

`--format json` requires `--list`, and `--format jsonl` applies only to runs,
without `--no-capture`. `--output` requires `--format`.

### Selecting Tests

`--filter` takes a glob matched against each test's ID. `*` matches within a
path segment, and a `**` segment matches any number of them, so
`'**/round_trips/**'` selects every case of `round_trips`.

The repeatable `--tags` option splits each occurrence on commas: alternatives in
one occurrence are ORed, while occurrences are ANDed. Prefix a tag with `!` to
require its absence. Matching is exact and case-sensitive.

`--tags !windows,!macos` means “not Windows OR not macOS.” Use
`--tags !windows --tags !macos` to exclude both.

The repeatable `--id` option selects tests by exact ID, with no glob syntax to
escape. A test must match `--filter`, `--tags` and `--id` to be selected.

### Exit Status

A run exits with zero when every selected test passes, and one when any module
or test fails. Skipped and ignored tests don't fail a run.

With `--list`, the exit status is one when a module fails to compile or load,
and zero otherwise, including when a module skips while loading.

### Machine-Readable Output

`--list` loads each module and prints the selected tests without running them
(`--jobs` and `--no-capture` don't apply). Pass `--format json` with `--list`
to emit a single JSON document, or `--format jsonl` during a test run to stream
newline-delimited JSON progress events; `--output FILE` redirects either format
to a file.

See [Test Runner Output Protocol](../spec/test-protocol.md) for the full schema
of both formats.
