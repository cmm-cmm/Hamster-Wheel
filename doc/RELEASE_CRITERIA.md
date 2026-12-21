# Criteria for merging dev into main

`main` holds 0.1.0. Everything since lives on `dev`, which is 0.9.0: the
0.8 scope plus the 0.9 work (TLS, HTTP/2, Linux packaging, the security
review, fuzzing, a soak). `main` should move only to a commit that a user could run in
production, so this document lists what has to be true of that commit, and
which of those things only the owner can decide.

A merge into `main` is not a release. Tagging, publishing a package or an
image, and announcing anything are separate steps, and each needs the owner's
approval.

## A. Gates on the exact commit

All of these pass on the commit that is merged, not on an earlier one:

From 1.0 `cargo test` includes the stability gates of
`doc/PACKAGING_UPGRADE_ROLLBACK.md`, "Compatibility": no key of
`doc/stable_1_0/config_keys.txt` and no metric of `doc/stable_1_0/metrics.txt`
may disappear or change type within 1.x.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings
cargo bench --no-run --features profiling
cargo audit --deny warnings
cargo test
```

Plus the ignored suites that need PHP, on Linux with a supported PHP and the
Laravel application from `doc/LOCAL_TEST_APPLICATIONS.md`:

```sh
cargo test --test php_worker -- --ignored
cargo test --test unix_signals -- --ignored
```

And on Windows, the qualified platform, the MSVC build, Clippy for
`x86_64-pc-windows-msvc`, and the `windows_*` ignored suites
(`doc/WINDOWS_OPERATIONS.md`), including the Windows-only ignored tests in
`tests/tls_reload_process.rs`. A cross-target Clippy run from Linux is not a
substitute for running them on Windows.

## B. Evidence that must be current

Each item is recorded in the named document with the commit it was measured
on. "Current" means measured on the commit being merged, or on an earlier
`dev` commit with no change since to the code the item covers.

| Item | Where | Bar |
|---|---|---|
| Linux verification | `doc/LINUX_VERIFICATION.md` | every ignored suite above passes |
| Windows verification | `doc/WINDOWS_OPERATIONS.md`, `doc/WINDOWS_SERVICE_LIFECYCLE_GAPS.md` | the Service qualification still holds |
| Soak | `doc/SOAK.md` | at least 60 minutes, no failed request, main-process RSS and descriptors flat after warm-up, workers replaced as configured |
| Fuzzing | `doc/FUZZING.md` | every target run for at least 20 minutes, no open finding in Hamster's own code |
| Packages | `doc/LINUX_PACKAGING.md` | tarball and `.deb` build twice with the same SHA-256; the `.deb` installs, serves, reloads, upgrades and purges in a systemd container |
| Security review | `doc/SECURITY_REVIEW_0_9.md` | no open finding; its "not covered" lists are accepted, not unknown |
| Benchmarks | `doc/BENCHMARKS.md` | the FrankenPHP comparison re-run on the commit if serving code changed since the last one |
| Hand-off | `doc/AI_HANDOFF.md` | describes the commit's actual state |

## C. Decisions only the owner can make

These are not engineering checks, and nothing in this repository can make
them:

1. **A license.** Decided on 2026-12-12: MIT. `LICENSE` is at the repository
   root, `Cargo.toml` says `license = "MIT"`, the tarball and `.deb` carry the
   text, the `.deb` has a Debian `copyright` file and the image a
   `org.opencontainers.image.licenses` label. The licenses of the 86 Rust
   crates the binary links are in `THIRD_PARTY_LICENSES.md`, which the
   tarball, the `.deb` and the image carry next to `LICENSE` (added
   2026-12-13).
2. **A maintainer identity** for package metadata (`DEB_MAINTAINER`) and image
   labels. Decided on 2026-12-14: `KonexForge <contact@konexforge.com>`,
   `Homepage: https://konexforge.com`, matching OCI image labels in
   `packaging/docker/Dockerfile`, `Cargo.toml` metadata, and Windows
   `CompanyName = "KonexForge"` in `build.rs`.
3. **The version `main` receives.** On 2026-12-21 the owner chose to prepare **1.0.0** on `dev`, with gate 8 accepted as proposed and HTTP/3 opt-in; 0.10.0 was never tagged, so its changes reach users in 1.0.0.
   Earlier: Decided on 2026-12-12 (0.9.0) and bumped on
   2026-12-14 to **0.9.1** for the first public multi-platform release on `main`
   (including the performance, security, Windows soak, packaging and community
   documentation updates). `Cargo.toml` says `version = "0.9.1"`, so the binary,
   the tarball, the `.deb`, the Windows ZIP, and the Windows resource carry it.
   On 2026-12-20 the owner chose **0.10.0** for the next release on `main`,
   ahead of 1.0.0, with the open items of `doc/RELEASE_1_0_READINESS.md`
   left open.
