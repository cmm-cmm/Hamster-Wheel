# HTTP/3 over QUIC

Status: implemented on branch `claude/http3` 2026-12-19, **off by default**.
Owner goal (2026-12-19): add HTTP/3 next, with performance work alongside.
It stays opt-in until it has had the fuzzing and soak time HTTP/2 had before
HTTP/2 became the default (`doc/RELEASE_CRITERIA.md`).

## What it is

`server.tls.http3 = true` makes the TLS listener also bind its address over
UDP and serve HTTP/3 (RFC 9114) on QUIC (RFC 9000/9001). The QUIC side uses
the listener's own TLS settings: the same certificates and SNI selection, the
same client authentication, the same session cache and ticketer, but TLS 1.3
only (QUIC has no other) and ALPN `h3` only. Responses over TCP (HTTP/1.1 and
HTTP/2) carry `Alt-Svc: h3=":PORT"; ma=86400`, which is how browsers discover
it; with `http3 = false` no UDP socket exists and no `Alt-Svc` is sent.

Above the connection nothing is new. A request arrives as an `http::Request`
with `Version::HTTP_3` and goes through the same `RequestService` as HTTP/1.1
and HTTP/2: request id, routing, access rules, handlers (static, PHP worker,
FastCGI, proxy, redirects), the access log and metrics.

## The QUIC stack and why

FACT: quinn 0.11 (QUIC) with the `h3` 0.0.9 and `h3-quinn` 0.0.12 crates
(HTTP/3 framing, QPACK), all from the hyperium/quinn-rs projects.

- **Same TLS stack.** quinn runs on rustls 0.23 with the aws-lc-rs provider,
  which is what the TCP listener already uses, so certificates, SNI, client
  authentication, resumption and certificate reload are shared, not
  reimplemented. `cargo tree -i ring` is empty: no second crypto library.
- **Same runtime.** quinn and h3 are tokio-native; no second event loop.
- **Same ecosystem as hyper.** `h3` is maintained by the hyperium org that
  maintains hyper and h2; reqwest's HTTP/3 and oha's HTTP/3 use the same pair.
- **Alternatives considered.** Cloudflare's quiche (and tokio-quiche) is the
  most production-proven, but brings BoringSSL and a C/CMake build, a second
  TLS stack whose certificate handling would have to be duplicated. s2n-quic
  has no HTTP/3 layer of its own (it also uses `h3`). msquic is C.

INFERENCE: `h3` is still 0.0.x and says of itself that it is not yet
production-hardened. That, not the code here, is the main reason the key is
off by default.

## Limits

| Limit | Value | Why |
|---|---|---|
| Concurrent request streams | 128 | Same as HTTP/2 (`MAX_CONCURRENT_STREAMS`), so one connection has the same share of admission. |
| Client unidirectional streams | 8 | Control + two QPACK streams, with room for reserved (grease) types. Push is never enabled. |
| Header section | `http1_max_buffer_size` | Same bound as HTTP/1.1 and HTTP/2 (SETTINGS_MAX_FIELD_SECTION_SIZE). |
| Handshake | `server.tls.handshake_timeout`, total, from the first packet | Covers the QUIC/TLS handshake and the HTTP/3 SETTINGS exchange. |
| Admission | `max_connections`, shared with TCP | A QUIC connection holds a slot from its first packet. At the bound a new one is refused at once with CONNECTION_REFUSED (an idle QUIC connection makes room for a waiting TCP one, as in doc/CONFIGURATION.md), instead of waiting in the endpoint's queue with its packets buffered (TCP waits in the kernel's backlog instead). |
| Response data held for a client | 4 MiB of unacknowledged data per connection, plus 1 MiB of file data that its streams share | Enough for 300 Mbit/s to one client 100 ms away. |
| Request head | `header_read_timeout` per stream | A stream that never sends HEADERS is dropped, like an HTTP/1.1 connection that never sends a request line. |
| Idle connection | closed (GOAWAY) after one to two `header_read_timeout` with no request in flight | The same rule as HTTP/2 (`http2::Activity`). QUIC's own idle timeout is `header_read_timeout`, with a server PING every half of it so a request waiting on PHP is not cut. |
| No progress on a response | stream reset (`H3_REQUEST_CANCELLED`) after `write_progress_timeout` | Each write (head, DATA, trailers, FIN) is bounded; a client that grants no flow-control credit cannot hold a stream and its response. The connection lives on. |
| Shutdown | GOAWAY, then the same bounded drain (`header_read_timeout`) | Requests in flight finish; then CONNECTION_CLOSE, and the endpoint waits up to 1 s for it to leave. |
| 0-RTT | refused | Early data can be replayed, and any request here may reach application code. |
| Retry / address validation | quinn defaults (anti-amplification limit of 3x) | No stateless Retry yet. |

