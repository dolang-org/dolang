# Pattern Matching

Patterns allow unpacking data according to its type, shape, or content. They
may appear in `let`, `bind`, `match`, and `for` statements, and lambda
parameters.

## Basic Unpacking

Listing several names in a `let` unpacks an array or other sequence:

```playground
#> import test:
#>   - assert_eq
let a b = [1, 2]
assert_eq $a 1
assert_eq $b 2
```

The pattern must account for every item, or unpacking raises an error. A
`...rest` item collects the surplus, and `...` alone discards it:

```playground
#> import test:
#>   - assert_eq
let first ...rest = [1, 2, 3, 4]
assert_eq $first 1
assert_eq [...rest] [2, 3, 4]

let head ... = [1, 2, 3, 4]
assert_eq $head 1
```

A pattern binds each name at most once, so `let a a = [1, 2]` is an error.
`_` is exempt and may appear any number of times.

## Key-value Unpacking

Key items match `Dict`s and other keyed collections. `:name` binds the value of
the symbol key `name` to `name`, and `age: years` binds the value of the symbol
key `age` to `years`:

```playground
#> import test:
#>   - assert_eq
let :name age: years = {name: "Alice", age: 30}
assert_eq $name "Alice"
assert_eq $years 30
```

A pattern can mix positional and key items. Against a record, the positional
items match the record's positional items:

```playground
#> import test:
#>   - assert_eq
let first :foo = {foo: 42, "ultramarine"}
assert_eq $first "ultramarine"
assert_eq $foo 42
```

### Non-symbol Keys

External input such as decoded JSON usually has string keys. To match those,
write the key as a constant:

```playground
#> import test:
#>   - assert_eq
import json

let payload = json.decode r|
  {"name": "Alice", "age": 30}

let "name": name "age": age = payload
assert_eq $name "Alice"
assert_eq $age 30
```

### Positional and Key Rests

`...` collects every kind of surplus item. `*` collects only surplus positional
items, and `**` only surplus key items:

```playground
#> import test:
#>   - assert_eq
let first *others **options = {1, 2, 3, color: "red"}
assert_eq $first 1
assert_eq [...others] [2, 3]
assert_eq {...options} {color: "red"}
```

`*` and `**` must come at the end of a pattern; `*` comes first when both are
specified. Neither can be combined with `...`. A surplus item that no rest
collects is an error. A bare `*` or `**` discards its kind of surplus.

Unpacking a bound rest continues from the remainder. Rests of particular
collections support additional capabilities besides further unpacking, such as
spreading and iteration. In general, a `*` rest or the rest of an array or
other sequence spreads and iterates as single elements. A `**` rest, or a `...`
rest of a `Dict`, `Record` or `Pack`, spreads as key-value pairs and iterates as
`(key, value)` tuples, with positional items having integer keys:

```playground
#> import test:
#>   - assert_eq
let _ *values **options = {1, 2, color: "red"}
for value = values
  assert_eq $value 2
for key value = options
  assert_eq (key, value) (:color:, "red")
```

A rest may be a view into the original container, so it may see later changes
to the container or raise `ConcurrencyError` if subsequent modification
invalidates it.

## Iterators

Many iterators can be unpacked, especially those over in-memory collections
such as `Array`. Iterators that stream or compute dynamically generally can't
be. To unpack such an iterator, first call [`buffer`](std.Iter.buffer) on it:

```playground
#> import test:
#>   - assert_eq
let a ...rest = [1, 2, 3].map(do |x| x * 10).buffer()
assert_eq $a 10
assert_eq [...rest] [20, 30]
```

Unpacking *does not* advance an unpackable iterator. However, the rest binding
of an iterator is generally an iterator itself, so iterating or spreading it
will advance it as usual.

## `bind`

`bind` takes the scrutinee (the value to match) on its first line, and the
pattern in vertical layout below it. Use it for a pattern too long for one
line:

```playground
#> import test:
#>   - assert_eq
bind {1, foo: false, 2, bar: nil}
  a b
  :foo :bar
assert_eq $a 1
assert_eq $b 2
assert_eq $foo false
assert_eq $bar nil
```

### Default Values in `bind`

An item in a `bind` pattern may have a default, which it takes when the value
has no such item:

```playground
#> import test:
#>   - assert_eq
bind []
  a = 1
  b = 2
assert_eq $a 1
assert_eq $b 2

bind [false]
  a = 1
  b = 2
assert_eq $a false
assert_eq $b 2

bind {}
  :foo = 42
assert_eq $foo 42

bind {foo: nil}
  :foo = 42
# nil is a present value, not missing
assert_eq $foo nil
```

### Patterns on the Header Line

A short pattern can follow `=>` on the `bind` line:

