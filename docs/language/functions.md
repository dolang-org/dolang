# Functions

Do supports named functions introduced by `def` and anonymous functions
introduced by `do`. Functions are first-class: they can be stored in
variables, passed as arguments and returned. They are also closures: they may
refer to variables in outer lexical scopes.

## `def`

`def` takes the function's name, its parameters, and an indented body. A call
passes arguments as a command does:

```playground
def greet name
  echo "Hello, $name!"

greet Alice
```

A function with no parameters has `()` after its name. `=>` after the
parameters puts a single-statement body on the same line:

```playground
#> import test:
#>   - assert_eq
def hello()
  echo Hello, world!

def double x => (x * 2)

hello()
assert_eq (double 4) 8
```

`pub def` exports a function from a [module](./modules.md).

## Return Values

A function returns the result of its last statement. An `if`, `match` or `try`
gives the result of the branch that ran.

```playground
#> import test:
#>   - assert_eq
def area w h
  (w * h)

assert_eq (area 3 4) 12
```

[`return`](./flow-control.md#return) leaves a function early.

## Parameters

### Key Parameters

`key: name` declares a parameter that a caller passes as the key argument
`key:`, bound to `name` in the body. `:name` is short for `name: name`:

```playground
def create_user :name age: years
  echo "$name is $years"

create_user name: Alice age: 30
```

### Default Values

A parameter with a default may be left out. The default is evaluated on each
call, so `[]` gives a fresh array each time, and it may use earlier parameters:

```playground
#> import test:
#>   - assert_eq
def window start end = (start + 10)
  (start..end)

assert_eq (window 5) (5..15)
assert_eq (window 5 20) (5..20)

def connect :host = "localhost" :port = 8080
  "$host:$port"

assert_eq (connect port: 3000) "localhost:3000"
```

### Rest Parameters

`...rest` collects the arguments no other parameter takes into a
[`Pack`](std.Pack), positional and key arguments alike:

```playground
def log level ...rest
  echo "[$level]" ...rest

log INFO hello world # [INFO] hello world
```

`*` collects only extra positional arguments, into a `Tuple`, and `**` only
extra key arguments, into a `Pack`:

```playground
def run cmd *args **opts
  echo $cmd $args $opts

run ls -l -a color: always # ls ("-l", "-a") (color: "always")
```

Without a rest parameter, an extra argument is an error.

### Argument Spreading

`...` spreads a collection into a call's arguments. Sequential or positional
elements (e.g. from an `Array` or `Pack`) become positional arguments, while
key-value elements (e.g. from a `Dict` or `Pack`) become key arguments. Only
symbol keys may be spread into a call.

```
let args = [1, 2, 3]
func ...args # func 1 2 3

let opts = {name: "Alice", age: 30}
func ...opts # func name: "Alice" age: 30
```

See [Spreading](./data-structures.md#spreading) for what each kind of value
contributes.

### Vertical Parameters

Long parameter lists can instead be laid out vertically in an indented block
after the function name. A dedented `do` ends the block and starts the body:

```playground
#> import test:
#>   - assert_eq
def build
  :from
  :pull = true
  :tag
  ...args
do
  echo "Building $tag from $from" pull=$pull ...args

def label
  :name
  :count = 1
do "$name x$count"

build from: alpine tag: app --no-cache
assert_eq (label(name: "widget")) "widget x1"
```

## `do` Blocks

`do` creates an anonymous function. At statement level, its body is one
statement on the same line or an indented block, and `|...|` lists its
parameters:

```playground
#> import test:
#>   - assert_eq
let greet = do echo hello
greet()

let process = do |x|
  let doubled = (x * 2)
  echo "Result: $doubled"
  doubled

assert_eq (process 3) 6
```

Inside parentheses, a `do` block's body is a single expression, like a lambda in
other languages:

```playground
#> import test:
#>   - assert_eq
let double = (do |x| x * 2)
assert_eq (double 5) 10
```

### Non-Local Flow Control

`return` in a `do` block leaves the enclosing `def`, and `break` and `continue`
act on the enclosing loop:

```playground
#> import test:
#>   - assert_eq
def validate_record record
  for field = [:id:, :name:, :email:]
    record.get $field else: do
      return {valid: false, missing: field}
  {valid: true}

assert_eq (validate_record {id: 1, name: "x"}) {valid: false, missing: :email:}
```

Such a block must be passed directly as an argument to a call, and it must not
attempt to break, continue, or return after that call returns.

## Decorators

Decorators before a `def` wrap or register the function:

```
#[memoize]
def fib n
  if (n < 2)
    n
  else
    (fib(n - 1) + fib(n - 2))
```

See [Decorators](./decorators.md) for syntax, ordering, and examples.
