# Compiler Frontend Architecture (dolang-compile)

`dolang-compile` turns Do source into bytecode, and separately type checks sets
of units. The type checker (`src/typeck/`) is larger than the rest of the crate
combined and has its own document:
[`src/typeck/ARCHITECTURE.md`](src/typeck/ARCHITECTURE.md).

## Pipeline

`Config::unit` runs the front half and returns a `Unit`. `Unit::emit` runs the
back half and writes bytecode. Type checking (`typeck::Check`) takes several
`Unit`s and never feeds back into compilation.

| Stage         | Module(s)           | Output                                            |
| ------------- | ------------------- | ------------------------------------------------- |
| Lex           | `lex.rs`            | tokens, with indentation as indent/dedent         |
| Parse         | `parse/`            | AST (`ast/`)                                      |
| Elaborate     | `elab.rs`           | name resolution and control-flow checks, in place |
| Resolve types | `resolvety.rs`      | type-name resolutions, in place (optional)        |
| Index         | `doc.rs`, `doc/`    | document table for tooling (optional)             |
| Lower         | `lower.rs` → `cfg/` | bytecode CFG                                      |
| Emit          | `emit.rs`           | bytecode and debug table                          |

The parser is recursive descent with Pratt parsing for operators. Its
`ExprMode` (`Shell`, `Compact`, `Full`) is the language's three syntactic
levels: statement level, after `$`, and inside brackets.

Elaboration resolves every variable to a lexical `(index, depth)` and keeps
where each binding came from in the variable itself, so neither lowering nor
emission needs a side table. It also finds captures and exports, and rejects
misplaced `break`, `continue` and `return`. A unit that fails to elaborate
is never lowered, and its types are not resolved.

Type names resolve apart from values, and only when documenting or type
checking (`Config::document`, `Config::typecheck`). A resolution (`TypeRes`)
counts frames outward, each a binder group or a lexical scope, and selects an
entry of the frame it reaches. A lexical scope numbers its type-only
declarations (type-only imports, `@let` aliases, `@class` protocols) apart from
its variables. `resolvety` must not change anything lowering reads. Document
indexing pushes the same frames as type resolution, so a resolution means the
same thing to both. Lowering ignores document metadata.

## Units and shared tables

`Compiler` holds the per-unit tables: the source file and line table, symbols,
binary strings, constants, and argument pack/unpack signatures (`sig.rs`). A
`Unit` keeps them frozen beside the elaborated AST, so diagnostics are
resolved lazily, and a `Unit<'static>` can be sent and shared between
threads. Emission thaws the same tables. The LSP and the type checker both
hold `Unit`s long-term, so a `Unit` must stay self-contained.

## Two control-flow graphs

`cfg/` is the bytecode CFG that `lower.rs` builds and `emit.rs` linearizes: a
stack-machine graph whose instructions are VM operations, with `try` bodies
and non-local exits implemented as the runtime does them (closures,
`NlGuard`). `typeck/cfg` is a separate graph built for type flow, which keeps
semantic structure instead. Neither is derived from the other, so new syntax
is lowered twice: `lower.rs` and `typeck/lower.rs`.

## Spans

`source::Span` is a byte range, used wherever source is sliced: lexer, parser,
elaborator and both lowerings. Diagnostics use `diag::Span`
(`dolang_bytecode::span::Span`): a line, a character column and a length
packed in a `u64`, which is what editors locate by. Finding a span's end or
bytes needs the source (`Unit::end`, `Unit::byte_range`, `Unit::text`). A
unit's own diagnostics are relative to it. Type checker diagnostics carry a
`SourceSpan` naming the unit, since one diagnostic can point into several.

## Debugging

With the `debug` feature, setting `DOLANG_EXPORT_DOT` writes each unit's AST
(before and after elaboration) and bytecode CFG as DOT files into the
directory it names. The type checker traces under the `typeck.*` topics of
`DOLANG_DEBUG` (see `typeck/trace.rs`).
