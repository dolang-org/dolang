# Vertical Layout

Vertical layout spreads a long command or a data structure over several lines,
in a style like YAML. An indented block under a command continues its
arguments, and an indented block after `$` builds data.

## Line Items

A line starting with `-` is a positional argument, and a line starting with a
key and a colon is a key argument. Either one is a line item, which takes the
rest of the line as its value, spaces included:

```
compile_sources
  - foo.c
  - file name with spaces.c
  output: build/app
```

A line item's value is otherwise parsed as a command argument normally is. An
item starting with a constant or delimited expression is a complete argument,
and `$` introduces compact expressions which may be implicitly concatenated:

```
echo
  - (1 + 2)
  - "A quoted string"
  - Implicitly concatenated: $object.field[index]
```

`$` and a space make the rest of the line a command, and its result is the
value:

```
some_func
  key1: $ command arg1 arg2
  key2: $ command arg3 arg4
```

## Bin-packing

A line that starts with neither `-` nor a key holds several positional
arguments, separated by spaces as on the command's first line. Lines in
different styles can be mixed:

```
func arg1 key1: val1
  arg2 arg3
  - an argument with spaces
  key2: val2
```

A `key: value` item can't share a line, but the `:name` shorthand, which passes
the variable `name` as the key `name`, can:

```
func
  arg1 :host :port
```

## Vertical Data

`$` followed by an indented block builds an array, a `Dict` or a
[`Record`](./data-structures.md#records-record). Positional items alone make an
array, keys alone a `Dict`, and both together a `Record`:

```playground
#> import test:
#>   - assert_eq
let command = $
  gcc
  -Wall -Werror
  - file name.c
assert_eq $command ["gcc", "-Wall", "-Werror", "file name.c"]

let config = $
  host: localhost
  port: 8080
assert_eq $config {host: "localhost", port: 8080}

let task = $
  - build
  help: compile the sources
assert_eq $task {"build", help: "compile the sources"}
```

As an argument, `$` and a block pass one structure value, not several arguments:

```playground
echo $
  a b c
```

## Nested Data

An indented block after `-` or a key, with nothing else on the line, makes that
item a nested `Array`, `Dict` or `Record`:

```playground
#> import test:
#>   - assert_eq
let people = $
  - name: Bob
    age: 45
  - name: Alice
    tags:
      - admin
      - dev
assert_eq $people[1][:tags:] ["admin", "dev"]
```

Nested data can't be bin-packed directly because it conflicts with line
continuation syntax (see below). Write `$` after the `-` or key to allow it:

```playground
#> import test:
#>   - assert_eq
let config = $
  flags: $
    -Wall -Werror
assert_eq $config[:flags:] ["-Wall", "-Werror"]
```

## Continuation Lines

A text value continues onto the following lines that are indented to match it,
with each line break folding into a space as in YAML. A blank line becomes a
newline instead:

```playground
#> import test:
#>   - assert_eq
let config = $
  motd: This is a long line of text that
    continues here
  notes:
    - First paragraph.

      Second paragraph.
assert_eq $config[:motd:] "This is a long line of text that continues here"
assert_eq $config[:notes:][0] "First paragraph.\nSecond paragraph."
```

A dash item continues on lines aligned with the text after its `- `, and a key
item on any line indented past its key.

## `if` in Vertical Layout

`if` adds items only when its condition holds:

```playground
#> import test:
#>   - assert_eq
let extra = false
let items = $
  first
  if extra
    second third
  last
assert_eq $items ["first", "last"]
```

`if let` works here too, with its names in scope for the branch's items.

Bin-packed items may appear directly after `=>` on an `if` line, or after
`else`, but only in a context where bin-packing is already allowed.

```playground
#> import test:
#>   - assert_eq
let verbose = false
let args = $
  if verbose => --verbose --trace
  else --quiet
assert_eq $args ["--quiet"]
```

## `for` in Vertical Layout

`for` adds the items of its body once per iteration:

```playground
#> import test:
#>   - assert_eq
let doubled = $
  for i = [1, 2, 3]
    (i * 2)
assert_eq $doubled [2, 4, 6]

let pairs = $
  for i = [1, 2] => $i (i * 10)
assert_eq $pairs [1, 10, 2, 20]
```

## `match` in Vertical Layout

A [`match`](./patterns.md#match) adds the items of the first arm that matches,
or none. An arm's names are in scope for its items. As with other forms,
inline bin-packed items may be followed in contexts that allow them:

```playground
#> import test:
#>   - assert_eq
def flags level
  $
    --color
    match level
      Int(n) if (n > 1) => --jobs $n
      :QUIET: => --quiet --no-progress
      _ => --verbose

assert_eq $flags(4) ["--color", "--jobs", 4]
assert_eq $flags(:QUIET:) ["--color", "--quiet", "--no-progress"]
assert_eq $flags(nil) ["--color", "--verbose"]
```

## Spreading

`...` spreads a value's items into vertical layout. It may be bin-packed where
applicable.

```playground
#> import test:
#>   - assert_eq
let extras = [4, 5, 6]
let all = $
  1 2 3
  ...extras
assert_eq $all [1, 2, 3, 4, 5, 6]
```

A block of spreads alone makes an array; a `Dict` or `Record` needs at least
one written key. See [Spreading](./data-structures.md#spreading) for what each
kind of value contributes.
