# Strings

Do has two string types: [`Str`](std.Str), an immutable UTF-8 string,
and [`Bin`](std.Bin), an immutable byte sequence that may hold
arbitrary non-UTF-8 data. Both have several literal forms, which vary in how
much processing they apply to their content:

- [Bare literals](#bare-literals) — statement-level text with no escapes or
  interpolation
- [`"..."`](#quoted-strings) — escapes and interpolation
- [`r"..."`](#raw-strings) — no escapes or interpolation, may span lines
- [`b"..."`](#binary-strings) — a `Bin` rather than a `Str`
- [`t"..."`](#formatted-sequences) — a [`Fmt`](std.Fmt) that keeps
  interpolations and literal text separate and inspectable
- [Here strings](#here-strings) — multi-line, introduced by an indented block
  rather than delimited, with `r` and `t` variants of their own

## Bare Literals

At statement level, most tokens are literal strings without any quoting:

```playground
echo "Quoted strings" or bare literals
```

See [Commands](commands.md#literal-strings) for what statement level treats as
literal text and [Implicit Concatenation](commands.md#implicit-concatenation)
for how adjacent tokens join.

## Quoted Strings

Double quotes delimit a string with escape processing and interpolation:

```
let name = "Alice"
echo "Hello, $name!"
echo "2 + 2 = $(2 + 2)"
echo "padded: ${count:05d}"
```

### Escaping

| Sequence   | Meaning              |
| ---------- | -------------------- |
| `\n`       | Newline              |
| `\t`       | Tab                  |
| `\\`       | Backslash            |
| `\"`       | Double quote         |
| `\$`       | Literal dollar sign  |
| `\u{NNNN}` | Unicode scalar value |

Unicode escapes contain one to six hexadecimal digits. A single underscore
may separate adjacent digits, as in `\u{1f_642}`. Leading, trailing, and
consecutive underscores are not accepted.

## Interpolation

`$` interpolates a value into supported string forms. Its behavior is more
conservative than in [compact expressions](expressions.md#compact-expressions):

- Simple variable substitution works: `"hello $name"`
- Anything beyond basic variable access must use `$()`: `"result: $(1 + 2)"`

```playground
let name = "Alice"
let age = 30

echo "Hello, $name!"
echo "$name is $age years old"
echo "In 10 years: $(age + 10)"
echo "Type: $(type name)"
```

In particular, a bare `$name` does not chain: `"$server.uri"` interpolates
`$server` and then appends the literal text `.uri`. Use `$(server.uri)` for
anything with a field access, index, or call in it.

### Formatted Interpolation

`${value:format-spec}` interpolates with formatting options. The value uses
compact-expression syntax; wrap it in parentheses to use a full expression.

```
let count = 42
echo "count: ${count:05d}"
echo "total: ${(subtotal + tax):8.2f}"
```

The specification may be omitted, along with its `:`, to interpolate with no
options: `"${count}"`.

The format specification is:

```
[[fill]align][sign][#][0][width][.precision][conversion]
```

`align` is `<`, `>`, or `^`. A preceding Unicode scalar sets the fill character.
The fill may be written as an escape, such as `\u{7d}` for `}`; an escape
anywhere else in the specification is an error. `sign` is `+` or a space, `#`
enables alternate formatting, and `0` selects numeric-aware zero padding. Width
and precision are decimal counts.

Conversions select the representation:

| Conversion | Meaning            |
| ---------- | ------------------ |
| `s`        | string             |
| `?`        | debug              |
| `!`        | verbatim           |
| `x`        | integer (hex)      |
| `o`        | integer (octal)    |
| `b`        | integer (binary)   |
| `d`        | integer (decimal)  |
| `e`        | float (scientific) |
| `f`        | float (fixed)      |

Without an explicit conversion, string conversion is used by default.

Width and precision may use `$name` or `$(expression)` instead of a decimal
count:

```
let width = 8
let precision = 2
echo "${amount:$width.$(precision)f}"
```

## Raw Strings

Raw strings disable escape sequences and interpolation, making them useful for
anything where literal characters such as `$` or `\` must appear frequently:
regular expressions, Windows file paths, etc. Internal newlines are also
permitted.

```playground
# Simple raw string - no escapes, no interpolation
let pattern = r"^\d+$"
echo $pattern  # ^\d+$

# Raw strings can contain unescaped backslashes
let path = r"C:\Users\Alice\Documents"
echo $path  # C:\Users\Alice\Documents

# Raw strings don't interpolate
let value = 42
echo "The value is $value"   # The value is 42
echo r"The value is $value"  # The value is $value
```

To include a double quote inside a raw string, use hashes around the delimiter:

```playground
let quoted = r#"She said, "Hello!""#
echo $quoted  # She said, "Hello!"
```

The number of `#` characters must match on both sides of the string.

## Here Strings

Here strings are multi-line string literals introduced by `|` (or `|-`). Like
quoted strings, they support interpolation and the same escape sequences, but
span multiple indented lines instead of a pair of delimiters.

```playground
let doc = |
  Hello,
  world!
echo $doc  # Hello,\nworld!\n
```

The indentation of the first content line establishes the **baseline**. That
many leading spaces are stripped from every subsequent content line. The here
string ends when indentation drops below the baseline.

```playground
#> import test:
#>   - assert_eq
let msg = |
  line one
  line two
assert_eq $msg "line one\nline two\n"
```

`|` is **clip mode**: a final newline is appended after the last content line,
matching YAML `|` behavior.

`|-` is **strip mode**: no final newline is added, matching YAML `|-` behavior.

```playground
#> import test:
#>   - assert_eq
let clipped = |
  hello
assert_eq $clipped "hello\n"

let stripped = |-
  hello
assert_eq $stripped "hello"
```

Blank lines within the content are preserved (with any indentation stripped per
usual), including those before the first content line, which still sets the
baseline. A content line starting with `#` is text, not a comment:

```playground
#> import test:
#>   - assert_eq
let with_gap = |-
  first

  third
assert_eq $with_gap "first\n\nthird"

let leading = |

  # heading
assert_eq $leading "\n# heading\n"
```

Interpolation works the same way as in quoted strings:

```
let name = "Alice"
let greeting = |
  Hello, $name!
  You have $(3 + 1) messages.
  Total: ${total:8.2f}
```

Use `\$` to suppress interpolation:

```playground
#> import test:
#>   - assert_eq
let literal = |-
  Price: \$42
assert_eq $literal r"Price: $42"
```

Use `\\` for a literal backslash.

### Raw Here Strings

Prefixing the introducer with `r` disables interpolation and escape processing
entirely, making `r|` and `r|-` the multi-line equivalents of raw strings.
Every character in the content — including `$` and `\` — is taken literally.

```playground
#> import test:
#>   - assert_eq
let script = r|
  #!/bin/bash
  echo $HOME
  echo $'\n'
assert_eq $script "#!/bin/bash\necho \$HOME\necho \$'\\n'\n"
```

Strip mode works the same way:

```playground
#> import test:
#>   - assert_eq
let pattern = r|-
  ^\d+\.\d+$
assert_eq $pattern r"^\d+\.\d+$"
```

All the same indentation rules apply as for regular here strings.

### Folded Here Strings

`>` and `>-` introduce a here string whose line breaks fold, as in YAML's folded
style. They suit a long single-line string that reads better wrapped, such as a
command line or a description. Indentation, termination, interpolation, escapes
and chomping work as for `|` and `|-`.

```
let cmd = >-
  rsync --archive --delete
  --exclude .git
  $src/ $host:$dest/
# cmd == "rsync --archive --delete --exclude .git $src/ $host:$dest/"
```

Folding follows these rules:

- A line break between two lines becomes a space.
- A blank line becomes a newline, and the line break before it is dropped. Each
  further blank line adds another newline.
- Line breaks before, after and between lines indented beyond the baseline are
  kept, along with the extra indentation. Folded text can carry an indented
  block or list this way.
- Blank lines before the first line are kept, as with `|`.
- Only line breaks in the source fold. A newline from a `\n` escape or from an
  interpolated value is kept.

```playground
#> import test:
#>   - assert_eq
let text = >
  First paragraph, wrapped
  over two lines.

  Second paragraph:
    - an indented line
  Last line.
assert_eq $text |
  First paragraph, wrapped over two lines.
  Second paragraph:
    - an indented line
  Last line.
```

`r>` and `r>-` fold a raw here string, and `t>` and `t>-` a
[formatted sequence](#formatted-sequences).

Like `|`, the introducer counts only at the end of a line followed by an
indented block. Elsewhere `>` is ordinary text.

## Binary Strings

Binary strings hold arbitrary bytes and are written with a `b"..."` prefix:

```playground
#> import test:
#>   - assert_eq
let data = b"\x01\x02\x03"
let text = b"hello"
assert_eq $data.len 3
assert_eq $text.len 5
```

### Escapes and Interpolation

Binary strings support the same escape sequences as regular strings,
plus hex byte escapes (`\xNN`):

```playground
#> import test:
#>   - assert_eq
let crlf   = b"\r\n"
let bullet = b"\xe2\x80\xa2"   # UTF-8 encoding of •
let check  = b"\u{2022}"       # The same UTF-8 bytes
assert_eq $crlf.len 2
assert_eq $bullet $check
```

`\xNN` is only valid inside binary strings; using it in a regular string is a
syntax error. A Unicode escape in a binary string contributes the scalar's
UTF-8 encoding.

Interpolation works the same way as in regular strings, using `$`:

```playground
#> import test:
#>   - assert_eq
let prefix = b"foo"
let result = b"$(prefix)bar"
assert_eq $result b"foobar"
```

Both `Str` and `Bin` values can be interpolated into a binary string. `Str`
values contribute their UTF-8 bytes; `Bin` values contribute their raw bytes.

### Comparison with `Str`

Binary strings and regular strings are distinct types and are never equal,
even when their byte content matches:

```playground
#> import test:
#>   - assert_ne
assert_ne b"hello" "hello"
```

## String Representations: `str`, `dbg`, and `std.verbatim`

Do has three builtins for converting values to strings, each serving a
different purpose:

### `str` -- Human-Readable

`str` produces a plain, human-readable string. It is the general-purpose
conversion used by string interpolation (`"$value"` is equivalent to
`"$(str value)"`):

```playground
#> import test:
#>   - assert_eq
assert_eq (str 42) "42"
assert_eq (str "hello") "hello"
assert_eq (str true) "true"
assert_eq (str nil) "nil"
```

### `dbg` -- Debug Representation

`dbg` produces a representation that shows internal structure. Strings are
quoted, type tags are visible, and the output is intended for debugging rather
than display:

```playground
#> import test:
#>   - assert_eq
assert_eq (dbg "hello") "\"hello\""
assert_eq (dbg 42) "42"
assert_eq (dbg :foo:) "<sym foo>"
```

### `std.verbatim` -- Verbatim Representation

`std.verbatim` produces a value's verbatim form. This is suitable for passing
a value to an external program, and preserves the textual forms of constants
in Do source code where possible. Numeric literals in unevaluated contexts
remember their verbatim text:

```playground
def print_verbatim x
  echo (std.verbatim x)

# Statement and vertical-layout numeric literals remember their textual form.
print_verbatim 042   # prints "042"
print_verbatim (042) # prints "42"
```

This is also the form used for implicit concatenation in statement and
vertical-layout contexts. Interpolation inside ordinary quoted strings and
here strings uses `str` conversion instead.

## Formatted Sequences

Prefixing a quoted string or here string introducer with `t` — `t"..."`,
`t|`, `t|-`, `t>`, `t>-` — produces a [`Fmt`](std.Fmt) instead of a `Str`. The
interpolation syntax is exactly the same; what differs is that the segments
are kept apart rather than concatenated, so a consumer sees each interpolated
value instead of only the text it produced.

```playground
#> import test:
#>   - assert_eq
let name = "Alice"
let seq = t"hello ${name:>8}!"

# Expanding gives what the equivalent `"..."` would have.
assert_eq $seq.format() "hello    Alice!"

# But the interpolated value is still there.
assert_eq $seq.len 3
let std.FmtValue(segment) = seq[1]
assert_eq $segment.value $name
```

Every interpolation is a [`FmtValue`](std.FmtValue), whether or not
it states a specification, and each records the text it was written as. The
literal text between them is an ordinary `Str`.

A sequence never expands implicitly: `str` and `"$seq"` raise rather than
flattening it, and expansion has to be asked for with
[`format()`](std.Fmt.format). See
[Trust](std.Fmt.trust) — the distinction between literal text and
interpolated values is what a consumer such as a query builder acts on.

The multi-line forms `t|`, `t|-`, `t>` and `t>-` interpolate as an ordinary here
string does:

```playground
#> import test:
#>   - assert_eq
let name = "Alice"
let doc = t|-
  hello $name

assert_eq $doc[1].value "Alice"
```

### Parameters

A `${#...}` produces a [`FmtParam`](std.FmtParam) segment: a named hole whose
meaning is up to the consumer of the sequence, such as a SQL placeholder.
`${#0}` names a position, `${#name}` names a key, and both take a specification
like any other formatted interpolation:

```playground
#> import test:
#>   - assert_eq
let stmt = t"select * from t where a = ${#0} and b = ${#name:>8}"
assert_eq $stmt[1].name 0
assert_eq $stmt[3].name :name:
```

`$#0` and `$#name` are the shorthand for a hole with no specification, the way
`$name` is for `${name}`:

```playground
#> import test:
#>   - assert_eq
let stmt = t"select * from t where a = $#0 and c = $#name"
assert_eq $stmt[1].name 0
assert_eq $stmt[3].name :name:
```

A number names a hole directly rather than counting holes, so `${#0}` is
parameter `0` wherever it appears, including in a sequence interpolated into
another.

[`format()`](std.Fmt.format) fills holes from its arguments, numbered holes
from positional arguments and named holes from key arguments, and raises an
error for a hole left unfilled.

```playground
#> import test:
#>   - assert_eq
let stmt = t"select * from t where a = ${#0} and c = ${#name}"
assert_eq $stmt.format(1, name: "n") "select * from t where a = 1 and c = n"
```

Parameters are valid only in a `t` string.
