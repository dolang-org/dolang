# HTTP Server

The [`http.server`](http.server) module serves HTTP from a script. It is meant
for small jobs: a webhook receiver, a status page, a directory of build
output, or the other end of a test.

## Serving Requests

[`serve`](http.server.serve) binds a socket and calls a handler with each
[`Request`](http.server.Request) until the calling strand is canceled:

```
import http.server: {serve}

serve port: 8080 do |req|
  if (req.method == "GET" && req.path == "/health")
    req.respond "ok\n"
  else
    req.respond status: 404 "not found\n"
```

A request has a `method`, `path`, `query`, `headers` and [`url`](url.Url), and
its body is read once, whole with `body()` or as a stream with `io()`. A
handler that returns without responding gives the client a 500.

Connections are served concurrently, each on its own strand, up to
`connections:` at once. An HTTP/2 connection also handles up to `requests:` at
once.

An error from the handler gives the client a 500. A
[`BrokenPipeError`](sys.BrokenPipeError) is dropped, since it means the client
left. Any other [`RuntimeError`](std.RuntimeError) goes to `on_error:`, which
by default throws it again and so ends `serve`. Pass a callable to carry on:

```
serve port: 8080 $handler on_error: do |err|
  echo "request failed: $err"
```

## Responding

[`respond`](http.server.Request.respond) sends one response, with `status:`
and `headers:`. Its body takes three forms:

```
# Whole: a string or binary value.
req.respond status: 201 headers: {"content-type": "application/json"} $text

# Drained: a readable stream, sent as it is read.
fs.open report.pdf do |file|
  req.respond $file headers: {"content-type": "application/pdf"}

# Written: a block that writes to the response.
req.respond do |out|
  for line = lines
    out.write "$line\n"
```

The [`Response`](http.server.Response) a block gets is a write-only
[`Io`](io.Io), so anything that writes to a stream can produce the body:

```
req.respond headers: {"content-encoding": "gzip"} do |out|
  compress.compress $out :GZIP: do |packed|
    packed.write $text
```

## Serving Files

[`files`](http.server.files) returns a handler that serves a directory. A path
that names a directory serves its `index.html`, and a path that leads out of
the directory gets a 404:

```
import http.server: {files, serve}

serve port: 8080 (files "site")
```

The `http.server` [entrypoint](index.md#bundled-entrypoints) does the same
from the command line and logs each request to stderr:

```bash
dolang -m http.server 8080 -d site
```

It binds `127.0.0.1` unless `-b` names another address.

## Building Blocks

`serve` is written with three levels that a script can use directly when it
needs to decide where work runs. Each level yields its work by iteration, and
a method taking a block claims one item for the duration of the block:

- A [`Listener`](http.server.Listener) yields accepted connections.
  [`Accepted.with`](http.server.Accepted.with) claims one, and shuts it down
  gracefully when the block exits.
- A [`Connection`](http.server.Connection) yields requests as they arrive.
  [`Admitted.with`](http.server.Admitted.with) claims one, and the request is
  finished when the block exits.
- A [`Request`](http.server.Request) is answered with `respond`.

```
import http.server: {listen}

listen port: 8080 do |listener|
  strand.scope do |s|
    for accepted = listener
      s.launch do
        accepted.with do |conn|
          for admitted = conn
            admitted.with do |req|
              req.respond "hello\n"
```

What iteration yields still belongs to its parent, which closes it on exit, so
leaving the `listen` block closes the connections nothing claimed yet.
An [`Admitted`](http.server.Admitted) has the request's head, so a script can
route on it before choosing a strand to handle it on.

If the client goes away, the block given to `Admitted.with` is canceled, and
`with` throws [`BrokenPipeError`](sys.BrokenPipeError).

Leaving `Accepted.with` normally or with a non-abort error (including strand
cancellation) shuts the connection down gracefully and drains responses in
flight; an abort closes the connection immediately.
[`dispatch`](http.server.dispatch) is the loop `serve` runs over a listener,
for a script that binds the listener itself:

```
import http.server: {dispatch, listen}

listen do |listener|
  echo "listening at $(listener.url)"
  dispatch $listener $handler
```
