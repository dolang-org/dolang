# Compiler Frontend Architecture (dolang-compile)

The `dolang-compile` crate transforms Do source code into bytecode through a
multi-phase pipeline: lex → parse → elaborate → lower → emit. Lexical analysis
converts indentation into explicit indent/dedent tokens. Parsing uses recursive
descent with Pratt expression parsing to build an AST. Elaboration performs name
resolution and validates control flow. Lowering converts the AST to a control
flow graph. Emission translates the CFG into bytecode. The `Compiler` type
orchestrates the process and maintains shared tables (source lines, symbols,
interned strings, constant pool, diagnostics).

Elaboration stores binding provenance directly in variables. Resolutions use
lexical scope depth and variable index; compilation needs no document table.
With `Config::document(true)`, a separate pass annotates the elaborated AST with
document node IDs and builds a table retained by `Unit`. Borrowed scope frames
follow the recursive traversal and annotate the AST's variable storage directly;
lexical scope depth is independent of document parentage. Token visits read the
annotations; without indexing they emit no node IDs. Lowering does not consume
document metadata.

Type names resolve apart from values, when documenting, to a `TypeRes`: a depth
counting binder groups and lexical scopes outward, and an entry of the frame it
reaches. A lexical scope numbers its type-only declarations (type-only imports,
`@let` aliases and `@class` protocols) separately from its variables, as
`Stmt::type_decls` enumerates them. Type resolution and document indexing push
the same frames, so a resolution means the same to both.

## Type checking foundations

