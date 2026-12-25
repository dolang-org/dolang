# Schemas

A schema is not itself a type, but a description of positional and keyed items
and their types which can parameterize a type, describe an argument pack, etc.
Schemas are closed: they admit only the items they list, unless a
[quantifier](#quantifiers) or an [open item](#open-items) admits more.

```
let options @ Dict[{name: Str, ?port: Int}] = {name: "db"}
```

A schema may appear:

- As the argument for a schema parameter, as in `Dict[{name: Str}]`
- [Included](#inclusions) in another schema, or among [type
  arguments](#type-arguments), as in `Record[Int, ...Colors]`
- As a binder's bound, as in `S @ {...}`
- As the body of a type alias, as in `@let Colors = {?fg: Color, ?bg: Color}`
- As the annotation of a [rest binding](./annotations.md#rest-bindings), or the
  parameter list of a [function type](./functions.md)

Each item is an element, optionally preceded by a quantifier saying how many of
that element the schema admits:

| Element  | Is                                           |
| -------- | -------------------------------------------- |
| `T`      | A positional item                            |
| `key: T` | A keyed item                                 |
| `(K): T` | A keyed item whose keys have type `K`        |
| `**V`    | Any number of keyed items of type `V`        |

## Positional Items

A type alone is a positional item:

```
let pair @ Record[...{Str, Int}] = {"a", 1}
```

## Keyed Items

`key: T` is a keyed item. Bare keys are literal symbols; a key given as a type
describes the keys it admits, and a name must be parenthesized so that it is not
taken for a symbol.

```
let headers @ Dict[{host: Str, "x-custom": Str}] = {}
let codes @ Dict[{(Tuple[Int, Int]): Str}] = {}
```

## Inclusions

The quantifier `...` before a positional element includes the items of the
schema `S` in `...S`:

```
@let Colors = {?fg: Color, ?bg: Color}
let style @ Dict[{?width: Int, ...Colors}] = {}
```

`...` before a type that references one or more
[schema binders](./generics.md#schema-binders) maps that type element-by-element
over their items, just like a
[rest binding's annotation](./annotations.md#rest-bindings). Each binder stands
for one item at a time, preserving its key and quantifier; when multiple schema
binders appear together, they are zipped item-for-item. Here the result holds a
`Box` for each argument:

```
def boxes[*Ts] *values @ ...Ts -> Tuple[...Box[Ts]]
  ...
```

A type that names no schema is an error.

A keyed inclusion `...(K): V` maps its key as well, keying each resulting item
by the key's type. Here `K` captures the arguments' keys, so calling
`parse verbose: a count: b` binds `K` to `:verbose:` and `:count:`. Bounding
`K` by `Sym` ensures every key is a symbol, as `...` rests and `Struct`
require:

```
def parse[*K @ Sym, *V] ...specs @ {...(K): Spec[V]} -> Struct[...(K): V]
  ...
```

Inside the function body, each item is read using its schema binders' bounds:
iterating `specs` yields each key as a `Sym` and each value as a `Spec[Value]`.
A binder that appears only in contravariant (input) positions, such as a
function parameter, reads as `Never`. If a binder appears in an invariant
position, such as `Array[V]`, the checker cannot determine the item's type —
use a [cast](./annotations.md#casts) there.

## Quantifiers

A quantifier before an item says how many of the element the schema admits.
Without one it admits exactly one:

| Quantifier | Admits                                                |
| ---------- | ----------------------------------------------------- |
| `?`        | Zero or one                                           |
| `*`        | Zero or more                                          |
| `...`      | The items of a schema, as an [inclusion](#inclusions) |

An item takes at most one quantifier, so `?` cannot also repeat and an
inclusion cannot be repeated. `**V` is shorthand for `*(Value): V`, a repeat of
any key, and takes no quantifier.

```
let options @ Dict[{name: Str, ?port: Int}] = {name: "db"}
let headers @ Dict[{*(Str): Str}] = {}
let cookies @ Dict[{*set_cookie: Str}] = {}
let flags @ Dict[{**Bool}] = {}
```

Since a `Dict` is a multi-map, a quantifier gives a literal key an exact
multiplicity: `key: V` admits one, `?key: V` at most one, and `*key: V` any
number. A key type counts the same way: `(Str): V` admits exactly one item with
a `Str` key, and `?(Str): V` at most one.

## Open Items

`...` alone admits any further item, and is shorthand for `*, **`. `*` and `**`
alone admit any further item of their own kind:

| Item  | Admits                       |
| ----- | ---------------------------- |
| `...` | Any further items            |
| `*`   | Any further positional items |
| `**`  | Any further keyed items      |

```
let anything @ Spread[{...}] = {}
let positional @ Tuple[...{Str, *}] = ("a", 1)
```

## Keys by Delimiter

The delimiter a list is written in decides the keys of `**V`, `**`, and `...`.
In a schema's braces they admit any key. In parentheses, the parameters of a
[function type](./functions.md) or a [tuple or `Pack`
type](./syntax.md#tuples-and-packs), and in the brackets of [type
arguments](#type-arguments), they admit only symbols. Write `*(Sym): V` in a
schema for symbol keys alone:

```
let counts @ Dict[{**Int}] = {"a": 1, b: 2}
let named @ Dict[{*(Sym): Int}] = {b: 2}
let options @ (**Int) = (b: 2)
```

An alias keeps the meaning of where it is written. Including `@let Counts =
{**Int}` in a function type's parameters, as in `((...Counts) -> nil)`, is an
error, because its keys need not be symbols.

## Type Arguments

[Type arguments](./syntax.md#type-arguments) are the items of a schema, so they
take quantifiers, and `...S` includes the schema `S`. A type alone fills the
next positional binder, and `key: T` the key binder of its name. Any other item,
such as `*Str` or `?port: Int`, goes to the variadic binder:

```
let row @ Tuple[*Str] = Tuple ["id", "name"]
let conn @ Pack[host: Str, ?port: Int] = (host: "db")
let any @ Record[...] = {1, a: 2}
```

An inclusion's items are types, never schemas, so an inclusion can't fill a
schema binder. A type with a schema binder that has no default, such as `Dict`,
takes an inclusion only when another argument fills that binder: by key, or by
position before the inclusion.

## Types as Schema Arguments

A type whose only positional parameter is a schema, such as `Dict` or `Spread`,
also accepts types in its place. Any other parameters must be key
parameters, which are passed by name as usual:

| Shorthand    | Stands for        |
| ------------ | ----------------- |
| `Spread[T]`  | `Spread[{*T}]`    |
| `Dict[K, V]` | `Dict[{*(K): V}]` |

The shorthand stands for the schema, so such a type takes no quantified item,
such as `*T` or `**V`, as an argument. An argument that is already a schema,
including a binder bounded by one, is passed as is:

```
let headers @ Dict[Str, Str] = {}
class Table[S @ {...}]
  pub field rows @ Dict[S] = {}
```

## Computing Types from Schemas

[Projections](./standard.md#projections) such as [`Keys`](std.Keys),
[`Values`](std.Values), and [`IndexItem`](std.IndexItem) compute types from a
schema:

```
@import std:
  - Keys
  - Values
  - IndexItem

@let Person = {name: Str, age: Int}
@let PersonKey = Keys[Person]
@let PersonValue = Values[Person]
@let NameValue = IndexItem[Person, :name:]
```

Here `PersonKey` is `(:name: | :age:)`, `PersonValue` is `(Str | Int)`, and
`NameValue` is `Str`.

## Vertical Layout

`$` followed by an indented body writes a schema in vertical layout, as in an
[alias](./aliases.md). Positional items may be bin-packed on an undashed line. A
dash introduces one positional item, and a keyed line introduces one keyed item.
Quantifiers and inclusions have the same meaning as in `{}`.

```
@let Arguments = $
  Str Int
  - (Path | nil)
  ?verbose: Bool
  ...Options
```

If the first item starts with `|`, the body instead defines a union. Every
alternative starts with `|` and contains one type.

```
@let Json = $
  | Scalar
  | Array[Json]
  | Dict[Str, Json]
```

`Type $` applies a vertical schema as one type argument. If the type already
has arguments in `[]`, the schema is appended to them. `Type ...$` instead
includes the schema among type arguments, as `Type[...{...}]` does.

```
@let Pair = Tuple ...$
  Str Int

@let Config = Dict $
  host: Str
  ?port: Int
  credentials:
    | nil
    | Dict $
        user: Str
        token: Str
```

An indented value under a key defines a union without another `$`. Its first
`|` must be on an indented line. A union may also start directly after a dash:

```
@let Input = $
  - | Str
    | Bin
  ?encoding: Str
```

The first token after `-` or `|` establishes an implicit indentation level,
as it does in vertical arguments or data literals.

The cases of a [schema family](./families.md) are written in the same layout.
