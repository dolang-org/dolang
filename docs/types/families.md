# Schema Families

A schema family allows a function to relate a type (say, a return type) to the
form of arguments with which it's called. It is defined with one or more
*parameters* and a set of *cases*, each a schema form which determines the
parameters when it matches.

## Declaring a Family

`@match` declares a family at the top level of a file. Like an
[alias](aliases.md), it has no runtime binding and may be exported. Each case
is a schema whose shape and item types determine the family's type parameters. A
single-line case holds schema items (keyed or positional) and may end with `=>`
followed by its *result*: the family with its parameters filled in for that
case.

```
@match FieldSchema[T]
  kind: :FLAG: ?help: Str => FieldSchema[Bool]
  | @[P]
    kind: :OPT:
    parse: (Str -> P)
    ?help: Str
  | @[P]
    kind: :ARG:
    parse: (Str -> P)
  => FieldSchema[P]
  | @[D]
    kind: :OPT:
    ?default: D
    ?help: Str
  => FieldSchema[Str | D]
```

A case too long for one line starts with `|` and holds items in [vertical
layout](schemas.md#vertical-layout). Further `|` lines add alternatives to it,
and a `=>` line at the indentation of the `|` ends them with the result they
share. Each alternative is a case of its own with that result, so the
`FieldSchema` declaration above has four cases.

`@[...]` at the start of a case or alternative declares binders for it alone.
They stand for the parts of a matching schema that the result uses, which must
be well-formed under the binders of each alternative. A case's binder can't have
a default.

A case without a result gives the family applied to its own parameters, which
the case's items may reference. `{}` is a case with no items:

```
@match Wrapped[T]
  value: T
  @[E] items: Array[E] => Wrapped[Array[E]]
  {} => Wrapped[nil]
```

A comment block above a case or `|` documents it, and one above an item
documents the item.

## Matching a Schema

A family applied to arguments, such as `FieldSchema[Int]`, is a schema. It goes
where a schema does: as a class's schema argument or a binder's bound.

```
@let Field[T] = BaseDict[FieldSchema[T]]
```

A schema fits `FieldSchema[T]` if it fits exactly one case, and that case's
result gives `T`. A schema that fits no case does not fit the family.

```
def read[*K @ Sym, *T] **fields @ {...(K): Field[T]} -> Struct[...(K): T]
  (parse_fields(fields) !@ Struct[...(K): T])

let opts = read
  verbose:
    kind: :FLAG:
    help: "Print more."
  port:
    kind: :OPT:
    parse: do |text| text.len
  host:
    kind: :OPT:
  user:
    kind: :OPT:
    default: nil
```

Here `opts.verbose` is `Bool`, `opts.port` is `Int`, `opts.host` is `Str`, and
`opts.user` is `(Str | nil)`. A case's binder that the schema leaves
unconstrained is `Never`, so the absent `default:` of `host` adds nothing to its
type. The chosen case also gives types to the items being matched: `text` is
`Str` without an annotation.

## Telling Cases Apart

Cases are distinguished by their shape and item types. No schema may fit two
cases of the same family, so a declaration is an error unless every pair of
cases differs in at least one of these ways:

- One requires a key that the other can't have, as the second case of
  `FieldSchema` requires `parse:`.
- They take different numbers of positional items.
- An item under the same key, or at the same position among the leading
  required positional items, has types that share no value: different
  constants, as `kind:` has, or [disjoint](classes.md#disjoint-classes)
  classes such as `Int` and `Str`.

Only types or constants that can be distinguished at runtime by type or
equality tests count. For example, all function types are `Func` at runtime
and can't be distinguished even if their parameters or return types differ.
`Array[Int]` and `Array[Str]` likewise can't distinguish schema family cases.

```
@match Parsed[T]
  parse: (Str -> Int) => Parsed[Int]
  parse: (Str -> Str) => Parsed[Str]   # error: cases 1 and 2 of `Parsed` overlap
```

A case that no schema could fit, such as one requiring an item of type `Never`,
is also an error.

## Inductive Families

A case consisting of positional items may include its own family as its last
item, which is presently the only supported form of inductive definition. A
schema fits the case if its leading items fit the items before the inclusion
and the rest of it fits the family again, so the family describes a sequence of
any length:

```
@match Chain[I, R]
  (I -> R)
  @[M] (I -> M) ...Chain[M, R]
```

A list of functions fits `Chain[I, R]` if each takes what the one before it
returns: the first takes `I` and the last returns `R`. A function can take such
a list as a rest parameter:

```
def chain[I, R] x@I *fs@Chain[I, R] -> R
  ...

let n = chain 1 (do |x| x + 1) (do |x| "$x") (do |s| s.len)
```

Here `n` is `Int`. Each block's parameter gets its type from the function
before it, so the second `x` is `Int` and `s` is `Str`.

In the body, each item of `fs` reads as `Never -> Value`, whether it is
iterated, indexed or unpacked: a function, with nothing known of what it takes
or returns. Cast an item to call it:

```
def chain[I, R] x@I *fs@Chain[I, R] -> R
  let v @ Value = x
  for f = fs
    v = (f !@ (Value -> Value)) $v
  (v !@ R)
```

An item of the list may be optional or repeated, as an `if` or `for` among
vertical arguments gives. The list must then fit with the item absent as well
as present, so the function after it takes what either gives:

```
let m = chain 1
  do |x| (x + 1)
  if verbose
    do |x| "$x"
  do |v| [v]
```

Here `v` is `Int | Str`. A repeated function may follow itself, so it must
take what it returns. A list that may have no items fits no case of `Chain`.

Optional and repeated items are checked only against a family of `Chain`'s
form: one case of a single item, and one of a single item followed by the
inclusion. A binder that this case replaces, as it does `I` with `M`, must be
contravariant, as a parameter's type is.

The cases of such a family have only positional items, and the inclusion is
written in the case itself, after its other items. Two cases must still
[differ](#telling-cases-apart) whichever case the inclusion stands
for, and the arguments it is given don't count. `Chain`'s cases differ in
length: one item, and two or more.

A family needs a case that doesn't include it. Without one no schema fits, as
each would go on without end, and every case is an error.

## Family Applications

Fitting a case is the only way to produce a family application. The checker
never chooses a case for a value typed with one, whatever the family is applied
to:

- `FieldSchema[A]` fits `FieldSchema[B]` according to the family's
  [variance](checking.md#generic-variance), which the checker infers from how
  each case's result uses its binders.
- An item read from a `Field[T]`, by index or by iteration, may be any case's:
  `field[:kind:]` is `:FLAG: | :OPT: | :ARG:`. A case without the item adds
  nothing. A case's binder reads as `Value` in a result and `Never` in a
  parameter, so `field[:parse:]` is `Str -> Value`. The implementation of a
  function such as `read` tests what it reads and
  [casts](annotations.md#casts) where the type depends on the case.
- An item has no type the checker can determine if the family
  [includes itself](#inductive-families), or if a
  case's item is invariant in one of its binders, as `Array[P]` is.
