# PHP Worker Pool

## 0.3.0 Lifecycle Supervisor

Milestone 0.3.0 keeps the 0.2 actor-owned transaction path and adds permanent
worker slots managed by a lifecycle supervisor. A slot is stable pool capacity;
its generation increments whenever the process is replaced, while PID remains
only a process property. Each idle capability carries
`{ slot, generation, mailbox }`, and the mailbox belongs to that exact
generation. The dispatcher has no worker lookup table.

Unexpected process, pipe, or protocol failure fails the affected request once
and schedules a replacement. A possibly-started request is never retried. The
first replacement is immediate; subsequent failures back off for
100, 200, 400, 800, 1600, 3200, then at most 5000 ms. After the tenth failure
the slot moves into a bounded cooldown band instead of being retired: 30, 60,
120, 240, then 300 seconds, repeating at that ceiling. **Slots are never
permanently retired**, so a pool that lost every worker to a transient host
problem restores itself without an operator restart. Failure history resets
when the slot completes a request successfully 15 seconds or more after the
first generation that followed its last counted failure reached READY, so
bootstrap time does not count toward it. A generation that a planned recycle
or an execution timeout replaced in between does not restart those 15
seconds. Earlier builds counted them per generation, and with
`max_requests` under load, or a route that times out now and then, a slot
was never forgiven, so a rare crash climbed into the cooldown band (a
ten-minute soak with four workers ended with none live and the next due two
minutes later).

A generation that ends after it took a request, because the application
crashed, exited or ran out of memory, never climbs past the fourth step: its
replacement starts after 0, 100, 200 and then 400 ms however often it happens
(since 1.2.1). The ladder and the cooldown are for a slot that cannot start,
and this one did. A request that arrives while no worker is live but such a
replacement is on its way waits for it in the queue, as it does during a
planned recycle, instead of getting a `503`.

An application execution timeout is deliberately outside that ladder. It also
kills and reaps the worker, and its request is also never retried, but it does
not increment the slot's failure history and its replacement is immediate no
matter how often it happens. A slot whose replacement reaches READY has not
demonstrated that it cannot start, which is the only thing the ladder protects
against; charging it there was measured to cost 30 seconds of total outage for
eleven slow requests. The respawn rate stays bounded because the deadline
itself bounds it, at `1 / (request_timeout + bootstrap)`. See
`doc/EXECUTION_TIMEOUT_POLICY.md`.

The current HTTP answer for that execution deadline is `504 PHP Worker
Execution Timeout`, distinguishing a missing timely application response from
a broken/invalid worker response (`502`). Neither answer authorizes replay of
a possibly-started transaction. Changing the status does not change worker
ownership, cancellation safety or recovery classification.

Stability is time based on purpose. Treating successful request *count* as
proof of health would tie the respawn rate to application throughput, because
a crash loop reaches any request threshold sooner the faster the pool serves.
The time threshold bounds the worst case at four spawns per minute per slot at
any load, and a permanently broken slot at roughly 0.2 spawns per minute.

Idle process death was detected passively, when its generation was next
selected, until 0.8. Since 0.8 a generation also waits on its idle process, so a
worker that dies while idle is replaced at once (see "Idle dispatch order" for
why this became necessary). There is still no stdout probe.

Only live generation tasks or pending backoff/bootstrap tasks own `idle_tx`.
The supervisor never keeps a permanent clone. Zero READY workers is therefore
transient while a replacement is possible. Because a slot always has a pending
replacement, `idle_rx` no longer closes through exhausted retries; admission
still refuses immediately rather than blocking, because `execute` checks
`live_workers` before queueing. New requests receive controlled 503 while no
process is live and none is due within moments (see above), and service resumes
after replacement READY.

Optional `max_requests` and `max_worker_age` policies default OFF. Recycling is
stop-then-spawn, happens only at a transaction boundary, and is serialized to
one voluntary recycle across the pool. A recycling worker closes its mailbox,
drains an already-buffered job, and does not publish another idle token.
Planned recycle does not increment failure history.

The dispatcher drains idle capabilities continuously, not only while it holds
a job, and discards capabilities whose generation has already closed its
mailbox. This is a correctness requirement of the recycle path, not an
optimization: a generation publishes its capability with a blocking send, so a
pool with no traffic would otherwise fill the `workers * 2` idle channel with
stale capabilities, block the next generation inside its publish before it
could arm its own age deadline, and stall `max_worker_age` at generation three.
`max_worker_age_recycles_a_pool_with_no_traffic` and
`dispatcher_drains_idle_capabilities_without_a_pending_job` are the regression
tests.

### Memory and idle recycling (0.9.x)

Two more planned policies, both OFF by default, follow the same path: they
recycle only at a transaction boundary, take the same one-at-a-time permit,
and are reported as `WorkerSpawnReason::MaxMemory` and `MaxIdle` without
counting as failures.

`max_worker_memory` (bytes) replaces a worker whose resident memory is above
the limit. It is read from `/proc/<pid>/status` `VmRSS` on Linux and from the
process working set (`K32GetProcessMemoryInfo`) on Windows, after a request
and at most once a second; a request that finishes within a second of the
last reading arms one more reading for when that second is up, so growth in a
burst is still seen once the worker goes quiet. The request that pushed the
worker over the limit completes normally; this is a soft ceiling for slow
leaks, not a guard against one request allocating too much, which is PHP's
`memory_limit`. Resident memory counts pages a forked worker still shares
with its prefork parent, so with `prefork = true` set the limit above what the
booted parent already holds.

`max_idle_time` (seconds) replaces a worker that served at least one request
and has then had none for that long. A worker that has never served is left
alone: its replacement would boot to the same state, so recycling it would
spend a bootstrap for nothing. An idle recycle waiting for the permit is
dropped if the worker serves again meanwhile. The point is to release what a
quiet application holds (connections, caches, a grown heap) after a burst.
The idea, and the choice of resident memory as the measure, come from
RoadRunner's supervisor (`doc/research/ROADRUNNER_COMPARISON_20261214.md`).

### Known 0.3.0 recycling limitation

`max_requests` is a soft threshold, not a cap. Voluntary recycling holds a
single pool-wide permit; a generation that cannot take the permit keeps serving
and retries at the next transaction boundary. Measured: `workers = 2`,
`max_requests = 1`, 200 requests produced 8 recycles. Overshoot is bounded by
permit contention and replacement bootstrap time, not by the configured value.
This does not violate a correctness invariant and only affects an optional
policy that defaults OFF.

Shutdown changes the global phase before signalling tasks, permanently closing
spawn authorization. Admission stops, backoff/bootstrap work is cancelled, the
dispatcher converges, in-flight and accepted work resolves, then live workers
receive SHUTDOWN. ACK validation, the two-second kill fallback, child reaping,
and task joins remain mandatory. Application Reset is deferred to the 0.4.0
Laravel Worker milestone. The full contract is in
`doc/WORKER_LIFECYCLE_0_3.md`.

`PoolSnapshot` reports target and READY counts, total respawns, and per-slot
`WorkerSnapshot` values: slot, generation, PID, lifecycle state, spawn reason,
request count, spawn time, consecutive failures, execution timeouts, and last
exit reason.

`live_workers` is the pool's health signal and the counter `execute` gates its
503 on. `ready_workers` counts workers that are READY *and idle*, because
`mark_busy` decrements it, so it measures spare capacity rather than health: a
four-worker pool that served 23,072 requests with no failure at all reported
zero ready workers in 20% of samples taken during that load. A degradation
check built on `ready_workers` would fire constantly under ordinary traffic.
Compare `live_workers` against `target_workers` instead.

`live_workers` follows an idle worker's death as it happens: the generation
watches its own process while it waits for a job. `consecutive_failures` decays and schedules replacements;
`execution_timeouts` does neither, so it stays a faithful count of how often
the application ran past its deadline on that slot. `PoolSnapshot` carries the
pool-wide `total_execution_timeouts` and `live_workers` beside
`total_respawns`.

