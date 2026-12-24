# Documentation Style

Keep prose in `docs/` and in doc comments direct and technical. The recurring
problems these address were AI-generated verbosity — if a sentence reads like
filler, cut it.

## Voice and Brevity

### Audience and Order

- **Write for linear reading.** Introduce every term, syntax form, and concept
  before relying on it in prose or an example. If an early example must touch
  a later topic, simplify the example or link forward.
- **Progress from common to specialized.** Start with the basic form a reader
  needs first; save variations, interactions, and edge cases for later
  paragraphs or sections. (Inside a section whose terms are already known,
  still lead with the rule.)
- **Define once and link on first use.** Don't re-explain a concept documented
  on another page; link to it where it first appears rather than assuming the
  reader has already read that page.
- **Describe the contract, not the implementation.** Write what a user observes
  — inputs, outputs, errors, and rules — not how the parser, checker, VM, or
  native crate produces them. Leave internals in `ARCHITECTURE.md` or source
  comments (outside `docs/vm/` and `docs/rust-api.md`). Compare:
    - Good: "Type annotations are checked statically and have no runtime
      effect."
    - Bad: "Type annotations are processed by the static checker and erased
      before execution, so the VM never inspects them at runtime."

### Narrative Docs

Before editing a page under `docs/`, read a neighboring section (or
[`docs/language/variables.md`](../docs/language/variables.md)) and match its
density and tone.

- **Lead with the rule.** Open each section and paragraph with the behavior or
  rule; follow with exceptions and edge cases.
- **Use short, active sentences with concrete subjects.** Write "The checker
  rejects…", not "It should be noted that the checker will reject…".
- **Default to prose for explanations.** Don't turn two sentences of prose into
  bold-lead-in bullets. Use bullets for parallel rules and tables for mappings
  or comparisons.
- **Cut meta-commentary and hedges.** Drop "Note that", "It's worth noting",
  "In this section", "simply", "just", "as mentioned above", and recap
  sentences at the end of short sections.
- **State current behavior.** Don't narrate history or past changes.
- **Show, don't over-explain.** Compare:
    - Good: "Assignment does not declare a variable; bind it first with
      `let`, a parameter, `for`, or `bind`."
    - Bad: "It's worth noting that assignment simply reassigns an existing
      variable rather than declaring a new one. In other words, make sure the
      variable has already been bound earlier (for example, via `let`, a
      function parameter, `for`, or another binding form) before assigning to
      it."

### General and API Reference

- **Lead with what it does, not what it is.** One-line descriptions should
  state the function/type's purpose directly, not narrate it.
    - Good: `Computes the BLAKE3 digest.`
    - Bad: `Computes the BLAKE3 digest of a string or binary value and returns
      the raw digest bytes.` (the signature already says what it takes and
      returns)
- **Don't restate what the annotations show.** Prose shouldn't repeat a
  parameter's or return value's type.
- **Don't list interface methods on every concrete type.** If `Blake3`
  implements `State`, say so once — don't re-list `update`, `digest`, etc.
  on the `Blake3` page. Link to `State` instead.
- **Use Do-native terminology.** Say "callable" or "block", not "thunk". Say
  "supertype", not "nominal base type".

## API Reference

The API reference under `docs/api/` is generated from doc comments in Do
sources. Never write or edit pages there; the directory is not checked in.
`dodo mkdocs` extracts each module with `dolang -m compile extract --doc`,
writes a page for the module and one for each documented public class, and
renders them with the mkdocstrings handler in `docs/mkdocstrings_handlers/do/`.
LSP hover text for imported and prelude names comes from the same doc
comments, which the server reads in the modules' sources.

Documented modules live in:

- `dolang-shell-modules/lib/` — modules written in Do, documented where they are
  implemented.
- `dolang-shell-modules/stub/` — stubs for native modules. A
  stub declares a module's public API, with `...` as each body, to carry
  its documentation and type annotations. Keep it in step with the native
  module.

A file `foo/bar.dol` documents module `foo.bar`. Only `pub` declarations are
extracted, and the pages leave out undocumented ones.

### Doc Comments

A block of comment lines directly above a declaration documents it; a blank line
ends a block. A block on the first line of a file (after any `#!` line)
documents the module, so a blank line must separate it from the first
declaration's block.

The handler lays out the page: signature headings, parameter tables, and the
tables of a module's types and functions. A doc comment holds only prose, in
this order:

