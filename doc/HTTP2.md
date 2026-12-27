# HTTP/2 over TLS

Status: implemented on `dev` 2026-12-12; enabled by default with TLS since
2026-12-14 (owner decision). Owner goal: match the protocol support of
FrankenPHP/Caddy, which offer HTTP/2 by default.

## What it is

`server.tls.http2` (default `true`) adds `h2` to the TLS listener's ALPN list,
ahead of `http/1.1`. A client that offers `h2` gets HTTP/2; one that offers only
`http/1.1`, or no ALPN at all, gets HTTP/1.1. Setting `http2 = false` disables
HTTP/2 so ALPN offers `http/1.1` only and an h2-only client fails the handshake.
Cleartext HTTP/2 (h2c, prior knowledge or `Upgrade`) is not offered, which
matches what browsers use.

Above the connection nothing is new: routing, the access log, metrics, static
files, the PHP worker, FastCGI and the reverse proxy see the same
`hyper::Request` they see over HTTP/1.1, with `Version::HTTP_2`.

## Dependency

FACT: hyper's `http2` feature, which brings the `h2` crate (0.4) and its
small dependencies (`slab`, `fnv`, `tokio-util`, `tracing`). No separate HTTP/2
implementation was considered: hyper already owns both HTTP/1.1 paths here,
and `h2` is the implementation hyper, reqwest and tonic ship. `cargo audit`
is clean with it.

`h2` is also named directly in `Cargo.toml`, at the version hyper already
pulls in, only so the server can recognise a peer's protocol error by its type
(`should_report_connection_error`). No code is added by naming it.

## Authority

HTTP/2 carries the authority in `:authority`, which hyper places in the URI,
and a client need not send `Host`. The router therefore, for HTTP/2 only:

- uses the URI authority to choose the virtual host and to check the
  certificate's scope (`421` outside it), exactly as for an HTTP/1.1
  absolute-form target;
- accepts a `Host` field only if it is a single field equal, ignoring ASCII
  case, to `:authority`, and answers `400` otherwise (RFC 9113 section 8.3.1
  lets a server treat the mismatch as malformed);
- then sets `Host` to the authority, so handlers, the proxy's
  `X-Forwarded-Host` and the PHP and FastCGI `HTTP_HOST` see the authority
  that selected the host.

A request without `:authority` falls back to the HTTP/1.1 rule: exactly one
valid `Host`.

## Limits

| Limit | Value | Why |
|---|---|---|
| Concurrent streams per connection | 128 | RFC 9113 recommends at least 100. Every stream goes through the same admission as an HTTP/1.1 request (body budget, worker queues), so this bounds one connection's share. |
| Header list size | `http1_max_buffer_size` | One request's header bytes are bounded the same way on both protocols. |
| Idle connection | closed after one to two `header_read_timeout` with no stream in flight and none begun | HTTP/1.1's header deadline is also its idle limit; hyper's HTTP/2 server has none, so a client could otherwise hold a TLS connection without asking for anything. A stream counts as in flight until its response body is dropped. |
| No progress on a response | connection dropped after one to two `write_progress_timeout` | A client can grant no flow-control window, so a response has nothing to write and the socket write deadline beneath never arms. A response body counts as waiting on the client until hyper asks it for a frame, and again after it hands one over, until hyper comes back; a body whose source is pending waits on the server side and does not count. If one waits and hyper asks no body for anything for the interval, the connection is dropped, as HTTP/1.1's write deadline drops one. Found by fuzzing (`doc/FUZZING.md`). |
| Peer protocol errors | counted, not logged | An `h2` error the peer sent, or that h2 raised on the peer's protocol violation, is treated like an HTTP/1.1 parse error, so malformed traffic cannot become a stderr backpressure path. |
| Shutdown | GOAWAY, then the same bounded drain as HTTP/1.1 (`header_read_timeout`) | Streams in flight finish; no new ones start. |
| Response data held for a client | 32 KiB per stream, plus 1 MiB of file data that the connection's streams share | A client says how much it is ready to take, not how fast it reads. One stream reads a file 128 KiB at a time; the more streams are open, the smaller each one's reads, down to 16 KiB. |
| Making room | an idle connection is closed when `max_connections` is reached and another waits | See doc/CONFIGURATION.md, `max_connections`. |
| Reset floods | hyper defaults | hyper bounds pending accept resets (20) and locally caused resets (1024). |

`body_read_timeout`, `write_progress_timeout` and lingering close keep working
because they sit beneath TLS or in the handlers, not in the HTTP/1.1 engine.

## PHP worker and FastCGI

The worker protocol's request frame gains HTTP version code `3` =
`HTTP/2.0`, the value FrankenPHP and nginx put in `SERVER_PROTOCOL`. A
`protocol.php` older than this change rejects code `3` and that request fails,
so enabling `http2` with a PHP worker location needs the `protocol.php` from
this release. FastCGI sends `SERVER_PROTOCOL=HTTP/2.0`.

## Not done

- Fuzzing, a soak run and a security review were done on 2026-12-12
  (`doc/FUZZING.md`, `doc/SOAK.md`, `doc/SECURITY_REVIEW_0_9.md`), and the owner
  enabled `server.tls.http2` by default on 2026-12-14 (`doc/RELEASE_CRITERIA.md`).
- No server push (deprecated by browsers), no h2c. HTTP/3 is a separate,
  opt-in listener (`server.tls.http3`, `doc/HTTP3.md`).
- The reverse proxy still speaks HTTP/1.1 to its upstream.
- No Early Hints (103). hyper 1.11.1, the version in `Cargo.lock`, has no
  server API for sending an informational response; it only reads them on the
  client side. Sending 103 needs that API upstream or a different HTTP layer,
  so it is deferred, for HTTP/1.1 and HTTP/2 alike.

## Tests

- `server::tls_tests::http2_is_negotiated_only_when_enabled_and_multiplexes_requests`:
  ALPN selection, 32 concurrent streams on one connection, `:authority`
  routing, Host agreement and mismatch (`400`), `421` outside the certificate.
- `server::tls_tests::without_http2_enabled_an_h2_only_client_is_refused`.
- `server::tls_tests::an_idle_http2_connection_is_closed_and_shutdown_sends_goaway`.
- `http2::tests::idle_waits_for_streams_to_finish_and_for_a_quiet_period`.
- `server::tls_tests::an_http2_client_that_grants_no_window_is_dropped_and_frees_its_slot`
  and `http2::tests::stalled_fires_only_while_a_response_waits_on_the_client`.
- `server::http2_error_tests::a_peers_http2_protocol_error_is_not_logged`.
- `src/fuzz.rs` tests: the harness reaches HTTP/2, and the fuzzer's
  zero-window input now ends.
- `tests/configuration.rs`: the key parses, defaults to `true`, and can be set to `false`.
- `fixtures/php-worker/protocol_test.php`: code `3` decodes to `HTTP/2.0`.