Every pool-scoped diagnostic names its pool, as `PHP worker pool <host><path>`,
including the child's own drained standard error. Each `php_worker` location
owns a distinct pool, so an operator can grep one application's lifecycle by a
string already present in the configuration. Pool state remains independent;
only the process-wide request-body memory budget is shared deliberately.

Initial startup is all-or-nothing across pools. A later pool failure rolls back
every earlier pool before startup returns, and the listener is never bound.
There is no degraded startup or startup retry. Normal shutdown attempts every
pool even after one reports an error. The initiating startup/shutdown failure
keeps its pool identity and remains the primary error source; rollback errors
are additional evidence rather than replacements for it.

A pool that loses its last live worker reports that, and reports again when one
returns:

```text
PHP worker pool localhost/ has no live worker after 1000 ms; requests are refused until one is READY
PHP worker pool localhost/ recovered: 1 of 1 workers live after 1636 ms with none
```

Both lines use the same threshold, `POOL_OUTAGE_NOTICE_AFTER`, so they always
appear in pairs. The threshold exists because every ordinary replacement passes
through zero live workers for as long as a bootstrap takes -- 38 ms for the
fixture, 58 to 403 ms for real Laravel applications -- and announcing those
produced far more outage lines than recoveries, which reads as a pile of
unresolved outages. One second clears the worst measured bootstrap about 2.5
times over while still reporting anything a client could notice, since the
backoff ladder holds a slot down for up to 5 s and the cooldown band for 30 to
300 s. Reporting is suppressed during shutdown, where losing every worker is
the goal rather than a fault.

Partial degradation is deliberately not reported. A pool that is serving on two
of four workers still answers every request, and the measured user-visible
failure was total refusal. Adding a second threshold for partial capacity would
need its own evidence. These values are
observational; correctness does not poll them.

## Slow requests

`slow_request_ms = 1000` under `[hosts.locations.php]` writes one `warn` line to
the server log (`doc/SERVER_LOG.md`) for each request answered later than that.
Off when absent; available since 1.2.0.

```text
slow PHP request: GET /report status=200 total_ms=3204 waited_ms=2100 php_ms=1104 pid=4711 pool=example.com/
```

- `total_ms` runs from the moment the request's body was read to the start of
  the answer. For a streamed response that is its first part, not its end; the
  access log's `total_us` covers all of it.
- `waited_ms` is the time until a worker took the request. A high value means
  every worker was busy, so look at the other slow lines of that moment or at
  the number of workers.
- `php_ms` is the time from there on: the application itself, with its database
  and API calls.
- `status=504` is a request that ran into `request_timeout`, and
  `pid=none` one that no worker took.
- The query string is left out because it often carries credentials.

The value belongs to the pool, so changing it needs a restart, like the pool's
other settings. Each request of a pool without the setting costs one check.

## 0.2.0 Architecture

Milestone 0.2.0 replaces the HTTP-owned single-worker transaction with a fixed
pool of actor-owned workers:

```text
HTTP task -> bounded jobs queue -> dispatcher -> per-worker mailbox
                                             -> dedicated worker task
                                             -> response oneshot
```

Each worker task exclusively owns one mutable `PhpWorker`, including its child,
stdin/stdout, request IDs, protocol state, shutdown, kill, and reap operations.
There is no global worker mutex and no task shares a process. One worker still
executes at most one request at a time; concurrency comes only from multiple PHP
processes. Protocol v1 and the 8 MiB frame, 1 MiB request body, and 128-header
limits remain byte-for-byte unchanged (since 2026-12-13 the body limit is
`php.max_request_body`, default 1 MiB, at most 6 MiB).

Admission uses bounded `mpsc::channel(queue_capacity)` and non-blocking
`try_send`. A full or closed queue returns 503 immediately. Accepted jobs are
paired FIFO with idle worker IDs. Only worker tasks hold `idle_tx`; therefore,
when the last healthy worker exits, `idle_rx` closes and the dispatcher resolves
its held job and every queued job with 503, closes admission, and exits without
polling or a healthy-counter race. One worker failure leaves the pool serving in
degraded mode; there is no respawn in 0.2.0.

## Cancellation Safety

The transaction lifetime is independent of the HTTP future. A queued job whose
oneshot receiver has closed is skipped before assignment, and the worker checks
again before writing. Once REQUEST writing begins, the worker task always reads
and validates the complete RESPONSE or handles a genuine timeout, process, I/O,
or protocol failure. Client disconnect is never a worker-health input. If the
receiver disappears after assignment, response delivery fails harmlessly and a
valid worker returns to READY.

This structurally fixes the known 0.1.2 cancellation availability limitation;
it does not treat cancellation as worker failure and does not retry a possibly
started transaction.

### Provably unstarted redispatch (0.4)

There are exactly two cases where a job may be dispatched again without
weakening that invariant, and both are proofs that PHP never received the
request rather than guesses that it probably did not.

1. **A closed generation mailbox.** The dispatcher's `TrySendError::Closed`
   means the generation task is gone and never took the job. This has existed
   since 0.2.
2. **A worker that was already dead, or that refused the first byte.** `execute`
   now returns `PhpWorkerError::NotStarted` when the process is found to have
   exited before a byte of the frame is written, or when the frame write fails
   having transferred **zero** bytes. The check polls the process's wait future
   once: on Linux that reads the pidfd readiness the reactor already holds, so
   it costs no system call per request (it was a `waitpid` until 2026-12-20);
   a process that died a moment earlier and is not yet reported is caught by
   the zero-byte write instead. `write_frame_tracked` exists to answer that
   question, because `write_all` cannot.

Everything else stays a `502`. A write that moved any number of bytes may have
been read by PHP; a timeout says nothing about how far PHP got. Both are treated
as started.

A job carries a `redispatches` counter and `MAX_NOT_STARTED_REDISPATCHES` is 1.
One retry covers the case this exists for -- a worker killed while idle, found
by a request that races its death -- while keeping a crash-looping pool from bouncing one job
between dead generations. A requeue that cannot be admitted, because the queue
is full or admission has closed, fails the job exactly as before.

The visible change is that killing an idle worker no longer costs a client a
`502`. Since 0.8 the death is usually found before any request arrives;
`respawn_after_idle_crash_restores_target` asserts that the next request gets a
`200` from the replacement and, through the fixture's execution marker, that it
ran exactly once. The requeue itself is pinned by the unit test of
`redispatch_not_started`.
`possibly_started_request_is_never_retried` is untouched and still passes.

### Idle dispatch order

Since 0.8 the dispatcher takes the most recently returned idle capability first
(last in, first out), skipping a generation that is still cleaning up when
another is free. A worker that served the previous request still has the
application's objects, opcache entries and allocator pages warm in its CPU's
cache. On the Laravel login page at one concurrent client this measured 10-20%
more requests per second than the earlier first-in, first-out order
(`take_idle_prefers_the_newest_finished_capability`).

The cost is that under light traffic the oldest idle workers may not be picked
for a long time. That is why a generation now watches its idle process: with
death found only on the next assignment, a dead worker at the back of the order
could stay counted as live indefinitely
(`an_idle_worker_that_dies_is_replaced_without_traffic`). `max_requests` and
`max_worker_age` work as before.

### Pipes and socket (Linux)

On Linux the worker's stdout and stdin pipes are grown to 256 KiB with
`F_SETPIPE_SZ` after spawn. The default 64 KiB pipe made PHP block several
times while writing an 80 KiB page; the larger pipe halves that write. In the
other direction, a 1 MiB request body went to the worker in about 19 writes,
each waiting for PHP to drain the pipe; with 256 KiB it takes about 6, and a
POST of 1 MiB served 21% more requests with 17% less server CPU
(doc/BENCHMARKS.md, 2026-12-14). A 1 MiB pipe gained about 5% more at four
times the kernel memory, which 64 workers would take past the default
per-user limit, so both pipes stay at 256 KiB. It is best effort: if the
kernel refuses (for example over `/proc/sys/fs/pipe-max-size` or
`pipe-user-pages-soft`), the default pipe is kept and nothing else changes.
The prefork path talks over a Unix socket and is not affected.

