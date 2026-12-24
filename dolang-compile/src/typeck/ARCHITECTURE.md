# Type Checker Architecture (dolang-compile/src/typeck)

The checker statically checks a set of compiled units against their type
annotations. It is gradual by default: what a `def` omits is `Unknown`, which is
consistent with everything. A unit's `@check` (or `Config::strict`) picks
stricter settings. User-facing semantics are in
[`docs/types/`](../../../docs/types/index.md). This document covers structure
and the design rules that hold across modules. Each module's own doc comment
states its rules in detail, and is the reference when changing it.

## Pipeline

`Check` collects units. Each must have compiled with `Config::typecheck`, so
elaboration and type resolution have run. `Check::run` consumes it and returns
`Checked`, which holds diagnostics, an optional `Analysis`, and optional
typelibs. The passes, in `Check::elaborate` order:

1. **Elaborate declarations** (`elab/`): collect each unit's declaration
   surface, link names across units, then solve aliases, kinds, signatures,
   captures and variances. Install typelib declarations, populate the
   database, and find each exhaustive class's subclasses. Then **seal** it.
2. **Post-seal declaration checks**: receiver specialization, alias recursion,
   schema-family and overload disjointness.
3. **Per unit, in parallel**: lower to the typing CFG (`lower.rs` → `cfg/`),
   settle decorated declarations (`flow/settle.rs`), check well-formedness and
   overrides, run type flow (`flow/`).
4. **Gather**: copy each run's facts into a results database, sort
   diagnostics, and write typelibs.

| Module                                     | Role                                                 |
| ------------------------------------------ | ---------------------------------------------------- |
| `types/`                                   | canonical type and declaration database              |
| `solver.rs`, `solver/`                     | subtype solver: judgments, inference, member lookup  |
| `elab/`                                    | declarations → database; declaration-level checks    |
| `cfg.rs`, `cfg/`                           | typing CFG                                           |
| `lower.rs`, `lower/`                       | elaborated AST → typing CFG                          |
| `flow.rs`, `flow/`                         | flow analysis and checking rules                     |
| `settle.rs`                                | parallel unit checks and decorator settling          |
| `settings.rs`                              | per-unit strictness                                  |
| `typelib.rs`, `typelib/`                   | serialized module interfaces                         |
| `analysis.rs`, `report.rs`, `undecided.rs` | outputs: judgments by span, diagnostics              |
| `smoke.rs`                                 | hidden no-panic solver smoke check                   |
| `trace.rs`                                 | `DOLANG_DEBUG` topics `typeck.{elab,flow,solver,wf}` |

## Determinism

Results never depend on the order units were added or which thread finishes
first. Passes visit units in a fixed order: modules by name, then scripts by
path. Each flow run interns in its own fork of the unit's database layer.
Results are copied out in unit and run order, joined at equal span and role,
and diagnostics are stably sorted by span. A new pass or parallel step must
keep this property.

## The type database

`types/` holds canonical types (`TypeId`) and declarations (`DeclId`).

- **Lifecycle.** Declarations are allocated as empty slots, so forward
  references work, and populated once. Sealing checks that every slot is
  filled and freezes the declaration set. Types can still be interned after
  sealing, and a sealed declaration can be retyped through `&mut Database`.
  Construction and lifecycle misuse panic, since they are compiler bugs.
  Source complexity limits are enforced earlier, by the parser and population.
- **IDs are database-local.** A fork reads its base's IDs, but the IDs it
  issues are its own. Copy between databases with `Database::copier`.
- **Interning normalizes structure but proves nothing.** Interning flattens
  unions, folds projections whose schema is known, and caches top and bottom.
  It never reasons about subtypes. Structural equality of open types does not
  mean they are equal.
- **Ordinary types are declarations.** `Int`, `Str` and the like are references
  to `std` declarations. Elaboration designates them as intrinsics. Only
  literals, unions, quantifiers, function types, schemas and the projections
  are structural.
- **Two kinds.** Types and schemas share the ID space but not kinds. Packs are
  schemas. Kinds come from declarations only, never from uses.
