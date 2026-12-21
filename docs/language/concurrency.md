# Concurrency

Do supports concurrent execution through **strands** - lightweight asynchronous
tasks. See the [`strand`](strand) module for full API
details.

## Strand Concepts

Key features of strands:

- **Lightweight**: Strands are not full OS threads
- **Asynchronous**: Strands suspend when performing operations that would
  otherwise block, such as file I/O, allowing other strands to run. This is
  handled transparently, without explicit `async` or `await` syntax. A strand
  that runs without suspending still yields periodically so CPU-bound work
  doesn't keep other strands from running.
- **Cancellable**: You can terminate a strand early, in which case it will
  raise a `CanceledError` when it next suspends or yields.

### Scoped vs Background Strands

Do distinguishes between two kinds of strands:

**Scoped strands** (used by
[`strand.fork`](strand.fork),
[`strand.pipeline`](strand.pipeline) and
[`strand.scope`](strand.scope))
are always joined before the function that creates them returns. You don't need
to manage them manually, and cancellation propagates automatically from parent
to child strands.

**Background strands** (created by
[`strand.spawn`](strand.spawn) and
[`strand.stream`](strand.stream)) are not tied to a scope.
The strand runs independently and may outlive the spawning context, but not its
[Task](strand.Task) handle: it is canceled once nothing refers to the handle, or
when the program's main strand finishes. Keep the handle, and call
[`join`](strand.Task.join) to wait for completion or
[`cancel`](strand.Strand.cancel) to terminate the strand. An error it raises is
lost if nobody joins it. For work that has to finish, use
[`Scope.launch`](strand.Scope.launch).

Held [`Resource`](strand.Resource)s are inherited by scoped strands but *not*
by background strands. Later scoped state changes in one strand do not impact
other strands.

## Spawning Strands

### `spawn`

The [`strand.spawn`](strand.spawn) function creates a new
background strand:

```playground
let worker = spawn do
  echo "Running in background"
  42

echo "Main strand continues"

let result = worker.join()
echo "Got result: $result"
```

The returned [Task](strand.Task) handle allows you to:

- Wait for completion with [`join`](strand.Task.join)
- Check if done with the [`done`](strand.Task.done) field
- Request cancellation with [`cancel`](strand.Strand.cancel)

## Concurrent Execution

### `fork`

The [`strand.fork`](strand.fork) function executes
multiple blocks concurrently and returns their results as a tuple:

```playground
#> import test:
#>   - assert_eq
let results = fork
  - do 42
  - do "hello"
  - do (1 + 2)

assert_eq $results (Tuple([42, "hello", 3]))
```

All blocks become runnable simultaneously and the function waits for all to
complete. Results are returned in the same order as the input blocks.

For small homogeneous fan-out, a `for` comprehension can construct the blocks:

```
let results = fork
  for server = build_servers
    do build_on $server
```

### `map`

[`strand.map`](strand.map) applies one
function concurrently to values pulled lazily from an iterator:

```
let results = []
strand.map 8 input: $jobs output: $results do |job|
  run_job $job
```

Results are emitted in completion order. To restore input order, enumerate the
input, preserve each index in the result, and sort after collecting.

[`strand.pool`](strand.pool) is the scoped
worker form for a known input when block results are not needed:

```
strand.pool 8 $jobs do |job|
  run_job $job
```

### `scope`

`fork`, `map` and `pool` start a fixed set of strands and wait for all of them.
[`strand.scope`](strand.scope) runs a block with a
[`Scope`](strand.Scope) handle that starts scoped strands as it goes and yields
their tasks as they complete:

```
strand.scope do |s|
  for url = urls
    s.spawn do fetch $url
  for task = s
    echo $task.join()
```

[`spawn`](strand.Scope.spawn) returns a [`Task`](strand.Task), as
`strand.spawn` does. Iterating the handle waits for the next task to complete,
and ends when none is running. The scope waits for every strand it started
before it returns the block's result, so a race cancels the losers itself:

```
let first = strand.scope do |s|
  for url = mirrors
    s.spawn do fetch $url
  let task = s.next()
  s.cancel()
  task.join()
```

[`launch`](strand.Scope.launch) starts a strand that has no task, for work whose
result nobody collects. [`stream`](strand.Scope.stream) returns a
[`Stream`](strand.Stream), as `strand.stream` does. [`wait`](strand.Scope.wait)
waits for every strand the handle started.

Once the block has returned and only streams are running, the scope closes their
channels, so a stream still waiting for input doesn't keep it from returning.

### Shared input and output