Since 2026-12-19 only stdin is a pipe. The worker's stdout is one end of a Unix
socket pair, which PHP writes to as to any descriptor. A pipe moves a large
write through pages the kernel allocates and frees each time; on the
benchmark host a 64 KiB write loop ran at 1.5 GB/s through a pipe (2.4 with
the pipe at 1 MiB) and 5.0 GB/s through a socket pair. A 1 MiB response
through four workers went from 2,292 to 3,095 RPS with 26% less CPU, and a
small response did not change at one connection. Stdin stays a pipe because a
socket made each small request cost about 12 µs more CPU and 10% of its rate
at one connection, for 3% on a 1 MiB upload (doc/BENCHMARKS.md, 2026-12-19).
A worker's own output still never reaches the client on its own: anything it
writes to stdout outside a frame is a protocol error, as before.

Since 2026-12-20 stdout is a pipe again, and the socket pair carries only
large frame payloads. A spawned worker on Linux gets its end as descriptor 4
and `HAMSTER_BULK_FD=4` in its environment. A frame of 32 KiB or more is
written as its length prefix on stdout with the top bit set
(`0x80000000 | length`), then its payload on descriptor 4; Hamster reads the
payload from the socket right after the prefix, so frames keep their order.
Smaller frames stay whole on stdout. The socket had made each small write
dearer: an SSE stream of 20 events, each its own frame, ran 12-17% faster
with stdout back on a pipe, while large bodies and streams keep the socket's
speed (doc/BENCHMARKS.md, 2026-12-20). `hamster_write_frame()` and
`hamster_stream_write()` do this by themselves; a worker that never opens
descriptor 4 writes everything to stdout as before. PHP opens a socket
descriptor as a socket stream, which writes with a timeout by default and
waits in `poll()` whenever the socket is full; the bundled protocol sets no
timeout (`stream_set_timeout($socket, -1)`), so a write blocks as one to
stdout does. Prefork workers are not affected.

## Pool Configuration

```toml
[[hosts.locations]]
path = "/php"
handler = "php_worker"

[hosts.locations.php]
executable = "php/8.5/php.exe"
script = "fixtures/php-worker/worker.php"
workers = 4
queue_capacity = 32
```

`workers` defaults to 1 and is validated in 1-64. `queue_capacity` defaults to
`min(workers * 8, 128)` and is validated in 1-128. In milestone 0.2 this section
permitted at most one PHP worker location; the current contract permits one
independent pool per `php_worker` location. See
`doc/MULTIPLE_PERSISTENT_APPLICATION_POOLS.md`. The 128 hard maximum caps one
pool's queued request payload at approximately 128 MiB when every admitted job
carries the 1 MiB maximum, before request metadata and allocator overhead.

This bounded queue limits the number of jobs admitted to the PHP pool; it is
not complete memory backpressure for the HTTP server. HTTP bodies are buffered
before `pool.execute()` attempts admission, and memory can also include the job
held by the dispatcher, in-flight worker jobs, and concurrently buffering HTTP
requests. Total-byte admission and body streaming remain backlog items outside
0.2.0. Deployments should choose a lower `queue_capacity` for a tighter memory
envelope.

Startup is all-or-nothing: children start concurrently, all must validate READY,
and admission is exposed only afterwards. On Windows, when `opcache` is not
set, the first child starts alone and the others follow once it is READY: with
OPcache on in `php.ini` they share its memory, and one that ends with
`0xc0000005` is started again, up to three times (`doc/PHP_SIZING.md`, *On
Windows*). Any partial failure shuts down every
child that reached READY and kills/reaps failed handshakes. Explicit shutdown
stops admission, drains accepted jobs, lets in-flight transactions finish, sends
SHUTDOWN to healthy workers, validates SHUTDOWN_ACK, applies the two-second
kill/reap fallback, and joins the worker and dispatcher tasks. Windows Ctrl+C
uses the same coordinated shutdown path and has process-level regression tests.

On Windows each worker is spawned with `CREATE_NO_WINDOW`: it gets its own
windowless console instead of sharing Hamster's. A console delivers Ctrl+C and
Ctrl+Break to every process attached to it and `php.exe` ends on either, so
before 2026-09-28 the key press that asked Hamster to stop also killed every
worker directly. A request executing at that moment answered
`502 PHP Worker Unavailable` instead of being drained, contrary to the
shutdown contract above, and the certificate reload key (Ctrl+Break) replaced
every worker on each reload. The older sections below record that behavior as
it was then. Now the console event reaches Hamster only;
`ctrl_c_drains_an_in_flight_php_request` requires the in-flight request to
return 200 and the worker to exit 0 after SHUTDOWN_ACK, and
`ctrl_break_reload_leaves_php_workers_serving` requires workers to survive a
reload. `DETACHED_PROCESS` would also isolate the worker, without a
`conhost.exe`, but leave it with no console at all: Windows then creates a new
console, normally a visible window, for each console program the application
starts unless that call suppresses it. It was rejected on that reasoning; it
was not measured.

The cost is one `conhost.exe` per worker, created and reaped with it. Measured
with a release build and eight fixture workers over five alternating runs: about
1.2 MiB private memory per worker and a READY time of 104.2 ms instead of
86.6 ms (medians), paid at spawn and replacement only; the request path is
unchanged. Raw figures: `benchmarks/results/worker_console_isolation_20260928.md`.

Application adapters (2026-09-28): besides the Laravel Octane adapter,
`symfony_worker.php` runs any Symfony HttpKernel application and
`psr15_worker.php` any PSR-15 handler through an entry file. All of them share
`adapter_support.php` (SAPI-equivalent request reconstruction, upload
temporaries, headers Hamster owns) and `httpfoundation.php`. A response whose
frame would exceed 8 MiB (since 2026-12-13: `php.max_response_size`, see
"Responses larger than a frame") is answered `500 Response Too Large` by the
adapter and the worker keeps serving; previously the failed write killed the worker
and the server answered 502. What persistent workers can and cannot run, and
the applications verified, are in `doc/PHP_APPLICATION_COMPATIBILITY.md`.

## 0.1.x Historical Architecture

## Architecture

Milestone 0.1.0 adds one persistent PHP CLI process without changing the
existing vector routers or handler enum design:

```text
HTTP Request
    -> Handler::PhpWorker
    -> PhpWorker transaction mutex
    -> persistent php.exe worker.php
    -> bootstrapped request loop
    -> validated HTTP Response
```

The executable and script are trusted startup configuration. Hamster Wheel
spawns the executable directly with the script as its only argument; no shell,
`php-cgi`, PHP-FPM, FastCGI, or command-string expansion is involved. Standard
input and standard output carry only the protocol. Standard error is a separate
pipe and is drained independently so diagnostics cannot corrupt framing.

The optional `php.env` table adds environment variables to the child on top of
the server's own environment, and every generation receives them, replacements
included. The pool never reads them. They exist so a worker script can be told
what application it serves without the server needing to know what kind of
application that is, which is what keeps framework-specific logic out of Rust
entirely; see `doc/LARAVEL_WORKER_0_4.md`.

systemd's notification variables (`NOTIFY_SOCKET`, `WATCHDOG_USEC`,
`WATCHDOG_PID`) describe Hamster, not its workers, and are removed from every
worker's environment after `php.env` is applied (`doc/LINUX_PACKAGING.md`,
"systemd notifications").

Because standard output is the frame stream, a worker script owns the whole of
it. PHP's own diagnostics must be redirected to standard error before anything
is loaded: PHP 8.5 emits deprecation notices for ordinary application code, and
a single such line printed ahead of the first frame is read as a frame length.
The shipped Laravel worker sets `display_errors = stderr` at its top and buffers
both bootstrap and request handling for this reason.

## Lifecycle and Process Management

