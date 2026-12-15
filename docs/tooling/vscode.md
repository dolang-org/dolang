# VS Code

The `dolang-code` extension adds Do support to VS Code, using the
[language server](./lsp.md) for most of its editing features.

## Features

- Syntax highlighting, indentation-aware editing, folding and bracket matching
- Language server integration: diagnostics with quick fixes, hover
  documentation, go to definition, document highlights and outline, semantic
  highlighting, and inlay hints with checked binding types
- Recognition of extensionless scripts by a `dolang` shebang line
- Running scripts, with or without arguments, and an interactive Do shell
- A [project](./index.md)'s tests in the Test Explorer
- Building and checking projects with [`doze`](./doze.md)

## Installation

Install the extension from the VSIX file:

```bash
code --install-extension dolang-*.vsix
```

The extension needs `dolang` and `dolang-lsp`. It uses, in order:

1. The paths in the `dolang.path` and `dolang.lsp.path` settings
2. The tools in `PATH`; on Unix, `dolang-vfs` must be installed beside `dolang`
3. Tools downloaded from the GitHub release matching the extension's version

## Running Scripts

Click the play button (▶) in the editor title bar, or right-click a file and
select "Run Do Script". "Run Do Script with Arguments…" prompts for arguments,
separated by spaces and quoted as in a shell. A script runs with its project's
module path.

To save argument sets, add `dolang` tasks to `.vscode/tasks.json`. Relative
`script` and `cwd` paths resolve against the workspace folder, and `cwd`
defaults to the script's directory:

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

"Open Do Interactive Shell" starts a REPL, and "Send Selection/Line to Do
Shell" runs the selection or current line in it.

## Projects

The Test Explorer shows the tests of each project in the workspace and runs
them with [`doze test`](./doze.md#testing). **Do: Build Project** runs
`doze bundle` and **Do: Check Project** runs `doze check`, with the check's
results in the Problems panel. All three need the language server, which finds
each project's root.

`doze` tasks run the same commands from `tasks.json`, with extra arguments:

```json
{
    "type": "doze",
    "command": "bundle",
    "args": ["--shebang", "/usr/bin/env dolang"]
}
```

## Restricted Mode

In an untrusted workspace, the extension provides syntax highlighting and
editing support only: the language server doesn't start, and nothing can be
run, including listing tests, which loads the test modules.

## Troubleshooting

The "Do" output channel logs which tools were used and where they came from.
The language server's output appears in the "Do Language Server" output
channel; `dolang.trace.server` adds a trace of its messages.
