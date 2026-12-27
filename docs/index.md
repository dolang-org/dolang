# Do Language

Do is a scripting language for CI/CD, DevOps, and automation with terse syntax,
indentation-oriented data declaration, gradual typing, structured concurrency,
and system APIs that are transparent across container and network boundaries.

!!! warning "Experimental Language"
    Do is early and still taking shape — syntax, the standard library, and
    APIs are all subject to change, and it's not ready for production
    workloads. If the ideas below interest you, this is a good time to poke
    around, try things out, and weigh in.

## Cross-Cross-Platform

Do is cross-platform: it supports Linux, macOS, Windows, and FreeBSD. It's also
cross-cross-platform: any platform can drive the core APIs of any other. The
interpreter stays local while a [VFS context](./shell/vfs.md) selects where
system work happens: the local host, a container, an SSH host, a libvirt guest,
across WSL, or elevated to administrator with sudo or UAC. Filesystem access,
running programs, and more follow the selected target, so the same function
works on each:

```
import fs sys

def inspect_target()
  echo "$(sys.os_info().os): $(fs.Path(".").canonical())"
  run hostname

inspect_target()

import ssh
ssh.with build.example.com do inspect_target()
```

Platform-specific APIs follow the target, not the host. A script running on
Linux or macOS can edit the registry of a remote Windows host:

```
import ssh winreg

ssh.with winbuild.example.com do
  winreg.open :LOCAL_MACHINE: access: :READ_WRITE: do |root|
    root.create r"SOFTWARE\Example" access: :READ_WRITE: do |key|
      key.set InstallDir r"C:\Example"
```

Contexts compose, so a local interpreter can enter an SSH host and then a
container on that host. APIs that are not VFS-aware, such as HTTP clients,
continue to run in the interpreter process.

## Language at a Glance

**Shell-like commands.** Bare words are strings; `$` introduces variables and
compact expressions.

```
run gcc -o main main.c -Wall -Werror -lm
```

**Full expressions.** Parentheses switch to expression syntax with operators
and calls, and can span lines.

```
let total = (price * tax_rate + shipping)
```

**Structured data.** Vertical layout builds nested values without a separate
data language.

```
let config = $
  host: localhost
  port: 8080
  features:
    - logging
    - metrics
```

**Patterns.** `match`, `let`, and `bind` destructure sequences, records, and
keyed values.

```
let label = match value
  Int(n) if (n < 0) => "negative"
  0 | 1 => "small"
  _ => "other"
```

**Gradual types.** Optional annotations are checked before the script runs;
`@check strict` opts a file into full checking.

```
def connect :host@Str = "localhost" :port@Int = 8080 -> Str
  "$host:$port"
```

**Structured concurrency.** Tasks, fork-join, cancellation, message passing,
pipelines.

```
let results = fork
  do build linux
  do build windows
  do build macos
```

## Declarative Meets Procedural

Structured data and executable blocks use the same syntax and runtime:

```
import progress podman

let PACKAGES = $
  - gcc
  - node

progress.with do podman.build
  from: fedora:42
  run: do progress.show
    total: $PACKAGES.len
    message: installing packages
    icon: 📦
    do |i|
      for pkg = PACKAGES
        i.update message: "installing $pkg"
        run dnf install -y $pkg
        i.delta()
  tag: my-image
```

The list, progress call, and loop are ordinary Do values and code. The `run:`
value is a function executed inside the build container's VFS context.

## Included Features

**Automation and system integration** — external programs
([`proc.run`](proc.run)), filesystems ([`fs`](fs)), containers
([`docker`](docker), [`podman`](podman), [`toolbx`](toolbx)),
[SSH](ssh), [WSL](wsl), [virtual machines](./vm/index.md)
([`libvirt`](libvirt)), privilege elevation ([`admin`](admin),
[`sudo`](sudo)), argument parsing ([`Args`](args)), system integration
([`sys`](sys), [`systemd`](systemd), [`xdg`](xdg)), identity and access
control ([`security`](security)), Windows administration
([`winreg`](winreg), [`winscm`](winscm), [`winnet`](winnet)), and safe
terminal output ([`term`](term), [`progress`](progress)).

**Data and protocols** — artifact [transfers](transfer), [HTTP](http),
[URLs](url), [INI](ini), [JSON](json), [TOML](toml), [XML](xml), [YAML](yaml),
[SQLite](sqlite), [regex](regex), [base64](base64), [digests](digest),
[zip](zip), [tar](tar), [compression](compress), [time](time),
[UUIDs](uuid), [glob](glob), [patch](patch), and [shlex](shlex).

**Concurrency** — [`strand`](strand) provides structured concurrency,
cancellation, channels, pipelines, streams, locks, and scoped resources.

**Tooling** — a [type checker](./types/index.md), a
[test framework](./shell/testing.md), the [`dodo`](dodo) task runner,
[projects](./tooling/index.md) and the [`doze`](./tooling/doze.md) package
manager, the [language server](./tooling/lsp.md) and
[VS Code extension](./tooling/vscode.md), a REPL, and a
[browser playground](https://dolang-org.github.io/dolang/playground/).

## Explore

**New to Do?** Start with the [Language Guide](./language/index.md).

**Want to see it in action?** Follow the
[command-line tool worked example](./shell/cli-tools.md).

**Curious about the VFS model?** Read the [VFS Guide](./shell/vfs.md).

**Want static checking?** Read the [Type Guide](./types/index.md).

**Provisioning machines?** Read the [VM Guide](./vm/index.md).
