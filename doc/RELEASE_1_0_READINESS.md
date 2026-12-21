# Readiness for 1.0.0

Status on 2026-12-14, written on `dev-linux` after 0.9.1 was released, with
a checklist added on 2026-12-20 (next section).
This document does not decide anything. It lists three things:

- what the 1.0 contract in `doc/ROADMAP_0_5_TO_1_0.md` asks for, with
  evidence for each item;
- the gates still open;
- a **proposal** for gate 8 ("identify which configuration and protocol
  surfaces receive a 1.0 stability guarantee"), which only the owner can
  accept.

The dev-to-main bar stays `doc/RELEASE_CRITERIA.md`. A 1.0 merge must meet
that bar, plus the open items here.

## Review on 2026-12-21, before 1.0

Asked for: a full check before the owner releases 1.0. Done on `dev` at
`0133523` and `7528097` (#88), 4 vCPU Linux VM, Rust 1.97 stable, PHP 8.3.6.

| Area | Result |
|---|---|
| Gates (Linux) | met: fmt, both Clippy runs, `cargo bench --no-run --features profiling`, `cargo doc`, `cargo test` 388 + integration suites, `third-party-licenses.py --check`, `cargo audit` (161 crates; fuzz lock 133) no finding |
| Ignored suites (Linux) | met: `--lib` 10, `php_worker` 96 (Laravel 12 + Octane, `HAMSTER_PMS_PROBE=1`), `php_cgi` 25 with php-cgi and PHP-FPM, `unix_signals`, probes. Not run: `php_applications` (Symfony Demo 3.1.0 needs PHP 8.4), DokuWiki and FlatPress (no workspace); CI skips them too |
| Windows | the owner ran the gate natively on 0.10.0 (2026-12-21, 488 tests, ignored suites; `doc/AI_HANDOFF.md`); no Windows soak on the current tree (item 6 stays open) |
| Security | one finding, fixed in #88: a PHP worker could `ftruncate` its stream ring and the server's next read of a chunk raised `SIGBUS`, ending the whole process. The ring is now sealed. Checked with no finding: the shared body file (read with `pread`, short file refused, length capped at 2 MiB), `STREAM_CHUNK_SHARED` positions (never past the ring, never wrapping, never over held data), stream frame sizes |
| Release workflow | a `workflow_dispatch` dry run on #88 built the Windows ZIP, the tarball and `.deb` and the Docker image, with nothing published |
| Benchmarks | `doc/BENCHMARKS.md`, "1.0 review" (2026-12-21): every cell at 1.5x FrankenPHP or more except the 1 MiB stream (1.33x shared, 1.11x pinned); against RoadRunner static C32 shared 1.20x and static C1 pinned 1.48x |
| Version and tags | `Cargo.toml` says 0.10.0 and `main` carries it, but no `v0.10.0` tag or GitHub Release exists, so the 0.10.0 packages the guides name were never built for users; v0.9.1 is the latest release |
| Dependencies | eight Dependabot PRs (tokio, bytes, toml, rcgen, hyper; three actions) target `main`, and the cargo ones fail CI because `THIRD_PARTY_LICENSES.md` is not regenerated. `.github/dependabot.yml` now targets `dev` |

Still open for the owner, unchanged: items 6, 7 and 13-17 below.

## Status on 2026-12-20: the 1.0 checklist

Written on `dev` after #72-#74, when the owner asked to finish quality and
stability for 1.0. Each line says what was checked, where the evidence is,
and who can close what is left. **Owner** marks a decision or a resource
only the owner has; nothing in this list bumps the version or releases.

| # | Item | State | Evidence or what is left | Who |
|---|---|---|---|---|
| 1 | Tests on Linux and Windows | met | CI runs `cargo test`, clippy with all features and the PHP worker tests on `ubuntu-latest` and `windows-latest` for every PR; green on `dev` at #74 | — |
| 2 | Fuzzing of every parser and connection path | met | `doc/FUZZING.md`, "Results, 2026-12-20: every target": all eight targets rerun ten minutes each on `dev` after #74, no finding; `http2_connection` with `-O` because of h2's upstream debug assertion (finding 3) | — |
| 3 | Soak (Linux) | met | `doc/SOAK.md`, "60 minutes on dev after #72-#74": 61.7 million requests across seven clients with the stream ring and 256 KiB bodies, 0 errors, RSS 27.6 to 29.7 MiB, descriptors and threads flat. A run of several hours on a real host would rule out a slow leak (see 7) | — |
| 4 | Overload: queue, body budget, connections, timeouts | met | `doc/SOAK.md`, "Overload, Linux (2026-12-20)": four phases pass; the body-refusal `Connection: close` fix (#74) came out of it | — |
| 5 | Memory growth | met on Linux | Soak RSS levels off (see 3); five rounds of the body-budget overload end within 40-46 MiB | — |
| 6 | Windows on the current tree | **open** | CI builds and tests on Windows, but the last real Windows soak is 2026-12-14, before HTTP/3, streamed responses and the compressed-copy cache (the stream ring and shared body are Linux only). One `benchmarks/soak_windows.py` run on a Windows machine closes it | **Owner** (a Windows host) |
| 7 | Real Linux host for the `.deb` | **open** | Only run under systemd in a container (item 7 of "Open before 1.0" below) | **Owner** (a host) |
| 8 | Safe defaults | met | Reviewed 2026-12-20: TLS 1.2 minimum, session tickets off, dotfile path components refused by file handlers, query strings out of the access log, incoming request ids not trusted, body memory budget 64 MiB, header, body and write timeouts 30 s, PHP request timeout 5 s, HTTP/3 off | — |
| 9 | Error messages and CLI | met | Configuration errors name the key, the value and the reason (`unknown field`, `cannot be canonicalized`, the TLS/cleartext conflict); #75 names a listener that cannot be bound and adds `--version` and `--help` | — |
| 10 | License and third-party notices | met | MIT (`LICENSE`); `packaging/third-party-licenses.py --check` passes against `Cargo.lock`, including the HTTP/3 crates | — |
| 11 | Maintainer identity | met | `KonexForge <contact@konexforge.com>` in `Cargo.toml`, the `.deb`, the Docker labels and the Windows resources since 2026-12-14; the owner confirmed name and address again on 2026-12-20 | — |
| 12 | Security advisories in dependencies | met | The `Security Audit` CI job (`cargo audit`) is green on `dev` | — |
| 13 | Gate 8: which surfaces 1.x keeps stable | **met (2026-12-21)**: the owner accepted the proposal below; the table is now `doc/PACKAGING_UPGRADE_ROLLBACK.md`, "Compatibility", with tests over `doc/stable_1_0/` | The proposal below. Since it was written, 0.9.x gained `server.tls.http3`, `compress_cache`, streamed worker responses and the Linux descriptors `HAMSTER_BODY_FD`, `HAMSTER_BULK_FD` and `HAMSTER_RING_FD`; the proposal would put the two keys under the stable configuration schema, and the streaming frames and descriptors under the unstable worker protocol, whose one-build rule covers them | **Owner** |
| 14 | HTTP/3 default | **met (2026-12-21)**: 1.0 keeps it opt-in, as the owner chose | Opt-in (`server.tls.http3 = false`). Fuzzed 2026-12-19 and 2026-12-20 and soaked 20 minutes on 2026-12-19; the roadmap does not require HTTP/3 for 1.0. Keeping it opt-in for 1.0 is the conservative choice | **Owner** |
| 15 | Installer and code signing | **open** | Item 5 below | **Owner** |
| 16 | Third-party security review | **open** | Item 6 below | **Owner** |
| 17 | Version 1.0.0 and the release | **prepared (2026-12-21)**: `dev` says 1.0.0; merge to `main`, the `v1.0.0` tag and the release wait for the owner. Earlier note: | The owner chose on 2026-12-20 to release 0.10.0 first, with this list as it stands; 1.0.0 only on the owner's word, after the items the owner wants closed | **Owner** |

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