The prototype state machine is `STARTING -> BOOTSTRAPPING -> READY -> BUSY ->
READY`. `PhpWorker::start` spawns one child with `kill_on_drop`, waits for a
validated `READY` frame, and refuses traffic until the handshake succeeds.
Exit, EOF, malformed framing, a wrong protocol version, or the fixed five-second
startup timeout fails server startup before the listener binds.

In the historical 0.1.0 implementation there was exactly one worker in a
runtime configuration. Every transaction held one Tokio async mutex from
request write through response read, so concurrent
HTTP requests queue and protocol bytes cannot interleave. This serialization is
intentional correctness scaffolding, not the 0.2.0 pool architecture.

An I/O, protocol, ID, or request-timeout failure marks the worker
unavailable and terminates it. The failed and later requests receive controlled
`502 Bad Gateway` responses; 0.1.0 never respawns automatically.

## Binary Framing Protocol

Every message is `[payload_length: u32 big-endian][payload]`. The length excludes
the four-byte prefix and cannot exceed 8 MiB. The first payload byte is its kind;
all integers are unsigned big-endian and every variable byte string carries an
explicit length. Readers reject oversized, truncated, trailing, or structurally
invalid frames.

The current version is 3 (TLS v1 added the scheme byte). Startup is strict: a
worker advertising any other READY version is terminated before the server
listener is bound.

Message kinds are:

- `READY (1)`: protocol version `u16`, PHP PID `u32`.
- `REQUEST (2)`: request ID `u64`; HTTP version `u8` (`1` HTTP/1.0, `2`
  HTTP/1.1, `3` HTTP/2.0, the last only with `server.tls.http2`); scheme `u8` (`1` http,
  `2` https: the connection's trusted scheme); typed peer and local
  endpoints (address family, 4/16 address bytes, port `u16`); method
  (`u16 + bytes`); URI, path, and query (`u32 + bytes` each); header count `u16`
  followed by name (`u16 + bytes`) and value (`u32 + bytes`) pairs; body
  (`u32 + bytes`).
- `RESPONSE (3)`: matching request ID `u64`; status `u16`; header pairs in the
  same encoding; body (`u32 + bytes`).
- `SHUTDOWN (4)`: no fields.
- `SHUTDOWN_ACK (5)`: no fields.
- `RESPONSE_BEFORE_CLEANUP (6)`: the same fields as `RESPONSE`. Accepted only
  from a pool with `php.respond_before_cleanup = true`; any other pool treats
  it as a protocol error and retires the generation.
- `CLEANUP_DONE (7)`: request ID `u64`. Sent after `RESPONSE_BEFORE_CLEANUP`
  once the request's cleanup has succeeded.
- `PART (8)` and `LAST_PART (9)`: the next slice of a `RESPONSE` or
  `RESPONSE_BEFORE_CLEANUP` payload too large for one frame (see below).
- `ZYGOTE_READY (10)`: the same fields as `READY`. Sent instead of `READY` by
  the prefork parent of a pool with `php.prefork = true` (see "Forked workers").
- `FORK (11)`: socket path (`u16 + bytes`). Asks the prefork parent to fork one
  worker that connects to that Unix socket.
- `FORKED (12)`: worker PID `u32`, or `0` when the fork failed.
- `STREAM_HEAD (13)`: the same fields as `RESPONSE`; its body is the first
  bytes of a streamed body of unknown length (see "Streamed responses").
- `STREAM_CHUNK (14)`: request ID `u64`, then the next bytes of that body
  (the rest of the frame, no length field).
- `STREAM_END (15)`: request ID `u64`. Ends the streamed body; the worker
  sends it once it is ready for its next request.
- `CANCEL (16)`, server to worker: request ID `u64`. Sent at most once during
  a stream, when its client has gone.
- `RESPONSE_SHARED (17)` and `RESPONSE_SHARED_BEFORE_CLEANUP (18)`: the
  fields of `RESPONSE` up to and including the body length, with no body
  bytes; the body is that many bytes at the start of the worker's shared body
  file (see "Shared body file").
- `STREAM_CHUNK_SHARED (19)`: request ID `u64`, position `u64`, length
  `u32`. A streamed chunk of that many bytes in the worker's stream ring (see
  "Stream ring").

### Responses larger than a frame

A worker whose encoded response is over 8 MiB sends it as `PART` frames
followed by one `LAST_PART`. Each carries, after its kind byte, the next slice
of the payload the single frame would have held; joined in order, the slices are
that payload, kind byte first. No other frame may come between them. Hamster
joins them up to the pool's `php.max_response_size` (default 512 MiB), which
the worker learns from `HAMSTER_MAX_RESPONSE_SIZE`; going past it, a stray
frame between parts or an empty message fails the request with `502` and
retires the generation, because the rest of its parts are unread.
`hamster_write_frame()` in `protocol.php` splits a large response by itself, so
a worker script needs no change. A script that builds its response with
`hamster_encode_response_frame()` instead of `hamster_encode_response()` gets,
for a response over one frame, a `HamsterLargeResponse` that holds the encoded
head and shares the body string; `hamster_write_frame()` cuts the parts from
the two, so the body is never copied into one frame string and the worker
holds a large page once instead of twice. The bundled adapters do this.
`hamster_write_frame()` refuses a response over the announced size, and
the bundled adapters answer `500 Response Too Large` before it gets that far.
Hamster does not join the parts. It reads the first part only until the
RESPONSE head is whole, sends the status and headers to the client with a
`Content-Length` from the body length the head declares, and passes the body
on in pieces of at most 1 MiB as it reads them. A head that declares more
than the limit is refused before its body is read, and every part is still
checked against the limit. The worker task never waits for the client: the
pieces go through an unbounded channel, so a slow client costs memory, as a
buffered response always did, while one that keeps up holds only what is in
flight. A client that leaves drops the channel, and the worker task reads the
rest of the parts and throws them away, so the pipe stays in step and the
worker serves its next request. If the worker fails or times out in the
middle, the client's response ends short of its `Content-Length`, never as a
complete-looking response, and the generation is retired. With
`respond_before_cleanup`, `CLEANUP_DONE` is read after the last part, as
before. A response that fits in one frame is read and sent whole, its body a
view into the frame. The version stays 3: only a worker sends
the new kinds, and a worker that never sends them is unchanged.

### Streamed responses

A response whose length is not known when it starts, such as Server-Sent
Events, token-by-token AI output or a large export written as it is read,
goes as one `STREAM_HEAD`, any number of `STREAM_CHUNK` frames and one
`STREAM_END`. Hamster sends the head to the client as soon as it has read
it, with no `Content-Length`: chunked on HTTP/1.1, to the close on HTTP/1.0,
DATA frames on HTTP/2. Each chunk goes to the client as it arrives, and a
location with `compress` flushes the compressor after each one, so an event
is never held back for the next. A worker that sets `Content-Length` or
`Transfer-Encoding` itself is refused as before.

`protocol.php` has the three calls:

```php
hamster_stream_start($stdout, $request['id'], 200, [['content-type', 'text/event-stream']]);
foreach ($events as $event) {
    if (!hamster_stream_write($stdin, $stdout, $request['id'], "data: {$event}\n\n")) {
        break; // the client has gone
    }
}
hamster_stream_end($stdout, $request['id']);
```

`hamster_stream_write()` splits a piece larger than a frame by itself.

**Laravel and Symfony.** The bundled adapters send a `StreamedResponse`
(Laravel's `response()->stream()`, `response()->eventStream()` and
`response()->streamJson()`, Symfony's `StreamedResponse` and
`StreamedJsonResponse`) this way: the status and headers at once, then each
write its callback makes, as it makes it, through an output buffer of chunk
size 1, as a SAPI that flushes every write would. An SSE callback that calls
only `flush()` therefore reaches the client event by event. The Laravel
adapter streams from `respond()` and sends `STREAM_END` after Octane's
cleanup; the Symfony worker runs `terminate()` and the upload cleanup after
the body and before `STREAM_END`. Output a Symfony controller printed before
returning goes first, as with any response; output `terminate()` prints after
a stream has nowhere to go and is reported on stderr. An exception from the
callback after the head went out stops the worker, which cuts the response
short and retires the generation, as for any failure mid-response. Every
write becomes a frame, so a callback that prints a million tiny pieces pays
for a million frames; one that builds rows into larger pieces does not.
`HAMSTER_STREAM_RESPONSES=0` in the pool's `env` restores the old behaviour:
the body is collected and sent whole. A `BinaryFileResponse` is still read
whole or, better, sent with X-Sendfile.

