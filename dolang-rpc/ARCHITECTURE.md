# dolang-rpc Architecture

`dolang-rpc` is a framed, multiplexed RPC session library with two independent
facilities:

- Request/response framing and correlation over any asynchronous byte stream:
  separate stdio pipes, TCP, or a local socket.
- Direct transfer of native OS handles and sockets
  ([`OsHandle` / `OsSocket`](#direct-native-handles)) when the transport
  supports it. Remote protocols use [opaque objects](#opaque-objects) instead.

The API, the limits and their defaults are documented in rustdoc; `Limits` in
`src/lib.rs` explains what each limit bounds.

## Endpoints

A `Protocol` is a marker type naming forward (`Request`/`Response`) and
reverse callback (`CallbackRequest`/`CallbackResponse`, or `Never` for one-way
protocols) message pairs. Both endpoints run the same symmetric send/receive
driver core (`endpoint.rs`); the client/server role determines the message-id
lane and the direction of native-handle duplication on Windows.

`Client<P>` and `Server<P>` have no public constructors. `Builder` runs the
handshake and returns an unbound endpoint (`client::Unbound`,
`server::Unbound`) that reports the negotiated application-protocol name and
version. `Unbound::bind::<P>()` binds a one-way client or a server;
`client::Unbound::bind_with_handler` installs a callback handler so the client
also accepts server-initiated calls. On the server side, `Server::caller` and
`CallContext::caller` hand out cloneable `Caller` handles for issuing
callbacks either inside a request handler or out of band.

Per-variant request/response typing is left to an application-level macro
that generates the dispatch enum; the session core stays untyped beyond
`Protocol`'s associated types. Forward and reverse calls track concurrency,
payload quota, and trailer credit independently so handlers waiting on
callbacks cannot deadlock against saturated forward limits.

## Request Dispatch

`Server::serve` and a callback-enabled `Client` share the same receive loop
and dispatch each incoming request as an independently cancellable future of a
concurrently called handler. The handler gets a `CallContext<R, C>` by value
(carrying `Caller` on the server, `()` on a client callback). The context is
not cloneable, so request-scoped state is linear. The handler answers by
consuming it (`respond`, `respond_with_trailer`); application failures belong
in the response type. Dropping the context without responding sends
`Error { id, Cancelled }`. `CallContext::shutdown` stops accepting new peer
requests without severing the transport under in-flight ones.

### Cancellation

`Call::cancel` sends at most one `Cancel { id }` and leaves the `Call`
awaitable; the outcome arrives through that future like any other error.
Dropping a `Call` cancels best-effort.

On `Cancel`, the server signals the request's context. Without a guard, it
aborts the handler task and writes `Error { id, Cancelled }` only after the
task has finished, so the handler's future is dropped before the caller sees
`Error::Cancelled`. `CallContext::cancel_guard` lets a handler intercept
cancellation for one operation: it reborrows the context mutably into an async
closure, and on cancellation drops the closure's future and returns
`Err(RequestCancelled)`. The handler keeps running with the context back in
hand, cleans up with ordinary error handling, and may send any response. The
mutable reborrow means nothing else in the request can use the context while
the guarded operation owns it.

Cancellation races completion normally. A late or unknown `Cancel` is a no-op
and never produces a second terminal message.

## Framing

The session's writer owns all frame writes, so concurrent callers cannot
interleave frame bytes. Every fragment has a 16-byte header: flags, kind, two
reserved bytes, payload length, and a `u64` message id. Ids are partitioned by
LSB — even ids (`Lane::Client`) for client-initiated calls, odd ids
(`Lane::Server`) for server-initiated calls, allocated in steps of 2 — and are
never reused within a session. Reserved bytes are written as zero and never
validated, so they remain available for a header extension without a breaking
wire change.

| Kind                        | Purpose                                                           |
| --------------------------- | ----------------------------------------------------------------- |
| `Message`                   | Ordinary RPC request or response; lane and role determine which   |
| `Error { id, code }`        | Terminal failure of one request (`Cancelled` or `ShuttingDown`)   |
| `Cancel { id }`             | Cancels a request in flight                                       |
| `Discard { id }`            | Advisory: the receiver no longer wants this trailer               |
| `Negotiate`                 | The handshake; must finish before any other kind is valid         |
| `Ack { id }`                | Confirms a `WANT_ACK` boundary                                    |
| `Release { id, n }`         | Drops references to an [opaque](#opaque-objects)                  |
| `Credit { id, n }`          | Returns [trailer credit](#trailer-flow-control)                   |
| `PayloadCredit { lane, n }` | Returns [payload quota](#payload-quota) for `id` (`0` or `1`)     |

`Release` and `Credit` tolerate an unknown id, because the sender may have
retired the thing named while the message was in flight. `PayloadCredit`
carries only the lane id (`0` for client, `1` for server): quota is charged
per message but released per call, and dropping call attribution lets any
number of releases on a lane coalesce into one count.

The envelope must keep frame boundaries and associate native-handle
serialization state with exactly one frame. Attachment counts are not in the
envelope; the handle representations in the payload say which handles its
deserializer consumes.

### Handshake

One `Negotiate` exchange settles two things, with no acknowledgement round
trip:

- The framing version. During negotiation each peer's `id` field carries its
  sorted, zero-terminated list of supported `u8` framing versions (up to 8),
  and each side picks the highest common one. Only version 1 exists.
- A mandatory application protocol: a name and a sorted list of `u16` versions,
  in the payload next to one handshake blob per offered framing version (for
  v1, the limits this end enforces and its optional authentication digest).
  Application versions are `u16` because protocols built on this crate revise
  far more often than the framing, and they are not bound by the `id` field's
  capacity.

There is no way to negotiate without an application protocol, so no
negotiation result carries an `Option` that is never `None`. A mismatch of
either version or of the protocol name sends a zero-payload `Negotiate` with
`FIRST | ABORT`, best-effort, and fails locally with an error that says which
of the three it was.

Each side drives its own write and its peer's read concurrently, so a
handshake payload too large for one pass cannot deadlock.

Limits are clamped field by field to the stricter of the two ends, including
the reverse-lane limits (`reverse_max_concurrent_calls`,
`reverse_max_outstanding_payload`, and `reverse_trailer_session_window`).
Negotiation then keeps each lane's `max_outstanding_payload` at least
`max_payload_size`, since a peer with a small quota could otherwise break the
relationship even when both ends are individually valid. That is a peer
decision, not a misconfiguration, so it is normalized rather than rejected.

### Pre-Shared Key Authentication

`Builder::key` makes negotiation prove, in both directions, that each peer
knows the same secret. It exists for transports whose access control cannot
identify the peer: a Unix-domain socket that must be world-connectable because
the connecting uid is not knowable in advance (a VFS agent inside a container,
whose id mapping is not under our control).

Each side derives two digests from the key with BLAKE3's key-derivation mode
under role-specific contexts, advertises its own role's digest, and requires
the other's. Verification happens as soon as the peer's blob is decoded,
before anything else it said is acted on; failure takes the same `ABORT` path
as a version mismatch. Because the digests are one-way and role-separated:

- A peer that connects first and harvests the server's digest cannot derive
  the client's, so reaching the socket ahead of the intended client gains
  nothing.
- A peer that binds the socket first cannot produce the server's digest, so
  impersonating the agent fails too. Client-only authentication would leave
  this open, and anyone whose uid maps onto the socket directory's owner can
  replace the socket.

The digests ride the existing symmetric exchange, which is why this is a
bearer proof rather than a challenge-response: no extra round trip, but no
nonce, so no replay resistance, and the session gets neither integrity nor
privacy. It is meant for keys minted per launch and carried over a channel the
peer cannot observe. The key is padded rather than salted, so it needs its own
entropy; `AuthKey::new`'s 16-byte floor is a backstop.

Keyed-to-unkeyed is refused from both sides, so a configuration mistake fails
closed. Neither `AuthKey` nor the handshake blob derives `Debug`, and errors
carry no key material: a digest authenticates its side as well as the key
does.

## Fragmentation And Trailers

Bulk data whose structure the request or response already describes does not
need to pass through postcard. A message may carry a raw **trailer** after its
postcard payload, written through `TrailerSend` (`AsyncWrite`) and read through
`TrailerRecv` (`AsyncRead`) rather than buffered whole.

Messages and trailers are fragmented and interleaved by id. The flags byte
holds `FIRST`, `LAST`, `ABORT`, `TRAILER` and `WANT_ACK`. `FIRST | LAST` is a
complete unfragmented message, so small calls keep a one-frame path with no
reassembly bookkeeping. `TRAILER` rides the payload's last fragment and
promises trailer data after it, so `TRAILER | LAST` is malformed. The message
is dispatched there, before its trailer is complete, and the trailer always
ends with a separate empty `LAST` fragment, even when the previous fragment
held its last byte. A message is therefore never committed while a
`TrailerSend` or `TrailerRecv` could still be transferring.

The sender's scheduler sends one bounded fragment from each active message in
turn, so a bulk transfer cannot starve small calls; `Cancel`, `Error`, `ABORT`
and credit fragments jump the queue. It shrinks its target fragment size after
a short write and grows it after atomic ones, adapting to what the transport
accepts in one write; a peer-signalled throttling hint could later feed the
same mechanism.

### Call Admission

`max_concurrent_calls` (and `reverse_max_concurrent_calls` on the server lane)
counts calls from a request's first fragment to its response. The initiating
endpoint leaves excess requests unencoded in its queue and keeps sending
control fragments. A slot is taken when the request reaches the scheduler and
freed on its response, `Error`, or an abort before dispatch, never earlier, so
a request that fails to encode cannot strand one.

On the handling side a call has two custodians in turn: the reassembler while
its payload arrives, then the receive driver from dispatch to response. A
message leaves payload phase in the same step that dispatches it, so the two
are disjoint and the limit applies to their **sum**. Separate budgets would
admit twice the limit, and twice the worst-case reassembly memory that sizes
the default. `check_call_admission` runs where the sum can grow: when the
reassembler opens a multi-fragment payload in the peer's lane, and at
dispatch. Single-fragment requests are checked at dispatch only. Responses
need none of this: the header gate refuses any response fragment that does
not belong to an active outgoing call, so response reassembly is bounded where
calls are issued.

Messages in their trailer phase are not counted on either side. A trailer may
outlive its call and stream indefinitely, so counting it would let a few
streams exhaust the limit, fatally on the receiver and as head-of-line
blocking on the sender. Trailer memory is bounded by credit instead, which
counts bytes and does not care how many trailers are open.

### Header Gates

Each reader validates a `Kind::Message` header against its lane and role
before the reassembler buffers anything. A message in the local lane is a
response, so its `FIRST` fragment must name an active outgoing call: ids are
minted locally, so any other id is fabricated. A message in the peer's lane is
a request, accepted only when the endpoint has a handler installed (refused on
a one-way client). Later fragments are not gated; the reassembler rejects ids
it has no entry for.

### Discard

A receiver whose application dropped its `TrailerRecv` sends `Discard { id }`
immediately, exactly once. It never changes the outcome of the message; it
only tells the sender to stop. It must be eager: a sender parked on exhausted
credit emits nothing more, so waiting for an unwanted fragment to arrive would
leave the sender parked forever. Under manual release it is also the only way
the sender can tell a consumer that is holding unreleased bytes from one that
is gone.

### Handle Attachment And Acknowledgement

Unix `SCM_RIGHTS` descriptors attach to postcard fragments in serialized index
order, at most `max_handles_per_fragment` per fragment (capped to the OS
ancillary-data limit). The reassembler accumulates them per message across
interleaved fragments. If the postcard bytes run out first, the scheduler sends
empty postcard fragments until all descriptors are out, and only then
completes the message or starts its trailer. Every accumulated descriptor must
be consumed by an `OsHandle` or `OsSocket` field; leftovers are a protocol
error and are closed with the message.

`WANT_ACK` marks the last non-trailer fragment of a message. The receiver
queues an `Ack` as soon as reassembly accepts that boundary, before it reads
any trailer (and on Windows, after decoding the message's handles and
sockets). One acknowledgement per message at most; `Ack` cannot request one;
an unsolicited or duplicate `Ack` is a protocol error. On macOS, messages
carrying descriptors request one because XNU can collect reachable sockets
while processing `SCM_RIGHTS`: the scheduler escrows every transmitted
`OwnedFd` until the `Ack` arrives. On Windows, the client requests one on any
message carrying `OsHandle` attachments (forward request or reverse response),
and either endpoint requests one on any message carrying `OsSocket`
attachments, so the receiver's post-decode `Ack` releases the sender's escrow
even when no further RPC reply follows.

## Trailer Flow Control

All trailers on a lane share one session-wide credit pool
(`trailer_session_window` for forward calls, `reverse_trailer_session_window`
for reverse calls). Keeping the two lanes separate ensures a handler waiting
on a reverse trailer cannot deadlock when forward trailer credit is exhausted.
Across every trailer on a lane, the peer may have at most that lane's window
of bytes outstanding that this end has not **retired**; `Credit { id, n }`
returns retired bytes. A sender that exhausts the pool parks until credit
arrives. A trailer has no total size cap.

Retiring is later than reading. Bytes in the consumer's buffer still occupy
memory until the consumer has written them on, so a consumer blocked writing
to a slow disk has moved the bytes without freeing them. Crediting on
retirement makes the pool bound end-to-end receiver memory, and makes the
sender track the destination's drain rate rather than the receiver's
willingness to buffer.

By default bytes retire as they are read, which suits `read_to_end` and
`io::copy`. `CallContext::trailer_manual_credit` and
`CallResult::into_response_trailer_manual_credit` opt into explicit
`release(n)`. The mode is fixed where the trailer is obtained, so no trailer is
half auto-credited. A manual consumer must never wait to accumulate more than
the pool holds before releasing, or it deadlocks against itself.

A request trailer is taken from its `CallContext`, not borrowed, so a handler
can keep reading after responding. With `respond_with_trailer` that makes one
call a duplex byte pipe: the call is complete once the response head is out,
so the pipe holds no call slot and costs only trailer credit. The two
directions are independent; closing one leaves the other open, and a vanished
peer shows up through the transport or a credit stall. That is a socket's
contract, and code layered on top owns the pairing.

### One Pool, No Per-Trailer Window

The pool is the only credit limit trailers have. A sender that lets one
trailer take the whole pool starves only its own other trailers, and since
`Credit` names the id responsible, a sender can apply per-stream limits as
local policy.

That is safe only because the receiver never assumes the pool is the sole
reason a sender is parked. A sender's per-stream budget is invisible on the
wire, and `trailer_credit_interval` is not advertised, so the sender cannot
size one against the receiver's coalescing. The receiver therefore flushes
whenever its own consumer is waiting on bytes that have not arrived.

### Coalescing

Credit is sent once half a `trailer_credit_interval` has accumulated, or when
the trailer ends, or whenever the peer might be parked: the pool is exhausted,
or this trailer's consumer is blocked with nothing staged. Only the first is
an optimization:

- Without the end-of-trailer flush, a transfer finishing below the threshold
  strands its debt for the life of the connection.
- Without the exhaustion clause, a consumer that retires less than the
  interval and then waits deadlocks against a sender parked on an empty pool.
- Without the stalled-consumer clause, the same deadlock returns for a sender
  parked on its own per-stream budget, which the receiver cannot observe.

The stall clause fires at both edges: when a consumer starts waiting, and when
credit is retired while it already waits (where a manual `release` lands). The
interval is local and bounds nothing, so the ends need not agree and no value
can stall a sender.

### Backstops And Ledger

The receiver enforces the pool connection-fatally, as a backstop against a
peer that ignores it. Negotiation floors the pool at 1; only zero deadlocks. A
pool below `max_fragment_size` is legal and produces short fragments.

The sender reserves credit under the pool's lock, because trailers holding
different send-state mutexes share the pool and a read-then-debit would let
two of them spend the same bytes. A reservation taken before requesting a
transport grant is carried across the wait, so a granted trailer never parks
while holding the lease. Parking with a live lease would wedge the
connection's single writer.

Outstanding bytes are tracked per message id in a ledger, not on the send or
receive state that spends them, because settlement outlives those objects: a
trailer's last `Credit` routinely arrives after its send has left the
scheduler, and charging the send would leak a little pool on every transfer.
Keying by id also makes settlement idempotent, so an abort that returns a
whole debt cannot be double-counted by a `Credit` that crossed it.

The ledger is how `Discard` refunds. The consumer sends `Discard { id }` and
stops charging for that id, including fragments already in flight; the sender
returns the id's remaining debt and drops the entry. Both reach zero without
counting the racing bytes, because `Credit` and `Discard` travel the same way
on one ordered stream. Crediting the racing fragments explicitly would keep a
dead trailer's entry alive with no clear point to drop it.

## Payload Quota

`max_payload_size` bounds one message, not the sum. Multiplied by
`max_concurrent_calls` it is the reassembly footprint a peer can demand,
reached cheaply by opening that many messages and sending one fragment of
each. `max_outstanding_payload` bounds the sum of charged postcard bytes
across every call that has not released.

Payloads get a cap and trailers do not because a payload must be reassembled
whole before it can be deserialized, while a trailer can be paced. The quota
counts wire bytes, an adequate proxy for deserialized size, though a
struct-heavy payload can grow four to eight times; the default allows for
that.

### The Whole Call

Releasing at dispatch would bound only reassembly buffers. A payload's memory
ends when the application is done with it, and dispatched payloads would still
be bounded only by `max_concurrent_calls` × `max_payload_size`, the product
this limit exists to escape. So the charge spans the whole call. That makes
the quota a byte-denominated concurrency bound, which lets
`max_concurrent_calls` be generous without admitting that many large calls.

### Charge At Admission

The sender subtracts a message's **full** payload size when the message moves
from waiting to active, before its first fragment, and restores it only when
the peer releases. A message that does not fit waits unstarted, holding
nothing, cancellable with no wire trace.

Charging incrementally would let several messages reach a partially sent state
that no remaining credit can finish, and nothing releases credit until
something finishes. Charging at admission makes that unreachable: anything
started can finish. It costs almost no utilization, since under end-of-use
release a fully sent message holds its payload against the pool anyway, and it
does not reduce interleaving among admitted messages. Because the sender's
reservation precedes the receiver's accounting and outlasts it, safety does
not depend on transport ordering.

Cancellation settles in two parts. What was reserved but never sent is
reclaimed locally at once. What reached the wire sits in the peer's
reassembler, and the peer credits it back when it retires the aborted message.

### Release

Every release is **drop-driven**: a dropped `CallResult`, a `CallContext`
whose handler panicked or returned without responding. A missed release is a
permanent subtraction from the pool, and enough of them stall the connection
with no diagnostic. A reconciliation protocol would be far more machinery than
the feature, so the drop paths are the whole defence.

- Server: `CallContext::release_payload`, or the context's drop.
- Client: `CallResult` releases when decomposed or dropped, or
  `take_payload_credit` hands out a `PayloadCredit` to drop later. That token
  is the one release that outlives the obvious scope.
- A message aborted before its last fragment was never handed out, so the
  reassembler settles it on the `ABORT` path.

Settlement uses the same per-id ledger as trailer credit and clamps to the
recorded debt, so releasing twice cannot over-credit.

### Two Pools

Payload quota and trailer credit are separate pools sharing one mechanism
(`window.rs`). Merging them is a deadlock, not a tuning mistake. In the usual
streaming upload, a small payload, a large trailer and a handler that reads
the whole trailer before responding, the payload's charge is held until the
handler completes, and the handler needs trailer credit to complete. `N` such
calls whose payloads fill a shared pool all wedge. Pricing a trailer fragment
into admission would only guarantee the trailer can start, and a rule that
handlers must release before reading deadlocks when broken, on the most common
trailer pattern.

Also, the dynamics differ (trailer credit recycles continuously; quota is held
long and released once), and a shared pool would let one bulk trailer starve
call admission, breaking the "starves only its own trailers" property. The
cost is that peer-attributable receiver memory is the sum of two limits.

The shape matches trailer credit, with two differences. Forward and reverse
lanes have separate payload-quota pools (`max_outstanding_payload` and
`reverse_max_outstanding_payload`) so saturating forward quota cannot deadlock
reverse callbacks; `PayloadCredit` carries only the lane id, so queued returns
on a lane merge into one fragment, sent with `Credit`'s priority. Every
release flushes, with no coalescing threshold and so no threshold deadlock.
The receiver checks the lane's aggregate just before it extends a reassembly
buffer, and a breach is fatal. It fires only when the peer exceeds issued
credit, not because the local application was slow to release.

### Scheduling

Admission out of the waiting queue is FIFO, which is starvation-free; admitted
messages round-robin; when nothing can be admitted the scheduler parks rather
than reordering. `ready` must be polled while a send waits on quota, because
that poll registers it on the pool. The scheduler therefore distinguishes
`has_work` (committed to the wire) from `has_pending` (also counting sends
parked on quota); which one means "drained" depends on whether credit can still
arrive, see [Shutdown](#shutdown-and-draining).

Control fragments and trailer-phase sends are never gated by quota: a handler
blocked on an inbound trailer cannot release. A trailer producer reserves no
trailer credit until its message has been admitted. Credit taken earlier would
be held for bytes that cannot move, and several unadmitted messages could hold
the whole trailer pool against the started messages whose completion would
free the quota they wait for. That is the one place the two pools would
otherwise meet.

### The Contract

Holding quota for the whole call means a long-pending call with a large
payload throttles the connection. Indefinitely pending calls (event polls) are
legitimate, so this is documented rather than designed around: release
explicitly before pending for a long time, or don't combine large payloads
with slow responses. Breaking it degrades throughput; it does not hang.

## Shutdown And Draining

Each endpoint runs a receive driver and a send driver, raced together. Neither
is cancel-safe (one holds a partly read fragment, the other a partly written
one), so each is polled whole. Folding them into one loop would let a stalled
write block reading, deadlocking against a peer that is itself blocked
writing.

Only one decision needs both: when the send driver may stop. It knows whether
it holds work; only the receive half knows whether more can arrive and whether
the peer can still return credit a parked send waits on. The receive driver
publishes a drain mode over a `watch`.

The send cannot simply be dropped when the receiver ends. Payload quota lets
the scheduler hold a message back, and its credit arrives through the receive
half. A graceful shutdown promises that accepted work finishes, and discarding
a queued response fails the peer's call for a response that already existed.
So the receive driver stays alive until the send driver drains, not the other
way round.

- **`Running`**: the send driver stops only when its channel closes, meaning
  every handle that could queue work is gone.
- **`Graceful`**: published once shutdown was requested and every dispatched
  call has answered. The send driver finishes everything (`has_pending`,
  parked sends included, since credit can still arrive) and the outgoing
  channel must be empty too: a handler queues its response before it
  completes, and completing seals the drain. The receive driver then reads on
  until the peer closes its transport, so control messages the peer sent
  before closing still arrive, and the send driver stays up to answer them.
  The client therefore closes its session after the shutdown response.
- **`Abrupt`**: published unconditionally when the receive driver exits, and
  never downgraded. No credit can arrive, so the send driver flushes only
  `has_work` and abandons the rest. This is what keeps a lost peer from
  becoming a hang.

Between the shutdown request and the seal, arriving peer requests are NACKed
with `Error { id, ShuttingDown }` (which surfaces to the peer as
`Error::ConnectionClosed`), and dropping their charge returns their quota;
this end is still reading, so the credit is still worth sending.

`Graceful` is unbounded: a peer that never closes holds this end open. The
caller bounds it by wrapping the driving future in a timeout, which aborts
both halves. The crate has no timer and imposes no policy.

### The Client

`Client::close` rejects new calls, fails pending client-initiated calls with
`ConnectionClosed`, discards unstarted client-lane sends, and requests graceful
shutdown on the receive driver. While draining, in-flight reverse callback
handlers may still finish and send their responses, while new reverse requests
are NACKed with `Error { id, ShuttingDown }`. Once no reverse handlers remain,
the writer drains committed writes and closes the client-to-server direction;
the reader stays alive through that to deliver credit, then reads until the
peer closes. Windows named pipes cannot half-close, so there `close` stops the
reader after the writer drains, and releasing the shared handle gives the peer
EOF.

`close` is unbounded too. `Client::abort` is the abrupt path: it fails pending
calls and signals the reader at once; the writer finishes fragments already
committed and abandons parked sends. Dropping the last client handle is also
abrupt and does not block. The reader's shutdown sender is owned apart from
the task handles, so an `abort` through one clone can interrupt another
clone's `close`.

## Serialization Context

Native handles and opaques need per-frame state while a payload is serialized
or deserialized. The crate installs the transport context in scoped
thread-local storage around each synchronous postcard call, and their serde
implementations read it directly. A swap guard restores the previous context
on return or unwind, so nested serialization uses the innermost one. Using
either type through serde outside a session panics. Explicit per-frame context
(rather than session-wide descriptor queues) keeps nested serialization,
cancellation, tests and concurrent sessions tractable, and ties each payload
to exactly its attachments.

Serializing an `OsHandle` moves its handle into the context immediately and
writes its wire representation: a queue index on Unix, the peer-local
`HANDLE` value on Windows. A second serialization fails because the handle is
gone. A message that fails to serialize is discarded by the writer.

On receive, the loop takes a `RecvFrame` from the transport before reading a
frame and keeps it through deserialization; handles that arrive early for a
later frame stay in the receiver. Unix indexes are honoured rather than read
in order, since a format or custom serde impl may deserialize handle fields in
a different order than it wrote them, so the receive state keeps stable
indexed slots. Dropping the `RecvFrame` removes the prefix through the highest
index taken and closes anything unconsumed in it.

## Direct Native Handles

`OsHandle<T>` defaults to the platform's owned handle type (`OwnedFd`,
`OwnedHandle`), and `OsSocket<T>` defaults to the platform's owned socket type
(`OwnedFd`, `OwnedSocket`). The names are descriptive rather than
capability-flavoured: they represent local resources, not an authorization
scheme. Both serialize only on a direct-handle transport; on a byte stream
they fail the call with `Error::UnsupportedCapability`.

**Unix**: a Unix-domain socket carries both `OsHandle` and `OsSocket`
descriptors with `SCM_RIGHTS`, sharing the same descriptor queue and
`max_handles_per_message` / `max_handles_per_fragment` limits. How the kernel
associates ancillary data with stream bytes varies by OS, so once a frame is
complete all of its descriptors are assumed present. Received descriptors are
close-on-exec atomically where the OS allows. macOS cannot, so
`transport/macos.rs` serializes receipt against every fork and spawn in the
process (issue #384).

**Windows (`OsHandle`)**: transfer is role-directed and synchronous with
serde. The server duplicates a client handle into itself while decoding, and
duplicates its own handles into the client while encoding, writing the
client-local value. The server holds the process rights for both directions,
which supports privilege-separated deployments where the client cannot open
the server with `PROCESS_DUP_HANDLE`. The named-pipe role is independent of
the RPC role and only identifies the peer process. The `unsafe` named-pipe
client constructors take a trusted peer process handle, verify its pid against
the pipe's, and keep it for the session, with synchronization access so a
future reclamation scheme can fence on peer exit.

The Windows client escrows the handles stolen from each outgoing message
(forward request or reverse response) and marks the message `WANT_ACK`, so the
numeric values stay valid until the server's post-decode `Ack` (or an error or
teardown) releases them. Server-to-client adoption is not acknowledged: if
serialization fails the server tries to close what it duplicated, but once
transmission starts a client-local handle may stay open until the client
exits. That bounded leak is safer than remotely closing an ambiguously
delivered handle whose slot may have been reused. An acknowledgement over the
same fallible connection would not help: a lost ack either leaks or closes a
reused slot.

Closing that gap for `OsHandle` needs a channel outside the connection: a
shared-memory ring of handle slots, fenced on peer process exit (#2302).

**Windows (`OsSocket`)**: Winsock sockets cannot travel through
`DuplicateHandle` without losing provider state. Instead, the sender calls
`WSADuplicateSocketW` with the peer's process id and serializes the resulting
`WSAPROTOCOL_INFOW` bytes inline in the postcard payload (counted against
`max_handles_per_message`), and the receiver reconstructs the socket with
`WSASocketW(FROM_PROTOCOL_INFO, ..., WSA_FLAG_OVERLAPPED |
WSA_FLAG_NO_HANDLE_INHERIT)`. Both ends retain the peer's pid from the named
pipe and initialize Winsock 2.2 lazily on first use.

Because `WSADuplicateSocketW` must be called by the socket's owner and
internally opens the peer process with `PROCESS_DUP_HANDLE`, server-to-client
transfer works in privilege-separated deployments, while client-to-server
transfer is best-effort and fails with an access error if the client cannot
open the server with `PROCESS_DUP_HANDLE`. Both endpoints escrow the source
`OwnedSocket` until `WANT_ACK` so the source descriptor stays open until the
receiver calls `WSASocketW`. There is no `WSACancelDuplicateSocket` and the
remote handle embedded in `WSAPROTOCOL_INFOW` is opaque, so a mid-message
serialization failure or lost message leaks the duplicated handle in the
target process until target exit and cannot be reclaimed via
`DUPLICATE_CLOSE_SOURCE` in #2302. Callers should transfer sockets before
registering them with an IOCP (such as Tokio's reactor), or with no overlapped
I/O in flight.

## Opaque Objects

An opaque is a session-scoped reference to a resource one endpoint owns. Its
wire form is only an owner bit and a never-reused id, so it crosses any
transport; the peer gets an identity to name in later requests, never the
resource. Protocols for remote files and sockets are built on it, and a
protocol may send an `OsHandle` on a capable local session and fall back to an
opaque elsewhere.

`M` is a public marker shared by the protocol, so the resource type can stay
private, or belong to a crate that cannot implement traits for the marker. The
marker must map to one resource type: registering a second type under it
panics, since the wire could not otherwise be type-checked.

The two wire positions are separate types. A `Gift<M>` names a resource the
**sender** owns; `CallContext::register` creates one. A `Cite<M>` names a
resource the **receiver** owns; `Gift::cite` creates one to send back. A
citation is checked against the marker its id was registered under.

Lifetime is reference-counted across the wire. Each gift sent adds to a
protocol count on the owner's entry; the receiving side mirrors the total, and
when its last local handle drops it returns the whole total in one `Release`.
The owner keeps the entry while it holds a local handle or the peer holds
references. A gift racing the drop of the receiver's last handle folds into
the entry's running total, owned by whichever handle is current, so a total is
never split. Totals saturate: an entry that reaches `u32::MAX` lives until the
session ends, and the holder normally collapses its mirror at `u32::MAX / 2`,
releasing the excess.

`unregister` empties the resource slot but keeps the entry until the peer
releases, so a citation in flight is told apart from an unknown id and the id
is not reused. `acquire` therefore fails for a revoked resource, and an
`OpaqueGuard` keeps the resource alive past a concurrent unregister.
`unregister` does not restore a resource still held by a guard, so a close
racing an in-flight write still takes effect when the write finishes;
`try_unregister` restores it, for operations where failing must be a no-op.
Each session has a serial, and redeeming an opaque against the wrong session
panics: it is a local logic error that no peer can cause.

## Transport Abstraction

The transport layer is crate-private. A connection splits into a sender, owned
by the session writer, and a receiver, owned by the receive loop, so the
session needs no transport mutex. A backend may still share one duplex handle
internally (Unix `AsyncFd`, Windows named pipes); stdio uses two unrelated
streams. The sender's `Send` is a transactional frame that writes on `finish`;
the receiver's `RecvFrame` reads bytes and dequeues handles with one frame's
index origin. Closed enums dispatch to the byte-stream, Unix-socket and
Windows-named-pipe backends without making the buffer methods object-safe.
Every frame kind goes through the same path.

| Transport                             | RPC and opaques | `OsHandle` / `OsSocket`                            |
| ------------------------------------- | --------------- | -------------------------------------------------- |
| Separate stdio pipes, TCP, any stream | yes             | no                                                 |
| Unix-domain socket                    | yes             | yes, via `SCM_RIGHTS`                              |
| Windows named pipe with peer process  | yes             | yes, via `DuplicateHandle` / `WSADuplicateSocketW` |

## Out Of Scope

- Generated IDL and per-request response typing.
- Borrowed (non-`'static`) trailers.
- Exactly-once delivery or certain ownership after connection failure.
- Direct handles over remote transports.
