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
result gives `T`. The items that tell cases apart are usually constants, such
as `kind:` here, or keys that only one case allows, such as `parse:`.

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

A case is chosen by its keys and by its items whose types are literals, such
as `kind: :OPT:`. The schema's other items are then checked against the chosen
case, as is the application the case gives against the one expected: `help: 3`
beside `kind: :FLAG:` is an error in `help`, not a schema without a case.

A schema that fits no case does not fit the family. Write cases so that their
keys and literal items tell them apart: the checker does not verify this, and
a schema that fits several cases selects none.

The items that choose a case must be known where the schema is matched. Write
them in the argument itself: a dictionary bound to a variable first has already
[decayed](./checking.md#literal-decay), so its `kind:` is only a `Sym`. An item
whose type is unknown may fit any case, and the arguments it would give are
unknown too.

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