4. **Whether HTTP/2 stays opt-in** (`server.tls.http2`), and the roadmap's
   gate 6: is 1.0 edge-capable (HTTP/2 is then a 1.0 requirement) or
   origin-only behind another TLS terminator. Decided on 2026-12-14: 1.0 is
   edge-capable and `server.tls.http2` defaults to `true` on TLS listeners
   (opt-out with `http2 = false`).
5. **Open product questions recorded elsewhere**: whether runtime
   compression gets a codec dependency. (Answered on 2026-12-13: yes,
   `flate2`, `brotli` and `zstd`, used only when a location sets `compress`;
   see `doc/COMPRESSION.md`. Answered on 2026-12-12: a Laravel
   response may be sent before the worker's cleanup, opt-in only, as
   `php.respond_before_cleanup`.)
6. **Whether to publish at all**: a tag, a GitHub release, a `.deb`, an
   image in a registry. Each is a separate yes.

## D. Status on 2026-12-21 (1.0 review)

`dev` at `7528097`. Gates A on Linux met again, ignored suites met (see
`doc/RELEASE_1_0_READINESS.md`, "Review on 2026-12-21"). The 0.10.0
publication recorded below did not happen: `main` carries 0.10.0, but there is
no `v0.10.0` tag, so the release workflow never ran for it. B. Benchmarks
re-run on this commit (`doc/BENCHMARKS.md`, "1.0 review"); B. Security review:
the 0.10 surfaces were reviewed in that pass, one finding fixed (#88).

## D. Status on 2026-12-20 (v0.10.0)

On the release branch (`dev` at `4a947bd` plus the version bump and the fuzz
harness fix), 4 vCPU Linux host, Rust stable, PHP 8.3.

| Item | Status |
|---|---|
| A. Gates (Linux) | met: fmt, both Clippy runs, bench build, `cargo audit --deny warnings` (161 crates, no finding), `third-party-licenses.py --check`, `cargo test` 493 passed |
| A. Ignored suites (Linux) | met with PHP 8.3 and Laravel 12 (`/tmp/pms-scratch`, `HAMSTER_PMS_PROBE=1`): `--lib` 10, `php_worker` 96, `unix_signals` 2, `php_cgi` with PHP-FPM and php-cgi 25 |
| A. Windows | partly: GitHub Actions builds, lints and runs the default tests on `windows-latest` for every PR (green on #75 and #76); the Windows ignored suites were last run on a Windows host on 2026-12-14 |
| B. Soak | met on Linux: 60 minutes on `dev` at `f49ac29`, 61.7M requests, 0 errors (`doc/SOAK.md`); Windows last on 2026-12-14 |
| B. Fuzzing | met: every target at least twenty minutes on this code, no finding in the server; one harness false positive in `http1_connection` (a redirect echoing a marker the request sent) fixed and that target run twenty minutes again (`doc/FUZZING.md`, 2026-12-20) |
| B. Packages | met on Linux: tarball and `.deb` for 0.10.0 built twice from one binary with identical SHA-256; the `.deb` says `0.10.0-1` and the KonexForge maintainer. The systemd container run was not repeated |
| B. Security review | not repeated since 2026-12-14; the changes since (HTTP/3 opt-in, streamed responses, the stream ring and shared body file, compressed copies) are covered by fuzzing, overload and soak, not by a review |
| B. Benchmarks | the FrankenPHP, RoadRunner and Apache comparison was last run on `dev` after #69-#70 (`doc/BENCHMARKS.md`, 2026-12-20); #73 changed the PHP request path and was measured on its own (6.8 to 5.7 system calls a request, rate within noise) |
| C. Owner decisions | 0.10.0 release, merge `dev` -> `main`, tag and publication on 2026-12-20 (the owner's words: release and "Ra 0.10.0") |

## D. Status on 2026-12-14

| Item | Status |
|---|---|
| A. Gates (Linux) | met on the branch of PR #38 (`dev` at `4a16d17` plus the soak and fuzz changes): fmt, both Clippy runs, bench build, audit, 425 tests; GitHub Actions CI (`.github/workflows/ci.yml`) now runs fmt, both Clippy runs, bench link, default tests, license check and `cargo audit` on Linux and Windows |
| A. Ignored suites (Linux) | met on the same branch with PHP 8.3 and Laravel: lib 10, `php_worker` 79, `unix_signals` 2, PHP-FPM 25 (`php_` tests) |
| A. Windows | met on 2026-12-14 (`rustc 1.98.1`, `x86_64-pc-windows-msvc`, PHP 8.5.13 NTS x64): fmt, both Clippy runs, bench link (all 9 benches), MSVC release build (`--validate` ok), `cargo audit --deny warnings` (0 findings, 138 crates), `third-party-licenses.py --check`, 437 default tests (including `tests/server_log.rs` 3/3 on Windows), and ignored suites: `--lib` 10/10, `validate_cli` 1/1, `windows_containment` 4/4, `windows_control` 16/16, `windows_headless` 2/2, `tls_reload_process` 3/3, `pool_visibility_probe` 1/1, `timeout_probe` 10/10, `multipool_probe` 9/9, `php_worker` 80/80 (with `www/pms-scratch`, `--test-threads=4`), `php_cgi` 8/8 fixture tests (2 `HAMSTER_PHP_APPS` tests not built on this host) |
| B. Soak | met on Linux (three 60-minute runs: 207M, 61M and 59.6M requests; `doc/SOAK.md`) and exercised on Windows on 2026-12-14 (`9cc8e96`, PHP 8.5.13, full stack + proxy with 14 origin kills, 8 config/cert reloads: 43.14 minutes / 43 cycles / 45.08M requests, 0 non-proxy errors, 52 proxy non-200 matching 52 in-flight origin kills, Private Bytes 13.4–17.6 MiB, handles tracking thread count 1:1 with zero leaks; stopped at minute 43 by owner request) |
| B. Fuzzing | met: six targets, 20 minutes each on 2026-12-13, no finding in the server; one harness finding fixed; `fastcgi_response` again after #36 with a read-in-pieces comparison, 20 minutes, no finding; fixture expanded on 2026-12-14 to cover redirects, location headers and off-host relative-redirect invariants (`doc/FUZZING.md`) |
| B. Packages | met: Linux tarball and `.deb` built twice with identical SHA-256 (`doc/LINUX_PACKAGING.md`), Windows self-contained `+crt-static` ZIP packager (`packaging/build-windows-zip.ps1`) verified on 2026-12-14, and `.github/workflows/release.yml` ready for Windows, Linux and Docker on `v*` tags |
| B. Security review | met across Linux, HTTP/2, 2026-12-13 features, TLS options/WebSocket, and the 2026-12-14 hardening pass (`websocket_max_connections`, Unix root/world-readable startup warnings, expanded fuzz invariants, PHP 8.5.13, `cargo audit --deny warnings` clean) (`doc/SECURITY_REVIEW_0_9.md`) |
| B. Benchmarks | met on 2026-12-14: on `62dc824` against FrankenPHP 1.14.1 every cell is above 1.5x except classic PHP `json` at 4 processes and 16 connections, 1.36x (`doc/BENCHMARKS.md`), which the owner accepted on 2026-12-14 as a known structural characteristic of the FastCGI design. On 2026-12-19, after the FastCGI parameter and thread changes, that cell measured 1.84x and 2.00x (1.86x through PHP-FPM) on another 4-vCPU host, where the unchanged static, worker and compression cells measured 1.68x to 2.34x the same day (`doc/BENCHMARKS.md`, "FastCGI: CGI parameters without allocations, threads beside local `php-cgi`") |
| C. Owner decisions | license (MIT), version (`0.9.1` public release on `main`), runtime compression, maintainer (`KonexForge <contact@konexforge.com>`), HTTP/2 default (`true`, 1.0 edge-capable), classic PHP `json` C16 (`1.36x`), merge `dev` -> `main`, and official `v0.9.1` release + GHCR publication all approved on 2026-12-14 |

All engineering gates (A), evidence items (B), and owner decisions (C1–C6) are
met for the `v0.9.1` merge to `main` and public release.

Everything else is in place, including the third-party license list
(`THIRD_PARTY_LICENSES.md`) in every package.

## E. How the merge is done

A pull request from `dev` into `main`, merged with a merge commit so `main`'s
history shows the qualified point. The pull request body lists the commit,
links each item in B and states each decision in C. No tag or release is made
by the merge itself.
