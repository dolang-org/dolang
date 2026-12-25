# VFS

Do can perform operations indirectly through the `dolang-vfs` companion program.
VFS[^vfs] contexts power [containers](containers.md),
[SSH remoting](ssh.md), [libvirt guests](../vm/index.md),
[WSL transitions](wsl.md), and [privilege elevation](admin.md).

[^vfs]: Versatile Familiar Spirit

## Architecture

The Do interpreter and program state remain in the original process.
`dolang-vfs` runs on the selected target and performs target-side operations
on the interpreter's behalf:

| Value or operation                                           | Context behavior                                 |
| ------------------------------------------------------------ | ------------------------------------------------ |
| `fs`, `proc.run`, `shell.env`, `shell.cd`, `sys`, `security` | Follow the active target                         |
| VFS-aware extensions                                         | Follow the target as documented by the extension |
| `http` and other network APIs                                | Follow the network route                         |
| `Path` values                                                | Carry a path style, but no target identity       |
| Open files and other handles                                 | Remain bound to the target that created them     |

Contexts may be nested. For example, a local interpreter can enter an SSH host
and then connect to a container VFS on that host. Leaving a context restores
the complete previous target.

## Context Scope

The [`vfs`](vfs) module creates and enters contexts. Call
[`Vfs.with`](vfs.Vfs.with) with a block to enter its context:

```
import sys
  fs:
    - Path
  vfs:
    - launch

let remote = launch do
  run ssh -T -e none server.example.com dolang-vfs --stdio mode: :CHUNK:
try
  remote.with do
    echo $sys.os_info().os
    run hostname
    echo $Path(".").canonical()
finally
  remote.stop()
```

The context is block-scoped. When the block returns or throws, the previous
context is restored. A `Vfs` handle can be entered more than once. Each entry
starts at the working directory captured when the handle was created; `cd`
and environment changes made during one entry do not change the starting state
of later entries.

## Paths, Scopes and Handles

A [`Path`](fs.Path) captures its Unix or Windows path style, but
not a particular host or VFS context. Each operation interprets the path
literally in the current context at the time of use. An absolute path can
therefore name a file on any compatible target, while a relative path also
depends on that context's current working directory.

Constructing `Path` from a string uses the current target's path style.
[`fs.unix.Path`](fs.unix.Path) and
[`fs.windows.Path`](fs.windows.Path) select a style explicitly.
Moving a `Path` between contexts does not retain access to its original target.

Open files and other handles behave differently. A handle is bound to the VFS
context that created it, so operations on it continue to address that context
even when another context is current.

Handles remain valid only while their originating VFS context remains
connected. Calling `stop()`, losing the connection, or leaving a helper that
owns a block-scoped connection invalidates its handles. `ssh.with`,
`docker.with`, `podman.with`, `toolbx.with`, `wsl.with_linux`,
`wsl.with_windows`, `sudo.with`, and `admin.with` all tear down the context
upon leaving the provided block, so any I/O to `File`s opened in the block must
also take place within it. A session from `sudo.session` or `toolbx.session`
lasts across its `with` blocks until `stop()`.

Manually constructed `Vfs` instances are not automatically torn down; that is
the user's responsibility.

## Returning to the Host

[`vfs.with_host`](vfs.with_host) temporarily
returns to the interpreter's original host context:

```
remote.with do
  let remote_name = sub do run hostname
  vfs.with_host do
    echo "remote: $remote_name"
    echo "local: $(sub do run hostname)"
```

`with_host` temporarily reverts the VFS context to the interpreter's startup
context, including its original working directory and environment.

## Network Route

Network APIs follow the active context like files and programs do, but no VFS
forwards networking yet. Outside the host context, connecting, binding,
resolving a name or sending a request throws
[`UnsupportedError`](std.UnsupportedError). This covers [`net`](net) and
[`http`](http) with its server and mock modules.
Passing `network: :HOST:` on entry selects split networking, which sends
network APIs to the host while files and programs go to the target:

```
ssh.with $host network: :HOST: do
  transfer.get $url $dest
```

[`Vfs.with`](vfs.Vfs.with), the `with` methods of sessions, domains and
containers, and the module functions such as `ssh.with` and `docker.with` all
take `network:`. It also goes to the functions that make a `Vfs` or a session,
where it sets the route that later entries use unless they choose their own:

```
let s = ssh.session $host network: :HOST:
s.with do transfer.get $url $dest
s.with network: :TARGET: do run make install
```

