# Do Language Plugin for Claude Code

Provides Do (`.dol`) language support for Claude Code:

- **`dolang` skill** (synced from
    [`agents/skills/dolang/SKILL.md`](../agents/skills/dolang/SKILL.md))
- **LSP integration** via `.lsp.json` using `dolang-lsp`

## Prerequisites

Install `dolang` and `dolang-lsp` somewhere on your `PATH`:

- **From a release archive:** Download the appropriate archive from
  <https://github.com/dolang-org/dolang/releases> and unpack its binaries into a
  directory on your `PATH` (for example `~/.local/bin`).
- **From source:** See [`BUILD.md`](../BUILD.md) and run
    `dodo install --prefix ~/.local` (or build `dolang-lsp` with
    `cargo build --release --bin dolang --bin dolang-lsp --bin dolang-vfs`).

Verify that `dolang-lsp` is reachable:

```bash
which dolang-lsp
```

## Installation

Add the `dolang-org/dolang` marketplace and install the plugin:

```bash
claude plugin marketplace add dolang-org/dolang
claude plugin install dolang@dolang
```

## Maintenance

`skills/` is synced from `agents/skills/` at the repository root. After editing
the canonical skill, run:

```bash
dodo sync-skills
```
