<p align="center">
  <img src="docs/dot-text.png" alt="Do Language mascot and wordmark" width="440">
</p>

<p align="center">
  <a href="https://dolang-org.github.io/dolang/">Documentation</a> · <a href="https://dolang-org.github.io/dolang/playground/">Playground</a>
</p>

Do is a scripting language for CI/CD, DevOps, and automation with terse syntax,
indentation-oriented data declaration, structured concurrency, and system APIs
that are transparent across container and network boundaries.

> **⚠️ Experimental:** Do is early and still taking shape — syntax, the
> standard library, and APIs are all subject to change, and it's not ready
> for production workloads. If the ideas below interest you, this is a good
> time to poke around, try things out, and weigh in.

## Quick Look

<p align="center">
  <img src="docs/cow.png" alt="Do code in Visual Studio Code" width="720">
</p>

<p align="center">
  <img src="docs/cow-run.webp" alt="cow.dol running in a terminal" width="720">
</p>

## Cross-Cross-Platform

Do is cross-platform: it supports Linux, macOS, Windows, and FreeBSD. It's also
cross-cross-platform: any platform can drive the core APIs of any other. The
interpreter stays local while a VFS context selects where system work happens:
the local host, a container, an SSH host, a libvirt guest, across WSL, or
elevated to administrator with sudo or UAC. Filesystem access, running
programs, and more follow the selected target. A script running on Linux or
macOS can edit the registry of a remote Windows host:

```
import ssh winreg

ssh.with winbuild.example.com do
  winreg.open :LOCAL_MACHINE: access: :READ_WRITE: do |root|
    root.create SOFTWARE\Example access: :READ_WRITE: do |key|
      key.set InstallDir C:\Example
```

## Also Included

- Gradual type checking with an expressive static type system.
- Structured concurrency: tasks, fork-join, cancellation, message passing,
  pipelines.
- Pattern matching and destructuring with `match`, `let`, and `bind`.
- Styled terminal output and progress displays.
- A test framework, the `dodo` task runner, and the `doze` package manager for
  checking, testing, bundling, and installing projects.
- Editor support: LSP server, Vim syntax definition, and a VS Code extension
  (build from source in [`dolang-code/`](./dolang-code); not yet on the
  Marketplace).
- A [browser playground](https://dolang-org.github.io/dolang/playground/).

## Included Modules

- **Automation and system integration:** processes, filesystems, containers,
  SSH, WSL, libvirt VMs, privilege elevation, argument parsing, systemd, XDG,
  progress, and terminal output.
- **Windows administration:** the registry, services, accounts, shares, domain
  membership, access tokens, SIDs, ACLs, and security descriptors.
- **Data and protocols:** artifact transfers, HTTP, URLs, JSON, TOML, YAML, XML,
  SQLite, regex, base64, digests, zip, tar, compression, UUIDs, globbing,
  patches, and shell quoting.
- **Concurrency:** strands, cancellation, channels, pipelines, streams, locks,
  and scoped resources.
- **Tooling:** compiler APIs, dynamic loading, testing, and task running.

## Try It

The [playground](https://dolang-org.github.io/dolang/playground/) runs Do in
the browser, with examples to start from.

To run it locally, install a bootstrap archive or build from source by
following [`BUILD.md`](./BUILD.md). Once installed, run the shell or an
example:

```bash
dolang
dolang example/cow.dol
```

See the [Language Guide](https://dolang-org.github.io/dolang/language/)
or follow the
[command-line tool example](https://dolang-org.github.io/dolang/shell/cli-tools/).

## Acknowledgements

Do builds on a lot of excellent Rust ecosystem work.

- Vendored code: `hashbrown`
- Implementation inspiration: `vint64` by Tony Arcieri; `tiny-sort-rs` by Lukas
  Bergdoll
- Runtime and I/O: `tokio`, `futures`, `mimalloc`, `linkme`
- Platform layers: `windows-sys`, `nix`, `libc`, `typed-path`
- Protocols and networking: `reqwest`, `hyper`, `url`
- Data formats: `serde`, `serde_json`, `toml`, `saphyr`, `quick-xml`,
  `postcard`
- Archives and storage: `async_zip`, `async-compression`, `tar-framing` from
  Astral's `astral-codec`, `sqlite-plugin`, `libsqlite3-sys`
- Hashing: `blake3`; RustCrypto's `sha1`, `sha2`, `md-5` and `digest`
- Text, time and patching: `regex`, `jiff`, `bstr`, `diffy`
- Terminal and tooling: `annotate-snippets`, `crossterm`, `indicatif`,
  `rustyline`, `tower-lsp-server`, `wasm-bindgen`

Thanks to the authors and maintainers of these projects.

## License

Do is available under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](./LICENSE-APACHE))
- MIT license ([LICENSE-MIT](./LICENSE-MIT))

at your option.
