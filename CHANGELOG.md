# Changelog

All notable changes to **Hamster Wheel** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **Shared body file for PHP workers on Linux**: a spawned worker gets an in-memory file as descriptor 3 (`HAMSTER_BODY_FD`); `hamster_write_frame()` writes a body of 64 KiB to 2 MiB there and sends `RESPONSE_SHARED`, a head without its bytes, which Hamster reads back with `pread`. 1 MiB responses at four workers, C16: 3,017 to 3,633 RPS with 20% less CPU, about 0.93x FrankenPHP for a 1 MiB body (doc/BENCHMARKS.md, 2026-12-19). Bundled adapters need no change; prefork and Windows keep frames.
- **systemd notifications on Linux**: Hamster sends `READY=1` once its listeners are bound and its PHP worker pools have started, `RELOADING=1`/`READY=1` around a SIGUSR1 reload, `STOPPING=1` when it drains, and watchdog pings when `WATCHDOG_USEC` is set. The packaged unit is now `Type=notify` with `NotifyAccess=main`, so `systemctl start` waits for the pools to boot and fails when one cannot (verified on systemd 255; doc/LINUX_PACKAGING.md). Workers never inherit `NOTIFY_SOCKET`. Learned from RoadRunner.
- **PHP worker memory and idle recycling**: `php.max_worker_memory` (bytes, Linux and Windows) replaces a worker whose resident memory passes the limit, read at most once a second after a request; `php.max_idle_time` (seconds) replaces a worker that served and then went quiet that long. Both default OFF, recycle only between requests through the existing one-at-a-time permit, and report `MaxMemory` / `MaxIdle` as the spawn reason. Learned from RoadRunner (doc/research/ROADRUNNER_COMPARISON_20261214.md).
- **Linux containment race harness**: `tests/containment_race.rs` swaps symlinks, directories and files under concurrent static requests (inline and blocking pool), and a `sendfile` test does the same under X-Sendfile; no response ever carried a byte from outside the root. Two deliberate mutants of the containment check were caught by it (doc/SECURITY_REVIEW_0_9.md).
- **Benchmarks toward 1.0**: `linux_io.py tls` (cleartext, TLS HTTP/1.1 and HTTP/2) and `linux_saturation.py` (concurrency sweep with declared saturation points); `doc/RELEASE_1_0_READINESS.md` lists the remaining 1.0 gates and proposes the 1.0 stability surfaces for the owner's decision.
- **X-Sendfile for PHP worker locations**: with `php.sendfile_root`, a `200` response carrying `X-Sendfile` is answered with the named file from beneath that directory, through the static handler's opened-handle containment, access rules, validators and ranges; the worker no longer streams downloads through the protocol. Hamster sets `X-Sendfile-Type: X-Sendfile` on those requests so Symfony/Laravel `BinaryFileResponse` can use it. Absent the key, the header passes through as before.

### Changed
- **PHP worker responses over a Unix socket on Linux**: a spawned worker's stdout is now one end of a socket pair instead of a pipe (stdin stays a 256 KiB pipe). Four workers, C16: 1 MiB responses 2,292 to 3,095 RPS with 26% less CPU per request; small responses unchanged at one connection, within noise to 5% lower at C32 (doc/BENCHMARKS.md, 2026-12-19). No change for PHP scripts, Windows or prefork pools.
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