1. A brief first paragraph. A class's first paragraph is its summary in the
   module's table of types.
2. Further paragraphs, if needed.
3. Sections as `##` headings, omitting any that don't apply: `## Returns` (only
   when it says more than the return type), `## Errors`, `## Example`.

A short code fence may follow the opening paragraphs without a heading. Once a
section begins, a later code fence goes under its own `## Example` rather than
inheriting the preceding section. Don't use bold text as a substitute for a
section heading.

When more than one exception is worth documenting, use a table with
`Exception` and `Condition` columns so each exception's meaning is explicit.
Single exceptions may use concise prose. Do not document incidental exceptions
such as cancellation or interruption unless they are part of the API's
specific contract.

A parameter's doc comment goes on the parameter itself, so declare documented
parameters vertically. The first paragraph becomes the parameter's row in the
table; later paragraphs become a subsection of its own, which may use nested
headings. A declaration with a parameter table has its signature heading
abbreviated to its first few required positional parameters.

```
# Pulls an image.
pub def pull
  # Image name or ID.
  image @ Str
  # Registry to pull from; the configured default when omitted.
  :registry @ Str = ...
do -> Image
  ...
```

### Types

Annotations supply the Type column, the return type after a signature heading,
and a field's type, with names linked to their documentation:

- Annotate what a caller may pass. A keyword to omit rather than pass `nil` is
  `:limit @ Int = ...`; a parameter that accepts `nil` is `@ (Int | nil)`.
- A native property is a method marked `#[getter]`, with its type as the return
  type: `pub def len self -> Int`.
- Name a type from another module with a type-only import item (`- @Iter`) when
  the module is otherwise unused.
- Leave out an annotation on a parameter that accepts anything.
- Annotate an overloaded function's `@def` overloads, not its implementation,
  whose annotations have no effect but for a method's receiver.

### Declarations in Stubs

- Write a declaration without parameters as `def name()`; `def name` directly
  followed by its body is a syntax error.
- A constructor is the special method `(init)`. A method on the type object is
  marked `#[class]` and still declares `self`. Its `@def` overloads take that
  scope from it and can't be decorated.
- Qualify a superclass from another module: `class Error: std.RuntimeError`. A
  class names one runtime supertype; name any other type it implements as a
  type-only supertype, as in `class Blake3: @State`.
- Give a module value its literal when it has one (`pub let PI @ Float =
  3.141592653589793`), and otherwise `...`, as in `pub let args @ Args = ...`.
  Fields whose values the native implementation supplies also use `...`, as in
  `pub field name @ Str = ...`. Protocol fields cannot have defaults.
  Evaluating a `...` value raises an error, as a `...` function body does.
- Write every parameter default as `...`. A default only makes the parameter
  optional; state its value in the parameter's doc comment, as in "True by
  default."

### Links

Link to another documented name by its identifier, as in
``[`Str`](std.Str)`` or ``[`Regex.match`](regex.Regex.match)``. A doc comment's
relative links resolve against the page that renders it, not the source file.
Link to a heading on the same page through the page itself
(`[section](./index.md#anchor)`), never a bare `[section](#anchor)`.

## Code Examples

- **Use plain fences.** The MkDocs setup handles highlighting without a language
  tag. A fence tagged `playground` renders the same, plus a link that opens the
  example in the browser playground; use it for examples that run there.
- **Don't include `import` lines** in examples unless the example is
  specifically about importing. API doc examples should assume the module's
  exports are in scope. In a `playground` fence, write the imports the example
  needs on lines starting with `#>`, which the page hides but the playground
  runs.
- **Use Do idioms in examples.** At statement level, prefer `$x.method()` and
  vertical layout over wrapping everything in `(...)`. Break long lines with
  here strings or vertical argument lists, not by cramming into one line.
- **Module-qualify only when the reader might be confused.** Within a module's
  own doc page, use bare names: `Blake3()` not `digest.Blake3()`.

## Factual Accuracy

- **Don't invent behavior.** If you haven't verified how a function handles
  edge cases, don't document edge-case behavior. Missing docs can be added
  later; wrong docs cause bugs.
- **Don't document removed or renamed features.** If the code doesn't have
  a "current directory" module search, don't document it. Check the
  implementation when uncertain.
- **Avoid "notes" that merely re-explain the obvious.** E.g. after showing
  `for i = (0..5)` with a comment giving its output, don't add a sentence
  repeating that it counts from 0 to 4.
