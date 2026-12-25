# Test Runner Output Protocol

`dolang -m test` supports machine-readable output for editors, IDEs, and CI
integrations via `--format json` (with `--list`) and `--format jsonl` (for test
runs). See [Testing](../shell/testing.md#running-tests) for CLI options.

## Listing Format (`--format json`)

With `--list --format json`, the runner writes one JSON document to standard
output, or to the file given by `--output`:

```json
{
  "version": 1,
  "modules": [
    {
      "path": "test/foo.dol",
      "module": "test/foo",
      "status": "loaded",
      "tests": [
        {
          "id": "test/foo/connects/backend=sqlite",
          "module": "test/foo",
          "name": "connects/backend=sqlite",
          "base": "connects",
          "params": [["backend", "sqlite"]],
          "tags": ["slow"],
          "location": {"file": "test/foo.dol", "line": 12, "column": 0, "len": 12}
        }
      ]
    },
    {
      "path": "test/bar.dol",
      "module": "test/bar",
      "status": "failed",
      "error": {"kind": "compile", "message": "...", "diagnostics": [...]}
    }
  ]
}
```

- `version` changes when the format changes incompatibly.
- Modules appear in path order, and tests in registration order. Paths are as
  given on the command line, with directories expanded.
- `status` is `loaded`, `failed`, `skipped` or `ignored`. A skipped or ignored
  module has a `message`, which may be `null`.
- A test's fields are those of [`TestInfo`](test.TestInfo). `location` is
  `null` when unknown.
- A failed module's `error` has a `kind` of `compile` or `load` and a
  `message`. A compile error lists `diagnostics`, each with a `severity`
  (`error`, `warning` or `lint`), `message` and `location`. A load error has
  `rendered`, the error as the run report prints it, with its backtrace. An
  `output` field holds what the module wrote while loading, when it wrote
  anything.
- Locations are zero-based, with columns and lengths in characters, as in
  [`inspect.Location`](inspect.Location).

## Progress Events (`--format jsonl`)

With `--format jsonl`, the runner executes the selected tests and writes
progress events to standard output, or to the file given by `--output`, in
place of the console report. Each line is one JSON object, written as events
happen, so events from concurrent modules and tests interleave. Output is
always captured, so `--no-capture` is rejected. The exit status is the same as
for the console report.

```json
{"event": "run-start", "version": 1, "modules": 1}
{"event": "module-start", "path": "test/foo.dol", "module": "test/foo"}
{"event": "module-end", "path": "test/foo.dol", "module": "test/foo", "status": "loaded", "tests": [...]}
{"event": "test-start", "id": "test/foo/adds", "module": "test/foo", "name": "adds", ...}
{"event": "test-end", "id": "test/foo/adds", "outcome": "failed", "duration": 0.002, "message": "assertion failed: 3 == 4", "error": {...}, "failure_location": {...}}
{"event": "run-end", "passed": 0, "failed": 1, "skipped": 0, "ignored": 0, "status": 1}
```

Each event's `event` field names it:

- `run-start` comes first, with the format `version` and the number of
  `modules`.
- `module-start` has the module's `path` and `module`.
- `module-end` follows when the module has loaded, or failed to. Its fields
  are those of a module in the `--list` document.
- `test-start` has the fields of a test in the `--list` document.
- `test-end` has the test's `id`, an `outcome` of `passed`, `failed`,
  `skipped` or `ignored`, and its `duration` in seconds. Ignored tests are
  reported, unlike in the report. Unless the test passed, it also has:
    - `message`: the [`Skip`](test.Skip) or [`Ignore`](test.Ignore) message,
      which may be `null`, or the string form of the error.
    - `failure_location`: the location of the innermost call in the test's
      file when the error was thrown, or `null`. This is the failing line
      even when the error comes from an assertion function, a fixture or a
      helper.
    - `output`: what the test wrote, when it wrote anything.
    - `error`, for a failure: the error's `type`, the `rendered` error as the
      report prints it, and the `backtrace`, innermost call first. Each frame
      has the `module`, `receiver`, `method` and `location` of
      [`inspect.Frame`](inspect.Frame). An [`Assert`](test.Assert) error from
      a comparison adds its `expected` and `actual` values.
- `run-end` comes last, with the number of tests `passed`, `failed`,
  `skipped` and `ignored`, and the exit `status`.
