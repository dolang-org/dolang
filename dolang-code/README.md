# Do Language Support

VS Code extension providing language support for the Do programming language.

## Features

- Syntax highlighting, indentation-aware editing, folding, and bracket matching
  for `.dol` files and scripts with a `dolang` shebang
- Language server features: diagnostics and quick fixes, hover documentation,
  go to definition, document highlights, outline, semantic highlighting, and
  inlay type hints
- Running scripts (with or without arguments), `dolang` tasks in `tasks.json`,
  and an interactive Do shell with send-selection/line support
- Test Explorer integration for Do projects
- Project commands to build, check, fetch, and update dependencies, plus `doze`
  build and test tasks

## Requirements

- VS Code 1.75.0 or later
- `dolang` and `dolang-lsp` on `PATH`, configured via settings, or downloaded
  automatically from the matching GitHub release

## Usage

### Running Scripts

Open a `.dol` file and click the play button (▶) in the editor title bar, or
run **Run Do Script** / **Run Do Script with Arguments…** from the editor or
Explorer context menu.

For repeatable runs, add a `dolang` task to `.vscode/tasks.json`:

```json
{
    "version": "2.0.0",
    "tasks": [
        {
            "type": "dolang",
            "label": "deploy staging",
            "script": "scripts/deploy.dol",
            "args": ["--env", "staging"]
        }
    ]
}
```

### Interactive Shell

Run **Open Do Interactive Shell** from the Command Palette to open a REPL
terminal, or **Send Selection/Line to Do Shell** from the editor to evaluate
code in the active shell.

### Testing and Projects

Tests in Do projects appear in the Test Explorer, with failures reported inline.

Use the Command Palette or Explorer context menu for project actions:

- **Do: Build Project**
- **Do: Check Project** (diagnostics appear in the Problems panel)
- **Do: Fetch Dependencies**
- **Do: Update Dependencies**

You can also define `doze` tasks in `.vscode/tasks.json` (with `"command":
"bundle"` or `"check"`), or use **Run Build Task** / **Run Test Task**.

## Settings

| Setting                    | Default    | Description                                                                                                    |
| -------------------------- | ---------- | -------------------------------------------------------------------------------------------------------------- |
| `dolang.path`              | `""`       | Explicit path to the `dolang` executable.                                                                      |
| `dolang.lsp.path`          | `""`       | Explicit path to the `dolang-lsp` executable.                                                                  |
| `dolang.autoSaveBeforeRun` | `true`     | Save modified Do files before running scripts, checks, builds, or tests.                                       |
| `dolang.keepTerminalOpen`  | `true`     | Keep the script terminal open after exit until a key is pressed.                                               |
| `dolang.doze.autoFetch`    | `"prompt"` | Whether to fetch dependencies automatically when opening a trusted project (`"auto"`, `"prompt"`, or `"off"`). |
| `dolang.trace.server`      | `"off"`    | Log language server protocol messages (`"off"`, `"messages"`, or `"verbose"`).                                 |

Tool resolution checks explicit settings first, then `PATH`, then a downloaded
release matching the extension version. Use **Re-download Do Tools** to refresh
a downloaded bundle, or **Restart Do Language Server** after updating local
tools.

## Restricted Mode

In an untrusted workspace, only syntax highlighting and basic editing are
enabled. The language server, script execution, tests, project commands,
dependency fetching, and custom tool paths are disabled until the workspace is
trusted.

## Installation

Install a VSIX from the
[GitHub releases](https://github.com/dolang-org/dolang/releases):

```bash
code --install-extension dolang-*.vsix
```

Or build from source:

```bash
cd dolang-code
npm ci
npm run package:vsix
```