- **Binder groups.** A quantifier owns one group. A reference counts groups
  outward, then selects a slot. Every declaration is **closed**: its one flat
  group holds the outer binders it is lambda-lifted over, then its written
  binders, then implicit ones (omitted ambient channels). Classes and protocols
  are top-level only, so they capture nothing. A method takes its class's whole
  group.
- **Rigids** stand for a declaration's own binders while it is checked. They
  never appear inside a declaration.
- **`Unknown` vs `Unsupported`.** `Unknown` is the dynamic type, interned once
  with a schema twin. It is what an omission or an erroneous site becomes.
  `Unsupported` stands in for a written type the database can't represent yet.
  Each one is unique, and the solver reports a judgment that reaches it as
  unsupported. Strictness is decided where an omission was written, never by
  finding `Unknown`.
- **Fresh vs regular literals.** A literal written in a type is regular. One a
  term produced is fresh, and only fresh literals decay to their class, as
  TypeScript's widening literals do.
- **No solver state.** Inference variables, skolems and flow facts never enter
  the database.

## The solver

`solver.rs` is a deliberately incomplete subtype engine over a sealed
database. It does not depend on the AST, the runtime or flow. Its tests submit
synthetic constraints directly.

**Terms and environments.** A term is an inference variable or a `TypeView`: a
canonical type paired with an immutable, interned substitution environment.
Open types are interpreted lazily through their environments, never rebuilt
with variables inside them. `reify` turns a fully resolved view back into a
canonical type. Only reified types leave a solver.

**Judgments and fixed point.** A judgment is a subtype obligation. Obligations
are interned by their operands and can be reprocessed. Each variable has
append-only lower and upper bounds. Opposite bounds generate new obligations,
except between two unsolved variables, which keeps chains linear. Bounds only
grow, so a contradiction found once holds under every later state, and results
don't depend on the order judgments arrive in.

**Committing solutions.** An assignment is stored apart from bounds and wakes
dependent obligations. There are two ways to commit:

- **Forced**: the join of the lower bounds is proven equivalent to an upper
  bound.
- **Defaulted**: the caller asks for it, and gets the join of solved lower
  bounds. Flow defaults a call's binders before its result, solving in between.

There are no intersection types, speculative assignments or rollback. Trial
forks are the only speculation, and they are discarded.

**Outcomes.** Each root judgment is proven, contradicted or residual.
Quiescence alone is not proof. Residuals are classified: undecided, ambiguous,
unsupported, structural limit, budget exhausted (`Residual::Exhausted`), or
internal. A work budget covers a solver's lifetime and grows with the input it
covers.

**Key rules** (details in each submodule):

- `Unknown` is consistent with everything in both directions, but consistency
  is not transitive, so no rule chains through `Unknown`. A union keeps it as an
  ordinary member. A variable is never assigned `Unknown` by forcing.
- Nominal inheritance walks supertypes left to right, depth first, carrying
  substitutions. The first matching declaration wins, even if its arguments
  then contradict. No backtracking, as runtime member lookup works.
- Well-formedness is assumed. Exposure substitutes without checking bounds.
  `elab/wellformed.rs` establishes bounds separately.
- A solver checks a declaration by **assuming** it. Its binders become rigids,
  and only assumed bounds are facts. Any other declaration's rigid has escaped.
- A quantifier on the left is instantiated with fresh variables. A quantifier
  on the right is skolemized. Skolems live in nested scopes, a variable sees
  only skolems in its scope, and scoped variables are settled by the solver
  itself.
- A union on the right whose terms aren't closed, an overloaded function, or a
  callable's several signatures, is decided by **trials**
  (`solver/alternatives.rs`). Each alternative is judged on a fork, and exactly
  one surviving alternative is chosen. Several survivors are ambiguous and
  record nothing. Neither an expected result nor channels choose an overload.
- Schemas (`solver/schema/`) flatten into positional and keyed lanes.
  Positions are distributed by count, as the runtime binds arguments. A schema
  that only includes `X` is `X`, decided only there.
- Projections (`IndexItem`, `Keys`, `Values`, …) are evaluated in one place,
  `solver/projection.rs`. The result is exact, an upper approximation (actual
  side only), or a lower approximation (expected side only).
