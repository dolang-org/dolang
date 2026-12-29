---
name: dolang
description: Write, read, review, or debug Do language scripts (`.dol` files, the `dolang` interpreter, `dodo.dol` task files, `dolang -m test` tests). Use whenever creating or editing a .dol file or running dolang, in any project.
---

# Writing Do (`.dol`) Code

Do is a shell-like scripting language for DevOps automation. Its syntax is
unusual; read the syntax summary below before writing any Do code, and check
your work with `dolang --check` (see "Checking Your Work") or the LSP/MCP
integration provided by an appropriate plugin.

For anything this summary does not cover, consult the online documentation at
<https://dolang-org.github.io/dolang/> or, when working in a checkout of the
`dolang` repository (<https://github.com/dolang-org/dolang>), read the files
referenced below (relative to the repository root). Do not guess at `std` or
extension APIs.

## Do Language Syntax Summary

Full reference: `docs/language/` (see "Reference Map" below). This section is a
quick reference to help avoid common syntax errors.

### Syntactic Levels

Do has three parsing contexts. Understanding which one you are in determines
whether `$` is needed or forbidden, whether operators are active, and whether
indented blocks are allowed.

#### 1. Statement Level (Shell-Like) — the default

At the top level and within indented blocks, tokens are **literal strings** by
default. Whitespace separates arguments. Operators like `+`, `/`, `=` are
literal characters, not operations.

```
echo hello world          # two literal string args: "hello", "world"
echo 1+1                  # one literal string arg: "1+1" (NOT 2)
echo https://example.com  # literal string, punctuation is literal
```

Use `$` to introduce variable references and compact expressions:

```
let name = Alice
echo hello $name          # "hello" "Alice"
echo $person.name         # field access
echo $arr[0]              # indexing
echo $func(x, y)          # C-style call
echo $!flag               # boolean not
```

Certain argument forms are automatically expressions without `$`:

- Parenthesized: `echo (1 + 1)` → `2`
- Data literals: `func [1, 2]`, `func {a: 1}`, `func (1, 2)`, `func (a: 1)`
- Quoted strings: `func "hello $name"`
- Constants: `func 42`, `func true`, `func nil`, `func :symbol:`
- `do` blocks: `func do |x| echo $x`

**Indented blocks are only valid at statement level.** The body of `if`,
`while`, `for`, `def`, `class`, `try`, etc. is an indented block under the
keyword (or, except for `class`, a statement on the same line), never an
expression inside `()`.

#### 2. Full Expression Level (C-Like) — inside `()`, `[]`, `{}`

Within parentheses, brackets, and braces, parsing switches to C-like: operators
work normally, newlines are ordinary spaces, `$` is **not used** (and using it
is a syntax error or means something different).

```
let x = (1 + 2 * 3)           # 7
let arr = [1, 2, 3]
let d = {name: "Alice", age: 30} # Dict: keys only; `{0: x}` keys are never positions
let rec = {1, 2, tag: "x"}    # Record: braces with positional items
let t = (1, "two", ...rest)   # tuple; (x,) is a singleton, () is empty
let r = (name: "Alice", 30)   # Pack: has a static key (`k: v` or `:k`)
let v = (
  some_long_expr(x, y) +
  another * factor
)
```

**No indented blocks inside `()`.** You cannot write `if`/`for`/`while` with
bodies inside parentheses; a literal's `for`/`if` elements
(`[for x = xs => x * 2]`) take a single element instead. Use `do` for inline
lambdas, and `&&`/`||` for conditional expressions:

```
# WRONG — indented block inside ()
# let x = (if condition
#   value)

# RIGHT — use && / || for ternary-style
let label = (condition && "yes" || "no")

# RIGHT — if/else as RHS at statement level (block form)
let x = if condition
  value_a
else
  value_b

# RIGHT — do lambda in expression context
let double = (do |x| x * 2)
assert_eq (double 5) 10
```

Function calls in expression context use either juxtaposition or C-style:

```
let r = (add 1 2)          # juxtaposition
let r = (add(1, 2))        # C-style
```

Since space introduces a juxtaposed argument and therefore functions like an
"operator", it can disambiguate some expressions:

```
(f(1, 2))      # two arguments
(f (1, 2))     # one tuple
(f xs[0])      # passes an element
(f xs [0])     # passes `xs` and an array
(f (x).y)      # passes `(x).y`; use `(f(x).y)` for a field of the result
(a-b) (a - b)  # subtraction
(f a -b)       # passes `a` and `-b`
(-f(x))        # negates the result; `(-f x)` would call `-f`
```

Spacing never changes binary operator precedence: `(f a+b)` is `(f a) + b`.
Write `(f (a + b))`.

#### 3. Compact Expression Level — after `$` or in implicit positions

A `$` at statement level starts a compact expression: variable access, field
access, indexing, C-style calls, chaining and unary prefix operators (`$!flag`,
`$-n`, `$~mask`, `$..n`). It does **not** support binary operators:
`$base..$head` is the text `v1..v2`, and a range needs parentheses, as in `for
i = (0..n)`.

Several positions are **implicitly** compact expressions (no `$` needed, and
using `$` is an error):

- **Receiver of a call** at statement level: `echo foo`
- **RHS of `let`/assignment**: `let x = foo.bar`
- **Condition of `if`/`while`**: `if flag`, `while running`
- **Iteratee of `for`**: `for x = items`
- **Scrutinee of `bind`**: `bind args`
- **Value of `return`/`throw`**: `return result`

These positions accept a compact expression followed optionally by command
arguments, so a command call works: `if func "arg"`, `let x = func 1 2`.

### Variables and Assignment

```
let x = 42                # declare and bind
x = (x + 1)               # reassign (x must already exist)
```

### Destructuring

```
let a b = [1, 2]
let first ...rest = [1, 2, 3, 4]
let first *pos **keyed = {1, 2, color: "red"}  # pos == (2,), keyed has color
let :name :age = {name: "Alice", age: 30}

bind args
  - x
  - y = 0
  :verbose = false

bind opts => :host :port = 80   # pattern on the header line, with defaults
```

Rests are iterable without copying: a `*` rest (or rest of a sequence) yields
values; a `**` rest (or `...` rest of a dict/record/`Pack`) yields
`(key, value)` tuples.

Standalone `let` and `bind` accept a diverging `else`. Matching follows
`if let` / `if bind`; a single name tests truthiness. Bindings remain in scope
afterward, but are not visible in `else`:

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

`else` starts a new line at the statement's indentation and takes an inline
statement or an indented block. Falling through raises `std.RuntimeError`;
the checker warns when it finds a path to that end. `else if` is not allowed.
For a `let` RHS beginning with `if`, `else` belongs to the RHS; a subsequent
`else` cannot attach to the `let`.

### Commands and Calls

```
echo hello world              # command: func + literal args
echo $name                    # command with variable substitution
echo (1 + 1)                  # command with expression arg
func [1, 2] {a: 3}            # data literal args
func ...args                  # spread iterable into call

foo                           # bare name → evaluates variable (NOT a call)
foo()                         # zero-arg call
foo 1 2                       # call with args

connect host: db port: 5432   # key arguments
let host = "db"
connect :host port: 5432      # :key shorthand (passes host: $host)
```

### `$` as Low-Precedence Call

`$` as an operator is a right-associative, low-precedence function call:

```
echo $ type $ str $ Range 10
# equivalent to: echo (type (str (Range 10)))
```

### Strings

```
"Hello, $name!"              # interpolation with $
"Result: $(1 + 2)"           # expression interpolation with $()
r"no\escapes\or$interp"      # raw string
r#"can contain "quotes""#    # raw string with # delimiters
b"\x01\x02\x03"              # binary string
```

Here strings (multi-line):

```
let doc = |
  Hello,
  world!
# doc == "Hello,\nworld!\n"

let stripped = |-
  hello
# stripped == "hello" (no trailing newline)

let raw = r|
  echo $HOME
# raw == "echo $HOME\n" (no interpolation)

let folded = >-
  one long
  line

  next
# folded == "one long line\nnext" (`>` folds breaks as in YAML; also r>, t>)
```

### Implicit Concatenation

Adjacent tokens without whitespace at statement level are concatenated:

```
let name = "world"
echo hello-$name              # "hello-world"
echo $name=$name              # "world=world"
echo prefix$name              # "prefixworld"
```

### Vertical Layout

Indented blocks under commands become arguments; after `$` they
construct data:

```
# Vertical arguments
compile_sources
  - foo.c
  - bar.c

# Vertical data (array)
let items = $
  - 1
  - 2
  - 3

# Vertical data (dict — keys only)
let config = $
  host: localhost
  port: 8080

# Vertical data (record — dash items and keys)
let task = $
  - build
  help: compile

# Nested
let data = $
  name: Alice
  scores:
    - 95
    - 87

# for/if in vertical layout
let doubled = $
  for i = [1, 2, 3]
    - (i * 2)
```

Under a command or after `$`, lines that start with neither `-` nor a key
**bin-pack** space-separated positional items (and `:name` shorthand;
`key: value` cannot share a line). Nested blocks directly under `-` or `key:`
cannot be bin-packed because of continuation lines — add `$` to re-enable it:

```
# Bin-packed command args and vertical data (mixable with `-` and `key:`)
func arg1 key1: val1
  arg2 arg3 :host :port
  - an argument with spaces

let command = $
  gcc -Wall -Werror
  - file name.c

# Nested bin-packing requires `$`
let config = $
  flags: $
    -Wall -Werror

# Inline bin-packing in `if` / `for` / `match`
let args = $
  if verbose => --verbose --trace
  else --quiet
```

Bare keys are symbols (`sym`) and must be valid identifiers. If you want a
string key, it must be quoted. An invalid bare key may parse as a string
literal instead:

```
# WRONG — `x-custom` isn't an identifier, so this doesn't parse as a key item
let headers = $
  x-custom: value

# RIGHT
let headers = $
  "x-custom": value
```

### Ranges

Range syntax is `start..end` (end exclusive), `start..`, `..end`, and `..`; a
missing start counts from 0. Outside brackets, parenthesize a range with a
start: `let r = (1..5)`. It also slices: `$arr[1..]`, `(s[..n])`. Give a step
with `by`: `(5..1).by -1` counts down; `5..1` is empty.

### Flow Control

`if`, `while`, `for` use indented block bodies. They also take a single
statement on the same line after `=>`, and `else` takes one directly:

```
if (score >= 70)
  echo pass
else if (score >= 80)
  echo good
else
  echo fail

while (count < 5)
  echo $count
  count = (count + 1)

for item = [1, 2, 3]
  echo $item

for k v = {name: "Alice", age: 30}   # dicts iterate as (key, value) tuples
  echo "$k: $v"

for i = (0..5)                      # 0, 1, 2, 3, 4
  echo $i

loop                                # until break, return or throw
  if done()
    break

if (n < 0) => return "negative"
else return "positive"

for x = items => echo $x
```

A same-line body whose statement continues after it (an `if` branch, a `try`
body, a `catch`) can't hold `if` or `try`, even as a `let` RHS; use a block or
`else if`. A `let`/`bind`/`match` there leaves a following `else` to the `if`.

`if` as RHS of `let`/assignment:

```
let max = if (a > b)
  a
else
  b
```

`match` runs the first arm whose pattern (and optional `if` guard) matches. A
body on the same line follows `=>`; an indented block follows the pattern or
guard directly. A bare name matches anything, so `_` is the fallback arm. No
match gives `nil` as the statement result.

```
let label = match value
  Int(n) if (n < 0) => "negative"
  0 | 1 => "small"
  Array(first _)
    echo $first
    "pair"
  other => "other: $other"
```

### Functions

```
def greet name
  echo "Hello, $name!"

def add a b
  (a + b)                 # implicit return (last expression)

def double x => (x * 2)   # same-line body after `=>`

pub def exported x        # public (module export)
  (x + 1)

def connect :host = "localhost" :port = 8080
  echo "Connecting to $host:$port"

def log level ...rest     # variadic: rest is a Pack
  echo "[$level]" ...rest

def run cmd *args **opts  # positional (Tuple) and key (Pack) rests
  echo $cmd ...args ...opts
```

Vertical parameter layout with `do` to introduce the body:

```
pub def build
  :from
  :pull = true
  :tag
  ...args
do
  echo "Building $tag from $from"

def greet
  :name
do echo "Hello, $name"    # same-line body directly after `do`
```

### `do` Blocks (Anonymous Functions)

```
# Statement context: one-liner
let f = do echo hello

# Statement context: with params
let f = do |x| echo (x * 2)

# Statement context: multi-line block
let f = do |x|
  let y = (x * 2)
  y

# Expression context: lambda (expression body, no indented block)
assert_eq ((do |x| x * 2) 5) 10
let evens = items.filter(do |x| x % 2 == 0)
```

### Error Handling

```
try
  risky_operation()
catch error.Type: err
  echo "Type error: $err"
catch err
  echo "Other: $err"
finally
  cleanup()

let result = try
  parse input
catch _
  default_value

let result = try parse input   # same-line bodies: `try`/`finally` directly,
catch _ => default_value       # `catch` after `=>`
```

Throw a `std` error type (or a subclass) with a message, e.g.
`throw std.ValueError "port out of range: $port"`. `throw` accepts any value,
but `catch std.Error` / `catch std.RuntimeError` won't catch a thrown string.

### Modules

```
import math                   # whole module
import math: m                # alias
import math:                  # specific items names
  - add
  - subtract
import math: {add, subtract: sub} # inline; `.` names the module
```

### Classes

```
class Point
  pub field x y = 0

  def (init) self x y
    self.x = x
    self.y = y

  pub def magnitude self
    ((self.x * self.x + self.y * self.y) / 1.0)

class Dog: Animal              # inheritance (single parent)
  pub field breed = nil

  def (init) self name breed
    impl(Animal).(init) $self $name dog
    self.breed = breed

let p = Point 3 4
echo $p.x                     # field access
echo $p.magnitude()           # method call
```

Classes are disjoint by default: the checker rejects a class inheriting from
two unrelated classes. Mark the extra parents `#[mixable]` (prelude decorator;
`#[final]` forbids subclassing, `#[abstract]` forbids direct instances; one
`#[...]` holds several, as in `#[abstract, exhaustive]`):

```
#[mixable]
class Pet
  pub def category _self
    "companion"

class LoudDog: Animal Pet
```

Classes are also sealed by default: only the declaring module can inherit from
one, whether written in Do or native. `#[unsealed]` opens it to any module, and
`#[unsealed "a.b" "c"]` to those named. Protocols aren't sealed. With
`#[exhaustive]` and `#[abstract]`, the checker knows that a `match` covering
every direct subclass is complete.

An abstract class may mark methods `#[abstract]`, with `...` as the body. A
class that isn't abstract must override every abstract method it inherits,
including the prelude's: a `class X: Iter` defines `(next)`, which ends by
throwing `std.IterStop()`, and a `class X: Iterable` defines `(iter)`.

An empty `:` introduces vertical supertypes. Mix bin-packed lines and single
supertype dash lines; a dedented `do` ends the list. Protocols use the same
layout, with implicitly checker-only supertypes:

```
class Derived[T]:
  Base[T] @Readable[T]
  - @Writable[T]
do
  pub field value @ T = nil
```

Private fields/methods use `.#`:

```
class Counter
  field count = 0             # private field

  pub def increment self
    self.#count = (self.#count + 1)

  pub def value self
    self.#count
```

### Type Annotations

Annotations document types and have no runtime effect. `@` and a compact type
follow a bound name before any default (e.g., `let count @ Int = 0`,
`def add a@Int b@Int -> Int`); parenthesize unions and function types
(`@(Str | Path)`). Read [`types.md`](./types.md) for schemas, quantifiers,
generics (`[]` / `@[]`), checker-only declarations (`@def`, `@class`, `@let`,
`@match`, `@check strict`), and casts (`(e @ T)`, `(e !@ T)`).

### Concurrency

The `strand` module and `spawn`, `fork`, `pipeline`, `stream`, and `put` are in
the prelude; no import is needed.

```
let s = spawn do
  expensive_work()
let result = s.join()

let results = fork
  do task_a()
  do task_b()
```

### Common Pitfalls

#### Unnecessary `$` in expression/implicit contexts

```
# WRONG -- $ not needed in "argument 0"
$echo foo

# Right
echo foo

# WRONG — $ not needed in let RHS (implicit compact expression)
let x = $foo

# RIGHT
let x = foo

# WRONG — $ not needed in if condition
if $flag
  echo yes

# RIGHT
if flag
  echo yes

# WRONG — $ not needed inside ()
let y = ($x + $z)

# RIGHT
let y = (x + z)
```

#### Missing `$` at statement level

```
# WRONG — name is literal string "name", not the variable
echo name

# RIGHT — $ introduces the variable
echo $name

# WRONG — this prints the literal "items.len"
echo items.len

# RIGHT
echo $items.len
```

No error results when the parameter accepts `Str`. To catch a bareword spelled
like a variable in scope, run with `--diagnose lint` (`dolang --diagnose lint
script.dol`); the LSP/MCP shows it too. Top-level classes, `def`s and imports
are exempt from the lint. Quote a string that happens to match a variable's
name on false positives: `"name"`.

#### `$name` Inside a String Literal Does Not Chain

Inside a `"..."` string, `$name` interpolates **only the bare identifier**.
It does not extend to field access, indexing, or calls the way `$` does in
argument/implicit-expression position. Anything beyond a bare name needs the
parenthesized `$(...)` form:

```
# WRONG — interpolates $server, then appends the literal text ".uri/hello"
echo "$server.uri/hello"

# RIGHT — $(...) evaluates the full expression
echo "$(server.uri)/hello"
```

#### Vertical/Key-Argument *Values* Are Still Statement Level

A bareword on the **value** side of a vertical key item, dash item, or
key argument is a literal string, not a variable reference — the same
"statement level is shell-like by default" rule from the top of this section
applies there too, and it's easy to forget once you're several nested calls
deep:

```
let name = "Alice"

# WRONG — pushes the literal string "name", not the value of $name
parts.push
  - name

# WRONG — dict value is the literal string "name", not $name's value
let d = $
  key: name

# RIGHT — $ introduces the variable in a value position same as anywhere else
parts.push
  - $name

let d = $
  key: $name
```

No compile error results; it surfaces as a confusing assertion failure.

#### No Python-Style `iter()` Builtin

There is no `iter` function. Iterator methods such as `map`, `filter`, `all`,
`any`, and `chain` are available directly on collections and other iterables;
when an explicit iterator is needed, call the `.iter()` method:

```
# WRONG — unbound identifier
let doubled = iter(items).map(do |x| x * 2)

# RIGHT
let doubled = items.map(do |x| x * 2)
let it = items.iter()
```

#### Expression-Level `if` (Does Not Exist)

There is no expression-level `if`/`else`. `if` is always a statement with an
indented block body. It can be on the RHS of `let`/assignment, but the branches
are still indented blocks:

```
# WRONG — no expression-level if
# let x = (if a > b then a else b)

# RIGHT — if/else as statement, result captured by let
let x = if (a > b)
  a
else
  b

# RIGHT — && / || as ad-hoc ternary in expression context
let x = (a > b && a || b)
```

#### Indented Blocks Inside `()`

Indented blocks (the bodies of `if`, `for`, `while`, `def`, multi-line `do`)
are a statement-level construct. They cannot appear inside `()`, `[]`, or `{}`.

```
# WRONG — block inside parentheses
# let result = (for x = items
#   x * 2)

# RIGHT — for at statement level with result
let result = $
  for x = items
    (x * 2)

# RIGHT — for/if elements in a literal (one element after `=>`, no `else`)
let doubled = [for x = items => if x > 0 => x * 2]

# RIGHT — do lambda in expression context (single expression body)
let doubled = items.map(do |x| x * 2)
```

`do` in expression context creates a lambda with an **expression** body (like
Python's `lambda`), not a block. For multi-statement blocks, use `do` at
statement level:

```
# Expression context: single-expression lambda
let f = (do |x| x * 2)

# Statement context: multi-statement block
let f = do |x|
  let y = (x * 2)
  echo "doubled: $y"
  y
```

## Checking Your Work

```bash
dolang --check script.dol            # type-check script and its imports, no execution
dolang --check --fail warning script.dol   # warnings fail too
dolang --check --diagnose lint script.dol  # also show lints (e.g. barewords naming locals)
dolang script.dol args...            # run (args in shell.args)
dolang -m test path/to/tests.dol     # run tests written with the `test` module
dolang -m dodo --list                # tasks in ./dodo.dol (also `dodo`)
dolang -m doze run args...           # run a project's main.dol with lib/ on the path
dolang -m doze check                 # check a project (main.dol + lib/ + test/)
dolang -m doze test                  # run a project's tests with lib/ on the path
dolang -m doze bundle                # check + pack into build/<name>.dolz
dolang -m doze install               # install into the site directory (Unix: plus a shim)
```

- Always run `--check` after writing or editing a script; fix every warning
  unless there is a clear reason not to.
- Diagnostic severities are `lint` < `warning` < `error`. `--diagnose LEVEL`
  shows diagnostics at or above `LEVEL` (default `warning`); `--fail LEVEL`
  fails on them (default `error`; `dolang -m test` defaults to `warning`).
  `doze` and `dolang -m test` take both.
- `echo` writes to **stderr**, not stdout.
- `--module-path PATH` adds module search directories for local imports.
  Module `a.b` is `a/b.dol` or, for a directory module, `a/b/_.dol` (not
  `mod.dol`, which is an ordinary module `a.b.mod`).
- A project (`main.dol`, modules under `lib/`, tests under `test/`, optional
  `doze.toml`) is driven by `doze`: `docs/tooling/index.md` (layout) and
  `docs/tooling/doze.md` (commands).
- Writing and running tests (`#[test]`, fixtures, parametrization, filters):
  `docs/shell/testing.md`.
- Scripts can also be precompiled `.dolc` bytecode or zip script bundles
  (`dolang -m compile bytecode|bundle|check`; `docs/spec/bundles.md`).
- CLI details: `docs/shell/index.md`. Entrypoints `ssh`, `admin`, `wsl`,
  `docker`, `podman` and `libvirt` run a local script elsewhere (elevated, over
  SSH, in a container...) and chain: `dolang -m ssh host -m admin build.dol`.
  The `transfer` entrypoint (`dolang -m transfer get|put|pack|unpack`)
  downloads, uploads and archives, showing progress.

## Reference Map

Read [`reference.md`](./reference.md) for the full map of `docs/language/`,
`docs/types/`, `docs/shell/`, `docs/tooling/`, API stubs under
`dolang-shell-modules/stub/`, bundled modules under
`dolang-shell-modules/lib/`, and real-world examples. Online docs:
<https://dolang-org.github.io/dolang/>.
