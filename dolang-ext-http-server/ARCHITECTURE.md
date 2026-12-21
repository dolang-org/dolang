# dolang-ext-http-server Architecture

Implements the native half of the `http.server` module: an HTTP server, served
with hyper on the VM's own thread, that hands connections and requests to Do
code by iteration. It registers `http._server`; the Do module
`dolang-shell-modules/lib/http/server.dol` re-exports it as `http.server` and
adds the convenience loops (`dispatch`, `serve`), which are written in Do so
that they use the same pools and scopes a script would. The stub
(`dolang-shell-modules/stub/http/_server.dol`) documents the API. The design
and its open questions are in issue #1908.

## Three levels, two handles each

Each level hands out work as an object that still belongs to its parent, and a
method taking a block claims it:

- `Listener` yields `Accepted`; `Accepted.serve` runs a block with a
  `Connection`.
- `Connection` yields `Admitted`; `Admitted.handle` runs a block with a
  `Request`.
- `Request.respond` sends a whole response, drains a stream as the body, or
  runs a block with a `Response` to write the body.

An unclaimed object is cleaned up when its parent goes away, and a claimed one
when its block exits. A claim always runs its block or raises: serving a
connection its listener already closed is a `StateError`, as is claiming
twice, since either is a mistake in the script's scoping.

## Layers

- **`src/net.rs`** owns the listener and the accepted streams nothing serves
  yet. It knows nothing of HTTP: a socket API (#1906) is meant to replace it,
  and `Accepted.serve` is its only call into the HTTP half.
- **`src/conn.rs`** is the hyper side. Nothing in it touches the VM, and every
  type is `'static`, which hyper's connection builder requires of the service
  and its bodies.
- **`src/server.rs`** is the VM side of a served connection: `serve`, and the
  objects from `Connection` down.

## Ownership without finalizers

Nothing relies on the collector to release a socket promptly:

- The listener keeps weak references to its unserved streams and takes each
  one when it closes. `serve` takes the stream the same way, so whichever
  comes first wins.
- `serve` spawns `conn::drive` with `Vm::spawn_task`, aborts it when the block
  exits, and waits for it to finish before returning. The task owns the stream
  and every hyper future of the connection, including its HTTP/2 stream tasks
  (`LocalExec`, as in `http.mock`), so aborting it drops them all.

## The exchange

`conn::Exchange` is the state one request shares between hyper's service future
and the request's VM objects. The service offers it on the connection's
bounded channel, which `Connection`'s iteration reads, and then waits for a
`Reply` on a oneshot.

hyper reports that a request is no longer wanted only by dropping things: the
service future before the head is sent, the response body after. A guard in
each severs the exchange when dropped early, which marks it gone and wakes
whoever waits on that. This covers a peer that disconnects, an HTTP/2 stream
reset on a live connection, and the abort when a `serve` block exits. A body
that hyper takes to its end disarms the guard.

A response body takes one of three forms, and a handler that fails after
sending the head makes the last two end with an error, so hyper resets the
stream or closes the connection instead of finishing the response cleanly:

- Whole: bytes sent as they are.
- Written: a bounded channel of chunks, which a `Response` feeds.
- Drained: a reader the task polls directly.

## Bodies as streams

Body bytes should not pass through the VM when both ends are native. A request
body read with `Request.io` is a byte handle over hyper's body, so a native
consumer pulls from hyper.

A `Response` is an `io.Io` that only writes. Its stream is the sending end of
the chunk channel, kept in `io::Shared`, and the handles it lends are clones.
A compressor given the response as its sink writes each chunk into the channel
itself. Ending the shared stream, on `close` or when the `respond` block
exits, ends the body and every lent handle, so a handle that outlives the
block can't hold the response open. Each write is one chunk; the response
gathers nothing.

`respond` given a readable `Io` gets its byte handle and sends it as the body,
which the task reads from. The handle shares the caller's stream, which the
caller may close as soon as `respond` returns, so `respond` waits for the task
to report the end of the drain on a oneshot. If `respond` is interrupted, its
receiver drops, and the body sees that and stops with an error.

hyper never reads the body of a response that has none (to `HEAD`, or with
status 1xx, 204 or 304), which would look like the peer leaving. `respond`
sends those an empty body in every form: it leaves a stream alone, and gives a
block a `Response` whose writer has no channel and drops what it is given. A
whole body is otherwise checked against a `content-length` header before it is
sent: hyper would send the mismatch as it is, and asserts against it in
debug builds.

hyper also stops reading a body once it has the bytes a `content-length`
header declares, without polling for the end. A drained body therefore counts
down that length itself: it reports the drain done with the last byte, reads
no further, and treats a stream that ends early as an error.

## Canceling a handler

`Admitted.handle` runs its block under an interrupt token nested in the calling
strand's, as `time.timeout` does, and a small task cancels that token when the
exchange is gone. The token can't live in the exchange, which must be
`'static`. The block is canceled on whichever strand `handle` was called from,
and only the block: the strand's own token is untouched.

`handle` always runs the block, even if the peer is already gone, and raises
whatever the block raises, after the client gets its 500 or broken response.
The one translation is the cancellation itself: the strand was not canceled,
so a cancellation that leaves the block becomes a `BrokenPipeError`, the same
error a write to the departed peer raises. What to do about either is the
caller's choice, and `dispatch` in the Do module makes one: it drops
`BrokenPipeError` and passes other `RuntimeError`s to `on_error`, which raises
them again unless the script says otherwise. The module never prints.

## Graceful stop

A listener's `Phase` is a watch channel that served connections subscribe to.
Severing a connection from its listener transfers ownership only: when the
phase leaves `Open`, `drive` calls hyper's graceful shutdown, which lets the
requests in flight finish and then ends the connection, and so its iteration.
