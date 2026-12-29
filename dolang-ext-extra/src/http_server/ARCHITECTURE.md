# dolang-ext-http-server Architecture

Implements the native half of the `http.server` module: an HTTP server, served
with hyper on the VM's own thread, that hands connections and requests to Do
code by iteration. It registers `http._server`; the Do module
`dolang-shell-modules/lib/http/server.dol` builds `Listener`, `Accepted`, and
`listen` on `net`, re-exports the native types as `http.server`, and adds the
convenience loops (`dispatch`, `serve`), which are written in Do so that they
use the same pools and scopes a script would. The stub
(`dolang-shell-modules/stub/http/_server.dol`) documents the native half.

## Three levels, two handles each

Each level hands out work as an object that still belongs to its parent, and a
method taking a block claims it:

- `Listener` yields `Accepted`; `Accepted.with` claims the underlying
  `net.Accepted` via `http._server.serve_stream` and runs a block with a
  `Connection`.
- `Connection` yields `Admitted`; `Admitted.with` runs a block with a
  `Request`.
- `Request.respond` sends a whole response, drains a stream as the body, or
  runs a block with a `Response` to write the body.

An unclaimed object is cleaned up when its parent goes away, and a claimed one
when its block exits. Claiming twice is a `StateError`; claiming an `Accepted`
whose listener already closed runs its block with an already-disconnected
`Connection` that yields no requests, so shutting down a listener concurrently
with a worker pool does not turn a normal race into a `StateError`.

## Layers

- **`src/conn.rs`** is the hyper side. Nothing in it touches the VM, and every
  type is `'static`, which hyper's connection builder requires of the service
  and its bodies.
- **`src/server.rs`** is the VM side of a served connection: `serve_stream`,
  and the objects from `Connection` down.

## Ownership and graceful drain without finalizers

Nothing relies on the collector to release a socket or finish a request
promptly:

- Unclaimed connections belong to their `net` listener, which closes them on
  exit. `serve_stream` claims the `TcpStream` from `net.Accepted` via
  `dolang_ext_net::claim_accepted`.
- `serve_stream` spawns `conn::drive` with `Vm::spawn_task`, tracks weak
  references to the `Exchange`s `Connection.next` handed out, and owns the
  admit receiver.
- When the `serve_stream` block exits, it closes the admit receiver and
  finishes any unclaimed `Exchange`s so hyper cannot wait on GC. On a normal
  exit or any non-abort error, it signals `conn::drive` to call hyper's
  `graceful_shutdown()` and awaits task completion under `InterruptMask::DO`.
  On `ABORTED` (either from the block or arriving during the drain), it aborts
  `conn::drive` immediately and waits for it to finish under
  `InterruptMask::all()`. The task owns the stream and every hyper future of
  the connection, including its HTTP/2 stream tasks (`LocalExec`), so aborting
  it drops them all.
- The stream is wrapped in `conn::Reclaimable`, which deposits the transport
  into a shared slot when dropped instead of closing it. `Connection.unwrap`
  sets an unwrapped flag, aborts `conn::drive`, awaits task drop under
  `InterruptMask::all()`, and hands the reclaimed `Io` back (either transferring
  ownership or closing it when a trailing block exits). When unwrapped,
  `Guard::drop` suppresses `gone_notify` so an in-flight `Admitted.with` block
  can use the reclaimed `Io` without being canceled, and `serve_stream` skips
  graceful drain on exit.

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

`Admitted.with` runs its block under an interrupt token nested in the calling
strand's, as `time.timeout` does, and a small task cancels that token when the
exchange is gone. The token can't live in the exchange, which must be
`'static`. The block is canceled on whichever strand `with` was called from,
and only the block: the strand's own token is untouched.

`with` always runs the block, even if the peer is already gone, and raises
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