**Timeouts.** `php.request_timeout` applies to each frame instead of the
whole response: a stream may run as long as its worker keeps writing (an SSE
endpoint sends a comment line as a heartbeat), while one that writes nothing
for that long is cut and its generation retired. The cut never looks
complete: the chunked body has no last chunk, the HTTP/2 stream is reset.

**Backpressure.** Between the worker task and the client sit at most 8
chunks. A worker that writes faster than its client reads waits for it, so a
stream that lasts for hours holds a few chunks, not all of them. A client
that reads nothing for `request_timeout` counts as gone.

**Cancellation.** When the client leaves, or stalls as above, Hamster sends
`CANCEL` once and from then on reads and drops what the worker writes until
`STREAM_END`, so the pipe stays in step and the worker keeps serving.
`hamster_stream_write()` looks for `CANCEL` at most every 20 ms (a
non-blocking `stream_select()` on stdin) and returns `false` once it has
come; the script then stops producing and ends the stream. A `CANCEL` that
arrives after the stream ended is skipped by `hamster_read_frame()`. On
Windows a pipe cannot be polled, so there `hamster_stream_write()` always
returns `true` and the worker learns nothing; Hamster still drops the rest.

A worker that dies or sends a wrong frame inside a stream cuts the client's
body short and retires its generation, as with a response in parts. The
version stays 3: only a worker sends the stream kinds, and `CANCEL` comes only
during a stream, which an older worker never starts.

### Shared body file (Linux)

A spawned worker on Linux gets an anonymous in-memory file (`memfd_create`)
as descriptor 3, and `HAMSTER_BODY_FD=3` in its environment. A body from 64
KiB to 2 MiB can be written there, from offset 0, and announced with
`RESPONSE_SHARED` (or `RESPONSE_SHARED_BEFORE_CLEANUP`), a response head
without its body bytes. Hamster reads the body back with `pread` before the
worker's next request. The worker writes into pages the file already holds,
which costs a memory copy; through a pipe or socket every write allocates
kernel buffers. On the benchmark host a 1 MiB response went from 3,017 to
3,633 RPS against the socket alone, with 20% less CPU (doc/BENCHMARKS.md,
2026-12-19).

`hamster_write_frame()` does this by itself for a `HamsterLargeResponse`,
which `hamster_encode_response_frame()` now returns for a body in that range
when the file is there, so the bundled adapters and any worker that uses the
frame encoder change nothing. A worker that never opens descriptor 3 sends
bodies in frames as before.

Limits: the server reads a shared body in one call on the connection's
thread, so a `RESPONSE_SHARED` may declare at most 2 MiB (and never more than
`max_response_size`); larger bodies keep using frames or parts. After a body
over 1 MiB the file is cut back to 1 MiB, so a worker keeps at most 1 MiB of
it between responses, counted in its shared memory. A file shorter than the
declared length fails the request with `502` and retires the generation, as
any protocol error. Prefork workers, Windows and a file the kernel refuses
(no `memfd_create`) use frames. The version stays 3.

### Stream ring (Linux)

A spawned worker on Linux also gets a second in-memory file as descriptor 5,
named by `HAMSTER_RING_FD=5`, with the size of its data region in
`HAMSTER_RING_BYTES` (4 MiB). Hamster maps the same file into its own memory.
A streamed chunk of 32 KiB or more is written into the ring and announced on
stdout with `STREAM_CHUNK_SHARED`; Hamster hands the client a view of the
mapped bytes, so the chunk is not copied through a pipe or socket into the
server and back out. The first 4096 bytes of the file are a header: its first
eight bytes are the position up to which Hamster has finished with the data
(sent it to the client or dropped it), little-endian. The data region is used
as a ring of growing positions; position `p` is at byte `4096 + p % size`.
A chunk never wraps: one that would cross the end starts at the next multiple
of the size, and that gap counts as finished. The worker writes a chunk only
where its end minus the finished position is at most the size, reading the
header again when its own copy says there is no room; with no room it sends
the chunk through the bulk socket as before, so a slow client never blocks
the ring for anyone else. Hamster refuses, and retires the generation for,
a chunk announced anywhere but where the ring continues or over data it has
not finished with. Chunks whose announcements Hamster has already read in
and that continue one another go to the client as one view, up to 1 MiB.
The file is sealed against shrinking and growing (`F_SEAL_SHRINK`,
`F_SEAL_GROW`) before the worker gets it: a worker that could shrink it would
turn Hamster's next read of a chunk into `SIGBUS` and stop the whole server.
A kernel without sealing leaves the ring unused.

`hamster_stream_write()` does this by itself. On the benchmark host a 1 MiB
stream in 16 pieces of 64 KiB went from 2,245 to 4,838 RPS against the bulk
socket, with CPU per request from 1,217 to 560 µs, which is FrankenPHP's
rate (doc/BENCHMARKS.md, 2026-12-20). The ring keeps up to 4 MiB per worker
once used, counted in its shared memory. Prefork workers, Windows and a
worker that never opens descriptor 5 send chunks in frames.

Where PHP has the FFI extension and allows it, `protocol.php` maps the ring
into the worker too and copies each chunk into it with `FFI::memcpy`, rather
than writing it with `write(2)`, where the kernel locks, marks and unlocks
every 4 KiB page. The CLI allows FFI under PHP's default `ffi.enable=preload`,
and Debian and Ubuntu ship it in `php-common`, so no setting is needed; where
FFI is missing or `ffi.enable=false`, the worker writes the file as before.
`HAMSTER_RING_FFI=0` in `php.env` turns the mapping off. The worker reads the
header's finished position from its mapping with one 8-byte load. On the
benchmark host a 1 MiB stream in 16 pieces of 64 KiB went from 4,595 to 5,203
RPS with shared CPUs (ten runs each) and from 3,038 to 3,644 with the server
on two vCPUs (six runs each; doc/BENCHMARKS.md, 2026-12-20).

### Responding before cleanup (opt-in)

With `php.respond_before_cleanup = true` the server starts each worker with
`HAMSTER_RESPOND_BEFORE_CLEANUP=1`; without it the variable is removed from the
child's environment, and `php.env` may not set it. A worker that sees the
variable may answer with `RESPONSE_BEFORE_CLEANUP`, run its per-request cleanup,
and then send `CLEANUP_DONE` for the same request ID. A worker that does not
know the variable keeps sending `RESPONSE` and behaves as before.

The server hands the response to the client as soon as it is decoded. PHP
reads its next request only after it has sent `CLEANUP_DONE`, so no request is
ever executed by a generation whose cleanup has not finished. The request's `request_timeout`
covers response and cleanup together. If the worker exits, writes anything else,
names another request, or runs out of time before `CLEANUP_DONE`, the generation
is retired and replaced like any failed generation; the client keeps the
response it already has and the request is never dispatched again. What the
option gives up is the chance to replace a response with `502` when cleanup
fails: the client sees the application's answer, and the failure shows only in
the server's error log and the pool's restart counters.

While the cleanup runs, the generation is already offered for the next job.
A job that arrives then is handled by its frame size:

- A request frame of at most 32 KiB is written to the worker's stdin during
  the cleanup. The pipe holds it until PHP reads it, so PHP starts on it the
  moment it has sent `CLEANUP_DONE`. If the cleanup then fails, the request may
  already be in PHP's pipe, so it counts as started: the client gets `502` and
  it is never dispatched again.
- A larger frame is held until `CLEANUP_DONE` and only then written, because
  writing it could block on a full pipe. If the cleanup fails it was never
  sent, so it goes back to the queue.

