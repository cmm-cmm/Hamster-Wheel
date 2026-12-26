<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="icon/svg/hamster-wheel-c02-horizontal-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="icon/svg/hamster-wheel-c02-horizontal-light.svg">
    <img alt="Hamster Wheel" src="icon/svg/hamster-wheel-c02-horizontal-light.svg" width="380">
  </picture>
</p>

# Hamster Wheel

[![CI](https://github.com/cmm-cmm/Hamster-Wheel/actions/workflows/ci.yml/badge.svg)](https://github.com/cmm-cmm/Hamster-Wheel/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/cmm-cmm/Hamster-Wheel)](https://github.com/cmm-cmm/Hamster-Wheel/releases)
[![Docker Hub](https://img.shields.io/docker/v/cmmcmm/hamster-wheel?label=Docker%20Hub&logo=docker)](https://hub.docker.com/r/cmmcmm/hamster-wheel)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust Edition 2024](https://img.shields.io/badge/Rust-Edition%202024-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/Platforms-Windows%20%7C%20Linux%20%7C%20Docker-informational)](doc/INSTALL_WINDOWS_LINUX_DOCKER.md)

**Hamster Wheel** (`hamster-wheel`) is a web and PHP application server in one binary, speaking HTTP/1.1, HTTP/2 and HTTP/3 (opt-in), built in **Rust** (`hyper` 1, `tokio`, `tokio-rustls` / `aws-lc-rs`) by **[KonexForge](https://konexforge.com)** · Website: **[hamsterwheel.konexforge.com](https://hamsterwheel.konexforge.com/)** ([Tiếng Việt](https://hamsterwheel.konexforge.com/vi/)) · Documentation: **[English](https://hamsterwheel.konexforge.com/docs/)**, **[Tiếng Việt](https://hamsterwheel.konexforge.com/vi/docs/)**.

> **Fast. Simple. Adaptive. Observable. Measured.**

Hamster Wheel treats static files, reverse proxying, FastCGI, and **persistent PHP worker pools** as first-class capabilities in one compiled binary — designed to run cleanly on **Windows**, **Linux**, and **Docker** with zero external runtime dependencies.

```text
                    ┌──────────────────────────────┐
  HTTP/1.1, 2 and 3 │        Hamster Wheel         │  Admin (/health, /ready, /metrics)
  TLS 1.2 / 1.3  ──▶│  Immutable Compiled Router   │──▶ JSON Access Log & Leveled Log
  mTLS / OCSP       └──────────────┬───────────────┘
                                   │
        ┌──────────────────────────┼──────────────────────────┐
        ▼                          ▼                          ▼
  Static Files               PHP Backends               Reverse Proxy
  • Opened-handle root       • Persistent Worker Pool   • Streaming bodies & pool
    containment (Win/Linux)    (binary stdio, prefork)  • Multi-upstream failover
  • ETag / 304 / 206 Range   • Laravel Octane / Symfony • Active health checks
  • zstd / br / gzip         • FastCGI v1 (php-cgi/FPM) • Bounded WebSocket tunnels
```

---

## Key Capabilities

- **TLS, HTTP/2 & HTTP/3**: TLS 1.2 / 1.3 via `rustls` + `aws-lc-rs`, **HTTP/2 enabled by default on TLS listeners** (opt-out via `http2 = false`), HTTP/3 over QUIC opt-in (`http3 = true`), SNI, session resumption, mutual TLS (mTLS), OCSP stapling, transactional certificate reload, and cleartext-to-HTTPS redirect.
- **Deterministic Routing & Virtual Hosts**: Compiled once at startup/reload into an immutable `RuntimeConfig` with per-location headers, redirects, and host-wide `deny_paths` / `deny_names` rules.
- **Contained Static File Serving**: Opened-handle filesystem containment on Windows and Linux (preventing path traversal and symlink escapes), conditional requests (`ETag` / `Last-Modified` / `304`), single-range `206`, precompressed sidecars (`.br`, `.zst`, `.gz`), and opt-in runtime compression (`zstd`, `br`, `gzip`).
- **Persistent PHP Worker Pools**: Typed binary stdio protocol with bounded admission, at-most-once execution, automatic crash/TTL/request-limit slot replacement, streamed responses, optional Linux `prefork`, and adapters for **Laravel Octane**, **Symfony**, and **PSR-15**.
- **FastCGI v1 Compatibility**: Connects to operator-managed `php-cgi` (TCP) or **PHP-FPM** (Unix domain sockets / TCP) with `FCGI_KEEP_CONN` reuse and opened-handle script/static containment.
- **Reverse Proxy & WebSockets**: Streaming bodies, upstream keep-alive pooling, connect failover across multiple upstreams, active health checks, and opt-in WebSocket tunneling with bounded `websocket_max_connections`.
- **Production Operations**: `--validate` dry-run checks, zero-downtime transactional reloads (`SIGUSR1`/`SIGHUP` on Unix, `--control` named pipe on Windows), structured JSON access/lifecycle logs + leveled server logs with built-in size rotation, `X-Request-Id`, and a separate admin listener (`/health`, `/ready`, `/metrics`).

---

## Installation

Pre-built release packages (with `SHA256SUMS` and GitHub Build Provenance Attestations) are published on the [GitHub Releases](https://github.com/cmm-cmm/Hamster-Wheel/releases) page.

### Windows (`x86_64`, self-contained `+crt-static`)

Download `hamster-wheel-<version>-windows-x86_64.zip` from Releases (no VC++ Redistributable required), verify its SHA-256 checksum, extract, and run:

```powershell
.\hamster-wheel.exe --config .\hamster.toml --validate
.\hamster-wheel.exe --config .\hamster.toml
```

Detailed setup (PHP 8.5.12+ NTS worker, FastCGI, TLS, WinSW Service, named-pipe reload): **[Windows Guide (VI)](doc/GUIDE_WINDOWS.md)** · **[Windows Operations (EN)](doc/WINDOWS_OPERATIONS.md)**.

### Linux (`x86_64` Debian 12+ / Ubuntu 22.04+, `libc6 >= 2.34`)

**Debian / Ubuntu `.deb` package (includes `systemd` unit & `hamster-wheel` system user):**

```sh
sudo dpkg -i hamster-wheel_<version>-1_amd64.deb
sudo hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
sudo systemctl enable --now hamster-wheel
```

**Relocatable `.tar.gz` archive:**

```sh
tar -xzf hamster-wheel-<version>-linux-x86_64.tar.gz
cd hamster-wheel-<version>-linux-x86_64
./bin/hamster-wheel --config hamster.toml --validate
./bin/hamster-wheel --config hamster.toml
```

Detailed setup (systemd hardening, `prefork`, PHP-FPM Unix socket, `SIGUSR1`/`SIGHUP`): **[Linux Guide (VI)](doc/GUIDE_LINUX.md)** · **[Linux Packaging (EN)](doc/LINUX_PACKAGING.md)**.

### Docker (`linux/amd64`, non-root `uid 10001`)

Pull from **[Docker Hub](https://hub.docker.com/r/cmmcmm/hamster-wheel)** (or GitHub Container Registry `ghcr.io/cmm-cmm/hamster-wheel:latest`):

```sh
docker pull cmmcmm/hamster-wheel:latest
docker run --rm --init -p 8080:8080 cmmcmm/hamster-wheel:latest
```

The image has no PHP. In an image that adds it ([Laravel example](packaging/docker/README.md#laravel-with-persistent-workers)), choose how many requests PHP handles at once and how much memory each may use; when nothing sets them it is **1 worker with PHP's 128 MB**:

```sh
docker run -d --init -p 8080:8080 --cpus 2 --memory 2g \
  -e HAMSTER_PHP_WORKERS=auto -e HAMSTER_PHP_MEMORY_LIMIT=256M my-app
docker logs <container> 2>&1 | grep "worker pool"   # the values in use and where they come from
```

Which values fit which server, and how to turn on OPcache and JIT, which are recommended, optional, and off in PHP for workers (`HAMSTER_PHP_OPCACHE=jit`, since 1.2.0): **[PHP workers and memory](doc/PHP_SIZING.md)**.

Detailed setup (TLS mounts, multi-stage PHP Worker image, Compose + PHP-FPM sidecar, live signal reloads): **[Docker Guide (VI)](doc/GUIDE_DOCKER.md)**.

### Build from Source

Requires stable Rust with **edition 2024** support (MSVC + Windows SDK on Windows, or `gcc`/`clang` on Linux):

```sh
git clone https://github.com/cmm-cmm/Hamster-Wheel.git
cd Hamster-Wheel
cargo build --release --locked
./target/release/hamster-wheel --config hamster.toml --validate
./target/release/hamster-wheel
```

Without `--config`, `hamster-wheel` serves `./public` on `127.0.0.1:8080`. The checked-in [hamster.toml](hamster.toml) expects a local **PHP 8.5.12+ NTS** runtime (`8.5.12-1+` on Windows) at `php/8.5/php.exe`. See [doc/BUILDING.md](doc/BUILDING.md) for full build and packaging steps.

---

## Minimal Configuration Example

```toml
[server]
listen = "0.0.0.0:8080"

[server.admin]
listen = "127.0.0.1:9090"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "./public"
compress = ["zstd", "br", "gzip"]
```

For HTTPS/HTTP/2, persistent PHP workers, FastCGI (PHP-FPM), and reverse proxy options, see the complete annotated reference in [doc/hamster.reference.toml](doc/hamster.reference.toml).

---

## Measured Performance & Reliability

All numbers below are medians from interleaved **release-build** runs on the same Linux host (4 vCPU, shared TLS certificate) comparing **Hamster Wheel** against **FrankenPHP 1.14.1** — see [doc/BENCHMARKS.md](doc/BENCHMARKS.md), [doc/FRANKENPHP_LINUX_COMPARISON.md](doc/FRANKENPHP_LINUX_COMPARISON.md), and [doc/SOAK.md](doc/SOAK.md) for machine specs, raw JSONL logs, and reproduction scripts:

| Workload (Linux 4 vCPU, same host) | Protocol & Concurrency | Hamster Wheel | FrankenPHP 1.14.1 | Speedup |
| --- | --- | ---: | ---: | ---: |
| **HTTPS Static (22 B)** | HTTP/2 (`4 conn × 8 streams`) | **77,453 RPS** (`p99 0.92 ms`) | 24,944 RPS (`p99 4.59 ms`) | **3.10×** |
| **HTTPS Static (22 B)** | HTTP/2 (`1 conn × 32 streams`) | **45,863 RPS** | 18,116 RPS | **2.53×** |
| **HTTPS Static (22 B)** | HTTP/1.1 (`C32`) | **91,936 RPS** | 62,086 RPS | **1.48×** |
| **HTTP Static (`ETag` + `Ranges`)** | HTTP/1.1 (`C32`) | **120,019 RPS** (`p99 0.90 ms`) | 63,586 RPS (`p99 4.72 ms`) | **1.89×** |
| **Persistent PHP Worker (`hello`, 4 workers)** | HTTP/2 (`4 conn × 8 streams`) | **38,392 RPS** | 19,889 RPS | **1.93×** |
| **Laravel 12 + Octane `/login`** (4 workers, JIT on both) | HTTP/1.1 (`C16`) | **5,006 RPS** | 2,898 RPS | **1.73×** |
| **Laravel 12 + Octane welcome page** (4 workers, JIT on both) | HTTP/1.1 (`C16`) | **3,549 RPS** | 2,161 RPS | **1.64×** |

### Soak, Fuzzing & Security Qualification

| Verification Gate | Result | Evidence |
| --- | --- | --- |
| **Linux Soak (3 × 60 min)** | **207M**, **61M**, and **59.6M** requests · 0 failed · flat RSS & FDs | [doc/SOAK.md](doc/SOAK.md) |
| **Windows Full-Stack Soak (43 min)** | **45.08M** requests · 14 upstream kills · 8 live reloads · 0 leaks | [doc/SOAK.md](doc/SOAK.md) |
| **Laravel Soak, Linux and Windows (7 h in 10 runs)** | **29.5M** requests · **8.4M** checked for state of another request, 0 found · code reloads without a lost request | [doc/SOAK.md](doc/SOAK.md) |
| **Fuzzing (`cargo-fuzz`)** | 6 parser/protocol/containment targets · 20m each · 0 open server findings | [doc/FUZZING.md](doc/FUZZING.md) |
| **Supply Chain & Advisories** | `cargo audit --deny warnings` clean (138 crates) · SLSA Provenance · `SHA256SUMS` | [doc/SECURITY_REVIEW_0_9.md](doc/SECURITY_REVIEW_0_9.md) |

---

## Documentation

| Topic | Document |
| --- | --- |
| **Deployment Guides (Vietnamese)** | [Windows](doc/GUIDE_WINDOWS.md) · [Linux](doc/GUIDE_LINUX.md) · [Docker](doc/GUIDE_DOCKER.md) · [Cross-Platform Overview](doc/INSTALL_WINDOWS_LINUX_DOCKER.md) |
| Building from Source & Packaging | [doc/BUILDING.md](doc/BUILDING.md) · [doc/LINUX_PACKAGING.md](doc/LINUX_PACKAGING.md) · [doc/WINDOWS_OPERATIONS.md](doc/WINDOWS_OPERATIONS.md) |
| Production Deployment Walk-Through | [doc/DEPLOYMENT.md](doc/DEPLOYMENT.md) · [doc/PACKAGING_UPGRADE_ROLLBACK.md](doc/PACKAGING_UPGRADE_ROLLBACK.md) |
| Complete Configuration Reference | [doc/hamster.reference.toml](doc/hamster.reference.toml) · [doc/CONFIGURATION.md](doc/CONFIGURATION.md) · [doc/CONFIG_RELOAD_0_8.md](doc/CONFIG_RELOAD_0_8.md) |
| Persistent PHP Workers & Laravel | [doc/PHP_WORKER.md](doc/PHP_WORKER.md) · [doc/LARAVEL_WORKER_0_4.md](doc/LARAVEL_WORKER_0_4.md) · [doc/WORKER_LIFECYCLE_0_3.md](doc/WORKER_LIFECYCLE_0_3.md) |
| FastCGI (`php-cgi` / PHP-FPM) | [doc/FASTCGI_V1.md](doc/FASTCGI_V1.md) |
| Reverse Proxy & WebSocket | [doc/REVERSE_PROXY_V1.md](doc/REVERSE_PROXY_V1.md) |
| TLS, mTLS, OCSP & HTTP/2 | [doc/TLS_V1.md](doc/TLS_V1.md) · [doc/TLS_OPTIONS.md](doc/TLS_OPTIONS.md) · [doc/HTTP2.md](doc/HTTP2.md) |
| Compression & Static Containment | [doc/COMPRESSION.md](doc/COMPRESSION.md) · [doc/STATIC_CONTAINMENT.md](doc/STATIC_CONTAINMENT.md) |
| Logging, Request IDs & Metrics | [doc/ACCESS_LOG_0_8.md](doc/ACCESS_LOG_0_8.md) · [doc/SERVER_LOG.md](doc/SERVER_LOG.md) · [doc/OBSERVABILITY_0_8.md](doc/OBSERVABILITY_0_8.md) |
| Security, Fuzzing, Soak & Benchmarks | [doc/SECURITY_REVIEW_0_9.md](doc/SECURITY_REVIEW_0_9.md) · [doc/FUZZING.md](doc/FUZZING.md) · [doc/SOAK.md](doc/SOAK.md) · [doc/BENCHMARKS.md](doc/BENCHMARKS.md) |
| Changelog & Release Criteria | [CHANGELOG.md](CHANGELOG.md) · [doc/RELEASE_CRITERIA.md](doc/RELEASE_CRITERIA.md) |

---

## Community, Security & Contributing

- **Contributing:** Read [CONTRIBUTING.md](CONTRIBUTING.md) for dev setup, coding standards, and verification gates.
- **Security:** Please report vulnerabilities privately per [SECURITY.md](SECURITY.md) (do not open public issues).
- **Support:** See [SUPPORT.md](SUPPORT.md) or open a structured [Bug Report](https://github.com/cmm-cmm/Hamster-Wheel/issues/new?template=bug_report.yml) / [Feature Request](https://github.com/cmm-cmm/Hamster-Wheel/issues/new?template=feature_request.yml).
- **Code of Conduct:** Participation is governed by our [Code of Conduct](CODE_OF_CONDUCT.md).

## License

Hamster Wheel is licensed under the **[MIT License](LICENSE)** by **[KonexForge](https://konexforge.com)**. Third-party Rust crate licenses linked into the binary are documented in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
