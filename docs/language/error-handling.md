# Error Handling

Do handles errors with `try`/`catch`/`finally` and `throw`.

## Throwing Errors

Throw one of the `std` [error types](#error-types), or a
[subclass](#subclassing-error-types) of one, constructed with a message:

```
throw std.ValueError "port out of range: $port"
```

`throw` accepts any value, but a handler for [`RuntimeError`](std.RuntimeError)
or [`Error`](std.Error) doesn't catch one that isn't an error type, such as a
string.

## Try / Catch / Finally

`try` executes a body and optionally catches thrown errors with `catch` or runs
cleanup code with `finally`:

```
try
  let data = parse input
  process $data
catch err
  echo "Failed: $err"
finally
  cleanup()
```

Either `catch` or `finally` (or both) may be present. The result of a `try`
statement is the result of its body on success, or the result of the executed
`catch` handler if an error was caught. Like `if`, `try` can be the right-hand
side of `let` or an assignment:

```
let result = try
  parse input
catch _
  default_value
```

### Same-Line Bodies

`try` and `finally` take a single-statement body on the same line directly.
A `catch` handler takes one after `=>`, since a body there would run into its
variable:

```
let result = try parse input
catch _ => default_value

try process $f
finally f.close()
```

Same-line and indented bodies can be mixed in one `try`.

### Typed Catch Handlers

Errors can be caught by type. Handlers are tried in order:

```
import std: {TypeError, IndexError}

try
  something()
catch TypeError: err
  echo "Type error: $err"
catch IndexError: err
  echo "Index error: $err"
catch err
  echo "Other error: $err"
```

Typed handlers use subtype matching, so a handler for a parent class catches
errors of any child class. A catch-all handler (without a type) must be last
and catches any error not matched by a preceding handler.

### Finally

The `finally` block runs whether the body succeeded or threw an error, after
any matching `catch` handler and before an uncaught error propagates:

```
let f = open_resource()
try
  process $f
finally
  f.close()
```

If the `finally` block itself throws an error, it takes priority over any
error from the body or catch handlers.

## Error Types

The `std` error types form a hierarchy rooted at [`Error`](std.Error):

```text
Error
├── AbortError
├── CanceledError
└── RuntimeError
    ├── TypeError
    ├── ValueError
    ├── ShapeError
    │   ├── ShapelessError
    │   ├── MissingItemError
    │   │   ├── MissingKeyError
    │   │   └── MissingPosError
    │   └── UnexpectedItemError
    │       ├── UnexpectedKeyError
    │       └── UnexpectedPosError
    ├── DataError
    └── FieldError, IndexError, StateError, ...
```

[`RuntimeError`](std.RuntimeError) is the supertype of every failure a program
might expect to recover from. [`AbortError`](std.AbortError) and
[`CanceledError`](std.CanceledError) sit outside it, so `catch RuntimeError`
never swallows them.

[`TypeError`](std.TypeError), [`ShapeError`](std.ShapeError), and
[`ValueError`](std.ValueError) say what is wrong with a value a caller passed:
its kind, its items (absent altogether, or missing or unexpected, in a call's
arguments or a destructured value), or its contents. Failures like these are
bugs in the calling code, mostly caught by type checking, and are seldom worth
catching.

A failure that type checking can't rule out needs a type callers can catch:

- [`DataError`](std.DataError) when an external document or stream is invalid.
  Module parse and decode errors subclass it. It is a sibling of `ValueError`,
  not a subtype.
- Otherwise a module's own subtype of `RuntimeError`.

The distinction between `ValueError` and `DataError` follows what the operation
is for. Bad contents in what it exists to parse or decode throw `DataError`, as
`int "abc"` does. Bad options or settings that control how it works throw
`ValueError`, as `indent: -1` does.

## Subclassing Error Types

A module that wants callers to be able to catch its failures specifically can
define its own error class. Inherit from the closest `std` error type and chain
to its constructor, passing up the message the error should display:

```
import std: {RuntimeError, ValueError}

class NoDomainError: RuntimeError
  pub field name = nil

  def (init) self name
    impl(RuntimeError).(init) $self "domain does not exist: $name"
    self.name = name
```

The chained call is what gives the instance its string form, so the subclass
needs no `(str)` of its own. Subtype matching then works the whole way up the
chain — a handler for the specific type, for the `std` type it inherits from, or
for [`Error`](std.Error) will all catch it:

```
try
  throw NoDomainError "guest0"
catch NoDomainError: err
  echo "missing: $(err.name)"
```

Inherit from the type that describes the failure — `DataError` for a malformed
document, `RuntimeError` when nothing more specific fits. `RuntimeError` and the
`std` error types below it are [unsealed](./classes.md#sealed-classes), except
for `ShapeError`, `MissingItemError`, and `UnexpectedItemError`; subclass one of
their concrete subtypes instead. To let other modules inherit from an error
class of your own, mark it `#[unsealed]`.