`a_request_waiting_on_a_cleanup_that_fails_is_failed_if_written_and_queued_again_if_not`
pins both. The idle capability of a generation that is still cleaning up is
taken last (see "Idle dispatch order").

`fixtures/php-worker/laravel_worker.php` supports it: Octane's response is
written when Octane produces it, and `CLEANUP_DONE` follows terminating
middleware, Octane's lifecycle listeners and upload removal. This is how
FrankenPHP's Octane worker orders the same steps. The worker library helpers are
`hamster_respond_before_cleanup()`, `hamster_before_cleanup()` and
`hamster_send_cleanup_done()` in `protocol.php`.

The complete request is buffered in one frame, and the complete response in one
frame or, above 8 MiB, in parts passed on to the client as they arrive. Header order and
duplicates are preserved, and values and bodies are binary-safe. The prototype
accepts at most 128 headers and an HTTP request body of `php.max_request_body`
(default 1 MiB, at most 6 MiB). There is no
streaming, multiplexing, or compression in the protocol.

### Forked workers (Linux, opt-in)

Without this option every worker is its own PHP process that loads and boots
the application. A booted Laravel application is about 150 MiB of private
memory per process, so a pool of four costs about four times that, and every
replacement worker pays the full boot again.

With `php.prefork = true` the pool starts one PHP process, the prefork parent,
with `HAMSTER_PREFORK=1` (removed from the environment otherwise; `php.env` may
not set it). The parent boots the application once and answers `ZYGOTE_READY`.
For every worker it needs, Hamster binds a fresh Unix socket in a private
`0700` directory under the temporary directory and sends `FORK` with its path.
The parent calls `pcntl_fork()` and answers `FORKED` with the child's PID. The
child closes the parent's pipes and its own standard input and output, seeds
its random generator again, connects to the socket, runs the adapter's
after-fork hook and sends `READY` on the socket. From then on it is an ordinary worker whose
frames travel on that socket instead of on pipes. Hamster checks that the
socket's peer is the PID the parent reported and watches the worker through a
pidfd, so timeouts, crashes, recycling and shutdown work as for a spawned
worker. The forked worker's exit status is collected by its parent, so the
error log reports it as unknown.

The socket directory is named `hamster-prefork-<pid>-…` and stays locked with
`flock` while its pool runs; a stopped server removes it. A server killed
outright cannot, so the next server to start a prefork pool removes this
user's directories of that name that are unlocked and more than a minute old.
The lock, not the PID, decides, so a server in another PID namespace that
shares the temporary directory keeps its own.

The children share the parent's memory pages until they write to them. On the
4-vCPU benchmark host the Laravel scratch application with four workers
measured, from first request to shutdown (`memprof.sh`, same run, release
builds):

| | Idle PSS | Peak PSS | After PSS |
|---|---:|---:|---:|
| Spawned workers | 704 MiB | 963 MiB | 713 MiB |
| `php.prefork = true` | 196 MiB | 457 MiB | 206 MiB |
| FrankenPHP 1.12.0 | 203 MiB | 475 MiB | 208 MiB |

A forked worker is ready 5-9 ms after `FORK`, instead of after a full boot.

What changes for the application:

- Code changes need `reload-workers` (SIGUSR2) or a restart. A replacement
  worker is forked from the parent's boot, so it runs the code that was loaded
  when the parent started; `reload-workers` starts a new parent. A configuration
  reload (SIGUSR1) keeps both.
- Connections opened during boot are shared with every child. The bundled
  adapters drop them in the child: `laravel_worker.php` purges resolved
  database and Redis connections, `symfony_worker.php` closes initialized
  Doctrine connections, and a PSR-15 entry file may return an `after_fork`
  callable. A custom script passes its own hook as the third argument of
  `hamster_ready($stdin, $stdout, $afterFork)` from `protocol.php`; a script
  that calls `hamster_send_ready()` instead fails pool start with a message
  naming `hamster_ready()`.
- If the parent dies, the workers already forked keep serving and the next
  worker the pool needs starts a new parent first.
- If Hamster itself is killed, idle forked workers exit when their socket
  closes; one in the middle of a request finishes it first.
- The option needs Linux and a PHP CLI with the `pcntl` extension; it is
  rejected in the configuration on other systems.

`prefork_workers_are_forked_from_one_booted_parent_and_stop_with_it`,
`a_forked_worker_past_its_deadline_is_killed_and_forked_again`,
`a_prefork_parent_that_died_is_started_again_for_the_next_worker`,
`a_script_that_cannot_fork_its_workers_fails_the_pool_at_start` and
`pms_w4_forked_from_one_parent_isolates_controllers_and_recovers_only_failed_slot`
pin this behavior.

### X-Sendfile (opt-in)

A download through the worker protocol costs the PHP process a read of the
whole file, an encode into frames and a pipe copy, and Hamster holds the whole
response in memory before sending it (up to `max_response_size`). With
`php.sendfile_root` set, the application can instead answer `200` with an
`X-Sendfile` header naming the file, and an empty body; Hamster then serves
the file itself, as a static location would, while the worker is already
free for the next request.

- **Which files.** Only regular files beneath `sendfile_root`. The value is a
  path relative to that directory (`reports/2026.pdf` or `/reports/2026.pdf`)
  or an absolute path that starts with it, which is how Symfony writes it. It
  is reduced to plain name components first: `..`, a drive, a stream name or
  a backslash makes the value invalid. The file is then opened once and its
  final location checked against the root on that same handle, so a link out
  of the root is refused. The host's access rules (dot segments) and the
  PHP-source denial apply as in a static location. Nothing absolute outside
  the root is ever opened: such a value is read as a name beneath the root.
- **What the client gets.** The file with `Content-Length`, `ETag`,
  `Last-Modified` and `Accept-Ranges` from the file, so conditional requests
  (`304`, `412`) and ranges (`206`, `416`) work as on a static location. The
  application's other headers (`Content-Disposition`, `Cache-Control`,
  cookies) are kept; its `Content-Type`, when it set one, replaces the type
  guessed from the extension. Its `Content-Length`, `ETag`, `Last-Modified`
  and body are discarded. A missing file, a directory or a denied name is
  `404`; an invalid value or one that resolves outside the root is `500
  Invalid X-Sendfile`, logged as a warning, since only the application can
  have produced it.
- **Other statuses.** On any status but `200` the header is removed and the
  application's own response is sent.