A strand started with `fork`, `spawn` or `pipeline` inherits its parent's
strand-local input and output, so several strands can call one iterator's
`next` or one sink's `put` at once. An iterator whose `next` suspends, such as
one that reads a channel or calls a function that does I/O, generally can't
tolerate a second call before the first returns.

[`Iter.locked`](std.Iter.locked) and [`Sink.prelocked`](std.Sink.prelocked)
return a version whose calls take turns. [`strand.redirect`](strand.redirect)
and the `input:` and `output:` arguments of `pipeline` lock what they install,
and `map` and `pool` lock the input and output their workers share.
[`strand.with_io`](strand.with_io) installs values as they are.

```
let items = [1, 2, 3].map(do |x| x * 2)
strand.redirect input: $items do
  fork (do next()) (do next())
```

### Resources

[`strand.Resource`](strand.Resource) provides explicit admission
limits independent of strand structure:

```
let network = strand.Resource 16

network.with do
  fetch_data()
```

Resource scopes are reentrant and scoped child strands inherit their parent's
reservations. Background strands created with `spawn` or `stream` do not
inherit them. When acquiring multiple resources, use a consistent order to
avoid deadlock. Resources do not guard program state; use a lock for that.

### Locks

A [`strand.Mutex`](strand.Mutex) prevents more than one strand from accessing
a value at a time:

```playground
#> import time test:
#>   - assert_eq
let balance = strand.Mutex 100

def withdraw amount
  balance.with do |g|
    let current = g.value
    time.sleep 0.01   # suspending point
    g.value = (current - amount)

fork
  do withdraw 30
  do withdraw 50

assert_eq (balance.with do |g| g.value) 20
```

The block receives a guard whose `value` field reads and writes the protected
value. The guard becomes invalid when the block exits. Note that a `Mutex`
can't prevent the contents of a mutable value, such as an `Array`, from having
its contents mutated outside a lock.

A [`strand.RwLock`](strand.RwLock) lets any number of strands
[`read`](strand.RwLock.read) at once, or one [`write`](strand.RwLock.write).

Taking a lock that the current strand already holds raises
[`DeadlockError`](std.DeadlockError), as does taking one held by a scoped
parent, which can't release it until its child finishes. Pass the guard to the
child instead. Background strands created with `spawn` or `stream` wait for the
lock.

To wait for a condition on the value, call
[`wait_until`](strand.Lock.wait_until) on the guard. It releases the lock while
it waits and returns with the lock held:

```playground
let queue = strand.Mutex []

let consumer = spawn do
  queue.with do |g|
    g.wait_until do |items| (items.len > 0)
    g.value[0]

queue.with do |g|
  g.value = ["job"]

echo $consumer.join()
```

A block that raises or is canceled releases its lock and leaves the value as it
was at that point. Use `try`/`finally` inside the block to restore an invariant.
A strand aborted while holding a lock may not have restored it, so it poisons
the lock: every later attempt to take it raises `StateError`.

### Lazy values

A [`strand.Lazy`](strand.Lazy) computes a value on its first call and gives
the same value on every later call:

```playground
#> import test:
#>   - assert_eq
let loads = 0
let port = strand.Lazy do
  loads = (loads + 1)
  8080

let ports = fork
  do port()
  do port()

assert_eq $ports (8080, 8080)
assert_eq $loads 1
```

A strand that calls it while another strand runs the block waits for the
result. If the block raises, every later call raises the same error, and the
block doesn't run again. [`get`](strand.Lazy.get) reads the value without
running the block, and [`state`](strand.Lazy.state) tells whether it has run.

## Pipelines

### `pipeline`

The
[`strand.pipeline`](strand.pipeline)
function connects multiple stages into a data processing pipeline:

```playground
#> import test:
#>   - assert_eq
let result = pipeline
  do strand.from [1, 2, 3, 4, 5]
  do strand.where do |x| (x > 2)
  do strand.each do |x| (x * 2)
  do strand.collect()

assert_eq $result [6, 8, 10]
```

Each stage runs in its own strand, with implicit channels connecting output to
input.

## Built-in Pipeline Stages

Several functions are designed to work as pipeline stages:

- [`strand.from`](strand.from) - emits values from an
  iterable
- [`strand.where`](strand.where) - filters values by a
  predicate
- [`strand.each`](strand.each) - transforms values
- [`strand.map`](strand.map) -
  transforms values concurrently
- [`strand.pool`](strand.pool) - runs scoped
  workers and discards their results
- [`strand.collect`](strand.collect) - gathers values
  into a collection

## Channel Communication

### `channel`

The [`strand.channel`](strand.channel) function creates a
sender/receiver pair for communicating between strands:

