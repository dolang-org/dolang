# dolang-lsp Architecture

LSP server for Do, on `tower-lsp-server` and `tokio`. Every change recompiles
the document for diagnostics and semantic tokens. Type checks run per
workspace once edits settle. Hover, inlay hints, go to definition and find
references read the result. Language-level lookups shared with the playground
are in `dolang-private-ide`.

| Module           | Owns                                                        |
| ---------------- | ----------------------------------------------------------- |
| `backend.rs`     | Handlers, the worker thread, the applier, request answering |
| `workspace.rs`   | Roots, members and revisions, module lookup, check validity |
| `interface.rs`   | What a check reads of a module without checking its source  |
| `lookup.rs`      | Declarations in the modules a check saw, by module and name |
| `module_path.rs` | The configured module path and containment of what it reads |
| `settings.rs`    | `.dolang-lsp.toml`                                          |
| `site.rs`        | Exports of programs installed with `doze install`           |
| `signature.rs`   | The one form hover writes signatures in                     |
| `typelib_index`  | Bundled typelibs and sources embedded at build time         |

## Threads

Handlers run on the event loop and never compile. They update document state
before their first `await`, so notifications apply in the order the client
sent them. A worker thread compiles each revision, then type checks
workspaces once their tables settle. An applier task publishes what the
worker made, but only for revisions that are still current. Requests wait for
the projection of the current revision, and fall back to the last published
one when the worker passes over a revision. The ordering rules are in the
`backend.rs` module doc.

## Workspaces And Revisions

A workspace is a root (the nearest ancestor with a `doze.toml` or a `.git`,
else the document's directory) with its settings. Its members are the
documents in it that are open for any reason: in the client, or as a module a
check imports. A member is one immutable revision, an `Arc` that new text
replaces in the workspace's table. Whoever holds an older one keeps it and can
tell it is stale. The workspace lock guards only the table. Reading files,
compiling and checking happen outside it.

Open documents are matched to modules by the module path, not by URI, and a
buffer the client has open stands in for its file. A nested root (a
submodule) owns its buffers, so an enclosing workspace reads the file.
`untitled:` buffers are scripts that nothing imports.

## Check Validity

This is the central design. A check runs the members whose checks aren't
valid, together with the closure of their imports, in one checker run, so
documents that share modules share a check. A member's check records what each
module in its closure looked up to: a member, an interface, or nothing, held
weakly. The check is valid while every one of those still looks up the same.

Validity is derived. A change to the table needs no bookkeeping beyond the
change itself: replacing a member invalidates whatever was checked against it
and nothing else. A check that finishes against a member replaced meanwhile is
invalid on arrival and runs again. Installed exports and bundled modules are
interfaces compared by pointer, so a reinstall invalidates the checks against
it the same way.

A valid check of a module writes its typelib, and later checks read that
typelib instead of the source. A module whose source stops compiling keeps its
last good typelib for its importers.

Checks keep the units they read from source, and interfaces carry their
sources, so cross-module hover, go to definition and find references find
declarations in exactly what the analysis was computed against. Find references
identifies a declaration by module and name (`lookup::Name`), not by node,
because different checks may hold different revisions of a module.

## Trust Boundary

Configuration comes from whatever tree the editor opens, so it is untrusted.
Everything it directs the server to read stays inside the workspace root:
roots are canonicalized and contained, module files are rechecked at open,
opened non-blocking, verified as regular files and read up to a size limit.
A check compiles at most `MAX_MODULES` sources. Reading never runs code.

The site directory (`site.rs`) is the one place read outside a root. It
belongs to the user, not to the opened tree, and reading a bundle runs
nothing in it. Only workspaces without a `doze.toml` see it.

## Bundled Typelibs

`dodo install` uses the newly built `dolang` to regenerate typelibs for the
bundled library in one `compile typelib` run. It copies each module's source
beside its typelib, then sets `DOLANG_LSP_TYPELIB_DIR` for the LSP build,
whose build script validates and embeds them. Ordinary builds embed an empty
index, so checks know no bundled module and hover has no bundled docs.
`dodo lsp-test` builds the directory the same way and runs the crate's tests
against it; tests that need the bundle return early without it. dolang-lsp is
not a default workspace member, so `dodo cargo-test` doesn't build it a second
time without the bundle.
