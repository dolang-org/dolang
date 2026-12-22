# Strings

Do has two string types: [`Str`](std.Str), an immutable UTF-8 string, and
[`Bin`](std.Bin), an immutable byte sequence. Their literal forms differ in how
much they process their content:

- [Bare literals](#bare-literals) — statement-level text, taken as written
- [`"..."`](#quoted-strings) — escapes and interpolation
- [`r"..."`](#raw-strings) — no escapes or interpolation
- [Here strings](#here-strings) — multi-line text in an indented block
- [`b"..."`](#binary-strings) — a `Bin` rather than a `Str`
- [`t"..."`](#formatted-sequences) — a `Fmt`, a structured sequence of text and
  interpolations for further application-specific processing

## Bare Literals

At statement level, most tokens are literal strings without any quoting:

```playground
echo These are bare literals
```

See [Commands](commands.md#literal-strings) for what statement level treats as
literal text and [Implicit Concatenation](commands.md#implicit-concatenation)
for how adjacent tokens join.

## Quoted Strings

Double quotes delimit a string with escape processing and
[interpolation](#interpolation):

```
let name = "Alice"
let greeting = "Hello, $name!\n"
```

### Escaping

| Sequence   | Meaning              |
| ---------- | -------------------- |
| `\n`       | Newline              |
| `\r`       | Carriage return      |
| `\t`       | Tab                  |
| `\0`       | Null character       |
| `\\`       | Backslash            |
| `\"`       | Double quote         |
| `\$`       | Literal dollar sign  |
| `\u{NNNN}` | Unicode scalar value |

A Unicode escape contains one to six hexadecimal digits.

## Interpolation

`$name` interpolates a variable, and `$(...)` any expression:

```playground
let name = "Alice"
let age = 30

echo "Hello, $name!"
echo "$name is $age years old"
echo "In 10 years: $(age + 10)"
echo "Type: $(type name)"
```

Unlike `$` in a [compact expression](expressions.md#compact-expressions),
`$name` doesn't continue into field access, indexing or calls: `"$server.uri"`
interpolates `server` and appends the text `.uri`. Write `$(server.uri)`
instead.

Interpolation converts a value to text with `str`, described next.

### String Representations

Do has three builtins for converting values to strings.

`str` produces a plain, human-readable string:

```playground
#> import test:
#>   - assert_eq
assert_eq (str 42) "42"
assert_eq (str "hello") "hello"
assert_eq (str true) "true"
assert_eq (str nil) "nil"
```

`dbg` produces a representation for debugging, with strings quoted and types
visible:

```playground
#> import test:
#>   - assert_eq
assert_eq (dbg "hello") "\"hello\""
assert_eq (dbg 42) "42"
assert_eq (dbg :foo:) "<sym foo>"
```

`std.verbatim` produces the form to pass to an external program. A numeric
literal at statement level or in vertical layout keeps its source text:

```playground
def print_verbatim x
  echo (std.verbatim x)

print_verbatim 042   # prints "042"
print_verbatim (042) # prints "42"
```

[Implicit concatenation](commands.md#implicit-concatenation) uses the verbatim
form. The checker requires a type that declares it, [`Verbatim`](std.Verbatim),
while `std.verbatim` takes any value.

### Formatted Interpolation

`${value:format-spec}` interpolates with formatting options. The value uses
compact-expression syntax; wrap it in parentheses to use a full expression.

```
let count = 42
echo "count: ${count:05d}"
echo "total: ${(subtotal + tax):8.2f}"
```

The format specification is:

```
[[fill]align][sign][#][0][width][.precision][conversion]
```

`align` is `<`, `>`, or `^`, optionally preceded by a fill character. `sign` is
`+` or a space, `#` enables alternate formatting, and `0` selects numeric-aware
zero padding. Width and precision are decimal counts.

The conversion selects the representation, `s` by default:

| Conversion | Meaning            |
| ---------- | ------------------ |
| `s`        | `str`              |
| `?`        | `dbg`              |
| `!`        | `std.verbatim`     |
| `x`        | integer (hex)      |
| `o`        | integer (octal)    |
| `b`        | integer (binary)   |
| `d`        | integer (decimal)  |
| `e`        | float (scientific) |
| `f`        | float (fixed)      |

Width and precision may use `$name` or `$(expression)` instead of a decimal
count:

```
let width = 8
let precision = 2
echo "${amount:$width.$(precision)f}"
```

## Raw Strings

A raw string has no escapes or interpolation, which suits text full of `$` or
`\`, such as regular expressions and Windows paths. It may span lines:

```playground
let pattern = r"^\d+$"
echo $pattern  # ^\d+$

let path = r"C:\Users\Alice\Documents"
echo $path  # C:\Users\Alice\Documents
```

To include a double quote, put the same number of `#` on both sides:

```playground
let quoted = r#"She said, "Hello!""#
echo $quoted  # She said, "Hello!"
```

## Here Strings

A `|` at the end of a line introduces a here string: the indented block below
it, as in YAML. Escapes and interpolation work as in quoted strings.

The first line of the block sets the indentation, which is removed from every
line. The here string ends when indentation drops below it. `|` keeps the line
break after the last line, and `|-` strips it:

```playground
#> import test:
#>   - assert_eq
let name = "Alice"
let msg = |
  Hello, $name!
    How are you?
assert_eq $msg "Hello, Alice!\n  How are you?\n"

let stripped = |-
  hello
assert_eq $stripped "hello"
```

Blank lines are kept, even before the first line of text. A line starting with
`#` is text, not a comment:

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

### Raw Here Strings

`r|` and `r|-` introduce a here string with no escapes or interpolation, as in
a raw string:

```playground
#> import test:
#>   - assert_eq
let script = r|
  #!/bin/bash
  echo $HOME
  echo $'\n'
assert_eq $script "#!/bin/bash\necho \$HOME\necho \$'\\n'\n"
```

### Folded Here Strings

`>` and `>-` introduce a here string whose line breaks fold into spaces, as in
YAML. They suit a long line that reads better wrapped, such as a command line.
Otherwise they work as `|` and `|-` do.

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

`r>` and `r>-` fold a raw here string.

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

Binary strings support the escapes of quoted strings, plus `\xNN` for a byte:

```playground
#> import test:
#>   - assert_eq
let crlf   = b"\r\n"
let bullet = b"\xe2\x80\xa2"   # UTF-8 encoding of •
let check  = b"\u{2022}"       # The same UTF-8 bytes
assert_eq $crlf.len 2
assert_eq $bullet $check
```

A Unicode escape contributes the character's UTF-8 encoding. Interpolation
works as in quoted strings:

```playground
#> import test:
#>   - assert_eq
let prefix = b"foo"
let result = b"$(prefix)bar"
assert_eq $result b"foobar"
```

An interpolated `Str` contributes its UTF-8 encoding, and a `Bin` its bytes.
Arbitrary values of other types are *not* coerced for inclusion like in
quoted text strings.

### Comparison with `Str`

A `Bin` never equals a `Str`, even one with the same bytes:

```playground
#> import test:
#>   - assert_ne
assert_ne b"hello" "hello"
```

## Formatted Sequences

A `t` before a quoted string, `t"..."`, produces a [`Fmt`](std.Fmt) instead of
a `Str`. A `Fmt` is a sequence of segments: the literal text as `Str`s, and
each interpolation as a [`FmtValue`](std.FmtValue) holding the value. A
consumer such as a query builder can then treat interpolated values
differently from the text around them; see [Trust](std.Fmt.trust).

```playground
#> import test:
#>   - assert_eq
let name = "Alice"
let seq = t"hello ${name:>8}!"
assert_eq $seq.len 3
assert_eq $seq[1].value $name

# Formatting gives what "..." would have.
assert_eq $seq.format() "hello    Alice!"
```

A `Fmt` is never converted to text implicitly: `str` and `"$seq"` raise an
error, so call [`format()`](std.Fmt.format) instead.

`t|`, `t|-`, `t>` and `t>-` are the here string forms:

```playground
#> import test:
#>   - assert_eq
let name = "Alice"
let doc = t|-
  hello $name

assert_eq $doc[1].value "Alice"
```

### Parameters

In a `t` string, `$#0` and `$#name` leave a hole for a value supplied later,
such as a SQL placeholder. Each becomes a [`FmtParam`](std.FmtParam) segment.
`$#0` names a position and `$#name` a key. `${#0:spec}` and `${#name:spec}`
add a format specification.

[`format()`](std.Fmt.format) fills numbered holes from its positional arguments
and named holes from its key arguments, and raises an error for a hole left
unfilled:

```playground
#> import test:
#>   - assert_eq
let stmt = t"select * from t where a = $#0 and c = $#name"
assert_eq $stmt[1].name 0
assert_eq $stmt[3].name :name:
assert_eq $stmt.format(1, name: "n") "select * from t where a = 1 and c = n"
```

Number the holes for `format()` from `#0` without a gap: it rejects an argument
that no hole uses, so it can't fill a hole after a missing number. Something
that reads holes by number may skip numbers, as the capture groups of
[`Regex.replace`](regex.Regex.replace) do in `t"$#2/$#1"`.
