# Fuzzing

Seven cargo-fuzz targets drive Hamster's parsers and its whole connection path
with arbitrary bytes. They live in `fuzz/`, a crate with its own workspace, so
`cargo build`, `cargo test` and `cargo clippy` at the top level never compile
libFuzzer. The targets call `hamster_wheel::fuzz`, which exists only with the
`fuzzing` feature.

## Targets

| Target | Input | What counts as a finding |
|---|---|---|
| `worker_frames` | bytes a PHP worker writes to the protocol pipe | a panic in the READY, RESPONSE or SHUTDOWN_ACK decoder |
| `fastcgi_response` | bytes a FastCGI backend sends | a panic in the record reader or the CGI response-head parser; a head end past the input; records, or the way the stream ends, that differ when the same bytes arrive in pieces (added 2026-12-13, after #36) |
| `request_headers` | seven header values split on `\n` (If-Match, If-None-Match, If-Modified-Since, If-Unmodified-Since, If-Range, Range, Accept-Encoding) | a panic in conditional, range or content-coding logic; a partial range outside the file |
| `http1_connection` | the bytes of one cleartext HTTP/1.1 connection | a panic, a connection still open after its input is spent, or a response that contains the file outside the document root or PHP source |
| `http2_connection` | the frames of one HTTP/2 connection after the client preface | the same as `http1_connection` |
| `worker_stream` | bytes a PHP worker writes for one response, read as the server reads them: the RESPONSE frame, then a body sent in part frames, piece by piece | a panic; a piece that is empty or larger than the read size; more bytes read than the limit (added 2026-12-13) |
| `worker_ring` | claims and releases of chunks in a PHP worker's stream ring (Linux): position and length as a worker announces them in STREAM_CHUNK_SHARED, and the order the server drops the views | a panic; an accepted chunk that wraps the ring or leaves the data region; two held chunks that share a byte; the released position the worker reads passing a held chunk; a held chunk's first or last byte overwritten (added 2026-12-20) |
| `http3_connection` | an HTTP/3 client's control stream and up to 16 request streams, each a 16-bit length and its bytes, over an in-memory QUIC transport (`src/fuzz/memory_quic.rs`) | a panic, a connection still open after its input is spent, or a response that contains the file outside the document root or PHP source (added 2026-12-19) |

The two connection targets serve a fixed configuration from a temporary
directory (`src/fuzz.rs`, `fixture`): static files with ranges, precompressed
`.br`/`.gz` sidecars and a directory index, a location that compresses at
request time with zstd, brotli and gzip (added 2026-12-13), a `secret.php` that a static
location must refuse, a `link` symlink and an `outside/escaped.txt` beyond the
root, and a not-found location. Every request reaches the real router through
`server::serve_fuzz_connection`, the same `serve_http` the listeners use,
without TLS or the socket wrappers beneath it.

Two choices in the harness matter for reading results:

- The client never half-closes. hyper's HTTP/1.1 server drops a request whose
  peer shuts down its write side before the response (`half_close` is off by
  default), so a harness that sent end of stream after its input received no
  responses at all. Two tests in `src/fuzz.rs` now prove the harness reaches
  files, ranges, precompressed responses, refusals and HTTP/2.
- Time is paused (`tokio/test-util`, enabled by the `fuzzing` feature only).
  The connection ends through its idle deadline, which paused time reaches as
  soon as every task is waiting. A connection still open after 10 seconds of
  paused time is waiting for something that will never come, and the target
  panics.

## Running

Nightly Rust and cargo-fuzz (`cargo install cargo-fuzz`) are needed. From
`fuzz/`:

```sh
cargo +nightly fuzz run http1_connection corpus/http1_connection seeds/http1_connection -- -max_total_time=1200 -timeout=15
```

`seeds/` holds a few hand-written inputs per target (HTTP/1.1 requests with
ranges, validators, precompressed negotiation and traversal; HTTP/2 frames
captured from curl; FastCGI records; header values). `corpus/` and
`artifacts/` are not committed. A finding is replayed with
`cargo +nightly fuzz run <target> artifacts/<target>/<file>`.

`cargo fuzz` builds with debug assertions by default. `http2_connection`
currently has to run with `-O` (release, no debug assertions); see the third
finding below.

## Dependency

`libfuzzer-sys` 0.4, in `fuzz/Cargo.toml` only. It is the libFuzzer binding
cargo-fuzz generates; nothing in the server's own dependency graph changes.
The `fuzzing` feature adds tokio's `test-util` feature to pause time; it is
not for production builds.

## Results, 2026-12-12

Linux, 4 cores, nightly Rust, cargo-fuzz 0.13.2, one process per target, 1,200
seconds each, started from the committed seeds (no seeds for
`worker_frames`). `http2_connection` was run three times: the first two runs
stopped on findings, the numbers below are the third, after the fixes.

| Target | Build | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---|
| `worker_frames` | debug assertions | 122,637,339 | 102,112 | 176 | 68 | none |
| `fastcgi_response` | debug assertions | 21,209,167 | 17,659 | 1,764 | 4,041 | none |
| `request_headers` | debug assertions | 41,525,086 | 34,575 | 846 | 1,114 | none |
| `http1_connection` | debug assertions | 1,237,965 | 1,030 | 5,958 | 2,301 | none |
| `http2_connection` | `-O` | 3,363,821 | 2,800 | 8,155 | 1,674 | two fixed, one upstream (below) |

FACT: these are the counts libFuzzer printed (`-print_final_stats=1`). Twenty
minutes per target is a first pass, not a claim that the parsers are free of
bugs; coverage was still rising slowly on both connection targets when the
time ran out.

## Results, 2026-12-13

What changed since the first pass and is reached by these targets: large and
streamed PHP responses (part frames) and runtime compression. Prefork workers
and FastCGI over a Unix socket speak the same frames and records as before,
through the same decoders, so `worker_frames` and `fastcgi_response` cover
what they parse; their process and socket handling is not fuzzed. The tree was `dev` at `10cac04` plus the harness commits
(`worker_stream`, the compressing location, `Accept-Encoding` against a real
`Compression` in `request_headers`). The server log, request identifiers,
redirects and location headers (PRs #23 to #26) came later and are not in the
fixture.

Same host and tools, two targets at a time, 1,200 seconds each, corpora kept
from the first pass where they existed.

| Target | Build | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---|
| `worker_frames` | debug assertions | 53,154,707 | 44,258 | 265 | 88 | none |
| `fastcgi_response` | debug assertions | 13,733,012 | 11,434 | 1,923 | 4,326 | none |
| `request_headers` | debug assertions | 11,978,268 | 9,973 | 839 | 970 | none |
| `http1_connection` | debug assertions | 476,140 | 396 | 7,926 | 2,546 | none |
| `http2_connection` | `-O` | 2,081,228 | 1,732 | 8,229 | 1,552 | none |
| `worker_stream` | debug assertions | 27,038,251 | 22,513 | 530 | 92 | one in the harness (below), then none |

FACT: the counts libFuzzer printed. Rates are lower than on 2026-12-12 because
two targets shared the four cores with each other and with builds, and the
connection fixture now compresses. Coverage on both connection targets rose
from the first pass (5,958 to 7,926 edges on HTTP/1.1, 8,155 to 8,229 on
HTTP/2), mostly from the compression path.

### Harness finding: `worker_stream` asserted more than the reader promises

The first `worker_stream` run stopped after a few seconds on
`body ended early without an error`: a response that declares 5,000 body bytes
and sends part frames carrying fewer, then a last part. The harness asserted
that the reader returns exactly the declared length. The reader does not
promise that; it bounds the message by its limit and leaves matching the
declared length to its caller, `PhpWorker::finish_body`, which refuses a
shorter and a longer body alike (a test there covers both). So the server
never sent a `Content-Length` that disagrees with the bytes; the assertion
was wrong. The harness now treats a mismatch as an error, as the server does,
and asserts the reader's own contract (no empty piece, no piece larger than
the read size, never more than the limit). Regression test:
`worker_stream_parts_that_disagree_with_the_body_are_refused`; the crashing
input is the seed `fuzz/seeds/worker_stream/parts_end_before_body`. The rerun
of 1,200 seconds is the row above.

### Finding 1, fixed: an HTTP/2 client that grants no window held a connection forever

Input: SETTINGS with `SETTINGS_INITIAL_WINDOW_SIZE = 0`, then a GET. The
response headers went out (HEADERS are not flow controlled) but no body byte
could, and the client never sent WINDOW_UPDATE. Nothing was written, so the
socket write deadline (`write_progress_timeout`, `doc/RESPONSE_LIVENESS_0_6_2.md`)
never armed; the stream kept its response body alive, so the HTTP/2 idle rule
never fired either. One client could hold a connection slot, and a response
body, for as long as it liked; with `max_connections` connections it could
hold all of them.

Fix: `http2::Activity` now also tracks response bodies that wait on the
client: one hyper has not yet asked for a frame, or one whose frame hyper
took and has not come back for. If one waits and hyper asks no body for
anything for `write_progress_timeout`, the connection is dropped, as the
HTTP/1.1 write deadline drops a connection whose socket takes no bytes. A body
whose source is pending (a PHP response not ready yet) waits on the server
side and does not count. Like the HTTP/1.1 rule, this bounds zero progress,
not a slow client that keeps moving.

Tests: `server::tls_tests::an_http2_client_that_grants_no_window_is_dropped_and_frees_its_slot`
(fails on the old code: the connection is never dropped and the single slot
stays taken), `http2::tests::stalled_fires_only_while_a_response_waits_on_the_client`,
and `fuzz::tests::http2_zero_window_finding_is_closed`, which replays the
fuzzer's input.

### Finding 2, fixed: every malformed HTTP/2 connection was logged to stderr

`should_report_connection_error` filtered peer-caused HTTP/1.1 errors but not
HTTP/2 ones, so each connection that broke the protocol wrote "failed to serve
connection ...: http2 error" to stderr: about 28,000 lines in one fuzz run. That is
the stderr backpressure path `doc/SECURITY_REVIEW_0_9.md` says the filter
exists to prevent. An `h2::Error` that the peer sent (`is_remote`) or that h2
raised on the peer's protocol violation (`is_library`) is now treated like a
parse error: counted, not logged. Errors Hamster itself causes are still
logged.

This adds `h2` 0.4.21 as a direct dependency, only to name its error type. It
was already in the build through hyper's `http2` feature at the same version,
so no new code is compiled.

Test: `server::http2_error_tests::a_peers_http2_protocol_error_is_not_logged`
(DATA on stream 0, and a client GOAWAY with PROTOCOL_ERROR; fails on the old
code).

### Finding 3, upstream and debug-only: a `debug_assert!` in h2 when a connection is dropped mid-stream

Input: a GET whose HEADERS frame does not set END_STREAM and a client that
never sends the body. The response is sent; the request stream stays open; the
connection goes idle, the graceful drain times out and the connection is
dropped. Dropping it reaches `debug_assert!(!self.has_streams())` in
`h2-0.4.21/src/proto/streams/counts.rs` (`Drop for Counts`).

FACT: the assertion is compiled only with debug assertions. The same input run
against a release build (`cargo fuzz run -O`) completes, and the server's
release profile has no debug assertions, so production builds are not
affected. FACT: 0.4.21 is the newest h2 on crates.io on 2026-12-12.
HYPOTHESIS: h2 expects every stream to be released before its connection
state is dropped, which a server that abandons a connection cannot promise;
not reported upstream yet. Dropping the connection is the intended behaviour
(the same bounded drain as HTTP/1.1), so nothing in Hamster changes. Until h2
changes, `http2_connection` runs with `-O`, which also turns off Hamster's own
debug assertions for that target.

Input (base64), kept here because it cannot be a passing test while the
assertion exists:

```text
AAASBAAAAAAAu8uDYZbcNP0oESl8pFBAEwAAAAAECAAAAAAAPn8AAQAALwEGAAAAAYKGQYsInVwLgXDcC8++9wSGYjNMunyneogltlDDy7a4P1MDKjgqcoeP0kqIELP/AAAABAAAAAAA
```

## Results, 2026-12-13 evening: `fastcgi_response` after #36

PR #36 changed how the FastCGI record reader fills its buffer (it reads into
spare capacity instead of a zeroed array). The target was extended for it:
the same input is read twice, once whole and once in pieces whose sizes the
first eight bytes pick (1 to 20,000 bytes, cycling), and both reads must yield
the same records and end the same way (clean end or the same error kind).
`the_fastcgi_target_reads_records_in_pieces` in `src/fuzz.rs` proves the
comparison reads records, including one larger than the 16 KiB read size, and
`seeds/fastcgi_response/seed3` carries a 40,000-byte record.

