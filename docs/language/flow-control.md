# Flow Control

Do supports conditionals and loops, usually written as indented blocks.

## Conditionals

### `if` / `else`

```playground
let score = 85
if (score >= 90)
  echo A
else if (score >= 80)
  echo B
else
  echo C
```

The condition can be a variable, a compact expression or a command call:

```
if flag
  echo "flag is set"

if func "argument"
  echo success
```

`nil`, `false`, zero, and empty strings and collections count as false;
everything else counts as true.

### Same-Line Bodies

`=>` after a condition puts a single-statement body on the same line. `else`
may take one directly:

```
if (n < 0) => return "negative"
else if (n == 0) => return "zero"
else return "positive"
```

### `if` as a Value

An `if` can be the right-hand side of `let` or an assignment. It gives the
result of the branch that runs, or `nil` if none does:

```playground
#> import test:
#>   - assert_eq
let count = 1
let msg = if (count == 0)
  "empty"
else if (count == 1)
  "one"
else
  "many"
assert_eq $msg one

let value = if false
  1
assert_eq $value nil
```

### Matching Patterns

`if let` runs its body when a value has the shape a
[pattern](patterns.md) describes, with the pattern's names bound:

```playground
let pair = [1, 2]
if let a b = pair
  echo "matched $a $b"
else
  echo "no match"
```

`match` tries a value against several patterns in turn and runs the body of
the first that matches. `_` matches anything:

```playground
#> import test:
#>   - assert_eq
def describe value
  match value
    0 => "zero"
    Int(n) => "int $n"
    _ => "other"

assert_eq (describe 0) zero
assert_eq (describe 7) "int 7"
assert_eq (describe "x") other
```

See [Conditional Matching](patterns.md#conditional-matching) and
[`match`](patterns.md#match) for the full rules.

## Loops

### `while`

```playground
let count = 0
while (count < 5)
  echo $count
  count = (count + 1)
```

`while let` repeats until its pattern fails to match.

### `loop`

`loop` repeats its body until a `break`, `return` or `throw` leaves it:

```playground
let count = 0
loop
  count = (count + 1)
  if (count == 3)
    break
echo $count  # 3
```

Only a `break` reaches the code after a `loop`, so a function that ends in a
`loop` with no `break` can declare a result of [`Never`](std.Never):

```
def serve listener -> std.Never
  loop
    handle (accept listener)
```

### `for`

`for` runs its body once for each item of an array, dict, range or other
iterable:

```playground
for item = [1, 2, 3]
  echo $item

for i = (0..3)
  echo $i
```

Iterating a `Dict` yields `(key, value)` tuples, which a pattern can unpack:

```playground
for k v = {name: "Alice", age: 30}
  echo "$k: $v"
```

`while`, `loop` and `for` take a same-line body after `=>`, as `if` does:

```
for item = items => echo $item
```

## Leaving Early

### `break` and `continue`

`break` exits the innermost loop, and `continue` skips to its next iteration:

```playground
for i = (0..10)
  if (i % 2 == 0)
    continue
  if (i > 7)
    break
  echo $i  # 1, 3, 5, 7
```

Both work from inside a [`do` block](functions.md) in the loop, such as a
fallback passed to `get`:

```
for item = items
  let id = item.get :id: else: do
    continue
  echo "Processing $id"
```

### `return`

`return` leaves the enclosing function early with a value, even from inside a
`do` block:

```playground
#> import test:
#>   - assert_eq
def find_first arr pred
  for item = arr
    if pred $item
      return item
  nil

assert_eq (find_first [1, 2, 3, 4] do |x| (x > 2)) 3
```

A script may also `return` from its top level, but a module may not.

### `throw`

`throw` raises an error, which unwinds the call stack until a `try` catches
it:

```
throw std.ValueError "port out of range: $port"
```

See [Error Handling](error-handling.md) for raising and catching errors.
