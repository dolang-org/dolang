# Module Paths and Caching

## Module Resolution

When a script imports a module, the shell resolves it by searching configured
module paths, followed by bundled modules. The **current directory is not
searched by default**.

### Module Search Paths

Modules are resolved in this order:

1. Paths supplied with repeatable **`--module-path <path>`** options, in the
   order specified

2. Modules bundled with `dolang`

For example, `dolang --module-path ./lib --module-path ../shared script.dol`
searches `./lib`, then `../shared`, then the bundled modules.

A [script bundle](../spec/bundles.md) searches its own `lib/` before
these. A script that imports third-party modules should be a
[project](../tooling/index.md), which `doze run` runs with its `lib/` on the
module path.

### File Resolution

Dotted module names map to file paths. For a module name like `foo.bar.baz`,
the shell tries:

1. `<search_path>/foo/bar/baz.dol`, then `<search_path>/foo/bar/baz.dolc`
2. `<search_path>/foo/bar/baz/_.dol`, then
   `<search_path>/foo/bar/baz/_.dolc`

A `.dolc` file holds precompiled bytecode. A module's source can sit beside the
directory of its submodules, as `foo.dol` with `foo/bar.dol`, or inside it, as
`foo/_.dol`. No module is named `_`, so `import foo._` fails.

```
import mylib
# Searches for mylib.dol or mylib/_.dol in module paths
```

## Bytecode Cache

The shell caches compiled bytecode to speed up subsequent loads. The cache is
stored in a central location:

| Platform | Location                                           |
| -------- | -------------------------------------------------- |
| Linux    | `${XDG_CACHE_HOME:-$HOME/.cache}/dolang/bytecode/` |
| macOS    | `~/Library/Caches/dolang/bytecode/`                |
| Windows  | `%LOCALAPPDATA%\dolang\cache\bytecode\`            |

Cache files are named by a Blake3 hash of the compilation mode, `--diagnose`
and `--fail` levels, prelude bindings, and the source file's absolute path, size
and modification time, with a `.dolc` extension. Changing the source changes
the name, so the old entry is no longer used. A cached file that fails bytecode
verification is recompiled.

This happens automatically and requires no configuration. `--no-cache`
disables the cache.

For programmatic loading from Do code, use the [`exec`](exec) module. It
shares this cache. A source read through another VFS context, such as a remote
or container one, is identified by a hash of its content instead.
