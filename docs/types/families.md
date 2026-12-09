# Schema Families

A schema family relates the shape of a schema to types. It lists *cases*, each a
schema, and a schema that fits one of them gives the family's arguments. A
function can then derive part of its signature from the keys and constants a
caller writes, as an option parser derives each option's type from its
specification.

## Declaring a Family

`@match` declares a family at the top level of a file. Like an
[alias](./aliases.md), it has no runtime binding, may declare
[binders](./generics.md), and may be exported. Each case starts with `|` and
holds schema items in [vertical layout](./schemas.md#vertical-layout). A `=>`
line at the indentation of the `|` ends the case with its *result*, the family
applied to what the case gives.

```
@match FieldSchema[T]
  | kind: :FLAG:
    ?help: Str
  => FieldSchema[Bool]
  | @[P]
    kind: :OPT:
    parse: (Str -> P)
    ?help: Str
  => FieldSchema[P]
  | @[D]
    kind: :OPT:
    ?default: D
    ?help: Str
  => FieldSchema[Str | D]
```

`@[...]` directly after the `|` declares binders for that case alone. They stand
for the parts of a matching schema that the result uses. A case's binder can't
have a default.

A case without a result gives the family applied to its own binders, which the
case's items may then use:

```
@match Wrapped[T]
  | value: T
  | @[E]
    items: Array[E]
  => Wrapped[Array[E]]
```

A comment block above a `|` documents the case, and one above an item documents
the item.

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

A case is chosen by its keys and by the items that tell it from another case,
such as `kind:` here. The schema's other items are then checked against the
chosen case, as is the application the case gives against the one expected:
`help: 3` beside `kind: :FLAG:` is an error in `help`, not a schema without a
case.

The items that choose a case must be known where the schema is matched. Write
them in the argument itself: a dictionary bound to a variable first has already
[decayed](./checking.md#literal-decay), so its `kind:` is only a `Sym`. An item
whose type is unknown may fit any case, and the arguments it would give are
unknown too.

## Telling Cases Apart

No schema may fit two cases of a family, so a declaration is an error unless
each two of its cases differ in at least one of these ways:

- One requires a key that the other can't have, as the second case of
  `FieldSchema` requires `parse:`.
- They take different numbers of positional items.
- An item under the same key, or at the same position among the leading
  required positional items, has types that share no value: different
  constants, as `kind:` has, or [disjoint](./classes.md#disjoint-classes)
  classes such as `Int` and `Str`.

Only what a value shows at runtime counts. Function types never differ this
way, nor do a class's type arguments: an empty array is an `Array[Int]` and an
`Array[Str]`. A binder stands for any type, so it differs from nothing.

```
@match Parsed[T]
  | parse: (Str -> Int)
  => Parsed[Int]
  | parse: (Str -> Str)   # error: cases 1 and 2 of `Parsed` overlap
  => Parsed[Str]
```

A case that no schema fits, such as one requiring an item of type `Never`, is
also an error.

## Including the Family

A case may include its own family as its last item. A schema fits the case if
its leading items fit the items before the inclusion and the rest of it fits
the family again, so the family describes a sequence of any length:

```
@match Chain[I, R]
  | - ((I) -> R)
  | @[M]
    - ((I) -> M)
    ...Chain[M, R]
```

A list of functions fits `Chain[I, R]` if each takes what the one before it
returns: the first takes `I` and the last returns `R`. A function can take such
a list as its rest:

```
def chain[I, R] x@I *fs@Chain[I, R] -> R
  ...

let n = chain 1 (do |x| x + 1) (do |x| "$x") (do |s| s.len)
```

Here `n` is `Int`. Each block's parameter gets its type from the function
before it, so the second `x` is `Int` and `s` is `Str`.

An item of the list may be optional or repeated, as an `if` or `for` among
vertical arguments gives. The list must then fit with the item absent as well
as present, so the function after it takes what either gives:

```
let m = chain 1
  - do |x| (x + 1)
  if verbose
    - do |x| "$x"
  - do |v| [v]
```

Here `v` is `Int | Str`. A repeated function also follows itself, so it must
take what it returns. A list that may have no items fits no case of `Chain`.

Optional and repeated items are checked only against a family of `Chain`'s
form: one case of a single item, and one of a single item followed by the
inclusion. A binder that case replaces, as it does `I` with `M`, must be
contravariant, as a parameter's type is.

The cases of such a family have only positional items, and the inclusion is
written in the case itself, after its other items. Two cases must still
[differ](./families.md#telling-cases-apart) whichever case the inclusion stands
for, and the arguments it is given don't count. `Chain`'s cases differ in
length: one item, and two or more.

A family needs a case that doesn't include it. Without one no schema fits, as
each would go on without end, and every case is an error.

## Family Applications

Fitting a case is the only way to produce a family application. The checker
never replaces an application with its cases, so a value typed with one can be
passed on but not taken apart:

- `FieldSchema[A]` fits `FieldSchema[B]` according to the family's
  [variance](./checking.md#generic-variance), which the checker infers from how
  each case's result uses its binders.
- An item read from a `Field[T]` has no type the checker can determine, since
  that depends on the case. The implementation of a function such as `read`
  examines its arguments dynamically and [casts](./annotations.md#casts) what
  it finds.