One run on `dev` at `4a16d17` plus that harness change, 1,200 seconds,
`-max_len=70000 -len_control=0` so records larger than the read size are
reached from the start, the corpus from earlier runs kept. A soak test was not
running at the same time.

| Target | Build | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---|
| `fastcgi_response` | debug assertions | 7,972,895 | 6,638 | 1,964 | 4,338 | none |

FACT: the counts libFuzzer printed. Coverage is above the morning run (1,923
edges) because inputs up to 70,000 bytes reach the buffer growth path. The
rate is lower because each input is read twice and inputs are larger.

## Results, 2026-12-19

Two new paths: HTTP/3 (`claude/http3`) and the compressed-copy cache
(`claude/compress-cache`). Linux, 4 vCPU, nightly 1.103.0 (2026-12-11),
cargo-fuzz 0.13.2, debug assertions, started from the committed seeds.

| Target | Tree | Seconds | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---:|---|
| `http3_connection` | `claude/http3` | 1,200 | 810,949 | 675 | 6,799 | 1,245 | one fixed (below) |
| `http3_connection`, after the fix, from the corpus | `claude/http3` | 600 | 386,879 | 643 | 6,835 | 1,027 | none; no log line |
| `http1_connection` | #56 + #58 + #59 merged locally | 900 | 1,406,877 | 1,561 | 7,792 | 2,577 | none |

