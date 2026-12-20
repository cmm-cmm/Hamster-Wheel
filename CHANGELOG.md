# Changelog

All notable changes to **Hamster Wheel** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **Laravel and Symfony streamed responses**: the bundled Octane and Symfony adapters send a `StreamedResponse` (`response()->stream()`, `eventStream()`, `streamJson()`, Symfony's `StreamedResponse`/`StreamedJsonResponse`) through the stream frames: headers at once, each write of the callback as it happens, `STREAM_END` after cleanup. Before, the body was collected and sent at the end. `HAMSTER_STREAM_RESPONSES=0` keeps the old behaviour (doc/PHP_WORKER.md, "Streamed responses").
- **Streamed PHP worker responses**: a worker can send a response of unknown length piece by piece (`STREAM_HEAD`, `STREAM_CHUNK`, `STREAM_END`; `hamster_stream_start/write/end()` in `protocol.php`) for Server-Sent Events, token streaming or large exports. Each piece reaches the client as it is written, chunked on HTTP/1.1 and as DATA frames on HTTP/2, flushed through `compress`. `request_timeout` applies per piece, at most 8 pieces wait for a slow client, and a client that leaves is reported to the worker with `CANCEL` (Linux), which keeps the worker. Protocol version unchanged (doc/PHP_WORKER.md, "Streamed responses").
- **HTTP/3 over QUIC, opt-in**: `server.tls.http3 = true` also serves the TLS listener's address over UDP with HTTP/3 (quinn and h3 on the listener's own rustls/aws-lc-rs settings: same certificates, SNI, client authentication, resumption and certificate reload; TLS 1.3 only, ALPN `h3`, no 0-RTT). TCP responses then carry `Alt-Svc`. Requests go through the same routing and handlers as HTTP/1.1 and HTTP/2; worker protocol version code 4 is `HTTP/3.0` (needs this release's `protocol.php`), FastCGI gets `SERVER_PROTOCOL=HTTP/3.0`. Same per-connection limits as HTTP/2 (128 streams, idle close, write deadline per stream). Off by default until fuzzed and soaked. Against FrankenPHP's HTTP/3 on the same host: 22 B 2.53–2.82x, 100 KB 1.80–1.90x (doc/HTTP3.md, doc/BENCHMARKS.md 2026-12-19).
- **Compressed copies of static files**: a `static` location with `compress` keeps the compressed copy of each whole file up to 1 MiB, per encoding, keyed on the file's device, inode, status change time and length, in at most `compress_cache` bytes (default 8 MiB, `0` for none; Unix only). A changed file is compressed again even when its modification time is put back. Linux A/B: zstd 32 KiB page C1 2,700 to 16,371 RPS, C32 13,392 to 77,520 (doc/COMPRESSION.md, doc/BENCHMARKS.md, 2026-12-19).
- **Shared body file for PHP workers on Linux**: a spawned worker gets an in-memory file as descriptor 3 (`HAMSTER_BODY_FD`); `hamster_write_frame()` writes a body of 64 KiB to 2 MiB there and sends `RESPONSE_SHARED`, a head without its bytes, which Hamster reads back with `pread`. 1 MiB responses at four workers, C16: 3,017 to 3,633 RPS with 20% less CPU, about 0.93x FrankenPHP for a 1 MiB body (doc/BENCHMARKS.md, 2026-12-19). Bundled adapters need no change; prefork and Windows keep frames.
- **systemd notifications on Linux**: Hamster sends `READY=1` once its listeners are bound and its PHP worker pools have started, `RELOADING=1`/`READY=1` around a SIGUSR1 reload, `STOPPING=1` when it drains, and watchdog pings when `WATCHDOG_USEC` is set. The packaged unit is now `Type=notify` with `NotifyAccess=main`, so `systemctl start` waits for the pools to boot and fails when one cannot (verified on systemd 255; doc/LINUX_PACKAGING.md). Workers never inherit `NOTIFY_SOCKET`. Learned from RoadRunner.
- **PHP worker memory and idle recycling**: `php.max_worker_memory` (bytes, Linux and Windows) replaces a worker whose resident memory passes the limit, read at most once a second after a request; `php.max_idle_time` (seconds) replaces a worker that served and then went quiet that long. Both default OFF, recycle only between requests through the existing one-at-a-time permit, and report `MaxMemory` / `MaxIdle` as the spawn reason. Learned from RoadRunner (doc/research/ROADRUNNER_COMPARISON_20261214.md).
- **Linux and Windows containment race harness**: `tests/containment_race.rs` races concurrent symlink/directory/file swaps on Linux and NTFS atomic in-place junction retargets (`FSCTL_SET_REPARSE_POINT`) plus directory-vs-junction swaps on Windows under both `static_io` modes (`inline` and `blocking_pool`), and `sendfile::tests` runs the matching race under `X-Sendfile`; no response ever carried a byte from outside the root (3.4M requests on Linux, 942k requests on Windows in 60s-per-mode release soaks). Pathname-model mutants were caught immediately on both platforms (`doc/SECURITY_REVIEW_0_9.md`, `doc/STATIC_CONTAINMENT.md`).
- **RoadRunner in the comparison benchmark**: `benchmarks/frankenphp_linux.py --roadrunner PATH` adds RoadRunner (3.5.0 measured) as a third arm for the static, worker and compress cells, with its PHP worker and pinned packages in `benchmarks/roadrunner/`. `--roadrunner-protobuf` loads a built `ext-protobuf` into its workers. First run on one 4-vCPU host: Hamster 1.90x to 2.25x RoadRunner with `ext-protobuf` on PHP worker cells (3.4x to 4.2x without it), 1.98x and 1.28x on static, 1.45x and 1.07x on zstd compression (doc/BENCHMARKS.md, 2026-12-19).
- **Benchmarks toward 1.0**: `linux_io.py tls` (cleartext, TLS HTTP/1.1 and HTTP/2), `linux_saturation.py` and `windows_saturation.ps1` (concurrency sweeps with declared saturation points), plus Windows `static_io` (`blocking_pool` vs `inline`) small/large-file A/B and elevated Windows ETW C4/C8 static profiling (`doc/BENCHMARKS.md`); `doc/RELEASE_1_0_READINESS.md` lists the remaining 1.0 gates and proposes the 1.0 stability surfaces for the owner's decision.
- **X-Sendfile for PHP worker locations**: with `php.sendfile_root`, a `200` response carrying `X-Sendfile` is answered with the named file from beneath that directory, through the static handler's opened-handle containment, access rules, validators and ranges; the worker no longer streams downloads through the protocol. Hamster sets `X-Sendfile-Type: X-Sendfile` on those requests so Symfony/Laravel `BinaryFileResponse` can use it. Absent the key, the header passes through as before.

### Changed
- **Small static files kept per location (Linux)**: an inline static location keeps the files of at most 64 KiB it has read whole (8 MiB or 4,096 files per location, per configuration generation) and serves one again after a single `stat` of its request path shows the same device, inode, length and change time; anything else takes the full open-and-check path. A 22-byte file at C32 went from 18.1 to 12.9 µs of CPU per request and from 125,695 to 141,798 RPS; against RoadRunner 3.5.0 that cell is 1.49-1.51x (doc/BENCHMARKS.md, doc/STATIC_CONTAINMENT.md, 2026-12-20).
- **PHP worker responses over a Unix socket on Linux**: a spawned worker's stdout is now one end of a socket pair instead of a pipe (stdin stays a 256 KiB pipe). Four workers, C16: 1 MiB responses 2,292 to 3,095 RPS with 26% less CPU per request; small responses unchanged at one connection, within noise to 5% lower at C32 (doc/BENCHMARKS.md, 2026-12-19). No change for PHP scripts, Windows or prefork pools.
- **FastCGI requests without per-request allocations for their parameters**: the CGI parameters are written straight into the one preamble buffer (borrowed values, addresses and ports formatted on the stack, `HTTP_*` names converted in place), a cached script resolution is shared instead of cloned, and a response head that arrives in one record is parsed as a view of it. Server instructions per request fell 23% and allocations from 42 to 13; the parameter block is byte for byte what it was. When `server.threads` is absent, the processes of FastCGI servers on a loopback address or a Unix socket (`concurrency` per server) now count against the default like PHP workers do. Linux A/B: `fcgi_hello` C4 16,259 to 20,610 RPS, `fcgi_json` C16 25,017 to 28,144; classic `json` C16 against FrankenPHP 1.14.1 from 1.51-1.57x to 1.84-2.00x (doc/BENCHMARKS.md, 2026-12-19).
- **PHP worker headers without copies**: request headers are encoded into the worker frame straight from the parsed request, and response header values share the frame's buffer. On a browser page request with eight response headers the server's user-space instructions fell 24% and its allocations from 65 to 16 per request (doc/BENCHMARKS.md, 2026-12-14). The wire format is unchanged.
- **Large static files stream inline on Linux**: when a static location's `static_io` runs inline (the default `auto` on a local Linux filesystem), files above 64 KiB are now read on the connection thread instead of one blocking-pool hand-off per 128 KiB. Linux release A/B: 65 KiB C32 38,149 to 88,910 RPS, 1 MiB C32 4,757 to 8,998 RPS (doc/BENCHMARKS.md, 2026-12-14). `blocking_pool` and Windows defaults are unchanged.
- **Larger PHP worker stdin pipe on Linux**: the worker's stdin is grown to 256 KiB like its stdout, so a 1 MiB request body takes about 6 writes instead of 19. POST 1 MiB at four workers, C16: 2,109 to 2,544 RPS, 17% less server CPU (doc/BENCHMARKS.md, 2026-12-14).

## [0.9.1] - 2026-12-14

First public multi-platform release on `main` (Windows x86_64 ZIP, Linux x86_64 `.deb` & `.tar.gz`, Docker Hub `cmmcmm/hamster-wheel` & GHCR `ghcr.io/cmm-cmm/hamster-wheel`).

### Added
- **Default HTTP/2 over TLS**: `server.tls.http2` now defaults to `true` on TLS listeners (opt-out with `http2 = false`).
- **WebSocket tunnel limit**: `proxy.websocket_max_connections` (default `256` per location) bounds concurrent upgraded WebSocket tunnels and returns `503 Service Unavailable` when exhausted.
- **Unix startup permission checks**: warns at startup when running as `root` or when a TLS private key / config file has world-readable permissions.
- **Dedicated deployment guides**: [Windows](doc/GUIDE_WINDOWS.md), [Linux](doc/GUIDE_LINUX.md), [Docker](doc/GUIDE_DOCKER.md), and [cross-platform overview](doc/INSTALL_WINDOWS_LINUX_DOCKER.md), bundled directly inside release packages.
- **Automated release & packaging**: self-contained Windows x86_64 `+crt-static` ZIP builder (`packaging/build-windows-zip.ps1`), reproducible Debian 12 `.deb` / `.tar.gz` packagers, GitHub Actions CI + Linux PHP-FPM/worker matrix, and automated GitHub Release + GHCR container publishing workflow (`.github/workflows/release.yml`).
- **Windows soak driver**: `benchmarks/soak_windows.py` exercising static, TLS/HTTP/2, PHP worker, FastCGI, reverse proxy fault injection, and live named-pipe reloads.
- **GitHub community files**: `CHANGELOG.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, `SUPPORT.md`, issue forms, PR template, and Dependabot configuration.

### Changed
- **Zero-copy POST body buffering**: pre-allocates and accumulates request bodies in `Vec<u8>` instead of repeated slice concatenation, cutting large-POST CPU cost by ~40%.
- **KonexForge maintainer metadata**: unified `KonexForge <contact@konexforge.com>` and `https://konexforge.com` across `Cargo.toml`, Windows version resources, `.deb` control metadata, and Docker OCI image labels.
- **Windows-hosted Linux/Docker packaging**: enforced LF line endings for shell scripts and packaging manifests via `.gitattributes` and CRLF hardening in `packaging/docker/Dockerfile`.

### Fixed
- Enabled `tests/server_log.rs` on Windows via `[server.control]` named-pipe reloads and logged control-pipe reload outcomes to `[server.log]`.
- Fixed Windows CRLF handling in config reference self-check (`the_reference_lists_every_key`) and TLS session resumption handling in `tests/tls_reload_process.rs`.
- Expanded fuzzing invariants for redirects, location headers, and off-host relative redirect protection.

## [0.9.0] - 2026-12-13 (Pre-release qualification on `dev`)

### Added
- **TLS 1.2 / 1.3 & HTTP/2**: `tokio-rustls` + `aws-lc-rs`, SNI, session resumption, mutual TLS (mTLS), OCSP stapling, transactional certificate reload (`SIGHUP` / named pipe), and cleartext-to-HTTPS redirect.
- **Static serving & compression**: opened-handle filesystem containment on Windows and Linux, conditional requests (`ETag`, `Last-Modified`, `304`), single-range `206`, precompressed sidecars (`.br`, `.zst`, `.gz`), and opt-in runtime compression (`zstd`, `br`, `gzip`).
- **Persistent PHP worker pools**: typed binary stdio protocol, bounded admission, automatic slot/generation replacement, streamed responses, Linux `prefork`, and Laravel Octane / Symfony / PSR-15 adapters.
- **FastCGI v1**: TCP (`php-cgi`) and Unix domain socket (PHP-FPM) support with `FCGI_KEEP_CONN` and opened-handle script/static containment.
- **Reverse proxy**: streaming request/response bodies, connection pooling, multi-upstream connect failover, active health checks, and opt-in WebSocket upgrade tunneling.
- **Operations & observability**: `--validate` dry-run, transactional live config reload (`SIGUSR1` on Unix, `--control` named pipe on Windows), JSON access/lifecycle log and leveled server log with built-in size rotation, `X-Request-Id`, and separate admin listener (`/health`, `/ready`, `/metrics`).
- **Release qualification**: MIT license + `THIRD_PARTY_LICENSES.md`, security review (`doc/SECURITY_REVIEW_0_9.md`), six 20-minute `cargo-fuzz` targets, three 60-minute Linux soaks, reproducible Debian/tarball packaging, and FrankenPHP comparison benchmarks.

## [0.1.0] - [0.3.1] - Early Prototypes

- Initial Rust HTTP core, routing, static file serving, configuration compilation, and PHP worker prototype milestones (`v0.2.0`, `v0.3.0`, `v0.3.1`).

[0.9.1]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v0.3.1...v0.9.1
[0.9.0]: https://github.com/cmm-cmm/Hamster-Wheel/releases/tag/v0.9.1