- A call is an ordinary judgment: the callee must be below
  `(args) <input >output -> result`. Ambient channels are implicit
  arguments, so they are contravariant.

**Reporting.** Each root carries provenance: origins for its actual and
expected sides. Obligations keep historical labeled edges, so a contradiction
is explained along a path from a root. A contravariant step swaps the sides. A
root made by `Solver::expect` bounds what a rule's result is expected to be.
Contradictions derived from it belong to whoever set the expectation.

| Submodule                                            | Concern                                              |
| ---------------------------------------------------- | ---------------------------------------------------- |
| `types.rs`                                           | IDs, IR terms, diagnostics, provenance, layer types  |
| `vars.rs`                                            | forcing, Tarjan SCC occurs check, variance, defaults |
| `report.rs`                                          | outcomes, contradiction paths, origin propagation    |
| `expose.rs`, `reify.rs`                              | head/schema exposure, MRO, reification, equality     |
| `reduce.rs`, `family.rs`                             | subtype reduction, schema-family cases and folding   |
| `schema/`, `item.rs`, `projection.rs`, `fields.rs`   | schemas, item selection, projections, member schemas |
| `alternatives.rs`, `overlap.rs`                      | trials, disjointness of cases                        |
| `member.rs`, `conform.rs`, `callable.rs`, `call.rs`  | lookup, conformance, calls                           |
| `lattice.rs`, `narrow.rs`                            | joins, meets, widening, narrowing for flow           |
| `unpack.rs`                                          | destructuring patterns                               |
| `nest.rs`                                            | grouped tables/memos/caches, nested solver overlays  |

## Elaboration

`elab/` reads each unit's **surface**, a copy of its declarations taken out of
the syntax tree. After collection, nothing reads syntax trees except lowering,
which lowers bodies. A unit checked from a typelib has a surface and no syntax
tree, and goes through the same passes.

- **Collection and linking.** Collection allocates a `DeclId` per class,
  protocol, alias, function and closure. Linking resolves names across units
  through exports, chasing imports but not aliases. Per-unit conclusions live
  in that unit's **facts**. Only the database, the designated declarations and
  the nominees are global.
- **Kinds** are solved by union-find. **Variances** are inferred as a least
  fixed point over uses, before anything is interned. Private members and
  `(init)` don't count, and `Phantom[...]` fields always do. A typelib's
  variances are taken as written.
- **Signatures**: an omitted annotation is `Unknown`, unless the unit's
  `sound_omissions` setting says otherwise. An omitted ambient channel is an
  unbounded implicit binder.
- **Designated declarations.** Names in a checked `std` (and `strand`) are
  treated specially only when they come from that module. A lookalike elsewhere
  is ordinary. `strand`'s pipe and script channel types are placeholders for
  classes the embedder nominates (`Check::pipes`, `Check::scripts`).
- **Population** interns every signature over its flat group. Every erroneous
  site becomes `Unknown`, so the sealed database keeps every structural
  invariant the solver assumes.
- **Well-formedness and overrides** are checked last, and locally
  (rely-guarantee). Each check assumes only its own declaration's bounds. No
  verdict is cached or fed into another check, so one invalid declaration
  can't make others validate. A check the solver can't decide doesn't pass.
- Recursive aliases must be contractive and regular.

## Typing CFG and lowering