```playground
#> import test:
#>   - assert_eq
bind {host: "example.com"} => :host :port = 80
assert_eq $host "example.com"
assert_eq $port 80
```

The line can end with a [`C $` type test](#type-test-patterns), whose pattern
follows as an indented block:

```
bind point => Point $
  x: px
  y: py
```

## Patterns in `for`

`for` matches each element against its pattern:

```playground
for k v = {name: "Alice", age: 30}
  echo "$k: $v"

for index value = [10, 20, 30].pairs()
  echo "$index: $value"

for :name :age = [{name: "Alice", age: 30}, {name: "Bob", age: 44}]
  echo "$name is $age years old"
```

## Nested Patterns

An item in parentheses unpacks its value with a pattern of its own:

```playground
#> import test:
#>   - assert_eq
let a (b c) = (1, (2, 3))
assert_eq [a, b, c] [1, 2, 3]

let :name address: (:city :zip) = $
  name: Alice
  address:
    city: Springfield
    zip: 12345
assert_eq [name, city, zip] ["Alice", "Springfield", 12345]
```

A space must separate the parentheses from a preceding name. Inside them,
items read as in a parameter list: they may have defaults, and newlines are
only whitespace:

```playground
#> import test:
#>   - assert_eq
let id (
  host
  port = 80
) = ("web", ("example.com",))
assert_eq [id, host, port] ["web", "example.com", 80]
```

Parentheses always unpack, even around a single identifier. `let (x) = [1]`
binds the item, where `let x = [1]` binds the array itself. An empty `()`
matches only an empty value, so `if let () = items` tests whether `items` is
empty.

In vertical layout, an indented block after a key nests the same way:

```playground
#> import test:
#>   - assert_eq
bind {status: 200, headers: {"content-type": "text/plain"}}
  :status
  headers:
    "content-type": type
assert_eq $status 200
assert_eq $type "text/plain"
```

So does a dash item with a block of its own:

```playground
#> import test:
#>   - assert_eq
bind [[1, 2]]
  - - first
    - second
assert_eq [first, second] [1, 2]
```

Lambda parameters accept nested patterns too:

```playground
#> import test:
#>   - assert_eq
let add = (do |(x1 y1) (x2 y2)| [x1 + x2, y1 + y2])
assert_eq (add([1, 2], [3, 4])) [4, 6]
```

## Conditional Matching

After `if` or `while`, `let` and `bind` test whether the pattern matches. When
it does, the body runs with the pattern's names in scope. When it doesn't, the
`else` branch runs:

```playground
if let a b = [1, 2]
  echo "matched $a $b"
else
  echo "no match"
```

`if bind` lays out its pattern vertically, as the `bind` statement does.
A dedented `do` ends the pattern and starts the body:

```
if bind response
  :status
  :body = ""
do
  echo "$status: $body"
else
  echo "unexpected shape"
```

As with `bind`, the pattern of an `if bind` may follow `=>` on the same line:

```
if bind response => :status :body = ""
  echo "$status $body"
```

If the pattern ends with a `C $` type test, the indented nested pattern
follows, with the positive branch followed by a dedented `do`:

```
if bind json.decode $data => Dict $
  "status": status
  "body": body
do
  echo "$status: $body"
```

Both forms work with `while`, and the loop ends the first time the pattern
doesn't match:

```
let i = 0
while let a b = pairs.get(i)
  echo "$a $b"
  i = (i + 1)
```

Both also work where `if` appears in
[vertical layout](./vertical-layout.md), building arrays, dictionaries, or
argument lists:

```
let parts = $
  always
  if let a b = pair
    $a $b
  else
    "no pair"
```

### What Counts as a Match

A pattern fails to match, taking the `else` branch, when:

- the value has no items to unpack, such as an `Int` or an instance of a class
  without [`(unpack)`](./classes.md#unpack-pattern-unpacking),
- an unpack finds too few or too many positional items,
- a key is missing or unexpected, or
- a type test or constant comparison fails.

A default fills in a missing item, so an item with a default never fails for
being missing. A nested pattern matches only if every level does.

A plain `let`, `bind` or `for` raises instead: a
[`ShapeError`](std.ShapeError) for a value's items, and a `TypeError` for a
failed type test or constant. Any other error propagates as usual, even from a
conditional pattern.

```playground
# Takes the else branch: [1, 2] unpacks, but not into three items
if let a b c = [1, 2]
  echo unreachable $a $b $c
else
  echo "wrong arity"

# Takes the else branch: an Int has no items
if let a b = 42
  echo unreachable $a $b
else
  echo "not unpackable"
```

The type checker reports a conditional pattern that unpacks a type with no
items, since it can never match: a warning in a
[strict](../types/strict.md#adjusting-checks) file and a lint otherwise.

### Binding a Single Name

A pattern that is a single name doesn't unpack. It binds the scrutinee itself,
and matches when the scrutinee is truthy:

```
if let value = lookup $key
  echo "found $value"
else
  echo "not found"
```

To match a sequence of exactly one item instead, put the name in parentheses:
`if let (value) = items`.

### `let` / `bind` with `else`

A standalone `let` or `bind` can have an `else` that runs when its pattern
doesn't match. Matching follows the same rules as `if let` and `if bind`,
including the truthiness test for a single name. The pattern's names stay in
scope after the statement:

```
let k v = s.split "="
else throw std.ValueError "expected KEY=VALUE: $s"
echo "$k -> $v"

bind response
  :status
  :body = ""
else
  return nil
```

The `else` body must not finish: it has to return, throw, break, continue, or
call something that never returns. Reaching its end raises `std.RuntimeError`
naming the statement, and the type checker warns when it finds a path there.
The pattern's names aren't in scope inside `else`.

`else` goes on its own line at the statement's indentation, followed by an
indented block or one statement on the same line. `else if` isn't accepted;
put an `if` in an indented body instead. When the right-hand side of a `let` is
an `if`, an `else` belongs to the `if`, and the `let` can't have one of its
own.

## Constant Patterns

A constant in a pattern binds no name. It matches a value equal to it, compared
with `==`:

```
if let "GET" path = request
  echo $path

if bind response
  status: 200
  :body
do
  echo $body
```

A constant can't have an annotation or default, and can't be a `def` parameter.
Interpolated strings and other expressions that aren't constants are rejected.

## Type-Test Patterns

`C(pattern)` tests whether the value is an instance of class `C`, and if so
matches the pattern inside the parentheses against the same value:

```
let Int(n) = 42
let Int(x) Str(label) = [1, "first"]
let Point(x: px y: py) = point
```

A single name inside the parentheses binds the whole value instead of
unpacking it, so `Int(n)` binds the integer. To unpack a single item, use
further nested parentheses: `Array((item))`.

The class may be a dotted runtime name such as `std.Int`, but it may not be
something bound within the current pattern. Checker-only imports, aliases and
protocols aren't runtime classes, so they can't be tested.

In vertical layout, `C $` introduces the inner pattern as an indented block:

```
bind point
  Point $
    x: px
    y: py
```

`C $` works in a `bind` block, at the end of a `bind … =>` pattern, and in
nested vertical patterns.

## Alternatives

`|` separates alternative patterns. They are tried in order, and the first
that matches binds the names:

```playground
#> import test:
#>   - assert_eq
def port_of address
  let Int(port) | _ Int(port) = address
  port

assert_eq (port_of 8080) 8080
let address = ["example.com", 443]
assert_eq (port_of address) 443
```

At the top level of `let`, `|` splits the whole pattern: `let a b | c = value`
tries `a b`, then `c`, each against the whole value. A single name as one
alternative binds the value itself, as it would as the whole pattern.

Anywhere else, parentheses group alternatives into one item of the enclosing
pattern:

```
if let ("GET" | "HEAD") path = request
  echo $path
```

An alternative group doesn't unpack, so to match a one-item sequence against
alternatives, put the group in a second pair of parentheses: `(("GET" |
"HEAD"))`. Lambda parameters accept alternatives only in such a group.

In vertical layout, an alternative group consists of consecutive indented items
starting with `|` and a space. Like a `-` item in YAML, an alternative continues
on the lines indented to match the text after its `|`:

```playground
#> import test:
#>   - assert_eq
def parse response
  bind response
    | :status
      :body
    | status body
  [status, body]

assert_eq (parse {status: 200, body: "ok"}) [200, "ok"]
assert_eq (parse [404, "missing"]) [404, "missing"]
```

Every alternative must bind the same names, in any order and position; `_` is
exempt. Defaults are evaluated only after the whole pattern matches, and only
those in the alternative that matched:

```
if bind args
  | :host :port = 80
  | host port
do
  echo "$host:$port"
```

When no alternative matches, a conditional pattern takes its `else` branch. A
plain `let`, `bind` or `for` raises the error the last alternative would raise
on its own. An error that isn't a failure to match (see
[What Counts as a Match](./patterns.md#what-counts-as-a-match)) propagates
without trying the remaining alternatives.

## Optional Sub-patterns

`?` before a nested pattern lets its item be absent. When it is, every name
inside takes its default, at any depth. Defaults are evaluated in item order and
may read names bound before them:

```playground
#> import test:
#>   - assert_eq
let ?"settings": ("port": port = 80 "next": next = (port + 1)) ... = {}
assert_eq $port 80
assert_eq $next 81

let first ?(second = 2) = (1,)
assert_eq $first 1
assert_eq $second 2
```

`?` applies only to its own level. In the following, `k` may be absent, but a
`k` that is present must contain `j`. Writing `?j:` would make `j` optional as
well:

```
let ?k: (j: (value = 0)) = data
```

Every name under `?` needs a default. With alternatives under `?`, only the
first instance of a name needs a default; when the optional item is absent,
the first instance's default is used:

```playground
#> import test:
#>   - assert_eq
let ?k: (Int(n = 0) | Str(n)) = {}
assert_eq $n 0
```

Restrictions:

- A rest under `?` can't have a name; an anonymous `...` is allowed.
- `?` can't come before a plain name or `:key`. Give it a default directly to
  make it optional, such as `x = 0` or `:key = 0`.
- Required positional items must come before optional ones.

In vertical layout, `?` and a space start an optional positional item whose
pattern is the block after it. A `?` touching a key makes that key item
optional. `- ?(...)` is another way to write an optional positional item:

```
bind data
  - first
  ? - second = 2
    - third = 3
  ?settings:
    :port = 80
    ...
```

Here the second item of `data`, if present, is a sequence unpacked into
`second` and `third`.

In lambda parameters, `?` makes that parameter optional in the lambda's
signature:

```playground
#> import test:
#>   - assert_eq
let port_of = do |?settings: (:port = 80)| port
assert_eq (port_of()) 80
assert_eq (port_of(settings: {port: 8080})) 8080
```

## `match`

`match` tries a value against a list of arms in order, and runs the body of
the first arm that matches. An arm is a pattern followed by its body, either an
indented block or `=>` and a statement on the same line:

```playground
#> import test:
#>   - assert_eq
def describe value
  match value
    Int(n) => "int $n"
    "GET" | "HEAD" => "read"
    Array(first _)
      let inner = describe $first
      "array of $inner"
    _ => "other"

assert_eq (describe 3) "int 3"
assert_eq (describe "HEAD") "read"
assert_eq (describe [1, 2]) "array of int 1"
assert_eq (describe nil) "other"
```

An arm's pattern is written as a `let` pattern is, with `|` splitting the whole
pattern, and its items may have defaults. Its names are in scope only in that
arm.

An arm starting with `|` lists its alternatives vertically, as a vertical
[alternatives](./patterns.md#alternatives) block does. Then `do` on its own
line ends them and starts the body as a block, or `=>` there takes a body on
the same line:

```playground
#> import test:
#>   - assert_eq
def summary response
  match response
    | Int(code)
    | Str(code)
    => "code $code"
    | :status
      :body = ""
    | status body
    do
      "$status $body"

assert_eq (summary {status: 200}) "200 "
assert_eq (summary [404, "missing"]) "404 missing"
assert_eq (summary 500) "code 500"
```

Single names aren't subject to truthiness tests as in `if let`, so they act
as catch-all arms.

A failure to match moves on to the next arm, but other errors propagate, as
described in [What Counts as a Match](./patterns.md#what-counts-as-a-match).

### Guards

`if` after an arm's pattern adds a guard: a condition checked after the
pattern matches, which can use the arm's names. If the guard fails, matching
continues with the next arm. The body follows as an indented block, or after a
`=>` that ends the condition:

```playground
#> import test:
#>   - assert_eq
def sign n
  match n
    m if (m < 0)
      :NEGATIVE:
    0 => :ZERO:
    m if (m > 100) => :LARGE:
    _ => :POSITIVE:

assert_eq (sign -3) :NEGATIVE:
assert_eq (sign 0) :ZERO:
assert_eq (sign 4) :POSITIVE:
assert_eq (sign 500) :LARGE:
```

A guard can also be `if let` or `if bind`, which matches a pattern of its own
as in [Conditional Matching](./patterns.md#conditional-matching). Its names
are in scope in the body along with the arm's.

### Fallback and the Result

A last arm whose pattern is a single name, such as `_`, runs when no other arm
matches. It may still have a guard:

```playground
#> import test:
#>   - assert_eq
def lookup table key
  match key
    Str(k) if let value = table.get(k)
      "$k is $value"
    _ if (type key Int) => "index $key"
    _ => "not found"

assert_eq (lookup {"a": 1} "a") "a is 1"
assert_eq (lookup {"a": 1} 4) "index 4"
assert_eq (lookup {"a": 1} "b") "not found"
```

Like `if`, `match` can be the right-hand side of `let` or an assignment. Its
result is that of the body that ran, or `nil` when no arm matches.

`match` can also be used in [vertical
layout](./vertical-layout.md#match-in-vertical-layout) of arguments or data
structures to introduce conditional items.