## Request validation

`h3` rejects malformed field sections itself (pseudo-headers, a `Host` that
differs from `:authority`, which it compares exactly) with a stream error
`H3_MESSAGE_ERROR`. On top of that, Hamster answers `400`:

- connection-specific fields (`Connection`, `Transfer-Encoding`, `Upgrade`,
  `Keep-Alive`, `Proxy-Connection`) and `TE` other than `trailers`
  (RFC 9114 section 4.2);
- an invalid or conflicting `Content-Length`.

A body whose DATA frames do not add up to `Content-Length` fails as a body
error (`H3_MESSAGE_ERROR` to the client's sending side); a PHP worker
location answers it `400`, like a truncated HTTP/1.1 body. Response fields
HTTP/3 forbids are removed before sending; `Date` is added as hyper adds it.

## PHP worker and FastCGI

Worker protocol HTTP version code `4` = `HTTP/3.0`. A `protocol.php` older
than this change rejects code `4` and the request fails, so enabling `http3`
with a PHP worker location needs the `protocol.php` from this release.
FastCGI sends `SERVER_PROTOCOL=HTTP/3.0`.

## Not done

- Fuzzing so far: the `http3_connection` target, 20 minutes (810,949
  inputs) on 2026-12-19, over an in-memory transport, so QUIC and TLS
  themselves (quinn, rustls) are not fuzzed here (`doc/FUZZING.md`). Soak so
  far: 20 minutes with an HTTP/3 client among six (`doc/SOAK.md`). HTTP/2 had
  a 60-minute soak before it became the default. No HTTP/3 to upstreams.
- No WebSocket over HTTP/3 (extended CONNECT, RFC 9220) and no datagrams.
- `Alt-Svc` is advertised whenever the key is on; there is no separate
  switch to serve HTTP/3 without advertising it.
- The access log records `HTTP/3.0`; there is no per-protocol metric yet.
- UDP receive buffers are the kernel's defaults. Under heavy load raise
  `net.core.rmem_max`/`wmem_max`; quinn uses GSO/GRO where the kernel has them.

## Logging

A connection's end is never logged, whatever its cause: every client ends
its connection with an error code, and a peer's protocol errors must not
become a write to stderr per connection (the HTTP/2 rule). The fuzz harness
found the first version logging every end at debug level, which is written
when `[server.log]` is absent.

## Tests

- `server::http3_tests::http3_serves_requests_with_the_same_authority_rules_as_http2`:
  `Alt-Svc` on HTTP/1.1, 16 concurrent streams, `Version::HTTP_3`,
  `Content-Length` and `Date`, HEAD, `:authority` routing on a connection
  whose SNI named another name, `421` outside the certificate.
- `server::http3_tests::without_http3_there_is_no_udp_endpoint_and_no_alt_svc`.
- `server::http3_tests::an_idle_http3_connection_is_closed_and_shutdown_drains_one_in_use`.
- `server::http3_tests::a_response_the_client_does_not_read_is_reset_after_the_write_deadline`.
- `server::http3_tests::at_max_connections_a_new_quic_connection_is_refused_at_once`.
- `http3::tests`: request field checks and `Content-Length` parsing.
- `fuzz::tests::harness_speaks_http3` (with `--features fuzzing`): the
  in-memory transport reaches a file, and refuses traversal and PHP source.
- An independent client: aioquic 1.9.3 (Python, its own QUIC and QPACK)
  against a release build, 2026-12-19: static 9 B and 300 KB files
  (SHA-256 matched), PHP worker `/metadata` (`HTTP/3.0`, scheme `https`,
  peer and local ports) and `/echo` with a 100 KB body (SHA-256 matched),
  `421` for an uncovered authority, `400` for `Connection: close`, `TE: gzip`
  and a body 5 bytes short of or 10 bytes past its `Content-Length`,
  `TE: trailers` accepted. aioquic's client treats a `Content-Length` on a
  HEAD response as a length mismatch, so HEAD was checked with h3's client.

## Performance

See `doc/BENCHMARKS.md`, "HTTP/3 (2026-12-19)".
