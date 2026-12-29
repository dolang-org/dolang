# Do Type Annotations

Annotations document types and have no runtime effect. Full guide (schemas,
quantifiers, implicit `<T`/`>T` parameters, vertical schemas): `docs/types/`
(start at `index.md`).

`@` and a type follow a bound name and precede any default. Write a space on
each side of `@`, except where several annotations share a line: there write
none, so whitespace separates only bindings (`self x@Int y@Int`, but
`self x @ Int`). `->` gives a return type after the parameters (or after the
`do` ending vertical parameters):

```
let count @ Int = 0
def connect :host@Str = "localhost" :port@(Int | nil) = nil
  echo $host
def add a@Int b@Int -> Int
  (a + b)
def build
  :tag @ Str
  ...args @ Str
do -> Array[Str]
  [tag, ...args]
let double = (do |x @ Int| -> Int x * 2)
```

An annotation or return type is a **compact type**: the first whitespace ends
it, even inside `()`. Parenthesize unions and function types: `@Str|Path` is not
a union, but `@(Str | Path)` is. Other forms: `@Dict[Str, Array[Int]]`,
`@Dict[{name: Str, ?port: Int}]`, `@((Int, ?Int) -> Int)`, `@(:a: | :b:)`.
`(Int, Str)` is `Tuple[Int, Str]`, and a form with a keyed item is a `Pack`,
`(name: Str, Int)`. Braces are a schema, never a type: give one to a class, as
in `Dict[{...}]`, or include its items among the arguments, as in
`Record[Int, ...Opts]`.

Type arguments are schema items, so they take quantifiers directly:
`Tuple[*Str]`, `Pack[host: Str, ?port: Int]`, `Record[*Int, **Str]`, and
`Record[...]` for any items. `...X` includes only a schema; for any number of a
type `T`, write `*T`, not `...T`. A type whose schema argument has no default,
such as `Dict` or `Spread`, takes `Dict[K, V]`, `Spread[T]` or a whole schema,
never a quantified item like `Dict[**Int]`.

`[]` directly after a `def` or `class` name declares type binders, with optional
bounds and defaults (`T @ Bound = Default`):

```
def first[T] items @ Array[T] -> T
  items[0]
class Registry[V]: Table[Sym, V]
pub @let Pair[T] = Tuple[T, T]
```

`@[]` declares binders for a function type, `@(@[T] (T) -> T)`, and directly
after `do` for a block, before its parameters:

```
let id = do @[T] |x @ T| -> T x
```

Checker-only declarations: `@def name` declares a bodiless overload (never
`pub`; it is exported with the implementation). `@class Name` declares a
protocol. `@` before a supertype names a protocol. `@let Name = Type` is a
checker-only alias. `@match Name[T]` declares a schema family: cases of schema
items on one line, each optionally ending in `=> Name[...]`, or runs of `|`
alternatives in vertical layout sharing a required `=> Name[...]` line; `{}` is
a case with no items (`docs/types/families.md`). `@` before an import item, or
`@import`, makes it checker-only. `@check strict` or `@check gradual` at the top
of a file (after any `#!` line and module doc comment, before other
statements) sets how strictly the file is checked; the default is gradual.
Overrides may follow the preset, as in `@check strict undecided: warning`
(`docs/types/strict.md`).

```
@def double x@Int -> Int
@def double x@Str -> Str
pub def double x
  (x + x)
pub @class Shape
  pub def area self -> Int
class Square: @Shape
  pub def area _self
    1
```

A cast takes the whole contents of its parentheses: `(e @ T)` checks `e`
against `T`; `(e !@ T)` asserts `T` unchecked. Neither has a runtime effect. As
a call argument, a cast needs its own parentheses: `f((x @ T))`.

```
let names = ([] @ Array[Str])
let dir = (path.parent !@ Path)
```
