# Do Language Plugin for Antigravity

Provides Do (`.dol`) language support for Google Antigravity (`agy` CLI, IDE,
and app):

- **`dolang` skill** (synced from
    [`agents/skills/dolang/SKILL.md`](../agents/skills/dolang/SKILL.md))
- **LSP bridge over MCP** via [`mcpls`](https://github.com/bug-ops/mcpls) and
    `dolang-lsp`

## Prerequisites

**1. `dolang` and `dolang-lsp` on `PATH`:**

- **From a release archive:** Download the appropriate archive from
  <https://github.com/dolang-org/dolang/releases> and unpack its binaries into a
  directory on your `PATH` (for example `~/.local/bin`).
- **From source:** See [`BUILD.md`](../BUILD.md) and run
  `dodo install --prefix ~/.local` (or build with
  `cargo build --release --bin dolang --bin dolang-lsp --bin dolang-vfs`).

**2. `mcpls` on `PATH`** (needed only for the `dolang-lsp` MCP server):

- Install `mcpls` and ensure the binary is on your `PATH`.
- Verify the bundled config detects `dolang-lsp`:

```bash
mcpls --config dolang-agy/mcpls.toml doctor
```

## Installation

Validate and install from a checkout:

```bash
agy plugin validate --strict ./dolang-agy
agy plugin install ./dolang-agy
```

Or validate directly from GitHub:

```bash
agy plugin validate https://github.com/dolang-org/dolang/tree/main/dolang-agy
```

## Maintenance

`skills/` is synced from `agents/skills/` at the repository root. After editing
the canonical skill, run:

```bash
dodo sync-skills
```