```playground
let send recv = strand.channel()

let worker = strand.spawn do
  send.put 1
  send.put 2
  send.put 3
  send.close()

for value = recv
  echo $value

worker.join()
```

Channels have a fixed capacity (default 1).

## Streams

### `stream`

The [`strand.stream`](strand.stream) function creates a
background strand with channels pre-wired to its input and output, returning a
[Stream](strand.Stream) handle. A Stream implements `Iterable` for
its output side and `Sinkable` for its input side, making it easy to bridge
background processing with the rest of your program without manually creating
and threading channels.

```playground
#> import test:
#>   - assert_eq
let s = stream do strand.each do |x| (x * 2)
let input = s.sink()
let output = s.iter()

input.put 21
assert_eq (output.next()) 42
s.join()
```

Inside the function, the strand reads from input with `strand.next()` and writes
to output with `put` — the same as any pipeline stage. Pipeline stage
functions like `each` and `where` work unchanged.

## Error Handling

When a strand exits with an error:

- If you call [`join`](strand.Task.join), the error is
  re-raised
- In `fork` and `pipeline` strands, all sibling strands are canceled.
  After all strands complete, one of their errors is re-raised, in preference
  to the errors the cancellation itself causes: `CanceledError`, and in
  pipelines `IterStop` and `SinkStop` from closed stages.
- In a `scope`, an error in the block cancels the strands it started, and the
    scope re-raises it. An error in a strand started with
    [`Scope.spawn`](strand.Scope.spawn) stays in its task; the scope re-raises
    it on exit if the task was never joined and never yielded by the handle.
    [`Scope.stream`](strand.Scope.stream) works the same way, except that
    reading the error from the stream also counts, and the scope never re-raises
    `IterStop` or `SinkStop`. An error in a strand started with
    [`Scope.launch`](strand.Scope.launch) cancels the block, and the scope
    re-raises it.

## Cancellation

When a strand is cancelled (either by propagation from a parent strand or
explicitly), current and subsequent suspending operations fail with a
`CanceledError`, and so does its next periodic yield, so a loop that never
suspends is canceled too. This effect is masked during `finally` blocks in
[`try`/`catch`/`finally`](./error-handling.md) statements to permit
possibly-suspending calls (e.g. to clean up temporary files).

A strand that doesn't respond to cancellation, such as one whose `finally` block
never ends, can be aborted by the host: `dolang` aborts every strand on a second
interrupt (Ctrl-C), or on the first once the script has called
[`exit`](shell.exit) or its main strand has finished. A termination request
(`SIGTERM` on Unix, Ctrl-Break on Windows) only cancels, however often it
arrives. On Unix, a `SIGQUIT` (Ctrl-\\) aborts them at once. An aborted strand
raises [`AbortError`](std.AbortError), which can't be caught, at its next
suspension or periodic yield, and `finally` blocks don't mask it. They still run
as the strand unwinds, but only until they next suspend or yield.

## Inspecting Strands

[`strand.snapshot`](strand.snapshot) captures every running strand at once, as
[`StrandInfo`](strand.StrandInfo) values. Each one records the strand, its
scoped parent (`nil` for a top-level strand), and its backtrace at the time of
capture. Following the parents rebuilds the tree, which helps when debugging a
stalled program. [`shell.render_backtrace`](shell.render_backtrace) formats a
backtrace the way the shell reports an uncaught error:

```
for info = strand.snapshot()
  let parent = (info.parent && info.parent.id || "-")
  echo "strand $(info.strand.id) (parent $parent)"
  echo $shell.render_backtrace(info.backtrace)
```

[`shell.render_frame`](shell.render_frame) formats a single frame, for layouts
such as one line per strand.

To inspect a script that is already running, send `dolang` a `SIGUSR1` on Unix.
It prints a tree of strands to stderr, each with its outermost call first and
its scoped children branching from its last, and the script carries on. This
also shows which strands are holding up an exit:

```
kill -USR1 $pid
```

On macOS and FreeBSD, `SIGINFO` (Ctrl-T) does the same from the script's own
terminal. `SIGQUIT` (Ctrl-\\) prints the tree and then aborts the script; a
second one kills `dolang` outright.

A [`Strand`](strand.Strand) handle observes a strand without keeping it alive
or joining it. [`strand.current`](strand.current) returns one for the current
strand, and a [`Task`](strand.Task) is also one. Handles compare equal when they
observe the same strand, and [`id`](strand.Strand.id) is never reused, so
strands can be matched across snapshots. A handle can list the strand's
[`children`](strand.Strand.children), capture its
[`backtrace`](strand.Strand.backtrace), or
[`cancel`](strand.Strand.cancel) it. A strand that has exited raises
`std.StateError` for operations that need it running.