- **`X-Sendfile-Type`.** Hamster sets this request header to `X-Sendfile` on
  every request to such a location, replacing whatever the client sent.
  Symfony's `BinaryFileResponse`, behind Laravel's `response()->download()`
  and `->file()`, reads it to decide to name the file rather than send it,
  once the application has called
  `BinaryFileResponse::trustXSendfileTypeHeader()` (for example in a service
  provider's `boot`). Without that call nothing changes.
- **Without `sendfile_root`.** Nothing changes: the header and the client's
  `X-Sendfile-Type` pass through as before, so enabling the key is a
  decision, not a side effect of an upgrade.

The pattern is RoadRunner's `sendfile` middleware and nginx's
`X-Accel-Redirect` (`doc/research/ROADRUNNER_COMPARISON_20261214.md`); unlike
RoadRunner, an absolute path is never trusted on its own.

## HTTP Mapping and Validation

Rust serializes the actual HTTP version, the listener-established scheme,
immediate peer/local socket endpoints,
HTTP method, complete URI, path, query without `?`, every header occurrence,
and the buffered body. Body-limit violations return `413`
without touching the worker. The PHP response status must be a valid HTTP status;
header names and values must pass Hyper's parsers. Hop-by-hop headers and worker
supplied `Content-Length` or `Server` are rejected so framing and server-owned
headers cannot conflict. Any malformed response yields `502`, never a panic.

## Configuration

```toml
[[hosts.locations]]
path = "/php"
handler = "php_worker"

[hosts.locations.php]
executable = "php/8.5/php.exe"
script = "fixtures/php-worker/worker.php"
```

Both paths may be absolute or relative to the directory containing
`hamster.toml`. Startup validation requires each path to exist and be a regular
file, then canonicalizes it once. `php` is required only for `php_worker` and is
rejected for other handlers. More than one PHP worker location was invalid in
the historical 0.1.x milestone described by this section; it is valid under
the current multi-pool contract. The development setup uses a locally supplied
PHP 8.5 NTS at `php/8.5/php.exe`; the `php/` directory is intentionally ignored
by Git. Place the PHP distribution at that path before using the checked-in
`hamster.toml`, which exposes the fixture at `/php`. PHP is never searched
from `PATH`.

## Shutdown

Ctrl+C first stops accepts and lets current connection tasks drain under the
existing server behavior. Shutdown then waits for any transaction holding the
worker mutex, sends `SHUTDOWN`, requires `SHUTDOWN_ACK`, closes stdin, and waits
up to two seconds for process exit. Timeout or protocol failure invokes direct
child kill and wait. On Windows, a console Ctrl+C can also terminate the child
before Rust sends `SHUTDOWN`; an already-exited child is treated as successfully
cleaned up. (Superseded on 2026-09-28: workers no longer share Hamster's
console; see Pool Configuration.) `kill_on_drop` remains a local fallback while Rust is alive; it is
not an abnormal-parent containment mechanism because process termination does
not run Rust destructors.

On Windows, a configuration containing PHP pools establishes an unnamed Job
Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` before the first pool can
start. Hamster configures the complete policy and then assigns itself to the
job. Initial workers, replacement generations, and ordinary direct descendants
inherit membership. If job creation, configuration, or self-assignment fails,
server startup fails before any PHP process is spawned or listener is bound;
there is no uncontained fallback.

The sole Hamster-created job handle has process lifetime. Graceful shutdown
still drains transactions, exchanges `SHUTDOWN`/`SHUTDOWN_ACK`, and reaps every
child normally; the job handle is not closed to implement routine shutdown. If
Hamster is terminated abnormally, Windows closes the final handle and reclaims
the inherited application process tree. Compatible outer jobs are supported by
Windows nested-job semantics. An outer job whose limits prevent nesting causes
fail-closed startup. Breakaway is not enabled. Processes created through an
external broker, including WMI `Win32_Process.Create`, are not ordinary inherited
descendants and are outside this containment contract. No equivalent Linux
containment is implemented or verified.

## Fixture and Persistent-State Proof

`fixtures/php-worker/bootstrap.php` initializes one process object and increments
the bootstrap counter once. `worker.php` keeps it plus a request counter alive
inside its loop. State responses expose PID, bootstrap count, and request count;
100 sequential HTTP requests must retain one PID, report bootstrap count one,
and advance the request count from one through 100.

This intentionally demonstrates the principal risk: a persistent runtime can
leak globals, statics, singleton objects, request references, transactions, or
other state across requests. The prototype does not reset Laravel containers,
globals, sessions, database state, or scoped services. State reset belongs to a
framework's adapter, below.

### PHP's own state between requests

The Laravel, Symfony and PSR-15 adapters put back what a request changed in PHP
itself, as the end of a request does under PHP-FPM (`process_state.php`): the
open native session and `$_SESSION`, `max_execution_time` and the timer
`set_time_limit()` started, `memory_limit`, `error_reporting`, locale, default
timezone, working directory, umask, `mb_internal_encoding`, libxml's error
list and mode, the last error, and the stat cache. The values restored are the
ones in force when the application had booted. It costs under 1% of a small
Laravel request.

Other `ini_set()` values, `putenv()`, superglobals an application writes to,
and an `mt_srand()` seed stay until the worker is replaced. Use
`random_int()` for anything that must not be guessed.

## Known Limitations and Roadmap

### 0.1.2 cancellation limitation (fixed in 0.2.0)

`PhpWorker::execute` runs inside the HTTP connection future and holds its guard
across await points. If a client disconnects while a PHP transaction is in
flight, that future is dropped after the REQUEST frame has been written but
before the RESPONSE frame is consumed, so the protocol stream is left out of
sync. The next request reads the previous response, the id check fails, and the
worker is latched unavailable; with one worker and no respawn, every later PHP
request returns 502 until the server restarts.

This was an architectural property present since 0.1.0, not a 0.1.2 regression.
It was deliberately not hotfixed because marking or killing the worker on
cancellation would still let one disconnecting client remove the only worker.
0.2.0 fixes it structurally: the transaction now runs inside a dedicated worker
task whose lifetime is independent of the HTTP request. See
`doc/research/WORKER_POOL_REVIEW.md`.

### Other limitations

Workers use fixed timeout and size limits and simple stderr diagnostics.
There is no health polling or adaptive sizing. Streaming exists for
responses (see "Streamed responses"), not yet for request bodies: an upload
reaches the worker whole, up to `max_request_body`.

### Laravel worker limitations (0.4)

`fixtures/php-worker/laravel_worker.php` adapts the protocol to Laravel Octane's
application sandbox. `laravel_request.php` rebuilds the request, including
cookies, urlencoded bodies and `multipart/form-data` uploads, because the SAPI
layer that normally does that is not in the path. `laravel_lifecycle.php` owns
only external/process-global cleanup which a cloned application cannot own.
The response is staged until termination and cleanup succeed, so a contaminated
generation is never made reusable by an early response frame. The adapter also
reserves a private duplicate of stdout for protocol frames and redirects fd 1
to the null device after bootstrap. Output buffering alone cannot contain
`fwrite(STDOUT, ...)`; after READY, direct application or cleanup writes no
longer reach the protocol pipe.

If Octane reports an uncaught lifecycle error, the staged response is not
written. PHP exits, Rust receives EOF, returns 502 for the possibly-started
request without replaying it, marks the generation unavailable and starts a
replacement. Sending a synthetic 500 before exit was tested and rejected
because Rust briefly advertised the dead generation as READY after accepting
the valid frame.

What the worker does not do:

- Request bodies are capped at `php.max_request_body` (default 1 MiB, at most
  6 MiB), uploads included. A larger upload is `413` before the worker sees
  it. Larger uploads belong on a `fastcgi` location, which streams the
  body with no Hamster size limit (`doc/FASTCGI_V1.md`).
- Userland globals/statics, runtime listeners and macros remain process state.
  Request-sensitive data must use scoped bindings or an explicit compatible
  Octane lifecycle hook.
- A singleton resolved in the base application or listed in `octane.warm` is
  worker-owned. It must not capture request, user or tenant state. A legacy
  singleton that must be rebuilt belongs in `octane.flush`.
- Streamed/file responses are captured into one frame; this is response-semantic
  support, not transport streaming.
- The adapter maps typed protocol endpoint/version/scheme fields into Symfony's
  request server bag (`HTTPS=on` and `REQUEST_SCHEME=https` for a TLS
  connection). It deliberately does not populate process-global
  `$_SERVER`. See `doc/APPLICATION_REQUEST_METADATA.md`.

The lifecycle, falsification evidence and current blockers are in
`doc/LARAVEL_WORKER_0_4.md` and
`doc/research/LARAVEL_LIFECYCLE_0_4_REVIEW.md`.

## 0.1.1 Windows IPC Investigation

The investigation is isolated in `benches/php_ipc.rs` and the
`ipc_echo.php`/`ipc_timeline.php` fixtures. It does not change the production
worker, protocol, router, configuration, or timeout behavior. Run individual
release suites with:

```powershell
cargo bench --target x86_64-pc-windows-msvc --bench php_ipc --features profiling -- raw
cargo bench --target x86_64-pc-windows-msvc --bench php_ipc --features profiling -- variants
cargo bench --target x86_64-pc-windows-msvc --bench php_ipc --features profiling -- sync
cargo bench --target x86_64-pc-windows-msvc --bench php_ipc --features profiling -- stderr
cargo bench --target x86_64-pc-windows-msvc --bench php_ipc --features profiling -- timeline
cargo bench --target x86_64-pc-windows-msvc --bench php_ipc --features profiling -- timeline_blocking
```

Omitting `-- <suite>` runs every suite. Cargo appends its own `--bench` flag
after anything passed behind `--`, so the suite is taken from the first
positional argument rather than `argv[1]`; an unknown or second suite name
fails with the accepted list. `cargo bench --no-run --features profiling` is the
gate that actually links every bench: `cargo clippy --all-targets` only checks
them and therefore cannot catch a linker error.

### Current Handoff Shape

For a small request, Rust's production `write_frame` makes two `write_all`
calls (four-byte prefix and payload) and one `flush`. PHP normally completes
two `fread` calls (prefix and payload), constructs one contiguous response
frame, performs one `fwrite`, and calls `fflush` once. Rust consumes the
response through two `read_exact` calls. PHP counters observed 1,841 `fread`
calls for 920 128-byte requests: exactly two per request plus the final EOF
probe. Larger payloads require more PHP reads (normally 8 KiB chunks).

On Windows, Tokio 1.53.1 implements child stdio by wrapping ordinary blocking
file handles in its blocking-I/O adapter. Each underlying read/write is handed
to a blocking task; `ChildStdin`/`ChildStdout` are not native overlapped named
pipes. The Rust-child control nevertheless completes in tens of microseconds,
so this adapter is measurable but cannot explain the PHP-only 15 ms plateau.

### PHP Windows Pipe Behavior

PHP 8.5.10 opens `php://stdin` as a non-blocking Windows pipe by default. Its
stdio stream implementation uses `PeekNamedPipe`; when no bytes are available,
it calls `usleep(10)` and polls again. The observed sleep is quantized near the
Windows 15.625 ms timer interval. This behavior is distinct from PHP output
buffering: `ob_get_level()` was zero, omitting `fflush` did not help, and the
write-buffer setting was unsupported.

`stream_set_blocking($stdin, true)` returned `false` and did not change latency.
A profiling-only open using a stream context with
`['pipe' => ['blocking' => true]]` bypassed the polling path and reduced the
production-format median from 15.137 ms to 67.9 us. This is causal experiment
evidence, not an accepted production change.

### Timing Semantics and Limits

Rust records encode, write completion, complete response receipt, and response
decode with one `Instant` domain. PHP reports only internal durations from
`hrtime`: decode, fixture handler, response encode, and response write/flush.
No absolute timestamp is subtracted across processes. The residual after
subtracting PHP internal duration from Rust's external wait is the combined
Rust-to-PHP and PHP-to-Rust transfer/wakeup time; the two directions cannot be
safely separated with this protocol.

The timeline fixture writes one diagnostic stderr line after each response.
That adds profiling overhead before the next request and is excluded from
production. Process CPU accounting is coarse on this Windows host, especially
for short high-throughput trials. Full results and ranges are recorded in
`Doc/BENCHMARKS.md`.

### Decision

Conclusion A applies: PHP's default Windows anonymous-pipe polling/buffering
behavior is the primary cause. Before any production edit, separately review a
minimal `pipe.blocking` fixture change for shutdown/timeout implications and
rerun every 0.1.0 failure and HTTP integration test plus the same benchmark.
Do not begin a worker pool to hide this latency.

## Windows worker stdio: overlapped named pipes (2026-12-23)

The investigation above found that Tokio drives a child's stdio on Windows
through its blocking-I/O adapter. It was measurable then and harmless at one
request at a time; at several thousand requests a second it is not. Every
read and write of a worker's stdin and stdout became a blocking-pool job, and
a read waiting for the next response held a pool thread throughout. With four
workers on a GitHub Windows runner the server sat at Tokio's limit of 512
blocking threads from C8 up, spent about 200 µs of CPU per `/hello`, and a
static file waiting for the same pool timed out in the soak (doc/SOAK.md,
2026-12-22).

A spawned worker's stdin, stdout and stderr are now overlapped named pipes
(`windows_pipes` in `src/php_worker.rs`). For each one the server creates a
single-instance pipe that refuses remote clients, opens its client end
itself, checks with `GetNamedPipeClientProcessId` that the one client is its
own process, and passes that synchronous client handle to `php.exe` as the
stream. Its own end is a Tokio `NamedPipeServer` on the completion port, like
a socket, so no read or write takes a thread. PHP sees the same thing as
before: a pipe (`FILE_TYPE_PIPE`) that its blocking stdin context reads
without polling; the worker, protocol and fixtures are unchanged. The end of
a worker still reads as EOF: the child's handles close with it, and a read of
a broken pipe returns 0. Linux and other targets keep their pipes and
sockets.

Measured on the same runner, 4 workers, `/hello`, three interleaved rounds:
server CPU per request 194-223 µs fell to 58-61 µs, requests per second rose
1.77-1.84x, p99 at C32 fell from 7.6 to 1.7 ms, and the server ran on 7
threads instead of up to 519 (doc/BENCHMARKS.md, 2026-12-23). The ignored PHP
worker suite runs on Windows in CI (`PHP Worker Tests (windows-latest)`).

## 0.1.2 Platform Verification Status

| Target | Status |
|---|---|
| `x86_64-pc-windows-msvc` | VERIFIED |
| `x86_64-unknown-linux-gnu` | COMPILE-CHECKED ONLY / NATIVE VERIFICATION DEFERRED |

Windows is the fully verified target for 0.1.2: formatting, clippy, unit and
integration tests, the PHP worker integration tests, the release build, the
benchmark link gate, PHP fixture lint, and a production regression run all pass
on it.

The non-Windows `cfg` paths type-check: `cargo check` and `cargo clippy` for
`x86_64-unknown-linux-gnu` were run as cross-target commands from the Windows
host and pass. That is not native verification. No native Linux linker, test
run, benchmark, or PHP worker execution has happened, and a cross-target check
must not be reported as one. Linux native qualification is a deferred platform
gate to be run when a Linux CI job or host exists; it is not a defect in 0.1.2
and does not block the milestone. This milestone therefore claims a verified
Windows target, not Linux support.

## 0.1.2 Production Blocking Pipe

The canonical production fixture now opens `php://stdin` on Windows with the
supported stream context `['pipe' => ['blocking' => true]]`. The context is
created and the stream is opened before `READY`; context creation, open, or
STDIO metadata failure throws and therefore fails Rust's startup handshake.
There is deliberately no fallback to the default polling stream. Non-Windows
workers retain the ordinary `php://stdin` open because the Windows pipe option
does not apply there.

PHP does not expose the internal Windows `pipe.blocking` flag through
`stream_context_get_options`, and `stream_get_meta_data()['blocked']` is `true`
for both the default and context paths. Startup can consequently verify a
successfully opened blocking STDIO stream but cannot query the internal flag
directly. The actual Windows behavior is guarded by the production HTTP
latency test: the accepted run has no samples clustered around 15.625 ms and
reduces P50 from about 15.2 ms to 0.13-0.14 ms. A return of that quantum is a
release blocker, not a condition for silent degradation.

The wire protocol remains version 1 and is byte-for-byte unchanged: one binary
length-prefixed frame per message, repeated headers, binary bodies, `READY`,
`SHUTDOWN`, and `SHUTDOWN_ACK`. The 8 MiB frame, 1 MiB request-body, and 128
header limits are unchanged. No profiling fixture is called by production.

Blocking read changes only how PHP waits while READY. Closing stdin, sending
`SHUTDOWN`, or process termination still wakes the read. Programmatic shutdown
waits for the transaction mutex, drains the current BUSY request, then performs
the existing two-second graceful handshake/kill fallback. On Windows, console
Ctrl+C may terminate the child while BUSY; Rust detects EOF, returns a
controlled 502 for that request, and completes cleanup. READY and BUSY Ctrl+C
checks left no orphan `php.exe`.

The default polling loop, timer-resolution changes, busy waiting, named pipes,
protocol redesign, respawn, and worker pooling were rejected for this
milestone. The single async mutex and one-worker state model remain intact.
