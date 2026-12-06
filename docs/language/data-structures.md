# Data Structures

Do's collections differ in whether their items are positional, keyed or both,
and in whether they can change:

| Type                         | Items                       | Mutable | Literal     |
| ---------------------------- | --------------------------- | ------- | ----------- |
| [`Array`](#arrays-array)     | Positional                  | Yes     | `[1, 2]`    |
| [`Tuple`](#tuples-tuple)     | Positional                  | No      | `(1, 2)`    |
| [`Dict`](#dictionaries-dict) | Keyed, any key              | Yes     | `{a: 1}`    |
| [`Pack`](#packs-pack)        | Positional and symbol-keyed | No      | `(1, a: 2)` |
| [`Record`](#records-record)  | Positional and symbol-keyed | Yes     | `{1, a: 2}` |
| [`Struct`](#structs-struct)  | Positional and symbol-keyed | Yes     | none        |
| [`Set`](#sets-set)           | Unique values               | Yes     | none        |

## Arrays (`Array`)

Arrays are ordered, mutable sequences of values.

### Literals

Inline with brackets:

```playground
#> import test:
#>   - assert_eq
let arr = [1, 2, 3]
let mixed = [1, "hello", true, nil]
assert_eq $arr[0] 1
assert_eq $mixed.len 4
```

`...` splices another collection or an iterator into the literal; see
[Spreading](#spreading):

```playground
#> import test:
#>   - assert_eq
let extras = [4, 5, 6]
let all = [1, 2, 3, ...extras]
assert_eq $all [1, 2, 3, 4, 5, 6]
```

See the [Array API](std.Array) for methods.

## Tuples (`Tuple`)

Tuples are immutable, ordered sequences of values.

Comma-separated items within parentheses construct a tuple. A single item needs
a trailing comma to distinguish it from mere grouping:

```playground
#> import test:
#>   - assert_eq
let tup = (1, "two", true)
assert_eq $tup[1] two
let empty = ()
let single = (1,)
assert_eq $empty.len 0
assert_eq $single.len 1
```

The `Tuple` type object builds a tuple from an iterable:

```playground
#> import test:
#>   - assert_eq
let tup = Tuple [1, 2, 3]
assert_eq $tup (1, 2, 3)
```

See the [Tuple API](std.Tuple) for details.

## Dictionaries (`Dict`)

Dictionaries are mutable mappings from keys to values. They keep their entries
in insertion order, and a key may have more than one value.

### Keys

A bare key in a dict literal is a symbol. A quoted string, a number, a
parenthesized expression or a `$` variable is evaluated as the key instead:

```playground
#> import test:
#>   - assert_eq
let field = "id"
let d = {name: "Alice", "full name": "Alice Smith", 42: "answer", $field: 7}
assert_eq $d[:name:] Alice
assert_eq $d["full name"] "Alice Smith"
assert_eq $d[42] answer
assert_eq $d["id"] 7
```

Every item of a dict has a key. A brace literal with a positional item makes a
[record](#records-record) instead.

### Multi-Map Semantics

Since a key can have several values:

- **Construction** keeps every value of a duplicate key in a literal or spread:

    ```playground
    #> import test:
    #>   - assert_eq
    let d = {...{a: 1}, ...{a: 2}}
    assert_eq $d {a: 1, a: 2}
    ```

- **Indexing** (`d[key]`) returns the key's latest value.

- **Assignment** (`d[key] = value`) replaces all of the key's values.

- **`insert`** adds another value, and **`get`** and **`pop`** take an optional
  index to select a value associated with a key.

See the [Dict API](std.Dict) for details.

## Packs (`Pack`)

A `Pack` is an immutable sequence of positional items and symbol-keyed items,
like a tuple with keys. Parentheses make a `Pack` rather than a tuple when at
least one item has a key. Index a `Pack` by symbol or by position. A position
counts only positional items, skipping keyed ones, and a negative position
counts from the end:

```playground
#> import test:
#>   - assert_eq
let name = "Alice"
let r = (:name, age: 30)
let mixed = (1, tag: "x", 2)
assert_eq $r[:name:] Alice
assert_eq $mixed[1] 2
```

The `pack` function builds a `Pack` from its arguments:

```playground
#> import test:
#>   - assert_eq
let r = pack name: Alice age: 30
assert_eq $r (name: "Alice", age: 30)
```

A key may repeat, and indexing finds its latest value. Iterating a `Pack`
yields `(key, value)` tuples in order, with a positional item's position as its
key: `(1, a: 2, 3)` yields `(0, 1)`, `(:a:, 2)` and `(1, 3)`.

`with` replaces or adds keys and `without` removes them, each returning a new
`Pack`:

```
let updated = r.with status: ready
let cleaned = updated.without :status:
```

See the [Pack API](std.Pack) for details.

## Records (`Record`)

A `Record` is the mutable counterpart of a `Pack`, as an array is of a tuple. A
brace literal with positional items makes one, as does a vertical data block
with both dash items and keys:

```playground
#> import test:
#>   - assert_eq
let r = {1, 2, tag: "x"}
r.push 3
r[:tag:] = "y"
assert_eq $r {1, 2, tag: "y", 3}

let task = $
  - build
  help: compile the sources
assert_eq $task {"build", help: "compile the sources"}
```

The `record` function builds a record from its arguments, and `Record` from
one spreadable source:

```playground
#> import test:
#>   - assert_eq
assert_eq (record 1 2 tag: "x") {1, 2, tag: "x"}
assert_eq (Record $ (1, tag: "x")) {1, tag: "x"}
```

A spread alone doesn't make a record, so `{...source}` is still a dict, which
raises an error if `source` has positional items. Use `Record $source` for
those.

A record literal's keys must be written as symbols. Spread a dict to add a
computed key:

```playground
#> import test:
#>   - assert_eq
let key = :tag:
let r = {1, ...{$key: "x"}}
assert_eq $r {1, tag: "x"}
```

An integer index selects a positional item and a symbol selects a key.
Positional items behave like an array's: `insert` and `pop` shift the items
after the one they add or remove, and `push` appends:

```playground
#> import test:
#>   - assert_eq
let r = {"a", "b", "c"}
r.insert 0 z
assert_eq (r.pop -1) c
assert_eq $r[0] z
```

Keys follow a dict's [multi-map rules](#multi-map-semantics).

Iterating a record yields `(index, value)` for each positional item and
`(key, value)` for each keyed item, in the order they were added. Equality
compares items in that order too, so the same items added in a different order
are unequal.

See the [Record API](std.Record) for details.

## Structs (`Struct`)

A `Struct` is like a record whose keys are fields. It has no methods of its
own, so a name reads or writes the item it keys:

```playground
let s = struct host: localhost port: 22
s.port = 2222
s.user = "root"
echo $s.host # localhost
```

Reading a name with no item raises [FieldError](std.FieldError). Assigning one
adds an item at the end. A key appears at most once.

The `struct` function builds a struct from its arguments, and `Struct` from one
spreadable source:

```playground
#> import test:
#>   - assert_eq
let s = Struct {host: "localhost", port: 22}
assert_eq $s.port 22
```

Since every plain name is an item, operations take the struct as an argument
to a class method instead:

```
let port = Struct.get $s :port: default: 22
if (Struct.contains s :user:)
  echo $s.user
```

An annotation tells the type checker which names a struct has:

```playground
def connect target @ Struct[host: Str, port: Int, ?user: Str]
  echo "$(target.host):$(target.port)"

connect $ struct host: localhost port: 22
```

See the [Struct API](std.Struct) for details.

## Sets (`Set`)

Sets are ordered, mutable collections that hold each value at most once. There
is no set literal; the `Set` type object builds one from any iterable:

```playground
#> import test:
#>   - assert_eq
let empty = Set()
let s = Set [3, 1, 2, 1]
assert_eq $empty.len 0
assert_eq [...s] [3, 1, 2]
```

Iteration follows insertion order. Adding a value already present leaves it
where it is.

See the [Set API](std.Set) for methods such as `add`, `contains`,
`union`, and `diff`.

## Comprehensions

In a literal, or in a call's parenthesized arguments, `for` and `if` elements
generate items, as they do in
[vertical layout](vertical-layout.md#for-in-vertical-layout):

```playground
#> import test:
#>   - assert_eq
let xs = [1, -2, 3]
assert_eq [for x = xs => x * 2] [2, -4, 6]
assert_eq [for x = xs => if x > 0 => x] [1, 3]
assert_eq [for x = [1, "a"] => if let Int(n) = x => n] [1]
```

`=>` is followed by exactly one element, which can be another `for` or `if`, a
spread, or a key item. The element ends at the next `,`, so later items are
outside it:

```playground
#> import test:
#>   - assert_eq
let verbose = true
assert_eq [for x = [1, 2] => for y = [10] => x + y, 0] [11, 12, 0]
assert_eq [for d = [[1, 2], [3]] => ...d] [1, 2, 3]
assert_eq ["build", if verbose => "-v", "src"] ["build", "-v", "src"]
```

The literal's kind depends on the items `for` and `if` generate: parentheses
make a tuple, or a `Pack` if a key appears among the items, and braces with a
positional item make a record. A bare key is a symbol, so a dict comprehension
over other keys parenthesizes its key:

```playground
#> import test:
#>   - assert_eq
let src = {a: 1, b: 2}
assert_eq {for k v = src => (k): v * 10} {a: 10, b: 20}
assert_eq (type((for x = [1, 2] => x))) $Tuple
```

An `if` element takes no `else`: in `if a => if b => x else y`, the `else`
could belong to either `if`. Use `&&` and `||` for a conditional value.

## Spreading

`...` spreads a value into a literal or into a call's arguments. What it
contributes depends on both the value and the context:

| Context                     | Spread input                          | Behavior                                                        |
| --------------------------- | ------------------------------------- | --------------------------------------------------------------- |
| Arguments, `Pack` or record | Array, tuple, set, [`Iter`](std.Iter) | Positional items, including pair elements                       |
| Arguments, `Pack` or record | `Pack`, record, struct                | Positional items stay positional, symbol keys are key arguments |
| Arguments, `Pack` or record | Dict                                  | Symbol keys are key arguments; another key raises an error      |
| Array or tuple              | Array, tuple, set, [`Iter`](std.Iter) | Positional elements                                             |
| Array or tuple              | `Pack`, record, struct                | Positional elements; a keyed entry raises an error              |
| Array or tuple              | Dict                                  | Raises an error, since every entry is keyed                     |
| Dict                        | Array, tuple, set, [`Iter`](std.Iter) | Raises an error, since every element is positional              |
| Dict                        | Dict, `Pack`, record, struct          | Keyed entries; a positional item raises an error                |
| Any                         | `kv()` adapter                        | Keyed entries; arrays and tuples reject them                    |

Spread a dict directly to keep its keys, duplicates and order:

```playground
#> import test:
#>   - assert_eq
let base = {name: "Alice"}
let extended = {...base, age: 30}
assert_eq $extended {name: "Alice", age: 30}
```

Spreading any `Iter`, including a dict's or `Pack`'s pair iterator, gives its
elements positionally:

```playground
#> import test:
#>   - assert_eq
let d = {a: 1, b: 2}
assert_eq [...d.iter()] [(:a:, 1), (:b:, 2)]
```

To spread an iterable of pairs as keyed entries, call `kv()` on it:

```playground
#> import test:
#>   - assert_eq
let entries = [("x", 1), ("y", 2)]
let dict = {...entries.kv()}
assert_eq $dict {"x": 1, "y": 2}
```

The `kv()` adapter can only be spread, not iterated.

An `Iterable` without spread support must first be converted to an iterator
with `iter()`.