[`vfs.with_network`](vfs.with_network) changes the route for part of a block.

Only opening consults the route. A client, listener, stream or response created
on the host stays usable inside any context, so a script can fetch on the host
and write the body to a path on the target.

## Connections

[`vfs.launch`](vfs.launch) connects to any strand which
speaks the VFS protocol on its input and output pipe, typically by immediately
running `dolang-vfs --stdio`.
[`vfs.unix.connect`](vfs.unix.connect) connects to a
`dolang-vfs --listen SOCKET` instance on Unix,
[`vfs.unix.listen`](vfs.unix.listen) waits for an agent to connect to it, and
[`vfs.windows.admin`](vfs.windows.admin)
performs Windows UAC elevation.

To start an agent of your own, bind a socket with `vfs.unix.listen` and run
`dolang-vfs --connect SOCKET` against it. The socket is connectable before the
agent starts, so nothing has to report that the agent is ready, and anything
the launcher writes to standard output, such as `sudo` prompts, stays out of
the way. The listener's [`accept`](vfs.unix.Listener.accept) returns the first
agent that completes the handshake and unlinks the socket.

The connection can be authenticated with a pre-shared key, which both ends
prove knowledge of during the handshake. This is worth doing when the
permissions on the socket cannot adequately gate access to it, as when the
agent runs as another user or in a container with ambiguous or incorrect UID
mapping. Start the agent with `dolang-vfs --key-stdin --connect SOCKET`, write
the key to its standard input as a single length byte followed by that many
bytes, and pass the same key to `vfs.unix.listen`. A connection that fails to
prove the key is dropped without using up the listener. `--key-stdin` works
the same way with `--listen` and `vfs.unix.connect`.

The helpers that start an agent for you — `docker.with`, `podman.with`, their
`build` counterparts, `toolbx.with`, `toolbx.session`, `sudo.with` and
`sudo.session` — do this themselves, generating a fresh key per session.

Unix socket connections and listeners, and Windows administrator connections,
are resolved through the active context. This makes it possible to enter an SSH
host and then connect to a container VFS reachable from that host, or to UAC
elevate from WSL.

Call `stop()` when a manually created handle is no longer needed to shut down
the VFS process and clean up related local resources. Prefer helpers such as
`ssh.with`, `docker.with`, `podman.with`, `wsl.with_linux`, and `admin.with`;
they clean up their VFS sessions when the block returns or throws.

## VFS Entrypoints

The bundled [`ssh`](ssh.md#running-a-script-over-ssh),
[`docker`](containers.md#running-a-script-in-a-container),
[`podman`](containers.md#running-a-script-in-a-container),
[`wsl`](wsl.md#running-a-script-across-wsl),
[`admin`](admin.md#running-a-script-elevated), and
[`libvirt`](../vm/provisioning.md#running-a-script-in-a-guest) entrypoints all
load a local script, bytecode, or [bundle](index.md#script-bundles) and run it
through a target VFS context. They share the same command-line conventions:

- Every argument after the script path is passed through unchanged, including
  arguments starting with `-`. Inside the script, `shell.program` is the local
  script path and `shell.args` holds those trailing arguments.
- `-m NAME` runs a bundled entrypoint instead of a local script, using the same
  spelling as the top-level command line. Entrypoints chain, and scripts are
  still read locally (for example, `dolang -m ssh host -m admin build.dol`).
- With no target script or `-m`, most entrypoints start an interactive REPL in
  the target context.
- `--cd DIR` sets the initial target working directory; repeatable `--env`
  sets (`NAME=VALUE`) or inherits (`NAME`) an environment variable; and
  `--unset-env NAME` unsets one.

## Errors

Target system errors cross the transport without being converted to the
interpreter host's error model. A Windows target returns Windows native error
codes even when the interpreter runs on Linux; see
[System Errors](system-errors.md).

## Version Compatibility

The VFS protocol does not currently negotiate versions. Use `dolang` and
`dolang-vfs` from the same build or release. Other combinations are unsupported
and may fail with a protocol error. Protocol versioning is planned for a
stable release.

## Trust Boundary

!!! warning
    `dolang-vfs` executes arbitrary operations with its target identity. Always
    restrict access to its client endpoint. Do not run the client endpoint on a
    system you do not trust, as a local administrator could possibly take
    control of it. The protocol is not encrypted, so always tunnel it over a
    secure channel such as SSH if traversing a network.
