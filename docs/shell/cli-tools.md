# Building CLI Tools

Do's standard library includes [`args`](args) for declarative argument parsing,
[`progress`](progress) for live terminal progress bars, and
[`strand.pool`](strand.pool) for structured concurrency. Together they cover
most of what a standalone command-line script needs.

## Example

[`example/download.dol`](https://github.com/dolang-org/dolang/blob/master/example/download.dol)
downloads files concurrently with progress reporting:

```
#!/usr/bin/env -S dolang --fail warning
import args fs http io progress strand url

def download client url
  let name = url.name
  if !name
    throw std.ValueError "no identifiable file name: $url"
  client.get $url do |resp|
    let len = resp.headers.get content-length
    let success = false
    try
      fs.open $name w do |file| progress.show
        message: $name
        total: (len && int len)
        units: :BYTES:
        do |w| io.copy $w.track(resp.io()) $file
      success = true
    finally
      if !success
        fs.remove $name ignore: true

args.with
  help: Download files over HTTP(S)
  limit:
    kind: :OPT:
    short: l
    parse: $int
    help: Maximum concurrent downloads
    default: 4
  urls:
    kind: :ARG:
    collect: true
    help: URLs to download
    parse: $url.Url
  do |args| progress.with do
    let client = http.Client()
    strand.pool $args.limit $args.urls do |url|
      download $client $url
```

### Argument Parsing

[`args.with`](args) describes the command line and invokes its block with an
[`Args`](args.Args) of converted values. Each option or argument is keyed by
the name its value is read under, and `kind:` tells which it is. `parse:`
specifies how to parse the argument from a string, e.g. `parse: $url.Url`
ensures that `download` receives URL objects. `collect: true` gathers the
remaining positional arguments into an array. The checker types each field from
its spec: `args.limit` is an `Int` and `args.urls` an `Array[url.Url]`.

### Progress Indicators

[`progress.with`](progress.with) activates progress rendering for the duration
of its block, and [`progress.show`](progress.show) creates a child indicator
with a label (`message:`), an optional `total:`, and display `units:`. When
`total:` is `nil` (for example, when `content-length` is absent), the indicator
renders as a spinner instead of a progress bar.

Calling `w.track(resp.io())` wraps the response [`Io`](io.Io) stream so that
every byte read by `io.copy` advances the indicator automatically.

### Structured Concurrency

[`strand.pool`](strand.pool) feeds URLs
lazily to a worker pool of `args.limit` strands. The call is scoped, waiting for
all work to finish (or an uncaught error to propagate, in which case remaining
workers are canceled) and cleaning up the pool on exit.
