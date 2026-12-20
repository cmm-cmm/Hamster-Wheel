# Readiness for 1.0.0

Status on 2026-12-14, written on `dev-linux` after 0.9.1 was released.
This document does not decide anything. It lists three things:

- what the 1.0 contract in `doc/ROADMAP_0_5_TO_1_0.md` asks for, with
  evidence for each item;
- the gates still open;
- a **proposal** for gate 8 ("identify which configuration and protocol
  surfaces receive a 1.0 stability guarantee"), which only the owner can
  accept.

The dev-to-main bar stays `doc/RELEASE_CRITERIA.md`. A 1.0 merge must meet
that bar, plus the open items here.

## The 1.0 contract, item by item

| Contract item | State | Evidence |
|---|---|---|
| Bounded HTTP/1.1 and HTTP/2 over TLS | met; HTTP/2 on by default (owner decision C4) | `doc/TLS_V1.md`, `doc/HTTP2.md`, `doc/TLS_OPTIONS.md`, `doc/TLS_CERTIFICATE_RELOAD.md`; HTTP/2 findings fixed in `doc/SECURITY_REVIEW_0_9.md`; cost measured in `doc/BENCHMARKS.md`, "TLS and HTTP/2 against cleartext" |
| Virtual hosts and deterministic routing | met | `doc/ROUTING.md`, router tests |
| Transport and client metadata policy | met | `doc/HTTP_TRANSPORT_0_5.md`, `doc/APPLICATION_REQUEST_METADATA.md` |
| Secure, bounded-memory static serving | met on Windows and Linux; other Unix targets not qualified | `doc/STATIC_CONTAINMENT.md`; Linux and Windows race harness `tests/containment_race.rs` (2026-12-14, 2026-12-15); `doc/research/IO_ARCHITECTURE_REVIEW_20261214.md` |
| FastCGI PHP compatibility | met | `doc/FASTCGI_V1.md`, `doc/PHP_APPLICATION_COMPATIBILITY.md` |
| Persistent-worker adapter contract plus the qualified Laravel adapter | met | `doc/PHP_WORKER.md`, `doc/LARAVEL_WORKER_0_4.md`, `doc/WORKER_LIFECYCLE_0_3.md`; recycling on memory and idle time and X-Sendfile added on 2026-12-14 |
| Minimal reliable reverse proxy | met | `doc/REVERSE_PROXY_V1.md` |
| Transactional reload and graceful drain | met | `doc/CONFIG_RELOAD_0_8.md` |
| Structured logs, metrics, health, readiness, CLI | met | `doc/ACCESS_LOG_0_8.md`, `doc/OBSERVABILITY_0_8.md`, `doc/SERVER_LOG.md` |
| Windows Service and Linux systemd | met on Ubuntu 24.04 in a systemd container and on Windows; since 14/12/2026 the unit is `Type=notify`, so a start waits for the worker pools and fails when one cannot boot | `doc/WINDOWS_OPERATIONS.md`, `doc/LINUX_PACKAGING.md`; a real Linux host and other distributions are NOT VERIFIED |
| Documented compatibility and upgrade policy | **open**: today the policy is "no compatibility promised; one build for everything" | `doc/PACKAGING_UPGRADE_ROLLBACK.md`, "Compatibility"; closing it is gate 8 below |

## Open before 1.0

1. **Gate 8: stability surfaces.** The owner decides. A proposal follows.
2. **Declared saturation points on Windows: closed (2026-12-15).**
   - Linux: `benchmarks/linux_saturation.py` and "Concurrency sweep and
     declared saturation points" in `doc/BENCHMARKS.md` (shared 4-vCPU host).
   - Windows: `benchmarks/windows_saturation.ps1` (.NET `SocketsHttpHandler`)
     and "Windows concurrency sweep and declared saturation points" in
     `doc/BENCHMARKS.md` (i5-12400 6C/12T, PHP 8.5.13 NTS x64, 0 errors
     across all 96 trials): `static` saturates at C8 (16,208 RPS),
     `static_inline` at C4 (15,939 RPS), `php_w1` at C4 (20,028 RPS), and
     `php_w4` at C16 (61,287 RPS; peak 63,102 RPS at C64).
3. **Windows static performance: closed (2026-12-15).**
   - Interleaved `static_io = "blocking_pool"` vs `"inline"` A/B ran on
     Windows across 22 B, 64 KiB, 65 KiB and 1 MiB (`doc/BENCHMARKS.md`).
     Both modes top out at ~15–16k RPS for small files, and `inline` hurts
     C1 1 MiB p99 (15.27 vs 1.38 ms) and post-saturation p99 (36.87 vs
     26.52 ms at C256), so `blocking_pool` remains the Windows default.
   - Elevated WPR/ETW traces (`GeneralProfile + FileIO + Minifilter`, C4 and
     C8, analyzed with `xperf` + `ntkrnlmp.pdb` per
     `doc/WINDOWS_STATIC_PROFILING.md`) attributed the ~16k RPS ceiling
     (`doc/BENCHMARKS.md`, "Windows static ETW profile"): 0 physical disk
     I/O, 8 kernel `FileIo` IRPs and 24 minifilter callbacks per request
     (5 minifilters on `D:` including Defender `WdFilter`, with `MsMpEng.exe`
     using 8–10% non-idle system CPU), causing an NTFS/Filter Manager
     `Executive` + `WrResource` lock convoy between blocking threads (3.6×
     more `hw-blocking → hw-blocking` wakeups and 3.2×–4.8× slower `FileIo`
     IRPs from C4 to C8, while Tokio handoffs stayed flat at ~1.14/request).
     Reducing per-request `QueryInfo` IRPs or caching opened handles remains
     post-1.0 R&D per the roadmap.
4. **Containment race harness on Windows: closed (2026-12-15).**
   - Linux (`2026-12-14`) and Windows (`2026-12-15`) are both covered by
     `tests/containment_race.rs` and `sendfile::tests`
     (`doc/SECURITY_REVIEW_0_9.md`, "Containment race harness"). Windows
     served 942,547 requests across 44,057 NTFS junction retarget / directory
     swap rounds in a 60-second release soak per mode with zero escapes, and
     caught the pathname-model mutant in 0.10 s (`containment_race`) and
     0.01 s (`sendfile`).
5. **Installer and code signing.** Neither platform has them
   (`doc/PACKAGING_UPGRADE_ROLLBACK.md`, "Not covered"). Two parts:
   - Signing needs a certificate the owner holds.
   - An MSI or winget package is a product choice.
6. **Third-party security review.** No one outside the project has reviewed
   it. This is the owner's to commission.
7. **Real-host Linux qualification.** The `.deb` has only run under systemd
   in a container. One run on a real Ubuntu or Debian host would close the
   "NOT VERIFIED" line.

Performance work found on the way to 1.0 is in `doc/BENCHMARKS.md`. None of
it blocks 1.0:

- **PHP worker headers.**
  - Request headers are now encoded into the frame in place, and response
    headers share the frame's buffer.
  - Together they cut server instructions per browser page request by 24%
    and allocations by 75%.
- **TLS.**
  - TLS costs this server about 1 µs per small request.
  - HTTP/2 costs about 9 µs more, almost all of it inside the `h2` crate.
- **Saturation.** Every cell holds its throughput past saturation, with no
  collapse and no error up to the queue limit.

**Measured against the release.** `doc/BENCHMARKS.md`, "v0.9.1 against dev-linux after the 0.9.x improvements", compares v0.9.1 with `dev-linux` at `abc06d4` on one Linux host, interleaved:

- static files above 64 KiB are 1.6–2.3 times faster (1 MiB over TLS +51%);
- 1 MiB POST bodies to PHP are 16–25% faster;
- header-heavy PHP pages are 6–10% faster, with 25% fewer instructions and 72% fewer allocations;
- paths the changes do not touch did not move beyond the noise.

## Proposal for gate 8

The proposal sorts each surface into one of two classes:

- **Stable**: within 1.x, an existing valid use keeps working, with the same
  meaning. New optional keys, fields, metrics or commands may be added.
  Removing or changing something needs 2.0. A deprecation may only warn,
  through `--validate` and the log, for at least one minor release.
- **Unstable**: may change in any 1.x minor release. The release notes must
  say what changed.

A rule that applies to every surface: **the server, the control client and
the PHP worker script still come from one build.** That rule is cheap to
keep, and the strict worker-protocol check already enforces it. The
guarantee below is about what an operator or an application writes, not
about mixing binaries.

| Surface | Proposed class | What exactly is covered | Why |
|---|---|---|---|
| Configuration file schema | **Stable** | Every key in `doc/hamster.reference.toml` and `doc/CONFIGURATION.md`: its name, type, default and meaning. Unknown keys stay an error. | Operators write it, and a 1.x upgrade must not need a config rewrite. `deny_unknown_fields` already turns any break into a startup or `--validate` error rather than a silent change. |
| Command line | **Stable** | `--config`, `--validate`, `--control <command>`, `--version` and `--help`, plus the exit codes `0` (ok) and `1` (error) | Service units and scripts call it. |
| Control commands | **Stable** names and outcomes: `ping`, `status`, `stop`, `reload`, `reload-certificates`. The text of `status` is **Unstable**. | Automation acts on success or failure, not on the wording. |
| Admin HTTP endpoints | **Stable**: `GET`/`HEAD` `/health`, `/ready` (200 or 503) and `/metrics` | Load balancers and Prometheus scrape them. |
| Metric names and labels | **Stable** for the names in `src/metrics.rs` at 1.0 and their label keys; new metrics may be added | Dashboards and alerts break silently when a name changes. |
| Access-log and lifecycle-log records | **Stable** for `kind`, `event` and the fields present at 1.0. New fields and new events may be added; consumers must tolerate them, as `doc/PACKAGING_UPGRADE_ROLLBACK.md` already says. | Log shippers parse them. |
| Response headers Hamster adds | **Stable** for the request-id header (default `x-request-id`) and its trust rule when configured. `Server:` carries the version only; its exact text is **Unstable**. | Applications and proxies read the request id. |
| Environment given to PHP workers (`HAMSTER_*`) | **Stable** for the variables an adapter reads | Adapters outside this repository may read them. |
| `X-Sendfile` from a PHP worker | **Stable**: header name, the root rule, `404` for a missing or denied file and `500` for a value outside the root (`doc/PHP_WORKER.md`, "X-Sendfile") | Applications emit it. |
| PHP worker wire protocol (frames, `PROTOCOL_VERSION`, currently 3) | **Unstable**, with a strict version check | Only the PHP adapter code shipped in the same build speaks it, and the one-build rule covers it. Freezing it would block the performance work it keeps getting (two frame changes on 2026-12-14 alone). |
| PHP adapter API (`fixtures/php-worker/*.php`, the Laravel adapter) | **Stable** at the application boundary: what an application or `bootstrap.php` calls and returns. **Unstable** inside it. | Applications are written against it. |
| FastCGI parameters sent to PHP | **Stable** for the CGI/1.1 and FastCGI-defined parameters (`doc/FASTCGI_V1.md`) | They are a standard, and applications read them. |
| Benchmark and profiling scripts, `profiling` feature, `*_profile.rs` | **Unstable**, not part of the product | Measurement code. |
| Rust library API (`lib.rs`) | **Unstable**; the crate is a binary with a test-facing library | No external crate consumes it. |

If the owner accepts this, three things change in the same change that
records the decision:

- `doc/PACKAGING_UPGRADE_ROLLBACK.md` "Compatibility" gets this table.
- `doc/CONFIGURATION.md` gets a "Stability" paragraph.
- `doc/RELEASE_CRITERIA.md` gains an A gate: a test that compiles
  `doc/hamster.reference.toml` and fails on any key that is removed or
  changes type. The admin paths and metric names get a matching test.

## What 1.0 does not need

From the roadmap, unchanged: Hamster Manager, automatic HTTPS, HTTP/3,
caching, advanced load balancing, more framework adapters, adaptive worker
sizing, HamsterLink, Morph. WebSocket proxying exists, but it is not part of
the contract.

## Candidates after 1.0, for the owner

Found while reading RoadRunner's source, all outside the 0.9 feature freeze
(`doc/research/ROADRUNNER_COMPARISON_20261214.md`, section 5):

- streaming worker responses of unknown length (SSE, token streaming), with
  a cancel frame when the client goes away;
- the PROXY protocol v1/v2 on listeners, for client addresses behind a TCP
  load balancer;
- adaptive worker counts driven by queue depth or wait time, not by a
  request timing out;
- per-worker memory in metrics, now that `max_worker_memory` recycles on it.
