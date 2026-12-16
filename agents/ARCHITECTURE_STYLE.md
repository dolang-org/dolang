# Architecture Notes

A crate's `ARCHITECTURE.md` is read before working in the crate, alongside the
code. It should hold what the code can't show at a glance. A large subsystem
may have its own `ARCHITECTURE.md` in its directory, linked from the crate's.

## What Belongs Where

- **`ARCHITECTURE.md`**: how the crate is structured (stages, layers, which
  module owns what), invariants and rules that span files, and why the design
  is the way it is, including alternatives that were rejected and why.
- **Module and item doc comments**: how a particular module behaves, its rule
  order, edge cases, and the meaning of its types and fields. Detail next to
  the code is read when the code is, and goes stale less.
- **`docs/`**: semantics a user of Do sees. Link to it rather than restating
  it.
- **Issues**: planned or speculative work. Leave a one-line pointer to the
  issue where the design anticipates it.

## Writing and Editing

- Don't list APIs, functions or fields; name the few that anchor a section and
  let rustdoc cover the rest.
- Don't narrate history or describe a fix. State the current design; a past
  bug is worth a sentence only as the reason for a rule.
- Edit the section a change affects instead of appending a note to the end.
  Remove text the change made false.
- Before moving detail into doc comments, check what they already say; the
  doc comment is often newer.
- Link modules and items by path in backticks; check that each still exists.
- Keep a crate's notes short enough to read in one sitting: a few thousand
  words at most. If a subsystem needs more, give it its own file.
