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
   `org.opencontainers.image.licenses` label.
2. **A maintainer identity** for package metadata (`DEB_MAINTAINER`) and image
   labels. The default is a placeholder that says "local build".
3. **The version `main` receives.** Decided on 2026-12-12: 0.9.0, to match
   the work it contains. `Cargo.toml` says `version = "0.9.0"`, so the binary,
   the tarball, the `.deb` and the Windows resource carry it.
4. **Whether HTTP/2 stays opt-in** (`server.tls.http2`), and the roadmap's
   gate 6: is 1.0 edge-capable (HTTP/2 is then a 1.0 requirement) or
   origin-only behind another TLS terminator.
5. **Open product questions recorded elsewhere**: whether runtime
   compression gets a codec dependency. (Answered on 2026-12-13: yes,
   `flate2`, `brotli` and `zstd`, used only when a location sets `compress`;
   see `doc/COMPRESSION.md`. Answered on 2026-12-12: a Laravel
   response may be sent before the worker's cleanup, opt-in only, as
   `php.respond_before_cleanup`.)
6. **Whether to publish at all**: a tag, a GitHub release, a `.deb`, an
   image in a registry. Each is a separate yes.

## D. Status on 2026-12-12

| Item | Status |
|---|---|
| A. Gates (Linux) | met on `dev` at the commit that adds this file: fmt, both Clippy runs, bench build, audit, 317 tests |
| A. Ignored suites (Linux) | met on 2026-12-12 with PHP 8.3 and Laravel (`doc/LINUX_VERIFICATION.md`) |
| A. Windows | **not met**: no Windows host was available for the 0.9 Linux and HTTP/2 work; only cross-target Clippy ran |
| B. Soak | met on Linux: 60 minutes, 207 million requests, no errors, 11 reloads, flat memory and descriptors (`doc/SOAK.md`); Windows not run |
| B. Fuzzing | met: five targets, 20 minutes each, two findings fixed, one upstream debug-only assertion recorded |
| B. Packages | met for the tarball and `.deb`; the container image built and ran, and the configuration permission fix was checked in a systemd container |
| B. Security review | met for Linux and HTTP/2; the Windows sections are from October and predate HTTP/2 |
| B. Benchmarks | met: the HTTPS, HTTP/2 and static comparisons were re-run on 2026-12-12; the fixes since touch only HTTP/2 connections that make no progress and error logging |
| C. Owner decisions | license (MIT) and version (0.9.0) decided on 2026-12-12; maintainer, HTTP/2 default and publishing still open |

So `dev` is not ready for `main` today: the Windows run and the owner's
remaining decisions are missing. Everything else is in place.

## E. How the merge is done

A pull request from `dev` into `main`, merged with a merge commit so `main`'s
history shows the qualified point. The pull request body lists the commit,
links each item in B and states each decision in C. No tag or release is made
by the merge itself.
