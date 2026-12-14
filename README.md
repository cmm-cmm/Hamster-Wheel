# Hamster Wheel

Hamster Wheel (`hamster-wheel`, v0.9.0) is a single-binary HTTP web and application server by [KonexForge](https://konexforge.com), written in Rust (`hyper` 1, `tokio`, `tokio-rustls` / `aws-lc-rs`, edition 2024).

## Capabilities

- **HTTP/1.1 and HTTP/2 over TLS** (HTTP/2 enabled by default with TLS; TLS 1.2 / 1.3, SNI, session resumption, mutual TLS client certificates, OCSP stapling, transactional certificate reload, cleartext-to-HTTPS redirect).
- **Virtual hosts and deterministic prefix routing** with per-location response headers, redirects, and host-wide `deny_paths` / `deny_names` rules.
- **Static file serving** with opened-handle filesystem containment on Windows and Linux, conditional requests (`ETag` / `Last-Modified` / `304`), single-range `206`, precompressed sidecars (`.br`, `.zst`, `.gz`), and opt-in runtime compression (`zstd`, `br`, `gzip`).
- **Persistent PHP worker pools** over a typed binary stdio protocol with automatic slot/generation replacement, bounded admission, at-most-once execution, large streamed responses, optional Linux `prefork`, and adapters for Laravel Octane, Symfony, and PSR-15.
- **FastCGI v1** over TCP (`php-cgi`) and Unix domain sockets (PHP-FPM) with kept connections (`FCGI_KEEP_CONN`) and opened-handle script/static resolution.
- **Reverse proxy** with streaming bodies, connection pooling, multiple upstreams with connect failover, active health checks, and opt-in WebSocket upgrade tunneling.
- **Operations & observability**: `--validate` dry-run check, transactional configuration reload (`SIGUSR1` on Unix, named-pipe `--control` on Windows), structured JSON access/lifecycle log and leveled server log with built-in size rotation, request IDs (`X-Request-Id`), and a separate admin listener (`/health`, `/ready`, `/metrics`).

## Quickstart

Build from source (requires stable Rust with edition 2024 support, plus MSVC + Windows SDK on Windows or `gcc`/`clang` on Linux):

```sh
cargo build --release --locked
```

Validate a configuration and start the server:

```sh
./target/release/hamster-wheel --config hamster.toml --validate
./target/release/hamster-wheel --config hamster.toml
```

Without `--config`, `hamster-wheel` serves `./public` on `127.0.0.1:8080`. The checked-in [hamster.toml](hamster.toml) expects a local PHP 8.5 NTS runtime at `php/8.5/php.exe` (use **PHP 8.5.12 or later**; `8.5.12-1+` on Windows).

See [doc/BUILDING.md](doc/BUILDING.md) for Windows, Linux, `.deb`/tarball packaging, and Docker build instructions.

## Documentation

| Topic | Document |
| --- | --- |
| Hướng dẫn chi tiết theo từng môi trường (VI) | [Windows](doc/GUIDE_WINDOWS.md), [Linux](doc/GUIDE_LINUX.md), [Docker](doc/GUIDE_DOCKER.md), [Tổng quan 3 nền tảng](doc/INSTALL_WINDOWS_LINUX_DOCKER.md) |
| Building from source (Windows, Linux, Docker) | [doc/BUILDING.md](doc/BUILDING.md) |
| Production deployment walk-through | [doc/DEPLOYMENT.md](doc/DEPLOYMENT.md) |
| Complete reference configuration (every key) | [doc/hamster.reference.toml](doc/hamster.reference.toml) |
| Configuration rules & reload semantics | [doc/CONFIGURATION.md](doc/CONFIGURATION.md), [doc/CONFIG_RELOAD_0_8.md](doc/CONFIG_RELOAD_0_8.md) |
| Persistent PHP workers & Laravel adapter | [doc/PHP_WORKER.md](doc/PHP_WORKER.md), [doc/LARAVEL_WORKER_0_4.md](doc/LARAVEL_WORKER_0_4.md) |
| FastCGI (`php-cgi` / PHP-FPM) | [doc/FASTCGI_V1.md](doc/FASTCGI_V1.md) |
| Reverse proxy & WebSocket | [doc/REVERSE_PROXY_V1.md](doc/REVERSE_PROXY_V1.md) |
| TLS, mTLS, OCSP & HTTP/2 | [doc/TLS_V1.md](doc/TLS_V1.md), [doc/TLS_OPTIONS.md](doc/TLS_OPTIONS.md), [doc/HTTP2.md](doc/HTTP2.md) |
| Compression & static containment | [doc/COMPRESSION.md](doc/COMPRESSION.md), [doc/STATIC_CONTAINMENT.md](doc/STATIC_CONTAINMENT.md) |
| Logging, request IDs & admin metrics | [doc/ACCESS_LOG_0_8.md](doc/ACCESS_LOG_0_8.md), [doc/SERVER_LOG.md](doc/SERVER_LOG.md), [doc/OBSERVABILITY_0_8.md](doc/OBSERVABILITY_0_8.md) |
| Windows & Linux operations / packaging | [doc/WINDOWS_OPERATIONS.md](doc/WINDOWS_OPERATIONS.md), [doc/LINUX_PACKAGING.md](doc/LINUX_PACKAGING.md) |
| Security review, fuzzing, soak & benchmarks | [doc/SECURITY_REVIEW_0_9.md](doc/SECURITY_REVIEW_0_9.md), [doc/FUZZING.md](doc/FUZZING.md), [doc/SOAK.md](doc/SOAK.md), [doc/BENCHMARKS.md](doc/BENCHMARKS.md) |
| Release criteria (`dev` -> `main`) | [doc/RELEASE_CRITERIA.md](doc/RELEASE_CRITERIA.md) |

## License

Hamster Wheel is licensed under the [MIT License](LICENSE). Third-party Rust crate licenses linked into the binary are listed in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
