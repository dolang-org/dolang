# Expressions

Do has three expression contexts: full expressions (inside delimiters), compact
expressions (after `$`), and string interpolation (inside string literals).

## Full Expressions

Within parentheses `()`, brackets `[]`, and braces `{}`, Do uses C-like syntax
where operators are available and a line break is like any other space:

```playground
let result = (1 + 2 * 3)     # 7
let arr = [1, 2, 3]
let dict = {name: "Alice", age: 30}
echo $result $arr $dict
```

Full expressions support:

- Arithmetic operators: `+`, `-` (including unary negation), `*`, `/`, `//`, `%`
- Comparison operators: `==`, `!=`, `<`, `<=`, `>`, `>=`
- Logical operators: `&&`, `||`, `!`
- Bitwise operators: `&`, `|`, `^`, `~`, `<<`, `>>`
- Range expressions: `a..b`, `..b`, `a..`, `..`
- Function calls:
    - Juxtaposition: `echo "hello" "world"`
    - C-style: `echo("hello", "world")`, `func()`
- Indexing: `arr[0]`, `dict["key"]`
- Field access: `obj.field`
- Tuple literals: `(1, 2)`, `(x,)`, `()`
- Pack literals: `(name: "Alice", age: 30)`
- Casts: `(value @ Type)`, `(value !@ Type)` (see
  [Casts](../types/annotations.md#casts))

Parentheses around a single item with no trailing comma only group it. With a
comma, several items, or none, they make a tuple, or a `Pack` if any item has a
static key. See [Tuples](data-structures.md#tuples-tuple) and
[Packs](data-structures.md#packs-pack).

Full expressions can span multiple lines:

```
let value = (
  some_long_computation(x, y) +
  another_value * factor
)
```

### Spacing

Since a space can separate a function from its arguments, spacing decides what
some tokens mean after a value:

| Token     | No space before            | Space before                                    |
| --------- | -------------------------- | ----------------------------------------------- |
| `(`, `[`  | Calls or indexes the value | Starts an argument                              |
| `-`, `..` | Binary operator            | Starts an argument, unless a space also follows |
| `!`, `~`  | Starts an argument         | Starts an argument                              |

```playground
def f ...args => str $args
let a = 5
let xs = [10, 20]
echo (f xs[0]) (f xs [0])     # (10,) ([10, 20], [0])
echo (f(1, 2)) (f (1, 2))     # (1, 2) ((1, 2),)
echo (a-1) (a - 1) (f a -1)   # 4 4 (5, -1)
```

Other spacing makes no difference. In particular, it doesn't change an
operator's precedence: `(f a+1)` adds 1 to the result of `f a`, and gives a
warning.

### Operator Precedence

From lowest to highest:

1. `$` (low-precedence call)
2. `||`
3. `&&`
4. `==`, `!=`, `<`, `<=`, `>`, `>=`
5. Range: `a..b`, `..b`, `a..`, `..`
6. `|`
7. `^`
8. `&`
9. `<<`, `>>`
10. `+`, `-`
11. `*`, `/`, `//`, `%`
12. Juxtaposed call: `f a b`
13. Unary `-`, `!`, `~`
14. C-style call, index, field access

A prefix operator applies to a juxtaposed call's callee or argument, not the
whole call, so negate a call's result with `(!f(x))` rather than `(!f x)`.

A cast (`@` or `!@` followed by a type) comes last in its parentheses and
applies to everything before it.

### Ternary-Style Expressions

There is no dedicated ternary operator, but `&&` and `||` short-circuit and
return their operands (as in Lua or Python), so you can write:

```
let label = (condition && "yes" || "no")
```

### Range Expressions

`..` constructs a [`Range`](std.Range) value.

```playground
#> import test:
#>   - assert_eq
let bounded = (1..5)
let from_start = ..5
let to_end = (1..)
let all = ..
assert_eq [...bounded] [1, 2, 3, 4]
assert_eq [...from_start] [0, 1, 2, 3, 4]
echo $to_end $all
```

`a..b` is half-open: it includes `a` and excludes `b`.

Open-ended forms are primarily used for slicing:

```playground
#> import test:
#>   - assert_eq
let arr = [0, 1, 2, 3]
assert_eq $arr[1..3] [1, 2]
assert_eq $arr[..2] [0, 1]
assert_eq $arr[2..] [2, 3]
assert_eq $arr[..] [0, 1, 2, 3]
```

Ranges are iterable. A missing start counts from 0, and `a..` and `..` are
unbounded.

Iteration counts up by 1 unless [`by`](std.Range.by) gives a step:
`(0..10).by 3` yields 0, 3, 6, 9. A range whose end lies on the wrong side of
its start is empty, so `5..1` has no values. Count down with a negative step:
`(5..1).by -1` yields 5, 4, 3, 2.

## Compact Expressions

The `$` prefix introduces a compact expression at statement level. It supports:

- Variable access: `$name`
- Field access: `$person.name`
- Indexing: `$arr[0]`
- C-style calls: `$func(arg1, arg2)`
- Chaining: `$obj.method(arg).field[0]`
- Unary prefix operators: `$!flag`, `$-n`, `$~mask`, `$..end`

```playground
let person = {name: "Alice", age: 30}
echo $person.len
echo $person[:age:]
echo $str(person[:age:])
```

Binary operators, `..` among them, end a compact expression. After `$`, the
rest of the argument is text, so `$base..$head` is a string such as `v1..v2`,
as `git log` expects. Parenthesize a range with a start: `$(start..end)`, or
`for i = (0..n)`.

### Implicit

Some special statement forms expect compact expressions without `$` to avoid
needing to write it in those cases:

- The command receiver (first position of a statement-level call)
- The right-hand side of a `let` or assignment
- The condition of an `if` or `while`
- The iteratee of a `for`
- The scrutinee of a `bind`
- The value of `return` or `throw`

Using `$` in these positions is a syntax error.

## `$` as Low-Precedence Call

The `$` operator serves as a low-precedence, right-associative function call
operator. Everything to the right of `$` is passed as an argument:

```playground
# These are equivalent:
echo (type (str (Range 10)))
echo $ type $ str $ Range 10
```

This works in both statement and expression contexts:

```playground
#> import test:
#>   - assert_eq
let ty = (type $ str $ Range 10)
assert_eq $ty $Str
```

## String Interpolation

Quoted strings, here strings, and binary strings interpolate values with `$`,
using a syntax of their own that is narrower than a compact expression. See
[Strings](strings.md#interpolation).