`typeck/type.rs` holds the canonical type and declaration database. Elaboration
populates it (see [Elaborating declarations](#elaborating-declarations)); it is
not connected to bytecode compilation. The database lives inside this crate
while its interfaces develop; its only compiler dependency is the source span
representation.

`DeclId` identifies an allocated source occurrence. Allocation reserves an empty
slot in a `Vec<Option<Declaration>>`, allowing forward references before the
complete declaration is populated. Population is one-time. Sealing asserts that
all slots are populated and converts the table to `alias::Box<[Declaration]>`,
preventing further declaration or unit changes. Sealing twice panics. Kind
checks involving empty slots are retained until sealing, including those from
normalized-away nodes. Types and symbols can still be interned after sealing.
Source spans pair a unit ID with a line, column and length, and binder
names/spans are parallel metadata for the definition's outer structural binder
group, including whether each slot was lifted from an enclosing declaration,
written, or an implicit ambient binder. A class or protocol also records its
members by name: fields with their type, scope and visibility, and methods by
their function declaration. A private member is named apart from public ones, as
the runtime gives it a symbol of its class's own, and instance and type-object
members are separate namespaces; otherwise the first member of a name wins. A
method's decorators decide what it becomes. Only `class` and `static` mean
something fixed by syntax; until decorator applications are evaluated, std's
`getter` and `setter`, found by what their names resolve to, make a method half
of a computed field's property, and any other decorator leaves a member of
unknown type. Each implementation of a method name is a function of its own, so
a getter and a setter are two. An overloaded function records its `@def`
signatures, which are declarations of their own; its own ID is its
implementation, and without one, which name resolution reports, its first
`@def`. Unit IDs are allocated from a counter and checked when declarations are
populated. Filenames and local symbol mappings belong to upper layers. Ordinary
symbols are interned by spelling; callers can allocate fresh symbols separately
when source identity must be preserved.

`TypeId` identifies a normalized structural expression in one database. Ordinary
types such as `Int` and `Sym` are declaration references, not builtin nodes.
Literal nodes describe exact values only. A literal is regular when written in a
type, or fresh when a literal term gave it, as TypeScript's widening literal
types are. Only a fresh literal decays to its class, so a signature's or a
schema's literals are never lost. A union keeps a regular twin over a fresh one;
otherwise the two relate alike, since the solver exposes a fresh literal as its
regular twin, and `same` treats them as one. Optional intrinsic slots associate
`Union`, `Keys`, `IndexKeys`, `Values`, `Entries`, `Tuple`, `Int`, `Bool`,
`Sym`, `Nil`, `Str` and a few more with their stub types. Each slot may be set
once before sealing; missing associations are allowed. Elaboration supplies
these associations, and the solver can use the literal backing types to enter
the declared supertype hierarchy. Schemas and ordinary types share the ID domain
but carry distinct kinds; packs are schemas, not a third kind. There are no
solver variables, skolems, or flow variables. A rigid names one slot of a
declaration's binder group, held abstract while that declaration is checked. It
is closed, since a declaration has exactly one group, and is interned on demand
after sealing, but a declaration never contains one. `abstract_rigids` turns a
declaration's rigids back into references to its group, and reports any other
declaration's rigid as having escaped. `Unknown` is the dynamic type that an
omitted `def` annotation stands for, and what an erroneous site is interned as.
It is interned once like top, with a schema-kinded twin for erroneous schema
positions, and a union keeps it as an ordinary member. How checker strictness
treats an omission is decided where it was written, not by finding `Unknown`. A
written type the database can't represent yet, such as a rest pattern mapped
over packs, is an `Unsupported` stand-in instead: each is unique, since what it
stands for can't be compared, and the solver reports a judgment reaching one as
unsupported rather than consistent.

Quantifiers own structural binder groups. References use relative group depth
and declaration-order slot, each a checked `u16`. The whole group is in scope in
its bounds, defaults, and body. Empty groups normalize away. Each bound has the
same kind as its binder. Elaboration resolves kinds before database
construction: an explicit schema bound makes a variable a schema, propagating
through aliases; otherwise an unbounded variable or one bounded by a type is a
type. Rest binders carry schemas, and elaboration converts their element bounds
to schema bounds according to the rest mode (positional, keyed, or both). Open
references carry their expected kind; checking them against an environment and
checking generic argument matching remain consumer responsibilities.

Database construction, lifecycle, kind, and representation-limit violations
panic as compiler invariant failures. Parser limits must reject excessive source
complexity before database construction; this layer does not enforce those
limits. Exposure cycles and references preventing scope removal remain
recoverable, with operation-specific error types.

Interning performs local shape/kind checks and structural union normalization,
not subtype reasoning. Bottom is the empty union; top has an explicit node. Both
are interned and cached when the database is created. Type interning and
shifting accept shared database references; arena storage keeps borrowed types
stable while the interning index uses interior mutability. Elaboration interns
`std.Value` as top and `std.Never` as bottom, so a union absorbs a written
`Never` as it does an empty union. An application of the `Union` intrinsic
interns as a union expanding its schema, and an expanded schema of positional
items contributes their types as members, so `Union[...Ts]` becomes an ordinary
union once `Ts` is substituted. Other expansions remain symbolic until a
consumer supplies their schema arguments. The projections `Keys`, `IndexKeys`,
`Values` and `Entries` intern as unions the same way, each a member projecting
its schema. Once the schema is known, `Values` folds every item's value,
whatever its multiplicity, projecting an included schema in turn. `Keys`,
`IndexKeys` and `Entries` fold the schema's keyed view, as a collection indexes
it (`Database::promoted`): each position is keyed by its index, a literal `Int`
while the positions before it are all required, and `Int` from the first that
may be missing or repeated on. `Keys` takes each key a value has: each keyed
item's, and each fixed position's index, or `Int` for all positions if one
varies. `IndexKeys` takes the keys indexing accepts: each keyed item's, and
`Int` for any positions, since an item projection selects every position by an
`Int`, negative and computed indexes included. So `IndexKeys[S]` is above
`Keys[S]`, which the solver also proves for a schema not yet known. `Entries`
takes each `Tuple[key, value]`. An included schema not yet known stays a member
beside what is known, unless positions, or keys that may be indexes, lie beside
it: their indexes, or collisions, depend on it, so the whole projection waits. A
key that may be a position's index conflicts with it: an `Int` literal a
position may have, counting a negative one from the end, or a domain of `Int`
alongside positions. The solver also finds a conflict in any other domain
alongside positions that may hold an `Int`, as `Value` does. A conflicting
projection stays unevaluated, and a judgment exposing it is contradicted. The
dynamic schema projects to `Unknown`. Without a designated `Tuple`, `Entries`
stays whole, and without a designated `Int`, so does `IndexKeys` of a schema
with positions and `Keys` and `Entries` of a varying position. The item
projections `IndexItem[S, K]` and `AssignItem[S, K]` intern as union members of
a schema and a key, and only the dynamic schema reduces them there: selecting by
a key takes the solver. `Database::normalize` gives a type the canonical form
interning would, for callers that need it before interning. Declaration wrappers
are not normalized away. Exposure follows transparent head references and
reports direct cycles, stopping at nominal declarations, quantifiers,
applications, and other structural forms. Recursive graphs are representable;
this does not establish recursive typing rules. Generic exposure returns the
definition intact in its defining scope.

Structural walking and rebuilding report quantifier boundaries and visit
bounds/defaults along with all other children. Declaration references are
leaves; definitions and declared supertypes must be visited explicitly. A
nominal definition's supertypes are interpreted inside its outer structural
binder group. Each records whether the runtime inherits from it: a class's `@`
supertypes, and all of a protocol's, are only claims, even one naming a class.
Shifting inserts/removes groups at a cutoff and refuses to remove
a group that is referenced. Memoization includes the scope as well as the node
identity.

All IDs are database-local and must not be mixed between databases. Structural
equality of open types does not imply equality of their interpretations. Future
solver and dataflow consumers must retain interpretation environments for open
types during exposure and substitution.

## Standalone subtype solver

`typeck/solver.rs` consumes a sealed database through a shared reference. It
accepts synthetic subtype constraints without depending on AST elaboration,
runtime types, or dataflow. Canonical types can still be interned during
solving.

A solver term is an inference-variable ID or a `TypeView`: a canonical type ID
paired with a solver-owned environment ID. Immutable, interned environment
frames each supply one binder group's substitutions and point to an outer
frame. Substitutions retain their own environments. Resolving a free reference
switches to its replacement's environment; structural quantifiers protect their
local references. This permits open arguments and nested quantifiers without
putting inference IDs into canonical types or eagerly rebuilding types.

Classes and protocols may only be declared at module top level and capture no
outer binders. Elaboration lambda-lifts captured binders of nested functions,
closures and aliases; methods take their class's whole binder group. Declaration
definitions and supertypes are closed outside their own generic group. Exposure
resets to the declaration's empty defining environment; generic instantiation
extends it with the supplied arguments. The solver does not scan declarations
for free references on exposure. Local telescope operations assert that binder
references have an interpretation when they are used.

The supported subtype fragment includes top and empty-union bottom, contextual
structural identity, transparent declaration exposure, literal identity, and
declared nominal inheritance. Literal-to-nominal judgments enter the hierarchy
through the corresponding registered intrinsic type; a missing registration
is residual. Distinct singleton literals and exhausted, concrete nominal
searches can establish contradictions.

`Unknown` is consistent with every type or schema of its kind, in either
direction, wherever a judgment meets it: at the root, under nominal arguments
of any variance, in function parameters and results, and as a union member. The
judgment is proven; the checker's strictness flags omissions where they were
written, not where `Unknown` is found. Consistency is not transitive: `Int` is
consistent with `Unknown` and `Unknown` with `Str`, but `Int` is not a subtype
of `Str`, so no rule chains through it. A union keeps `Unknown` as an ordinary
member, so every other member of a union on the left must still hold.

Generic applications require every argument in its binder's slot, as population
places them: a keyword argument in its binder's, a variadic binder's arguments
as one schema, and omitted arguments as their defaults. Binders of either kind
and any binding but an implicit one are applied this way. Arguments left as
written after an expansion of unknown reach are residual. Subtype judgments
assume well-formed inputs: callers establish argument bounds and validate
declaration bodies and supertypes under their binder assumptions. Exposure
substitutes arguments without generating binder-bound obligations, including on
unselected inheritance paths; well-formedness checking establishes them.
Matching constructors decompose according to declared variance.
Inheritance walks left-to-right, depth-first, carrying substitutions through
each edge. The first matching declaration wins, even if its arguments contradict
the expected arguments or remain unresolved. An earlier incomplete branch cannot
be skipped to find a later match. This follows runtime member lookup's left-wins
ordering and avoids speculative inference or combining bounds from alternative
paths.

A function type is a subtype of another when its parameter list includes the
other's (see [Schemas](#schemas)), its result is a subtype of the other's, and
its ambient channels are supertypes of the other's. Channels are implicit
arguments, so both are contravariant; since `Sink` is contravariant in its
element type, a function that writes `Int`s can be given a `Sink[Int | Float]`.
A def's omitted channel is an unbounded implicit binder, which a use
instantiates as it does any other. Union-left judgments require every member. A
closed union-right judgment accepts a member proved by an isolated, closed
subtype query, which cannot add inference bounds or diagnostic edges to the
calling solver; one with a term still to infer chooses a member by trials (see
[Alternatives and trials](#alternatives-and-trials)). Expanded union packs and
alternatives that cannot be proved remain residual. The exception is a literal,
a function, or a concrete class on the left: when every member refutes it, it
contradicts the union. A class has values outside every class it doesn't reach,
its own instances or those of a subclass inheriting only it, so such a member
refutes it even though a subclass of both may share their values. A protocol may
be covered by several members' classes, so nothing refutes one. A value may fit
several applications of a generic class together without fitting any one, as
every `Tuple[Int | Str]` is a `Tuple[Int]` or a `Tuple[Str]`, so a class
reaching the classes of several rejecting generic members is left residual. A
generic member whose class it doesn't reach refutes it as a non-generic one
does. With only one such member reached, no other member collects the values its
arguments reject, so that rejection is final. A literal's or function's class is
fixed, so it is refuted outright. `Int`, `Str` and `Sym` have infinitely many
literals, which a class's literals, finitely many, can't cover. A function
relates to a literal through `Func`. A projection, restriction or member schema
is evaluated in one place (`solver/projection.rs`), with one of three results.
It is exact when the projection is reified once its schema's environment is
substituted, which waits on the schema's variables, or when a skolem key's
bounds or the schema's shape alone determine it. It is an upper approximation,
which only the actual side takes, when a rigid schema widens to its bound or a
rigid or skolem key widens toward its bound. A lower approximation is only for
the expected side. A write through a rigid's member schema, or a key of it,
lowers to its bound's. Every subclass shares that, so a judgment against it is
derived. A key of a rigid schema lowers to the keys its bound requires. Those
are only some of the keys it admits, so they are probed and otherwise left to
the later rules. `AssignItem` is antitone in its key, so its key never
approximates. A variable key never approximates either, since its solution may
select a precise item. Otherwise it is stuck, and relates only as itself
through the rules for projections. Narrowing evaluates a closed projection the
way a head does, before it drops members. A variable's bound is evaluated
exactly when it is recorded. A lower bound holding a skolem that the variable
can't see is promoted to what its upper approximation gives, and defaulting
leaves out such a bound. An item projection is evaluated once its schema and key
are closed, by exposing or reifying it (`solver/item.rs`). The key selects items
of the schema's keyed view: each member of the key goes to the literal item it
is, or else to the literal items inside it and the domains that own it, as an
actual keyed item goes to an expected schema's domains. `Int` selects every
fixed position too, since an index out of range is a runtime error, as an
array's is; a literal index past them is unadmitted. A negative literal counts
from the end: past fixed positions alone it selects one of them, and before
varying ones it also selects each fixed one as far back as it counts, since the
varying ones may be fewer. `IndexItem` joins the
selected values. `AssignItem` meets them: a value below a closed `AssignItem`
that selects several values is related to each, before the expected side's
head would compute the meet. Evaluated, as where it isn't the
expected side, the meet needs no intersection types: the lower of two ordered
values, the bottom type for a literal outside the other or a final class that
doesn't reach the other, and otherwise `Unknown`, unresolved in a strict unit.
Two other classes share the values of a subclass of both. A key member the
schema doesn't admit whole contradicts the projection, as a conflicting schema
does. A rigid key selects only by its bound, so exactly only where each item the
bound selects has the same value; otherwise the projection is residual.

The item projections vary with their arguments as follows:

| Projection         | Schema    | Key           |
| ------------------ | --------- | ------------- |
| `IndexItem[S, K]`  | covariant | covariant     |
| `AssignItem[S, K]` | invariant | contravariant |

A wider key selects more items, which raises their join and lowers their meet.
Wider item values raise both, but a wider schema may also admit more items: for
`{a: Int} <: {a: Int, ?b: Str}`, `AssignItem` with key `Sym` gives `Int` and
`Never`. More items can only raise a join, so `IndexItem` stays covariant, while
`AssignItem` is pulled both ways. One left unevaluated is below an item
projection of the same kind on the right by these variances: an `IndexItem`
whose schema and key are proven wider, or an `AssignItem` of the same schema
whose key is proven narrower. An unevaluated `IndexItem` is also below the one
with a rigid in its key widened toward its bound, one step at a time after its
schema: a rigid key to its bound, then `IndexKeys[S]` of a rigid schema to
`IndexKeys` of its bound, and likewise `Keys`. So `IndexItem[S, K]` with
`K @ IndexKeys[S]` is below `IndexItem[B, IndexKeys[B]]` for `S @ B`, the join
of `B`'s values. `AssignItem` is antitone in its key, so its key isn't widened.
Schema subtyping never promotes positions to `Int` keys, but projecting after it
keeps them aligned: a position in a value of the narrower schema fits the wider
schema's position at the same index. A function's result that is an item
projection is exposed where the function is related, so a call reports a key its
schema doesn't admit even when nothing uses the result. Quantified types on the
right are related through skolems (see
[Skolems and scopes](#skolems-and-scopes)). Contextual identity and top/bottom
rules can still settle some judgments involving otherwise unsupported forms:
anything is below top and `Unknown`, even a type that can't be exposed.

### Schemas

`typeck/solver/schema.rs` relates schemas. A schema admits item sequences whose
positional and keyed items are independent. Positional items are distributed by
count, as the runtime binds positional arguments: each required item takes one,
optional items take what is left over from left to right, and a repeated item
takes the rest. Keyed items are unordered across keys. Within a key, a literal
key takes as many of its items as its multiplicity admits, in order, as a named
parameter does, and the rest go to a key domain `(K): V`.

A parameter list binds by count. The schema of a type argument, as `Unpack`'s
or `Tuple`'s, is the items a value holds, which may fill its multiplicities any
way that fits: `(1, true)` is below `Unpack[{Int, ?Str, *Bool}]` but isn't
accepted by `(Int, ?Str, *Bool) -> nil`. A relation records which reading
applies. A type argument starts the second; a parameter list and a variable's
bounds start the first, which is the stricter. Anything else inherits it.

Both sides flatten into lanes of positional and keyed atoms. A required
inclusion splices its items; an optional or repeated one gives its single item
that multiplicity, and correlating several items' counts is residual. A schema
that can't be exposed stays opaque, occupying the lanes its bound allows. The
same rigid on both sides pairs up and splits the positional lanes into segments.
Only the last segment's expected items may vary in count, since counts are
distributed over the whole lane. An actual rigid without a counterpart stands
for its bound, and an expected one contradicts the judgment. `Unknown` leaves
the lanes it occupies unchecked, except that the actual side's items with
literal keys must still fit the expected side's items with those keys.

A schema that only includes `X` is `X`, and this is decided only here. A bounded
schema rigid or skolem related to a schema that isn't rest-shaped is related as
`{...X}`, so it pairs with itself on the other side instead of standing for its
bound. A side that is only a variable relates as that variable to the whole of
the other side. A side that is only a rigid does so only when the other side is
also a single opaque or a bare term. When the rigid is a bare term itself, it is
paired, and if nothing pairs with it, it relates through its bounds as it would
anywhere else.

A keyed rigid left unpaired on one side may be held by a variable on the other,
as when a fixture that injects or consumes keys relates to the test function it
wraps. Where the variable is the only unpaired opaque on its side, the variable
is split: it relates to `{...R, ...Rem}` for a fresh remainder `Rem`, and the
rest of both sides relates with `Rem` in the variable's place and without `R`.
The split runs after the lone opaques relate, so a variable across from only a
rigid still takes the rigid itself. The remainder is what the variable holds
besides the rigid. It defaults to the least its bounds allow, which is `{}`
where nothing is below it, and a schema default splices in the schemas it
includes whole, so the variable holds `{...R}`'s items rather than
`{...R, ...{}}`.

Positional inclusion tries every way of filling the actual side's
multiplicities, up to one overflow past the expected items. Each actual atom
must be a subtype of every expected atom its items can land on. Where the
expected side is the items a value holds and a filling's count distribution is
refuted, the filling still fits when the item types, compared without adding
bounds, prove some path through the expected multiplicities. Otherwise too few
or too many items contradict the judgment, naming the expected item that can go
missing or the actual item that can be excess. So does a literal key whose count
can fall outside its item's multiplicity, where a domain on the actual side may
hold the key any number of times, unless a repeated domain beside the literal
admits the key. An actual item that may come before the literal is full must fit
it, and one that may come after must fit that domain. Keys not named on the
expected side go to its domains. Several domains own keys as a literal key does:
each member of an actual item's key goes to the narrowest domain admitting it,
and to any domain lying inside it, and its value must fit each. So a lookup
bound `{*(K): V, ...}` isn't vacuous, though its `...` admits every key. A
domain counts the items it owns as a literal does: a required or optional one
admits at most one, and a required one with none is missing. An actual item
counts toward a domain's fewest items only if that domain owns its whole key and
no expected literal could take it. A bounded domain that admits an expected
literal's key is residual, since the literal takes that key's first items. A
domain key still to be inferred waits for its solution, and one whose relation
to an item's key can't be decided is residual. When several expected repeated
items could take the overflow, the judgment is residual.

Subtyping never admits a positional item as an `Int`-keyed item; only the
projections key positions by their indexes. Positional items against an expected
schema with none but a domain that might admit `Int` are residual rather than
contradictions.

An expected schema whose items are all repeated, with at most one positional
item `*P` and one keyed item `*(K): V`, as in `{*T}`, `{**V}` and `{...}`,
admits each actual item independently. Each positional item's type must be a
subtype of `P`, and each keyed item's key of `K` and value of `V`. An included
schema must itself be included in the whole shape, through the ordinary rules
for rigids and `Unknown`. This decides schema binder bounds, symbol keys in
parameter lists (`<: {*Value, **Value}`), and packs expanded into a
positional-only rest (`<: {*Value}`) without flattening.

A schema variable is opaque like a rigid. The same variable on both sides pairs
up. So does a variable with a rigid or skolem across from it, when both sides
have their opaques in the same places, as a quantified signature related to its
own instantiation does: the variable is bounded by the rigid. An expected
variable without a counterpart takes what the actual side has left: it must end
its positional lane, after required items only, and it takes the keyed items the
expected side doesn't name, or is residual beside a key domain. What it takes
becomes a schema built around the atoms' solver terms, which is its lower bound.
An actual variable without a counterpart is bounded only by a rest-shaped
expected schema; otherwise the judgment is residual.

A call is checked as an ordinary judgment: the callee's type must be a subtype
of the function type the call expects, `(args) <input >output -> result`.
`Solver::call` builds that type around solver terms, since canonical types
can't hold them. Its parameter list has a required item for each positional or
keyword argument, whose key is the literal name, and includes each spread
value's schema. Contradictions and derivations under the parameter list name the
argument by its index, so the caller can point at it. Omitting an optional
argument adds no item, while passing `nil` is checked like any other value.

### Rigids

A solver checks declarations it is told to assume. `rigid_environment` assumes a
declaration and interprets its group as its rigids, so its type, supertypes and
members viewed there are what is checked. Only assumed declarations' bounds are
facts: a rigid's bound is its binder's bound with the declaration's rigids
substituted, and a rest binder without one is bounded by its mode's shape,
`{*Value}`, `{**Sym: Value}` or both. Flow analysis assumes a declaration with
the rigids its body is checked under instead (`assume_group`): a lifted binder
is the enclosing declaration's rigid, so a method's own binder bounded by its
class's schema is bounded by the schema the body's `self` has. Exposure and
instantiation never assume the bounds of anything else. Probes inherit the
assumed declarations. A probe answers only with a status, so it stops at the
first contradiction: its own derivations are conjunctive, and alternatives are
rejected on solvers nested in it.

A rigid is a subtype of itself, top and `Unknown`, and bottom and `Unknown` are
subtypes of it. Otherwise, an assumed rigid on the left reduces to its bound. An
omitted ambient channel's rigid has none in the database; the solver checking a
body gives it its unit's: `Unknown` in a gradual unit, so using the channel's
elements is dynamic, and none in a strict one, so reading or writing it needs
the channel annotated. A reduction through it is labeled as one. An unbounded
rigid, or one on the right, contradicts the judgment. Forwarding an omitted
ambient channel to a callee is identity and never consults a bound. A union on
the right is proved by a member identical to the left side before alternatives
are probed. A positional pack's items are each below a union that expands the
same pack, so `{...Ts}` is below `{*Union[...Ts]}` without the pack's bound.
Rigids are closed, so they reify to themselves and assignments may contain them.
A rigid of a declaration not assumed has escaped its own check: it is related
only to itself and top, and reifying it is residual.

`reach` walks a term to a target declaration through the substitution-carrying
inheritance walk, continuing through an assumed rigid's bound, and returns the
target's arguments. It reports a term that doesn't reach the target, and
`Unknown` as reaching anything. `inherits` walks only the supertypes the runtime
inherits from.

### Instantiation

A quantified function type on the left of a function type is instantiated: each
binder gets a fresh variable of its kind, and a schema variable records the
lanes its rest mode allows. Each variable must be below its binder's bound,
interpreted in the instantiation's environment, and the body below the expected
function. Implicit ambient binders and lifted binders are instantiated the same
way; a call's channels bound a callee's channel variables from below, and
defaulting settles them on the caller's channels. The environment is recorded by
obligation, so reprocessing derives the same obligations without creating
variables. Variables never leave the solver: flow analysis creates a solver per
step and exports only reified types. Each variable belongs to the innermost
scope among the variables and skolems of the obligation that created it, so a
quantified type instantiated against a skolemized body may take its skolems.

### Skolems and scopes

A quantified type on the right of a structural type is skolemized: each binder
becomes a skolem, `Term::Skolem`, and the actual side is related to the body
under an environment of them. The body must hold for every choice of the
binders, so it must hold for these. A skolem is solver-local and never enters a
canonical type; reifying one is an escape. Its bound is the binder's bound read
in the skolemization's environment, which carries F-bounds and outer
substitutions, and a rest binder without one is bounded by its shape. A
binder that selects items of a schema `S` in the body, as the key of
`IndexItem[S, K]` or `AssignItem[S, K]` outside any nested quantifier, is also
bounded by `IndexKeys[S]`: a key outside them has no item, so the body promises
nothing for it. The implied bound is never declared, so it leaves variance
alone; it is why `(index) self key@Str -> Int` conforms to `(index)[K] self
key@K -> IndexItem[{*(Str): Int}, K]`. A rigid has the bounds its
declaration's type implies as well, which instantiation establishes beside the
declared one. A rigid or skolem with several bounds is below whatever one of
them is below, found by probing each; a rule that reduces it to one bound takes
the declared one first. Skolems
follow the rules of rigids: a skolem is below itself, top and `Unknown`, and
bottom and `Unknown` are below it; on the left it reduces to its bound, labeled
as a rigid's is, and otherwise it contradicts the judgment. One without a bound
is below a union only through a member that is itself, top or `Unknown`. The
skolems are created once per obligation, as instantiations are. Contextually
identical quantified types are proved before either rule applies.

Each skolemization opens a scope inside the obligation's innermost one. A
variable sees the skolems of its scope and the scopes around it, and a bound
holding any other has escaped. A skolem that is a whole lower bound is promoted:
the variable is bounded below by the skolem's bound instead, or by top if it has
none, which is the least type above it without it. Any other escaping bound is
not recorded, and its judgment is residual; if the variable is solved
otherwise, its solution is related to the skolem directly, which can contradict
it.

A variable's solution may hold skolems it sees. Such a solution is chosen only
by identity: every lower bound must be the same term, holding no unsolved
variable. A bound the same as it forces it; otherwise it is a default. Skolems
are never joined or probed. A scope's variables are invisible outside its
judgment, so the solver settles them itself: at quiescence, it defaults one at a
time, innermost scope first and in creation order, and solves again. A default
that fails for an unsolved variable in the lower bounds isn't tried again until
that variable is solved. Without a default, the variables nothing is below take
bottom, all those of the innermost scope at once. Variables of the root scope
are left to the caller, unless the solver is closed: a judgment between
declarations' types, whose variables no caller sees, settles them last in the
same way.

The supported higher-rank fragment is a prenex quantifier on either side of any
obligation, including quantifiers reached through function parameters and
results, which the rules reach recursively: a quantified parameter becomes a
quantifier on the right by contravariance. Residual forms are:

- a quantified type on the right of a variable, which would need impredicative
  instantiation; the bound is not recorded;
- a quantified type on the right of a class instance;
- a projection whose schema or key holds a skolem, since projections are
  evaluated by reifying them. It stays unevaluated and relates only to an
  identical projection, a member of a union on the left proved by the same
  member on the right. The exception is an item projection of a closed schema
  by a skolem key, which selects as a rigid key does: the value every item one
  of its bounds selects has, where there is one.

### Alternatives and trials

`typeck/solver/alternatives.rs` judges a union on the right whose relation isn't
closed, where a member must be chosen to infer through: `Int <: ?T | nil` bounds
`?T` only once `nil` is ruled out. Each member is tried on a fork, a clone of
the solver to which the trial adds the member's own judgment and solves; nothing
a trial finds reaches the solver it was forked from. A trial whose judgment is
contradicted rejects its member, and any other outcome leaves it possible. A
member proven without adding a bound or assignment holds outright and is chosen.
Otherwise exactly one possible member is chosen, and the judgment derives it,
labeled by the member's index. None contradicts the judgment as above, and
several leave it residual as ambiguous, with nothing recorded.

Bounds only grow, so a rejection holds under every later state, and choices
don't depend on the order judgments arrive in. Trials run when solving is
quiescent, before any scope settles, one judgment at a time in creation order;
solving resumes after a choice. An ambiguous judgment is tried again once
bounds or assignments have changed since, as a caller's defaults change them.
Once a judgment has had a member to infer through it stays with trials, even
after its terms are solved. Forks charge their work to the caller's budget, and
exhausting it is residual. A fork judges the alternatives of the judgments it
creates, nested to a fixed depth beyond which they stay untried, but not those
it was forked with, which are its parent's to judge.

What a rule's result is expected to be doesn't choose how it's made: a trial
whose every contradiction derives from an expectation root (`Solver::expect`),
of its solver or one it's nested in, leaves its member possible. The choice is
then contradicted by the expectation alone, which is its producer's to report.

The same trials choose among alternatives on the left. A callable class's
signatures below one function type derive the chosen one below it; none
fitting is the caller's residual rather than a contradiction, since a subclass
may fit.

An overloaded function is `Type::Overloaded`: its `@def` signatures and its
implementation's. `head()` exposes an overloaded def as it, and flow builds it
from a method's signatures. On the left of a function type, trials choose one
overload, relating each to a selection in place of the function type: the
twin a call registers for its own (`Solver::blind`), whose `do` blocks are
their twins and whose result is `Value`, or else the function type with its
result `Value`. So only what's passed chooses, and what's expected of the
result is related to the chosen overload. A trial settles the variables its
fork creates, the overload's instantiated binders, as a closed solver settles
its own, so an overload is judged under the least choice of them, as a call of
it alone would be: `a[1..3]` rejects `[K] key@K -> IndexItem[S, K]`, since `K`
is at least `Range`. None fitting is `Contradiction::NoOverload`, and the
judgment keeps the trials that rejected each overload, with their forks
(`Solver::rejections`); several possible are ambiguous, with the overloads left
possible kept (`Solver::possible`). Anywhere else an overloaded function is its
implementation, and dynamic without one; what's below it is below each of its
signatures.

An alternative that what's read of it without solving rules out is set aside,
and tried only when no other is possible, to say why. That's an overload whose
parameters can't take a call's keys or count (`Solver::admits_shape`), and a
case of a schema family that requires a key the schema lacks, or whose item
telling it from the family's other cases is literals and the schema's is
another (`Solver::admits_case`).

A schema family's application included in an expected schema stays whole
(`Opacity::Rest`), as a parameter list's rest does: it takes the items left
over in its lanes, which are related to it as a schema of their own. A family
that includes itself is matched this way item by item. Each case's own items
take the leading ones, which solve its binders, and what is left is related to
the family as the case applies it. Where each of the schema's items is required
and positional, their count chooses the case without a trial if it leaves only
one (`Solver::counted_case`): a trial of a case that includes the family would
match everything after its items on its fork. Such a family is below a schema
of repeated items if each case's own items are (`Solver::own_items`).

A schema with optional or repeated items has to fit however they turn out, so
such an item is summarized rather than expanded (`Solver::fold_quantified`).
The fold's state is the family applied to a fresh variable for each binder the
recursive case replaces (`Solver::threaded`); the others stay as given. The
state after an item is below the family as it stood before it, which is the
item absent, and the item followed by the state fits what stood before an
optional item, or the state itself for a repeated one. A schema that ends in an
application of the family takes the recursive case, whose own inclusion the
application is then related to (`Step::Follows`), so the family's variance
turns these into bounds on the variables and the solver finds the join. An item
that may be last, since each after it may be absent, is also related alone,
which its count sends to the case that ends the schema. Only a family of one
single-item case and one single-item recursive case is folded this way, and
only with contravariant state.

An alternative whose judgment has closed since the judgment got its alternatives
is probed instead of tried, where trials are strict, nothing is expected of the
rule's result, and it isn't an overload's. It has nothing to infer, so a probe
decides it as a trial would, but stops at its first contradiction, and its
verdict is kept for the run. One that's proven is chosen at once, as a union
whose terms are closed from the start has its members probed.

A `do` block's result doesn't choose. A rule gives a block whose result is known
a twin leaving its result to a variable (`Solver::blind`), and trials judge the
twin in its place, so a result that doesn't fit is reported against the chosen
member.

### Member lookup

`typeck/solver/member.rs` finds a receiver's member as the runtime does. It is a
query on the solver, not a judgment: it adds no bounds, but the receiver is a
term, possibly holding inference variables, and its class is reached through the
same substitution-carrying walk as subtyping. A rigid or skolem in scope is
looked up through its bound, a literal or function through its intrinsic class,
and top, or a rigid or skolem without a bound, through the `Value` class, whose
members every value has. An unsolved variable is residual, a union is
unsupported until alternatives are judged, and `Unknown` is dynamic.

The class and its ancestors are searched in MRO order, left to right and depth
first, and the first member of the name wins. A supertype that isn't nominal
makes a member not yet found dynamic. A member no ancestor has is then looked up
on `Value`, last. `Value` ends every search without being anyone's supertype, so
ancestry and subtyping never see it. Instance members and type-object members
are separate namespaces. An instance with no member of an ordinary name falls
back to its class's `(get)` and `(set)` methods. A class object has type
`Meta[C]`, `C`'s metatype, which reaches `Type[C]`: its members are `C`'s class
members, its static members only on `C` itself, and then `Type[C]`'s instance
members. `impl` is an ordinary function, `[T] (Meta[T]) -> Impl[T]`. `Meta` and
`Impl` are intrinsics, and an application of either to a class interns as the
internal `Type::Meta` or `Type::Impl` applied to the class's arguments,
invariant in them; the solver's `head` does the same for an argument known only
under an environment, such as a solved binder. Written of anything else, they're
ill-formed, except of a binder: `Meta[T]` of a rigid reaches `Type[T]`, and a
class's metatype fits `Meta[X]` of a variable by solving `X` to its instance. An
implementation's members are `C`'s instance methods, unbound, and it otherwise
reaches `Value`. A `Type[C]` is no `Meta[C]`, since it may hold a subclass's
object, whose methods needn't take every `C`. A private member is its class's
own, so private access names that class, and the receiver is walked to it.

A found member is interpreted with the arguments its class is reached with. A
method is lifted over its class's binders, so `Database::split` separates them
from its own and the class's arguments are applied, leaving it quantified over
the rest: `map[U] self f @ (T -> U) -> U` found through `Box[Int]` is
`[U] (Box[Int], (Int -> U)) -> U`. Its receiver parameter stays, so a call
passes the receiver as its first argument, and each signature of an overloaded
method, its overloads and its implementation, is applied alike. A property's
getter and setter are methods. A result says whether the member is public, since
only a public member can be replaced in a subclass, so only access to one may
dispatch.

A search can follow only the supertypes the runtime inherits from. A class's `@`
supertypes and all of a protocol's are claims, so what a class reaches only
through one is not an implementation of its own.

### Conformance

`typeck/solver/conform.rs` states what a supertype's members require of a class
or protocol. Its answer is a set of ordinary subtype judgments for the caller
to constrain, so conformance can become a subtyping rule for structural
protocols (#828) without caching a verdict. For each public, non-static member
of the supertype's MRO, `(init)` aside, the member the supertype has is
required, and the declaration's own is provided: the first in its runtime MRO
for a class, or in its whole MRO for a protocol. Members compare by kind:

- fields invariantly, both ways, as they are mutable;
- methods by their implementations, the provided below the required. The
  required side's overloads are not compared. On the provided side, an overload
  below the required implementation satisfies it in place of the implementation
  (found by a probe). An overload is an unchecked assertion narrowing its
  implementation, so it can state what the solver can't prove, such as
  `Tuple.(index)`'s precise result for `Index[{...Ts}]`;
- properties accessor by accessor, and a property may not drop an accessor the
  required one has;
- a protocol's field by a property with both accessors, the getter's result
  below the field's type and the setter accepting it.

Any other change of kind is reported, as the runtime refuses a class that
replaces a field with a method or property. A protocol's member that nothing
provides is missing; a claimed class's member is covered by `claimed_classes`,
which reports each class a claim names, down its ancestry, that the declaration
doesn't inherit at runtime, or inherits with arguments the claim doesn't allow.

A required method is called on the declaration's instances, so its receiver is
narrowed to them. A receiver `C[a…]` becomes the declaration's class applied to
the arguments that make it reach `C[a…]` along the supertype the member was
found through: a default receiver becomes the declaration's own type, and
`chomp[U] self @ Iterable[U]` checked for `Iter[T]` takes `self @ Iter[U]`. The
provided method keeps its receiver, so one callable on fewer instances fails.
`Value`'s receiver, top, becomes the declaration's own type. Any other receiver
that isn't a class application, or can't be matched, stays as written.

### Assignments and fixed point

Each variable retains append-only lower/upper bound terms and all introducing
obligations. Opposite bounds generate ordinary subtype obligations, propagating
constraints through variable relationships. Two opposite bounds that are both
unsolved variables generate none: `?A <: ?V <: ?B` records no bound between `?A`
and `?B`, so a chain of variables keeps the bounds between neighbours rather
than their transitive closure. Any other bound is still carried to each variable
of the chain, one obligation a variable, and stops around a cycle where it's
already recorded. When one of the three is solved, the judgments that imposed
the bounds are reduced again with the solution, which pairs as any other bound.
Assignments are stored separately from these sets; neither bounds nor canonical
types are rewritten. A stored `Array[?A]` view is interpreted through `?A`'s
assignment when used.

The assignment policy commits only forced, fully resolved solutions. The union
of the currently reifiable lower bounds is a candidate `C`. Every reifiable
upper bound must admit `C`, and at least one must also be proved a subtype of
`C`. Thus the constraints force equivalence to `C`; a one-sided lower bound or
an arbitrary satisfiable interval does not select a solution. Consistency is not
antisymmetric, so a bound containing `Unknown` must still admit `C` but is never
part of `C` and never forces it; this also keeps a variable from being assigned
`Unknown`, which would chain consistency transitively. Bounds containing
unsolved variables remain obligations and are revisited after commitments.
Unsupported concrete compatibility checks defer commitment. There are no
intersection nodes, speculative assignments, rollback, or defaults to top or
bottom; trials run on forks, which are discarded. Closed proof queries reuse the
subtype engine and charge their work to the caller's lifetime budget.

Forcing alone rarely settles a call: its result variable and most of its
callee's variables have only lower bounds and binder bounds. `default` is a
separate, caller-driven choice: it assigns the join of a variable's lower
bounds, all of which must be solved, or `Unknown` if one of them is. The default
must satisfy every solved upper bound; the obligations pairing lower and upper
bounds check the rest once it commits. A type variable without lower bounds is
never defaulted. A schema variable may instead take a closed shape of required
literal items from its upper bounds. Item projections through the other bounds
constrain its values, and the candidate must satisfy every bound; opaque shapes
and unrepresentable intersections remain unresolved. The caller defaults a
variable's lower bounds before it, such as a
call's binders before its result, and solves between defaults so that their
consequences can force later variables. Defaulted assignments are marked as
such, so a contradiction reached through one can be reported as an inference
choice. A default can decay the join's fresh literals to their classes, except
in exact schema keys, the keys of item projections, and binder bounds, unless
the decayed join violates a bound. Nor does a variable instantiating a binder
that an item projection in its signature selects by decay, since a decayed key
selects differently (`Database::item_keys`). A forced assignment keeps its
literals, since its bounds require them. A rule decays only where a literal
would lock in: `locked` finds the variables that its outputs (its results, and
as inputs the parameters of the `do` blocks it passes values) reach at a
position that isn't covariant, through variables' bounds, where a later value
couldn't widen them; the rest keep their precise join, which subsumption widens
as needed. To help a caller choose, `raised` finds the variables that raising
given terms could raise: those at a covariant or invariant position in them, or
in a raised variable's upper bounds. A function's parameters and channels don't
count, nor does an item projection's key, since a value can't choose the key
that selects it; a form it can't see into counts in full. Both walks take an
item projection's schema, and `locked` its key, at the projection's variances.

Joins, for defaults and for flow state, drop union members proven below another
member. A member containing `Unknown` neither subsumes nor is subsumed, since
consistency isn't antisymmetric, and `Unknown` itself absorbs the join. A join
alone doesn't converge on a type that keeps growing, so a widening point counts
a variable's increases and widens in two stages: first to the least ancestor the
union's members share, found through the first member's MRO with arguments
combined by variance, then to `Unknown`. Sharing only `Value` widens to
`Unknown`, since a static top would make every later use a contradiction.

Narrowing a flow type by an `Assume` works member by member against a class `C`
or a literal, and stays above each member's true intersection with the target. A
class member is disjoint from `C` only if it is final and neither class reaches
the other: any other class may have a subclass that is also a `C`. A
member that `type x C` can't prove disjoint or already reaching `C` becomes `C`,
with the member's arguments where they carry down by variance and `Unknown`
otherwise. A reach that can't be proven keeps a member under a negative relation
and makes it `C` under a positive one. A class's `(==)` may be user-defined, so
a literal comparison strips only other literals, except that `Nil` and `Bool`
members lose the literal they're unequal to. An empty result is bottom, making
the edge unreachable.

Exact candidate dependencies receive a scope-aware occurs check. Recursive
substitutions remain recursive residuals; variable-only cycles remain unsolved
unless concrete bounds force them. Assignments hold no unsolved variables, so
they cannot introduce assignment cycles, and the check only labels judgments
that wait on such a variable. It runs when outcomes are reported, once per
state: the variables on a cycle of bounds with one, its strongly connected
component, stand for it. Declaration wrappers remain
opaque to this check: supported recursion through declarations is distinct from
substitution recursion.

Obligations are interned by their original operands, including environments,
but processing is repeatable. Each has a queued flag and a replaceable current
reduction state. Scope-aware traversal subscribes obligations to variables
throughout contextual types, including nested binders, function channels, and
replacement environments. Assignments queue subscribers and conservatively mark
all unsolved variables' candidates dirty. New bounds also mark their variable
dirty. Reduction and candidate evaluation alternate until neither produces work.
Adding constraints resumes the fixed point; an unchanged solve does no work.
This fixed point remains independent of CFG/dataflow analysis.

### Reporting and reification

Each submitted root retains its provenance: an origin for its actual side and
for its expected side, where source gives one, saying what the side is (an
expression, a value that must be something, an empty dict's schema, a held
argument, a call with its arguments' spans, or a rule's expected result) and
where. Each outcome carries its root's provenance. Obligations retain original
operands and historical labeled edges for arguments, parameters, returns, union
members, bound propagation, and assignments. A bound propagation's edge also
names its partner: the earliest obligation that imposed the other bound it pairs
with its parent's. Current proof premises are tracked separately and replaced on
reprocessing. Historical edges explain contradictions to every contributing
root, preferring a path without an assignment edge, which explains only by what
the assignment was drawn from.

Explaining a contradiction carries the root's origins down its path. A call's
arguments narrow the call to its arguments, and an item or key of them to that
argument. A contravariant step swaps the origins, as it does the sides, so a
reader tracks which is found. A bound propagation takes the side its partner
imposed from the partner. An assignment's child takes its actual side from its
parent, a source of the variable's bounds, and its expected side from its own
path. A partner's or child's origins are those along the path a diagnostic would
read to it, from the first root to reach it by the same walk. Flow places a
call's contradiction by these origins: at the first argument its path reaches,
whether by narrowing the arguments or as a partner, as through a channel; at the
call for an extra or missing argument of its arguments; and otherwise at the
call. Flow diagnoses a rule's outcomes by what their
actual sides are: a root whose actual side is a held argument, or that has no
origin, checks nothing of its own, since a held argument's sub-rule checks it.
A root that bounds what a rule's result is expected to be (`Solver::expect`)
has no actual side either. A contradiction whose obligation derives from it,
through any step but an assignment (`Solver::derived`), is left to whatever
expects the result, which checks the result as `reify_apart` finds it: each
variable as the join of the lower bounds not imposed only by what derives from
that root, and a solved one as its solution if that root imposes none of its
lower bounds, or only those.
Historical cycles and obsolete residuals do not prevent a current proof. Cycles
in current proof premises remain unresolved. Reports distinguish proven,
contradicted, and unresolved roots; quiescence alone is not proof.

`solution` exposes a committed canonical type, or nothing for a solution
holding skolems, `solution_sources` exposes its
supporting obligations, and `unresolved` enumerates variables available for
later inference or generalization. `reify` rebuilds a fully resolved contextual
view using the database's scope-aware child mapping. It preserves local binder
coordinates, bounds/defaults, declaration wrappers, and each replacement's own
environment. All existing structural forms can be reconstructed; reconstruction
does not imply subtype support for those forms. An unsolved variable produces an
inference residual. Solver IDs never enter the canonical database.

Work and structural limits produce distinct residuals. The work budget applies
to the solver's lifetime; exhausting it (`Residual::Exhausted`) stops solving
and leaves every pending obligation undecided. A budget that covers work
growing with its input grows with it: a fold over a schema family adds a
budget for each item of the longest schema folded (`Gas::grant_items`), once,
however often trials and the fold's own steps fold those items again, so a
fold that repeats without converging runs out. A structural limit
(`Residual::Limit`), of traversal or nesting depth or of the ways to align
positional items, leaves only the judgment that reached it undecided, and a
variable whose candidate reaches one is left unassigned. Invalid IDs,
environments, substitution kinds, and unsealed databases are API errors and
panic. Transparent declaration exposure cycles and generic arity mismatches
also panic; well-formedness checking diagnoses what causes them. Omitted
arguments with binder defaults remain residual.

Environments use an immutable `intern::Table`; obligations use stable `MonoVec`
storage and a `MonoHashMap` relation index. Bound terms, sources, and
subscribers use monotonic collections. Assignments and scheduling flags use
interior mutability; current proof premises are replaced between reductions.
Setup needs exclusive access, while reduction and insertion preserve borrowed
solver state.

`Intrinsic::Func` associates the runtime function supertype with the checker.
It takes no arguments: a quantified function type has no application of it,
which would need a higher-kinded type. Written in a type, `Func` is the gradual
function; only a supertype list keeps it nominal. Every function type's class is
`Func` (`Database::func_class`), so a function reaches `Func`'s supertypes and
members. A function's `(call)` is the function itself, quantified or not. A
missing registration is residual.

A value that isn't a function is below a function type through its signatures
(`solver/callable.rs`). An instance's class must reach `Func`, and is called
through its own `(call)`. Narrowing by `Func` relies on that edge: a class below
a function type must narrow as one. A class object `Type[C]` is called through
`C`'s class-level `(call)`, or else through its `(init)` with `C`'s binders
merged into the constructor's, so a generic class's arguments are inferred. The
signatures are judged as alternatives on the left (see
[Alternatives and trials](#alternatives-and-trials)). A class that doesn't
reach `Func`, or none of whose signatures fits, isn't below the function type,
since some of its values are of the class itself. That a subclass may reach
`Func`, or override `(call)` with wider parameters and a narrower result,
matters only to narrowing.

## Typing CFG

`typeck::cfg` is the graph that type flow analyzes. It is separate from the
bytecode CFG: it keeps semantic structure and ignores the runtime's
implementation of control flow. The design, including the flow analysis over
the graph, is recorded in issue #734.

A module is one analysis region. Its top-level code is the entry function, and
every def, method implementation, lambda and field initializer is a function
nested in it, identified by its declaration. Each function's locals are hoisted
to the function. A function's variables of its enclosing functions are its
captures. A
`do` block's unannotated parameters, omitted channels and omitted return type
are its signature: variables its parent owns and it captures, starting as
bottom. The call it's passed to joins its expectations into them, and the
block's exit joins its result in, so each side sees the other's changes as it
would a capture's. Every function has an exit block, the only one that returns,
and a result variable. A return assigns the result and continues to the exit,
through any `finally`; a variable survives the empty stack that a `finally` is
entered with.

A block owns its steps and ends in a terminal. A step is a statement whose
expressions stay trees. Expressions mirror the AST. Checking rules are calls,
method invocations (lookup and call in one rule), member accesses, subscripts,
operators and collection literals. `&&` and `||` are
control flow, so a narrowing test's successors begin with `Assume` steps.
Creating a function is preceded by a `Capture` step naming it, in the creating
statement's block; for a comprehension item, the item block. `Func.escapes`
lists the variables of its parent that it or a function nested in it captures,
which `finish` filters to those only their owner assigns, other than signature
variables. `finish` also starts a function's entry block with a `Cache` step
naming the captures it may cache. A
pattern binds without its defaults; each default is a `Default` step after the
binding step, or on the success edge of the terminal that binds it, which joins
it into the variable. An optional sub-pattern marks its item optional in the
unpack schema, including in a lambda's signature, without introducing a
presence test. Its bindings still match the item's variable. Defaults join in
item order after the whole pattern matches, including a collapsed binding's
default where an optional ancestor can leave it absent. Alternative bindings
join before their defaults, which are conservatively joined from every
alternative; only the first alternative can supply a collapsed default from
an absent ancestor. This keeps defaults dependent on earlier bindings after
those bindings' own defaults. An interpolation is a `FmtValue`, which a string
formats in place, and a `t"..."` sequence is a `Fmt` of text, `FmtValue`s and
`FmtParam`s; std's classes of those names are designated for their types.

Only short circuits cross blocks mid-expression. A short circuit's left operand
goes on an operand stack, and its result is there at the join; the rest of the
expression stays a tree with an `Operand` hole in its place. This is a
post-order linearization frozen partway: the stack holds completed subtrees and
the remaining tree pops them in order. A step or terminal pops one entry per
hole, in evaluation order; below those lie only the pending results of the
statement's earlier short circuits. `If` pops its condition, so a short circuit
`Dup`s its left operand, and its long path `Pop`s it before pushing the right
operand. A rule evaluated before a short circuit is thus judged after it; flow
state can't observe the difference, since expressions neither assign nor bind,
narrowing in the right operand is rejoined at the join, and calls change only
volatile variables, which are never narrowed.

Comprehensions also cross blocks mid-expression. A `for` item's iteratee and an
`if` item's condition are lowered to blocks before the collection or call that
holds them. In the items' values, only what depends on where it's evaluated is
assigned to synthetic variables in those blocks: variable reads, which see the
body's narrowing, and short circuits, whose results can't cross to the
collection's operand stack. Everything else stays in the tree, where the rule's
expected type reaches it. A read happening before the calls around it makes no
difference, since calls change only volatile variables. Items can't assign, so
no state crosses iterations: a `for` item is a `Next` whose body continues to
its exit, with no back edge. The
collection keeps a tree of `For` and `If` items, which says only how often each
value occurs, and flow builds the rule's schema from it. The variables, and the
comprehension's own bindings, start as bottom
rather than unassigned, so the loop's exit edge and an `if`'s other branch add
nothing to them. Statements are never
nested in expressions, so an exceptional edge discards the whole stack. A
handler is an ordinary block entered with the exception alone on the stack;
`Catch` dispatches it to clauses by class. A class that is a name or a dotted
path stays in the `Catch` that tries it; any other is evaluated in blocks of its
own, above the exception, and begins the next `Catch`, which the previous one's
`otherwise` reaches.

`Leave` enters a `finally` with a tag saying how to continue after
`EndFinally`: at a block, or by rethrowing. Lowering routes each exit once,
through trampoline blocks where `finally`s nest. A block records how many
`finally` bodies of its function enclose it. During flow the tags form a stack
of that depth, which keys the block's state, so a `finally` is analyzed once
per continuation rather than joining them.

A `break`, `continue` or `return` in a `do` block happens during the call that
the closure is an argument of. In the closure, `Escape` ends a `break` or
`continue`'s path: whatever it changed in enclosing functions' variables reaches
them through captures. `ReturnFrom` merges only the returned value, as the def's
result, into the def's exit block. The rest comes from a `Guard` in the
enclosing function, placed before the call. Besides continuing normally, it has
phantom edges, which discard the stack, to each target the closures in the
statement may jump to. A return's phantom target assigns `Never` to the result,
then continues to the exit, through `finally` blocks as any return would.

`Ir::validate` checks structure: edges and handlers stay in their function,
depths only grow by `Leave`, returns come from exit blocks, non-local terminals
leave for enclosing functions, variables are owned or captured, closures are
instantiated by their parent, and rules are unique. Stack depths are checked by
flow analysis.

`typeck::lower` builds a unit's graph from its elaborated syntax tree. As in the
bytecode lowerer, a focused block is extended and switched as control flow
requires. Unlike it, function bodies and statement blocks are queued, each with
its context. Lexical frames mirror the resolver's scopes, so a variable's
`(index, depth)` resolution decodes directly, and each allocates its variables
in the enclosing function. A `try`'s parts and an `NlGuard`, closures only at
runtime, are lowered inline, so a jump out of one is local. Only lambdas, defs,
methods and field initializers are functions, and captures are found by
comparing a variable's owner with the function reading it. Declarations are
found by the address of their node. Imports and prelude names resolve to
`Import` expressions, including a dotted path through a module. A statement's
value, needed by `let x = if …` or as a function's implicit result, goes in a
variable rather than on the stack, so every statement starts and ends with an
empty one. Where a statement would need a value twice, the value is bound to a
synthetic variable first, so that no step needs an entry buried below another
step's.

## Type flow

`typeck/flow.rs` runs over each unit's graph once it is lowered, in runs
(`cfg/split.rs`), each iterating to a fixed point with one work queue, ordered
by reverse postorder so the result is deterministic. A block's state holds a
fact for each variable its function owns (the join of the types it may hold, and
whether it may be unassigned) and the operand stack's types. It is stored per
context, the stack of `finally` tags the block was entered with, so a
`finally`'s normal and rethrow entries are never joined. States only grow: they
join where control merges, and at the target of an edge that retreats in the
queue's order the join widens (`solver::Widening`) once it has grown too often,
or goes to the local's annotation.

An assignment is a strong update, and a fresh literal assigned to a declared
local decays to its class when that fits the annotation. A parameter's or
pattern item's default is evaluated expecting the variable's annotation, and its
fresh literals decay. Constants and a dict literal's keys are fresh; exact keys,
such as a keyword's or one passed as a pair, are regular. It keeps the
annotation when it fits. A `nil` or symbol literal that doesn't is a sentinel,
joined into the variable's type for the body to narrow away, while callers see
only the annotation. Any other default is reported. An `Assume` narrows with
`Solver::narrow`, and an edge left with nothing is unreachable. A test against
`Func` never drops a class, which a subclass may make callable; one that doesn't
reach `Func` becomes the gradual function. Flow state marks
a stack entry that a `Dup` copied from the one below it, and any other step
clears the mark. An `If` on a marked copy narrows the original on its `then`
edge to its truthy values, dropping `nil` and `false`, so a short circuit's
result is narrowed by the test it passed. A step that can throw joins its prior
state into its handler; a `Catch` narrows the exception by each clause's class.
Parameters are bound at the entry block: a def's from its signature under its
group's rigids (`Tables::group_rigids`, which also closes `Var.annotation`
during lowering), a `do` block's from its signature variables.

State shared between functions is flow-insensitive. An ivar, a variable that a
function other than its owner reads or writes, has an accumulator: one type,
which widens to its annotation if it has one, and which every function but its
owner reads it as. A non-local return joins its value into its def's result the
same way. Its owner caches its type in its flow state, narrowing it there,
unless it's volatile: assigned by another function, and so changed by any call
that may run that function. A volatile variable's owner reads the accumulator
too, and keeps only whether it may be unassigned. Only a cached type is
narrowed. Reading an accumulator makes the block depend on it, and it is queued
again when the type grows.

Every assignment to a volatile variable joins its accumulator. Any other ivar is
assigned only by its owner, and read elsewhere only by functions it escapes
through, none of which can run before it's created. Its accumulator joins what
the owner holds at each `Capture` of such a function, so a narrowing before the
function is created reaches it, and then each assignment on a path after one:
the flow state carries a may-have-escaped bit per variable, joined by `or`.
Binding a variable clears the bit, since each binding makes a fresh cell, as a
loop's `let` does on each iteration; a `def` or `class` is the exception
(`VarFlags::HOISTED`), since its name is in scope, and may be captured, before
its binding runs. A type that doesn't fit the annotation, as a sentinel
default's, joins with the annotation; an assignment's value that doesn't fit is
reported where it's written, and joins as the annotation.

A function caches the ivars it captures too, other than volatile and signature
variables and results: `finish` lists them in a `Cache` step at its entry, which
loads each one's accumulator into the function's flow state. Reads and
narrowing then use that copy, and the entry, as the accumulator's reader, runs
again when it grows. The copy holds while the owner doesn't change the variable
once it escapes: a function the owner spawns may run between any two of the
owner's steps. An owner's assignment on a path where the variable may have
escaped thaws its accumulator, which queues its readers again. The entries then
mark their copies thawed (`May::THAWED`, joined by `or`), so the reads after
them go to the accumulator, and nothing narrows it. Nothing branches to an
entry block, so every block of the function sees the mark.

A `do` block's signature variables are joined the same way. Its exit joins its
result into its result variable. A call it's an argument of types it: it enters
the call's solve as its declared function type (`Tables::group_rigids` closes
lifted binders), with a fresh variable for each parameter and channel it leaves
open. Parameters are contravariant, so those variables' lower bounds are what
the callee passes. Once the rule is concluded, the variables are solved by
defaulting, and their solutions join into the signature variables. The block's
result enters as its joined type, or, while that is still bottom, as a fresh
variable that keeps the call undecided. The call's block reads the result
variable, so it runs again when the block's analysis grows the result. A block
anywhere else gets `Unknown` joined into its parameter and channel variables,
and its value is its declared type with the joined result. A block's omitted
channels aren't quantified as a def's are: calls in the block pass its channel
variables' joined types, and depend on them.

A run is a function and the functions nested in it that flow can't analyze
apart from it, decided before flow from what each function captures and
assigns of its ancestors' variables (`Func::uses`, `Func::assigns`). A `do`
block, whose signature couples it to its caller, or a function that assigns a
variable a function of the run owns, is included in the run. Any other is
detached: late if it captures such a variable, early otherwise. Every function
that assigns a variable is in its owner's run, so what a run reads from the runs
above it (`Run::inherited`) is fixed before it starts: a late run inherits the
final accumulators of the run it's detached from, and an early run what that
run inherited. Exported variables don't count, since an importer may change
them at any time.

Lowering interns in a fork of its own, which is shared as the unit's layer, and
each run is a rayon task with a fork of the layer. A run's inherited types are
copied from its parent's fork. Once every unit is checked, each run's facts are
copied, in unit and run order, into a standalone results database that the
`Checked` keeps, through one `Copies` memo, which keeps each copied
declaration's original for rendering. The copied facts are sorted by span and
role, and those at the same span and role are joined: types by least upper
bound, and unassigned if either is. Problems and undecided checks are gathered
in run order and stably sorted by span, so nothing depends on which run finishes
first.

Checking rules (`flow/rule.rs`) are solved by a fresh solver on each run, and
only reified types leave it:

A template synthesizes `Fmt[V, S]`: `V` joins the interpolated value types,
while `S` holds one required item for each distinct hole. Numeric names form
positional items only for the contiguous prefix from zero; names after a gap
remain integer keys and are warned about. An expected template schema supplies
hole types through item projection; without one they are `Unknown`. Nested
templates contribute their type to `V`, not their holes to `S`. A `FmtValue`
preserves its value type, and width and precision are still checked as `Int`.

The rules are:

- A call constrains its callee below `Solver::call_items` of its arguments,
  passing the caller's declared channels. An argument that doesn't fit is
  reported once, with notes for each contradiction beneath its relation: what
  doesn't fit what, or the schema item that may be missing or isn't admitted,
  then a trailing note for each type found around it, through the derivation
  steps into a type's parts. A step that reverses its relation, into a
  contravariant position or the reverse half of an invariant argument
  (`Step::reverses`), swaps which side is found. Union members that don't fit,
  if several do, are noted as their union. A collection literal that doesn't
  fit what's expected of it is reported the same way. A non-function callee
  calls its `(call)` special method, passing the receiver first as a method
  call does. A known missing method is diagnosed; an unknown callee stays
  untyped. Calling a member's value, such as a field's or a getter's result,
  dispatches the same way (`Flow::call_target`). A union calls each
  alternative and joins their results. Its arguments are evaluated once, and
  each alternative solves its call separately, preserving its receiver's
  argument indexes in diagnostics, and releases the held arguments in its own
  rule. What its arguments are expected to be comes from the callee's
  parameters. A parameter that mentions the callee's binders gives an
  expectation only once the call is solved, so a collection literal, call or
  template passed to it is held back: it's evaluated as far as it can be
  without its expectation (`Prepared`), and the call's rule stands a fresh
  variable for it. A call that can't use its context is finished instead, and
  passed closed (`Flow::context_sensitive`). That holds when nothing among
  its arguments is held back, is a `do` block its rule types, or has a
  literal, and its callee's result names its binders only covariantly and
  only ones a parameter names. Its result's least solution then fits whatever
  any solution does. Once what the rule makes is solved, its held arguments are
  released, and then those held back in them, level by level, with a solve
  between levels (`Flow::release`). Each is a sub-rule in a fork of the rule's
  solver, which the rule then takes over, except a dict or record whose
  expectation is solved and chooses its schema (`Flow::direct`): that one is
  the chosen type whatever its items are, so its variable is bounded by the
  type both ways and its items are checked in the rule's own solver, whose
  budget grows by a sub-rule's for each. A held argument's expectation is
  what's solved so far expects of its variable, open in the binders not yet
  solved, so what it holds, such as a nested handler, raises them with the
  other arguments; where a variable the
  held arguments can't raise (`Solver::raised`) would solve it once given its
  least solution, it takes that solved expectation. Each sub-rule has a budget
  of its own, so that what one held argument costs leaves no less for the next;
  one it runs out of exhausts the rule's. A fresh dict expected to be one of
  several schemas, as a union's members or an open union's alternatives
  give them, takes the one its shape fits (`Flow::shape_fits`), probed in a
  discarded fork with a budget of its own. Its values are fresh variables
  there, so only its keys choose, and its constants where a schema expects
  values of their class: `:SMALL:` rules out a schema expecting `:NAMED:`, while
  `"two"` doesn't rule out one expecting `Int`, and is reported against it. What
  its other values are inferred to be doesn't choose, and with none or several
  fitting it's unchosen. What a closed expectation's members give is kept for
  the run (`Flow::fresh_candidates`). A sub-rule is made once, bounded by its
  expectation through seed roots (`Solver::seed`).
  The checks it makes don't report what derives from its seeds, which the
  argument reports itself, and a diagnostic shows a value apart from the
  bounds its seeds impose (`Solver::seeded`). What the call is expected to
  give bounds its result as an expectation root, made once, whose
  contradictions are left to whatever expects it. Only the rule defaults, but
  in a run that defaults, each sub-rule first defaults its own variables, as a
  rule of its own would. A held template supplies a cached preliminary type
  with its interpolated values and distinct hole names, and its hole types
  take its expectation once that's solved. A rule waits on a `do` block's
  result that isn't known yet only where what it concludes can mention it: its
  results, what it passes its blocks, and what its output is written
  (`Solver::reached`). A result that only a check mentions, as a handler's
  expected to give a closed type is, is taken as bottom at once, and the rule's
  block doesn't run again when it's known; the final pass checks it. A rule a
  run of which exhausts its budget concludes only what the run got to, and
  joins it as any run does, so the final pass reports the call as undecided,
  whichever run ran out.
- A call through an overloaded function, a def, a method, `(init)` or a
  class-level `(call)`, calls its overloads as a whole (`Type::Overloaded`),
  which the solver chooses among (see "Alternatives and trials"). Every
  argument that takes an expectation is held back, so each overload's trial
  bounds a held argument's open parts itself. An overloaded def's
  value is `Type::Decl` of it, so it's chosen among wherever it's passed as a
  function. A call no overload takes is reported with a note for each
  overload, giving what its trial's contradictions say of a call of it alone.
  A call several overloads take is reported naming them, unless what it
  passes is partly dynamic once defaulted, or isn't solved: then several may
  fit only for lack of what would tell them apart, and the call is dynamic
  without a diagnostic or an undecided check. Either way the call gives
  `Unknown`.
- A comprehension's items are passed as often as its tree says. The items of an
  outermost `for`, with everything nested in it, join into one repeated item of
  each kind: `*T` for positional items, `*k: V` for each literal key, and
  `*(K): V` for the rest. An `if` outside every `for` passes its branches'
  items once if the branches are alike (the same kinds and keys, each required),
  and otherwise makes them optional; the solver's limit on alignments bounds
  what that costs. A spread that's repeated or optional gives its solved
  schema's items, so that the solver never has to repeat or leave out an
  inclusion of several items.
- An array, dict, tuple or pack literal builds its designated class over
  inference variables for its items, a spread through `Spread[S]`. What's
  expected of an array or dict comes from solving `Array[E]` or `Dict[S]` below
  the expected type, through aliases, or below the one member of a union for
  which that gives an argument: `E` or `S` is the argument's single upper bound,
  if it has one. So an expected supertype, such as `BaseArray[E]` (the covariant
  read-only half of `Array`) or `Iterable[E]`, gives one, as `Array[E]` does.
  An array joins every item into its element type, however often it occurs,
  and expects each item to be `E`. It's inferred as `Array[E]`, so its
  invariant element type can widen to the expectation. A dict joins its items
  into `Dict[{*(K): V}]`, so that a local it's assigned to can gain entries,
  unless it has an expectation: then its items' own schema, built as a call's
  arguments are, must be below `S`, and it's `Dict[S]`. `std.BaseDict` and
  `std.BaseArray` are separate classes only to the checker: the runtime exports
  `Dict` and `Array` under both names. Tuples and packs have no vertical
  form, so they hold no comprehension.
- A `do` block among a call's arguments, or a collection's items when the
  collection has an expected type, is typed by the rule. A rule with a check it
  couldn't resolve counts as undecided, so defaulting rounds reach it. Once no
  undecided rule is left, a block's parameters and channels that nothing gave
  anything become `Unknown`, which may start more rounds.
- A `for` item is what the `(next)` of the iteratee's `(iter)` gives, as calls
  of those members; without an iteratee, the `(next)` of the function's input
  channel, or `Unknown` if it declares none. An unpacking pattern
  requires `value <: Unpack[...]` and is walked (`solver/unpack.rs`) against
  the `S` each member of the value's solved type reaches, as the runtime binds
  it: positional items by count, keyed items by key. An item takes the join of
  what it can bind. A rest is the `Rest` of the supertype edge reaching
  `Unpack`, with that edge's class binders solved again by matching its `S`
  against the tail, if that is within `Rest`'s bound, or else `Rest`'s default
  for the tail, which only spreads. A pattern no filling of `S` matches
  is diagnosed as impossible, and its bound edge is unreachable. A member whose
  `S` can't be found, as for a structural conformance, leaves the whole pattern
  to the earlier rule: every item optional, anything else admitted, and rests
  and constant keys `Unknown`.
  A slot no schema member fills is bottom. Unpacking bottom binds every slot
  to bottom and remains reachable, so defaults beneath an absent optional item
  supply their types. Alternative matching stays conservative; flow does not
  track presence to select only the first alternative's defaults or diagnose
  an optional item that is always absent.
- A binary string's parts must be `Bin`, and an interpolation's width and
  precision `Int`.
- A member use (`flow/member.rs`) looks its member up (see "Member lookup")
  and is checked as the runtime makes it, as a call through the member where
  there is one. A method call passes the receiver first to an instance's method,
  and calls a field's value or a getter's result as it is. A read gives a
  field's type, a getter's or `(get)`'s result, or a method bound to its
  receiver. The bound method's signature omits the receiver parameter unless
  that mentions the method's own binders. A write must fit a field's type or
  call the setter or `(set)`. Indexing calls `(index)`, and an index target
  `(assign)`. An operator
  calls its special method on its left operand, or its reflected method on its
  right when the left lacks the operation. For commutative operators, the
  right operand's forward method is used when its reflected method is absent.
  `==`, `!=` and `!` are `Bool`, and
  the comparisons require `(lt)` and are `Bool`. A missing member, and a
  read or write its kind doesn't allow, are reported. A lookup that can't
  decide is an unresolved check. An overloaded method is dynamic except where
  it's called.
- A use of a union's member, including a union alias's, is made of each
  alternative, and every alternative must have the member. A call through it
  calls each alternative's member as a union callee is called, its arguments
  evaluated once; a read joins what each alternative gives; and a write is
  checked against each, its value expected to be the fields' type only if they
  agree. An operator dispatches on each alternative of its left operand, so one
  that lacks the method reaches the right operand's. The alternatives a use
  finds without the member are reported together, naming the union. An
  alternative that projects a schema is an unresolved check.
- A class object is called as its class-level `(call)`, if it has one, and
  otherwise as its constructor: `(init)`, looked up on the class applied to its
  rigids, without its receiver and giving the instance, with the rigids
  abstracted again and the class's binders merged into `(init)`'s own
  (`Database::merge_groups`, the inverse of `split`). A class without `(init)`
  takes no arguments. A range constructs `Range` from its bounds.

A type fixed before the fixed point is pre-seeded as an upper bound on a rule's
result: a local's annotation, a def's declared result, or a parameter type that
doesn't mention the callee's binders. A rule contributes only once decided:
without contradiction, with its results solved without defaulting. Until then it
contributes bottom, and a rule with a bottom input doesn't run. A rule's results
are its latest run's, which needn't be monotone: the analysis converges because
states and accumulators widen. Each (block, context) records whether its
latest run left a rule undecided. When the queue empties, each function's
earliest such block is marked and requeued, and its next run, once, defaults the
variables of each rule it leaves undecided, a variable without lower bounds
becoming `Unknown`. A marked block that reruns later, because its inputs grew,
waits for another stuck point, so it never defaults on inputs still settling.
Rounds repeat until no block is undecided.

Lowering copies a variable's value into a statement's destination, such as a
function's result, as `ExprKind::Copy`, which flow reads without recording it as
a reference.
Expressions lowering makes up, such as a statement's `nil` value, a flag, or the
test of a constant pattern, are marked `synthetic`: they keep a source span for
diagnostics, but flow doesn't judge them there.

Once the rounds end, a final pass reruns every block over its final state,
defaulting any rule it leaves undecided, as the last run of a marked block did.
When the check was asked for an analysis, it appends to a log, once for each
context, what each variable reference and binding saw, and each source
expression's value and the type expected of it, if any. An argument held back
or a `do` block passed to a call is typed by the call's rule, so its value is
logged once the rule's final run is solved. A member use written in source
also logs the class declaring the member it reached, once for each alternative
of a union receiver. A call written in source logs the signature it reached,
instantiated, and the index of the overload it chose among its function's
`@def` signatures. The solver finds both by following the call's derivations
to the call that relates its arguments to a function's parameters. Implicit
uses, such as an operator's special member, a getter, or a `for`'s `(iter)`,
log neither. These entries are kept apart rather than joined. The `flow`,
`value`, `expected`, `reached` and `callee` judgments report the log after
joining. A trial that checks whether a value
fits truncates the log back to its length before the trial. The
pass reports each problem once per span: contradicted rules,
values that don't fit a local's annotation or a function's declared result, and
reads that may be unassigned. Checks the solver can't decide are reported by
`typeck/undecided.rs`, at the severity of the unit's `undecided` setting (none
when it is `quiet`); an internal residual is an error in any unit.

## Checking units and diagnostic locations

`typeck::Check` collects the units to check together. A unit must have compiled
without failure and with `Config::typecheck`, so that elaboration and type
resolution have run; anything else is rejected. `Config::typecheck` runs type
resolution without building the document index. Adding a unit returns its
`UnitId`, which is meaningful only within that check; paths do not identify
units. A module name may be added only once. Adding a source unit collects its
shard then, so a check knows what each unit needs: `Check::depends` lists the
modules of its shard's module table, the modules it imports and the prelude
modules it uses, with `std`, whose designated types every unit has, and for
`strand`, the modules of the nominated pipe and script channel types.

A unit's strictness is a set of checker settings (`typeck::settings`), filled
from `strict` through a preset and then adjusted by the overrides of the root
block's `@check` (`ast::Block::check`), which the parser admits only before the
file's other statements. `strict` is `Config::strict` if set, or else the
`@check`'s preset; the overrides apply either way. Three flags follow the preset
alone. Only `sound_omissions`, which makes an omitted return `nil` rather than
`Unknown`, changes what a signature means. A typelib holds its signatures as
elaborated, so it records no setting. The others only change
how a unit's own code is checked and diagnosed: required annotations; `Unknown`
synthesis in bodies and in unclassed `catch` clauses (`sound_bodies`); whether
an operation on a union must hold for every alternative (`unions: all`; with
`any`, flow drops the alternatives whose use fails while one holds, and the
solver drops a union's members that a probe contradicts while one may fit, in a
judgment reached from a root through steps that keep to its value, such as a
call's arguments; probes, trials and the type arguments of a value stay strict);
and the severities (`settings::Level`) of undecided checks, of irrefutable
patterns a value may not match (`Problem::Unguaranteed`), and of refutable
patterns over members that never unpack (`Problem::NeverUnpacks`). A severity
only decides what is reported, at what severity; a `quiet` one isn't reported at
all. A typelib doesn't record these. They apply by the unit doing the check, so
a flow run hands its unit's settings to each solver it makes. `Check::missing`
lists what the units need that none of them is. A driver adds the units it
starts from, adds one for each missing module it can find, and repeats until
every missing module is one it already looked for; the check then reports
imports of those as not found. `Check::run` consumes the check and returns a
`Checked`, which yields the type checker's diagnostics. The units' own
diagnostics stay with the units. A `Checked` borrows none of its units: it keeps
each unit's name and path, and its diagnostics with their spans already
resolved to lines and columns.

A typelib is written from a check. With `Check::typelibs`, the check keeps the
typelib of each module it checks from source, encoded once the module's
decorated declarations have settled, and `Checked::typelib` writes it. Its spans
are written as one stream, in the order its content holds them, each relative to
the one before it: a name on the same line is a gap from where the last span
ended, a span on another line a count of lines and a column relative to the
first span on the last one's line, and a name's length is left out where it is
the name's. A module importing a module the check doesn't have has none, since
its typelib would hold an interface elaborated against the missing module. A
typelib holds each declaration its module's interface keeps in the database's
form: a record of each signature, with its type, binders, supertypes, public
members and cases, as elaborated, and its types as nodes of one table, each
after its children. What the database doesn't hold is written beside it: each
declaration's name, kind and outer class; for each function signature, its
parameters' names and how they are passed, and where its binders, parameters
and annotations are written, which an override's diagnostics point at; the
module's exports, exported variables and imports; and what its public decorated
declarations settled to.
What elaboration concludes from a record, such as its binders' kinds and
variances and what a method captures, is derived from it when read. A type names
a declaration of another module by the module and the name it exports it by.
Reading checks everything the database asserts of what is installed in it, so a
malformed typelib is an error, never a panic. Reading one gives a shard whose
declarations are foreign, with no surface, and facts holding the records, which
are linked as any unit's are. No elaboration pass reads a foreign declaration's
surface: after signatures, the install pass interns each record and populates
the database with it, and a name that no longer resolves to what the typelib was
written against, of another kind or applied to arguments its declaration no
longer takes, reads as unknown, reported once per name at the import of its
module, or at the first line where the typelib names a module it doesn't import.
A typelib written with errors holds the unknown types they left. A typelib whose
module is or imports `strand` also records the pipe and script channel types the
check nominated (see `Check::pipes` and `Check::scripts`), since those facts can
depend on them: a builder nominating others rejects it, and a check without a
recorded nominee's module reports it as not found.

A public `diag::Span` is a line, a column and a length, packed in a `u64`, with
the column and length counted in characters (Unicode scalar values, a tab as
one). That is what editors locate by; UTF-16 positions and display widths are
computed from the line's text by whoever has it. The length counts each line
break a span crosses, so its end, and its bytes, are found only with the source:
`Unit::end`, `Unit::byte_range` and `Unit::text`, through the unit's line table.

The checker's surface holds the same spans: collection locates each span it
copies from the syntax tree, so a unit checked from source and one checked from
its typelib hold the same kind of span, and diagnostics raised from the surface
are located already. Byte spans remain where the checker reads syntax or slices
source: lowering and the links found by the spans of their heads. Lowering
locates each span it puts in the typing CFG, joining spans from the syntax tree
first where it needs one across several nodes, and names each source variable,
so flow analysis holds located spans. Its problems and judgments need no
locating, so `typeck::Node::span` is a public span like any other and
`Analysis::at` takes a position. Joining two spans of the
surface needs the source, since a span's length counts the lines it crosses;
only a unit with source has spans to join.

A `SourceSpan` is a span with an optional unit. A unit's own diagnostics have
no unit and are relative to that unit. Type checker diagnostics name a unit in
every location, so one diagnostic can point into several units. Mapping a unit
to its file and rendering diagnostics belong to callers. Token and document
spans remain local.

Callers assemble modules and stubs without executing imports. The embedding
states the environment scripts run in by nominating the types
`strand.ScriptInput` and `strand.ScriptOutput` stand for, with `Check::scripts`.
A unit's top level takes its channels from its mode: a module's are `Value`, and
a script's or REPL turn's are the script channel placeholders, which are
dynamic when nothing is nominated or `strand` isn't checked.

## Elaborating declarations

`Check::run` allocates each unit in the database, in the order units were
added, then runs the passes in `typeck/elab` over common tables and the frozen
syntax trees. The tables refer to declaration nodes in place. Passes visit units
in a fixed order, modules by name and then scripts by path, so declarations and
diagnostics do not depend on the order units were added.

Collection walks each unit with the frames type resolution pushed, binder groups
and lexical scopes, so each type name's `TypeRes` nominates its target without a
side table. Entering a scope allocates a `DeclId` for each class, protocol,
alias and function its statements declare; a def's `@def` overloads join its
function, as the methods of one name do in a class body. Lambdas and field
initializers are closure declarations, and each declaration records the one
enclosing it.

A module's exports are its root block's `pub` declarations and bindings, and the
names its `pub` imports re-export. A unit has a link table, of what its type
names refer to as far as the unit can tell, each once, and a module table of the
modules it imports. Its text, from declared names to constant strings, is in its
string table, each string once, which the surface refers to only by ID. A name
on the surface holds only its link, so a diagnostic quotes it from the source.
Lowering, which reads syntax, finds a name's link by the span of its head. A
typelib keeps a span only where it locates a definition, a part of a function's
signature, an export or an import.
Once
every unit is collected, each module table is resolved, and each link that goes
through an import follows the exports of the units checked. Imports and renames
are chased away but aliases are not, so `Pair[Int]` refers to the `Pair` alias.
Each transparent alias then has its underlying head found by following alias
chains, in declaration order. Imports of modules no unit provides, import
cycles, alias cycles and imports of names a checked module does not export are
diagnosed, and their names are erroneous. A missing module is reported at its
import, and an import that fails otherwise once per link, at its first name.

Collection fills each unit's shard, and linking moves it and its facts to their
place in the tables, filling in what only linking can tell. Each later pass
records what it concludes about a unit's declarations, such as kinds, completed
signatures, variance and binder groups, in that unit's facts. Only what crosses
units is global: the database, the designated declarations and the nominated
placeholders' nominees. Linking numbers each unit's declarations, sites and
links in one contiguous range, in link order, so an ID's unit is found by a
binary search over the ranges' bases. The database declarations of a function's
signatures other than the one its own ID holds follow its unit's declarations in
the same range.

`Checked` drops the tables. An analysis reports what they concluded about each
span of a unit: what a type name refers to, the type written there and each
declaration's type. The type-checking tests in
`language-regression/tests/typeck` assert these with annotations in fixture
source.

Kinds come from declarations only, never from uses. A variadic binder is a
schema; any other binder, positional or keyword, has its bound's kind, and a
transparent alias its body's. These equations are solved by union-find over one
variable per binder and alias, so alias chains and cycles across units need no
ordering. A kind nothing determines is a type. One that only an erroneous name
could have determined, including an alias on a cycle, is flexible: it is
recorded as a type but never reported as a mismatch. Every type expression is
then checked against the kind its use requires. A rest binding's annotation is
either kind, giving each item's type or the whole pack, and a variadic binder's
bound likewise. Type arguments are matched to the binders they fill: positional
arguments in order and then to a variadic binder, keyword arguments by name, and
an expansion `...X` of either kind, a type expanding as any number of it. A
declaration whose only positional binder is a schema, with only keyword binders
besides, takes `Foo[T]` and `Foo[K, V]` for its items. Applying a schema, a
binder or a declaration without binders is an error, as is naming a value or
module as a type.

Signature completion fills each def and method signature with the defaults for
what it omits, the same for public and private definitions. An omitted
parameter, rest or return annotation is `Unknown`, a rest's as each of its
items. An omitted ambient channel is an unbounded implicit binder following the
signature's written binders, in either mode; only how the body sees it depends
on the unit (see [Rigids](#rigids)). A channel may be any type: a `for` without
an iteratee reads the input through its `(next)`. A method's unannotated
receiver is its class applied to its own binders, except on a `class` or
`static` method. A function type written without channels in a def's signature
shares that def's channels; elsewhere, the def's body included, they are
`Value`. A closure is populated with its annotations and `Unknown` for what it
omits, channels included; CFG flow infers the omissions separately, without
changing the database. Top-level declarations of a checked `std` module named
`Value`, `Phantom`, `Union`, `Keys`, `IndexKeys`, `Values`, `Entries`, `Func`,
`Int`, `Bool`, `Sym`, `Nil`, `Str`, `Iter` and `Sink` are designated for special
treatment; the same name in another module is only a lookalike. So are the
classes that literal and constructor expressions produce, `Float`, `Bin`,
`Array`, `Dict`, `Tuple`, `Pack`, `Range` and the `Fmt` classes, which the check
tables record without the database needing them, except `Tuple`, which `Entries`
builds. A checked `strand` module's opaque `PipeSender`, `PipeReceiver`,
`ScriptInput` and `ScriptOutput` are designated too: each stands for the class
the `Check` nominates, resolved as if the placeholder imported it, and is
populated as a transparent alias of that class applied to its binders, whose
variance it takes. A nominee in no checked module, or no nominee, leaves the
placeholder `Unknown`; one that isn't a class, or can't take the placeholder's
type arguments positionally, is diagnosed on the placeholder. The `kind`, `sig`,
`ambient` and `designated` judgments report these results.

Variance is inferred for every binder, and for each outer binder a nested
declaration uses, before anything is interned, since a quantified type's binders
carry it. A def or method uses its parameters, rest parameters and ambient
channels contravariantly and its result covariantly; an instance method's
receiver, annotated or not, does not count. A class or protocol uses its
supertypes covariantly, its public fields invariantly, since they are mutable,
and each binder as its public and special methods use it. Private members and
`(init)` do not count, as Scala's `private[this]` members and constructors do
not: a private member is reached only through a `self` parameter, so whatever it
stores or returns passes through a method that counts, and `(init)` runs only on
an object being constructed. This relies on elaboration refusing `.#` on
anything but a `self` parameter, and `.(init)` calls outside an `(init)` body or
on anything but its `self`. A field whose type is an application of `Phantom`
always counts, whatever its visibility, using its arguments covariantly as
Rust's `PhantomData` does, so `Phantom[(T -> nil)]` marks a class contravariant.
A transparent alias uses its body covariantly; `Union`, the projections and
`Phantom` take their binders covariantly, except that `AssignItem` takes its
schema invariantly and its key contravariantly (see
[Standalone subtype solver](#standalone-subtype-solver)), and any other opaque
alias uses none.
A bound of a binder's own group is a covariant position for it, since widening
the binder widens the bound, which the other arguments then still meet. An outer
binder used in the bound of a nested group is used contravariantly there.
Defaults and bodies do not count. A type argument is used as the binder it fills
varies, matched as kind checking matches it, and one whose binder is unknown is
invariant. A type declared within a generic declaration takes the outer binders
it is lifted over as implicit arguments. These equations are solved by a
worklist for their least solution, which is unique whatever the order. A binder
with no use, including one used only through itself, is then invariant, as is
any use through it, and a second round propagates that. Only declarations
checked from source are solved for: one loaded from a typelib takes the
variances its records hold, which are the solution's, as fixed. The `variance`
judgment reports a binder's variance, and `captured` a nested declaration's
outer binders.

Every declaration is closed. Before variance, the captures pass finds the outer
binders each is lifted over: those it names anywhere, in its signature, members
or body, and those that what it names, or what is nested in it, is lifted over.
A method is lifted over all of its class's binders, and a lifted binder keeps
its bound, so a declaration also takes what its lifted binders' bounds name.

Population then interns each declaration signature over one flat group: the
binders it is lifted over, outermost first, then its written binders, then its
implicit ones. A lifted binder takes the variance its declaration uses it with,
or is invariant. A reference to a declaration passes the binders it is lifted
over as leading arguments, then one argument per written binder as type argument
matching places them. A variadic binder's arguments become a schema. An omitted
argument takes its binder's default, substituted with the arguments before it,
since a later binder is not yet known there. Arguments after an expansion whose
reach is unknown stay as written, for the solver to leave residual. Each written
type is also interned in its group, by its span, for flow analysis. Classes
record their members, the signatures of an overloaded def or method are
declarations of their own, and designated declarations set the database's
intrinsics.

Population diagnoses what needs no solver: missing type arguments, a generic
name used without them, an inheritance cycle, and a binder group or type too
large to represent. Each erroneous site, whenever it was diagnosed, is interned
as `Unknown` of the kind its position requires, and an alias on a cycle gets an
`Unknown` body, so the sealed database keeps every structural invariant the
solver assumes. It is sealed but not validated until well-formedness is
checked. `Checked`'s hidden `smoke` method relates every type the database
holds to itself and to top, to show that the solver judges it without
panicking. An analysis's declaration and annotation roles report what was
interned, and its reference role what each written name refers to.

Sealing closes the set of declarations, but a declaration can still be retyped
through `&mut Database`, which validates it as population does. Right after
sealing, each instance method with an annotated receiver `self @ U` is
specialized. A solver assuming the method runs `reach` from `U` to the method's
class, walking a rigid through its bound. The class arguments it reaches with,
reified over the method's rigids, replace the class's binders throughout the
method's type, which is abstracted back to its group:
`def int self @ Box[Int] -> T` in `class Box[T]` becomes `(Box[Int]) -> Int`.
`self` keeps `U` verbatim. The method stays lifted over every class binder; a
replaced one is unused, which affects neither variance, computed long before,
nor member lookup, which stays positional. Walks read only class supertypes and
the method's own bounds, so the order of methods doesn't matter. A receiver that
doesn't reach its class, or whose walk is undecided, is diagnosed and keeps the
unspecialized type.

Well-formedness is checked last. Each check holds the binders of the declaration
it is written in as rigids, assuming only their bounds, and every application of
a declaration is checked against that declaration's bounds. So validation is
local, rely-guarantee: if every check passes, every assumption is backed by one,
whatever order checks run in, and an invalid declaration elsewhere can only add
diagnostics, never make the whole validate. No verdict is cached or fed into
another check. A check the solver can't decide doesn't pass. `Unknown` passes
vacuously, but its site was already diagnosed.

Written types are checked where they are written, found by span in the
applications and function types population records, so diagnostics point at the
offending argument. Each argument of an application, including a keyword
argument, a variadic binder's items, a default filling an omitted argument and a
leading lifted binder, must satisfy its binder's bound with the application's
arguments substituted. An unbounded rest binder is bounded by its mode's shape,
so a pack expanded into `Tuple[*Ts]` has no keyed items. Arguments left as
written after an expansion of unknown reach are undecided. A function type's
parameters must have symbol keys, and its written channels must reach `Iter` and
`Sink` when `std` designates them. `Phantom` only marks variance, so its
arguments satisfy no shape, and function types within them may have any keys.
Class supertypes, which have no type expression of their own, are checked the
same way. Each declaration's binder defaults must satisfy their bounds, and a
def or method signature's parameters and written channels are checked as
declared.

A bare `**` or `...` in a schema admits any keyed item, so `Dict[Str, Int]`
satisfies `S @ {...}`; in a parameter list it admits only named ones. A written
`**T` item, and every rest binder's shape, has symbol keys.

Recursion among transparent aliases must be contractive and regular. Every cycle
of aliases must pass through a reference guarded by a class's arguments, a
function type or a schema's items: a union member, an argument of a transparent
alias and a schema inclusion don't guard, since each is flattened into its
surroundings. So `Item = Leaf | Node` with `Node = Dict[{*Item}]` is accepted,
though `Item`'s reference to `Node` is bare. Each reference within a cycle must
pass the referring alias's binders unchanged, so `E[T] = nil | Box[E[Array[T]]]`
is rejected, as OCaml rejects irregular abbreviations. Recursion through class
supertypes is left to the solver, which reports expanding inheritance as
residual.

Overrides and protocol conformance are checked after well-formedness, in
`elab/overrides.rs`. Each class and protocol is checked against each supertype
it names, under its own rigids, in one closed solver whose variables it settles
itself. Every requirement the solver states is constrained there, and a
contradicted one is reported: an override where it is declared, and an
inherited member, a missing one or a class a claim needs at the supertype
reference. Each is also checked against `Value`, which it has without naming
it, though only for the members it declares itself: an override of `(eq)` must
still accept any value, and a narrower one is an overload beside it. The checks
are local, as well-formedness's are. An instance `(call)`
in a class or protocol that doesn't reach `Func` is warned of, since the solver
won't pass its instances as functions.

A check the checker can't decide is reported at the unit's `undecided`
severity: an error in a strict unit unless overridden, and nothing in a gradual
one, though a `wf` judgment reports each either way.