`cfg/` is the graph type flow analyzes, separate from the bytecode CFG (design
in #734). It keeps semantic structure and ignores how the runtime implements
control flow.

- A module is one graph. Its top level is the entry function, and every def,
  method, lambda and field initializer is a function nested in it. Locals are
  hoisted to their function.
- A block holds steps whose expressions stay trees, and a terminal. Only short
  circuits and comprehensions cross blocks mid-expression, through an operand
  stack with `Operand` holes. A statement starts and ends with an empty stack.
- Creating a function is a `Capture` step. A function's entry `Cache` step
  loads the captured variables it may narrow.
- A `finally` is analyzed once per continuation. The stack of `finally` tags a
  block was entered with keys its state and is never joined.
- A `break`, `continue` or `return` in a `do` block leaves during the call
  that the block is an argument of. A `Guard` before the call has phantom edges
  to each target.
- A `do` block's omitted parameter, channel and return types are variables
  its parent owns, so the call it's passed to and the block exchange types as
  captures do.

`lower.rs` follows the bytecode lowerer's shape. Lexical frames mirror the
resolver's scopes, so `(index, depth)` resolutions decode directly.

## Type flow

`flow.rs` is a forward worklist analysis to a fixed point, iterating in
reverse postorder. Each block's state holds, for each variable, its joined
type and whether it may be unassigned. States only grow, and widen at
retreating edges.

- **Flow steps are a hard solver boundary.** Each checking rule (call, member
  use, collection literal, template, `for` item, unpacking) is solved by a
  fresh solver on each run (`flow/rule/`), and only reified types leave it.
  No solver spans steps. Inference within one expression comes from **held
  arguments**: an argument whose expectation depends on the callee's binders
  is evaluated after the call solves them (`Flow::release`).
- **Variables shared between functions** are flow-insensitive. An ivar has one
  accumulator. Its owner narrows a cached copy unless the variable is
  volatile, meaning another function assigns it. Escape tracking decides when
  a capture's cached copy stays valid.
- **Rigids stay in their function.** A value a function gives a variable of
  an enclosing one may hold only the rigids in scope where the variable is
  declared (`Flow::contained`). A `do` block that writes binders is checked
  under their rigids, as a def is, and its value is quantified over them
  (`Flow::generic_block`), while each use still fills its implicit channel
  binders. Its result variable may hold those rigids, since it is only read
  back into that quantified type.
- **Runs.** A unit's functions are split into runs before flow
  (`cfg/split.rs`), by what each captures and assigns. Each run is a rayon task
  with its own database fork. A run's inputs from enclosing runs are fixed
  before it starts.
- **Undecided rules and defaulting.** A rule contributes only once decided.
  Until then it gives bottom. When the queue empties, the rules that the
  earliest stuck block of each function left undecided become defaulting, and
  that block runs again, in rounds. Defaulting is per rule, not per run: a
  rule first reached past a defaulted one runs plain, so the `do` blocks it's
  passed run with what it determines before a default decides anything. A
  final pass reruns every block to record judgments and report problems.
- **Decorator settling** (`flow/settle.rs`) runs flow over a decorated
  declaration's region alone, to find what a public decorated declaration's
  value is.

## Settings and strictness

`settings.rs`: a preset (`strict` or `gradual`) fills every setting, and
`@check` overrides may follow, except for the flags, which follow the preset
alone. Only `sound_omissions` changes what a signature means, and a typelib
holds signatures as elaborated, so it records no setting. Everything else
changes only how a unit's own code is checked and diagnosed, and applies by the
unit doing the check, not the unit that declared what is checked. Undecided
checks are reported at the unit's `undecided` severity (`undecided.rs`). An
internal residual is an error in any unit.

## Typelibs

`typelib.rs`: a module's interface as the database holds it after
elaboration, plus what the database doesn't hold (names, parameter passing,
spans locating definitions, exports and imports). It contains no source and no
bodies. A typelib's declarations are installed as written, never elaborated or
checked again. A name that no longer resolves to what the typelib was written
against reads as unknown and is reported at the import. A malformed typelib is
an error, never a panic. A typelib that depends on nominated `strand` types
records them, and only a check nominating the same types loads it.

`Check::missing` lists the modules the units need that none of them provides.
A driver adds what it can find, from source or typelib, and repeats.

## Outputs and testing

`Checked` borrows none of its units. Its diagnostics are already resolved to
lines and columns. `Analysis` reports judgments by span (`flow`, `value`,
`expected`, `reached`, `callee`, `kind`, `sig`, `variance`, `wf`, …).
`language-regression/tests/typeck` asserts them through annotations in fixture
source. That is where checker behaviour is tested. The solver's own unit tests
(`solver/tests`) cover it in isolation. `Checked`'s hidden `smoke` method
relates every interned type to itself and to top, as a no-panic check.