`http3_connection` drives the real h3 server, Hamster's HTTP/3 request
path and the same router and fixture as the other connection targets; the
transport underneath is a stub, so QUIC packet handling and TLS (quinn,
rustls) are not reached. In `http1_connection` the fixture's `/text`
location compresses at request time and, on the merged tree, keeps its
copies in the compressed-copy cache at its default size.

### Finding 4, fixed: every HTTP/3 connection's end was logged

The first build logged each HTTP/3 connection's end with its error at debug
level, and the server writes debug lines when `[server.log]` is absent. Every
client ends a connection with some code, and malformed input ends it with
another, so a peer could turn connections into stderr writes: the HTTP/2
finding 2 again. The fuzzer's output showed it at once. The end of a
connection is no longer logged (`src/http3.rs`); a rerun of
`http3_connection` from its corpus wrote no such line (below).

## Results, 2026-12-20: `worker_ring`

New target for the stream ring (#68, #69): a worker writes each streamed
chunk of 32 KiB or more into a shared 4 MiB mapping and announces only its
position and length, and the server hands out a view of that range without
copying it. Both numbers come from PHP, so the checks in
`StreamRing::take` are what keep the views apart and inside the mapping.
The harness keeps one ring for all inputs, as a worker keeps one for its
life, plays the worker (writes a stamp into the first and last byte of each
chunk it was allowed), and drops views in the order the input says.

| Target | Build | Seconds | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---:|---|
| `worker_ring` | debug assertions | 1,200 | 1,080,698 | 899 | 359 | 412 | none |

FACT: Linux, 4 vCPU, nightly, cargo-fuzz 0.13.2, from the two committed
seeds, while a soak ran on the same host (the rate was 3,700 a second
before the soak started). The first version of the harness made a fresh
4 MiB ring and stamped every byte of each chunk for every input and ran at
70 inputs a second; it was rewritten before this run.

## Results, 2026-12-20: every target on dev after #72-#74

Every target rerun for ten minutes from its committed corpus on `dev` at
f49ac29, two at a time on the same 4 vCPU host, with debug assertions
except `http2_connection`, which runs with `-O` (finding 3: the debug build
stops on h2's own `debug_assert!` after about 132,000 inputs; the input it
stopped on runs clean on the `-O` build).

| Target | Build | Seconds | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---:|---|
| `http1_connection` | debug assertions | 600 | 880,425 | 1,464 | 7,750 | 2,000 | none |
| `http2_connection` | `-O` | 600 | 1,605,667 | 2,671 | 7,800 | 1,296 | none |
| `http3_connection` | debug assertions | 600 | 282,810 | 470 | 6,734 | 977 | none |
| `worker_frames` | debug assertions | 600 | 41,317,555 | 68,748 | 263 | 88 | none |
| `worker_stream` | debug assertions | 600 | 14,823,991 | 24,665 | 602 | 164 | none |
| `worker_ring` | debug assertions | 600 | 912,598 | 1,518 | 359 | 420 | none |
| `fastcgi_response` | debug assertions | 600 | 5,490,448 | 9,135 | 1,542 | 2,452 | none |
| `request_headers` | debug assertions | 600 | 11,715,569 | 19,493 | 834 | 1,038 | none |

FACT: no crash, leak report or timeout in any target; every run exited 0.
A soak ran on the same host for part of the time, so rates are lower than
on an idle host.

### Second ten minutes, and a harness finding

Each target ran ten more minutes from the corpus the first run left, two at
a time, so every target has had at least twenty minutes on this code
(`doc/RELEASE_CRITERIA.md` asks for twenty).

| Target | Build | Seconds | Executions | exec/s | Coverage (edges) | Corpus | Findings |
|---|---|---:|---:|---:|---:|---:|---|
| `http1_connection` | debug assertions | 1,200 | 799,983 | 666 | 7,928 | 2,656 | none after the harness fix below |
| `http2_connection` | `-O` | 600 | 1,847,928 | 3,074 | 8,024 | 1,372 | none |
| `http3_connection` | debug assertions | 600 | 442,330 | 735 | 6,954 | 995 | none |
| `worker_frames` | debug assertions | 600 | 31,896,769 | 53,072 | 263 | 82 | none |
| `worker_stream` | debug assertions | 600 | 12,795,763 | 21,290 | 602 | 130 | none |
| `worker_ring` | debug assertions | 600 | 448,207 | 745 | 359 | 332 | none |
| `fastcgi_response` | debug assertions | 600 | 5,288,880 | 8,800 | 1,677 | 2,714 | none |
| `request_headers` | debug assertions | 600 | 12,510,856 | 20,816 | 839 | 899 | none |

Harness finding, fixed: `http1_connection` stopped after 356,365 inputs with
`served ESCAPED-7f3a9c2e`, the check that a file outside the document root
never reaches a client. The input sent the marker itself, in the path of a
request under `/old`, the fixture's redirect with `keep_path`, and the server
answered `308` with that path in `Location`, as documented
(doc/CONFIGURATION.md, `keep_path`). libFuzzer learns the marker from the
check's own comparison, so it was bound to try it. `check_containment` now
takes the input and skips a marker the input carries; every other input is
checked as before, and `fuzz::tests::harness_exercises_redirects_headers_and_request_ids`
shows an echoed marker passes and an unrequested one still fails. The saved
input runs clean, is in the corpus, and the target then ran twenty minutes
(the first row) with no finding.

## Not covered

- QUIC packet handling: `http3_connection` starts above it, at quinn's
  streams; quinn is fuzzed upstream.
- TLS: the targets start above it. rustls is fuzzed upstream; Hamster's TLS
  code is the certificate selection and reload around it, which a byte
  stream cannot reach.
- The socket wrappers (`WriteProgressTimeout`, lingering close) and the
  reverse proxy's response path. The PHP worker's frame reader is covered
  by `worker_stream` since 2026-12-13.
- The server log, request identifiers, redirects and location headers:
  `request_id` (`trust_incoming = true`), a relative `redirect` location
  (`/old` -> `/`, `keep_path = true`, with an assertion rejecting any off-host
  `Location: //` or `/\`) and per-location `headers` were added to `src/fuzz.rs`
  on 2026-12-14 (`fuzz::tests::harness_exercises_redirects_headers_and_request_ids`);
  a fresh 20-minute libFuzzer pass on Linux has not yet been re-run after that
  fixture expansion.
- Configuration parsing (`toml`), which only the operator controls.
- Anything slower than one connection per execution: concurrency between
  connections, reloads under load. The soak test (`doc/SOAK.md`) covers
  those by running the server, not by generating inputs.
