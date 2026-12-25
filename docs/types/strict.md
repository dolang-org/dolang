# Strict Checking

A file opts into strict checking with `@check` at its top:

```
@check strict
```

`@check` comes before any other statement, after any `#!` line, comments and the
file's documentation. A file has at most one. Like other `@` statements, it has
no runtime effect.

A strict file must annotate its named functions' parameters and its classes'
fields, as well as `pub let` values. A method's receiver is implicitly typed by
its class and need not be annotated.

Omitted annotations that remain have conservative types rather than unknown
ones:

- An omitted return type is `nil`
- An omitted `<` or `>` parameter is `Value` in a block/lambda's body. In a
  `def`, it is universally quantified.

A pattern that could throw an error when it doesn't match (in `let`, `bind`,
`for`, or a block's parameters) is an error in a strict file. To handle a
mismatch, give a `let` or `bind` an
[`else`](../language/patterns.md#let-bind-with-else) or use a `match` statement.

```
let k v = s.split "="
else throw std.ValueError "expected KEY=VALUE: $s"
```

An operation on a union value, such as reading a member, calling a method,
indexing or an operator, must be valid for every member of the union in a
strict file. A non-strict file checks it for each member and accepts it if some
member allows it; the result comes from the members that do. An operation no
member allows is an error in either. In a non-strict file, a decoded JSON value
can be indexed without a type test at each level:

```
let name = json.decode(text)["package"]["name"]
```

Likewise, a union value passed as an argument, assigned to an annotated
variable or returned as a declared result must fit with every member in a
strict file, but with only one in a non-strict file. There, `Path name` takes
the decoded `name` above, and `let s @ Str = name` gives `s` the type `Str`.

Code the checker can't verify, such as a form it doesn't handle, is an error in
a strict file, with a note giving the reason.

An empty collection whose type nothing determines, such as `[]` bound to an
unannotated variable, is an error in a strict file. Annotate what it's bound to,
or cast it: `([] @ Array[Str])`.

To leave a type unchecked in a strict file, annotate it with
[`std.Unknown`](std.Unknown), the unknown type, rather than omitting the
annotation:

```
def (get) self name @ Str -> std.Unknown
  self.#values[name]
```

`@check gradual` names the default explicitly. Strictness belongs to the file,
so strict and non-strict modules can import each other.

## Adjusting Checks

Settings after the preset adjust some of the checks it gives, as `name: value`
on the `@check` line or one per line in an indented block:

```
@check strict undecided: warning
```

```
@check gradual
  irrefutable: error
  unmatchable: quiet
```

| Setting       | Values       | `strict`  | `gradual` |
| ------------- | ------------ | --------- | --------- |
| `unions`      | `all`, `any` | `all`     | `any`     |
| `undecided`   | severity     | `error`   | `quiet`   |
| `irrefutable` | severity     | `error`   | `quiet`   |
| `unmatchable` | severity     | `warning` | `lint`    |

`unions` decides whether an operation on a union, or a union where a type is
expected, must hold for every member (`all`) or for some (`any`), as described
above. It changes what is inferred.

The others are severities: `quiet`, `lint`, `warning` or `error`. A severity
changes only how a diagnostic is reported, and `quiet` leaves it out; the types
inferred stay the same.

- `undecided`: code the checker can't verify. It goes unchecked either way.
  Code it gave up on for taking too much work is at least a warning.
- `irrefutable`: a pattern that could throw an error when it doesn't match.
- `unmatchable`: a refutable pattern, as in `match`, over a value some of whose
  types never unpack, so it never matches them. Test the type first or match
  those types in an earlier arm.

Only these can be adjusted; annotation requirements and the typing of omitted
annotations follow the preset.
