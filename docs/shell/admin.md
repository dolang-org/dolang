# Privilege Elevation

The `admin` module queries and acquires administrator privileges in a
cross-platform manner. The elevated block runs in a modified [VFS
context](./vfs.md), so filesystem operations and external programs both use
the elevated identity.

Use `admin.with` for code that requires administrator privileges, such as
installing files to system paths:

```
import admin

admin.with do
  echo "administrator: $(admin.query())"
```

On Unix, `admin.with` uses `sudo`. On Windows, it requests elevation through
UAC. If [`admin.query()`](admin) reports that the current context
is already elevated, the block runs directly without creating another context.

[`admin.session`](admin.session) elevates up front and returns a
[`Session`](admin.Session) that can be entered any number of times until it is
stopped, as [`sudo.session`](#unix-sudo) does. Given a block, it stops the
session when the block exits:

```
import admin

admin.session do |s|
  s.with do run apt-get update
  build_packages()
  s.with do run apt-get install -y ./example.deb
```

A session always elevates, through `sudo` or UAC, even from a context that
already has administrator privileges, since it may later be entered from
another context.

## Running a Script Elevated

The bundled `admin` entrypoint loads a local script, bytecode, or
[bundle](./index.md#script-bundles) and runs it in an elevated context, as
`admin.with` would:

```
dolang -m admin install.dol --prefix /usr/local
```

Only the VFS context is elevated. The interpreter keeps running as the invoking
user, so its bytecode cache and REPL history stay under that user's
directories, whereas `sudo dolang install.dol` would create them as root. On
Windows, it elevates a single run from an ordinary console.

Every argument after the script path is passed through unchanged. Inside the
target script, `shell.program` is the script path and `shell.args` contains only
those trailing arguments. `-m` runs a bundled entrypoint instead, using the same
`-m NAME` spelling as the top-level command line; with no target, it starts the
REPL. `--cd` sets the initial elevated directory; repeat `--env` to set
(`NAME=VALUE`) or inherit (`NAME`) an environment variable, and `--unset-env`
to unset one.

## Unix `sudo`

The `sudo` module provides more granular use of `sudo` on Unix targets.
[`sudo.run`](sudo) elevates one verbatim command:

```
import sudo

sudo.run install -m 0644 example.conf /etc/example.conf
```

It takes the same `stdin:`, `stdout:`, `stderr:`, `mode:` and `policy:` keys as
[`run`](proc.run). They apply to the `sudo` process, so captured output also
carries anything `sudo` or its PAM modules print.

[`sudo.with`](sudo) runs a complete block through a scoped VFS
context:

```
import sudo fs

let shadow = sudo.with do fs.read_str /etc/shadow
```

Both accept `user:` to run as an account other than root. They also accept `cd:`
and `env:` overrides. For `sudo.run`, these use sudo's native `-D` and
`--preserve-env` facilities and remain subject to sudoers policy. `sudo.with`
starts a `dolang-vfs` daemon through `sudo`, connects through a Unix socket
authenticated with a one-time key, and cleans up the session when the block
returns or throws. It also works remotely via an existing SSH context.

With no `env:` entries, `sudo.with` starts from the environment permitted by
`sudo -E` and the active sudoers policy. An explicit value sets a variable,
`nil` unsets it, and `:INHERIT:` captures the current strand value before
elevation.

[`sudo.session`](sudo.session) authenticates up front, so any prompt happens
before a long unattended stretch rather than wherever elevated work first
starts. It takes the same keys as `sudo.with` and returns a
[`Session`](sudo.Session), which can be entered any number of times until it is
stopped. Given a block, it stops the session when the block exits:

```
import sudo

sudo.session do |s|
  s.with do run apt-get update
  build_packages()
  s.with do run apt-get install -y ./example.deb
```

`sudo.with` is a session entered once.

## Windows UAC

On a Windows VFS target, `admin.with` launches an elevated copy of the target's
current executable and communicates with it via a private named pipe. It also
also works when the Windows context was entered from WSL. Cancelling the UAC
prompt raises a permission error.

[`vfs.windows.admin()`](vfs.windows.admin) exposes the
lower-level context when its lifetime must be controlled directly:

```
import vfs.windows

let elevated = vfs.windows.admin()
try
  elevated.with do
    run sc.exe query example
finally
  elevated.stop()
```

Windows does not reliably allow an elevated process to use console handles from
its unelevated parent. Interactive console programs may hang, fail, or produce
no output. Captured or redirected output and pipelines should work correctly.

Since UAC generally requires a user to be physically present, it is not usable
over SSH. However, administrator accounts generally receive a full elevated
token when connecting over SSH, in which case `admin.with` will execute the
supplied block directly.
