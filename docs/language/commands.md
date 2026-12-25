# Commands

At statement level, Do uses shell-like syntax where most tokens are literal
strings.

## Basic Commands

A command is a function call where the function name is followed by its
arguments, separated by whitespace:

```playground
echo hello world
# prints: hello world
```

The first position (the function to call) is parsed as a [compact
expression](expressions.md#compact-expressions) (covered in the next section),
so `echo` in the above example is looked up as a variable. The remaining tokens
are literal strings.

## Literal Strings

Most punctuation and characters that aren't reserved by the language are
treated as literal strings within command arguments:

```playground
echo https://example.com/path?query=1&other=2
# prints: https://example.com/path?query=1&other=2

echo 1+1
# prints: 1+1 (not 2!)

echo foo.bar.baz
# prints: foo.bar.baz
```

## Substitution

Use `$` to insert variable values (or more complex [compact
expressions](expressions.md#compact-expressions)).

```playground
let name = "Alice"
echo hello $name
# prints: hello Alice
```

The substitutions are *never* split into multiple arguments implicitly.

## Implicit Concatenation

Multiple `$` expressions not separated by whitespace are concatenated as
strings.

```playground
let hello = "hello "
let world = "world"
echo $hello$world
# prints: hello world
```

Each value is converted to its [verbatim](strings.md#string-representations)
form. The checker rejects one that doesn't have it, such as `nil` or an array.
Quote the argument to use the value's `str` form instead:

```
run tool --name=$name     # rejected if `name` may be `nil`
echo "items=$items"
```

## Expression Arguments

Certain argument forms are always treated as expressions.

### Parentheses

```playground
echo (1 + 1)
# prints: 2
```

### Data Structure Literals

```
# Passes an array literal
func [1, 2]
# Passes a dictionary literal
func {"foo": "bar"}
```

### Quoted Strings

```
# Passes a quoted string
func "Hello, world!"
```

### Constants

```
# Passes an integer, bool, nil, and a symbol, respectively
func 1 false nil :symbol:
```

### `do` Blocks

A `do` block passes an anonymous function as an argument (see
[`do` Blocks](functions.md#do-blocks)):

```
items.each do |item| echo $item
```

### Spreads

Prefix a sequence, symbol-keyed collection, or other spreadable value with
`...` to unpack its elements as arguments to the call (see
[Argument Spreading](functions.md#argument-spreading)):

```
let args = ["--verbose", "build"]
run cargo ...args
```

## Key Arguments

Key arguments use `key: value` syntax:

```
Range end: 10
Range start: 1 end: 10 step: 2
```

The value is treated as usual: interpreted as a literal string unless subject
to one of the above exceptions.

The `:key` shorthand passes a variable with the same name as a key argument:

```
let start = 1
let end = 10
Range :start :end
# equivalent to: Range start: $start end: $end
```

## Bare Names and Zero-Argument Calls

A bare name without arguments is always evaluated as a
[compact expression](expressions.md#compact-expressions), not a call. This
applies everywhere: at statement level, in `let`/assignment right-hand sides,
`if`/`while` conditions, `for` iteratees, `bind` scrutinees, and
`return`/`throw` values.

To call a function with no arguments, use `()`:

```
# Calls func with one argument -- this is a command
func arg1

# Evaluates the variable foo -- not a call
foo

# Calls foo with no arguments
foo()
```
