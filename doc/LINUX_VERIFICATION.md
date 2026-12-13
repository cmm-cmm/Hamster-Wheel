# Linux Verification (2026-10-18)

What was verified on native Linux, on the `dev-linux` branch at `ece1391`, and
what was not. The Windows record (`doc/AI_HANDOFF.md`, *Verified Platform*)
is unchanged; nothing here is evidence about Windows.

## Environment

| | |
|---|---|
| Host | Cloud container, 4 vCPU Intel Xeon @ 2.10 GHz, 16 GiB, no swap |
| OS | Ubuntu 24.04.5 LTS, Linux 6.18 |
| Toolchain | rustc / cargo 1.97.0, target `x86_64-unknown-linux-gnu` |
| PHP | 8.5.11 NTS 64-bit, CLI and CGI, built from the `php-8.5.11` tag of `php/php-src` into `/opt/php-8.5` (`doc/LOCAL_TEST_APPLICATIONS.md`); tag signature not verified |
| PHP modules | the extensions the tests use are compiled in: curl, fileinfo, intl, mbstring, openssl, pdo_sqlite, sodium, sqlite3, zip, plus OPcache |
| Runtime layout | `php/8.5/php` and `php/8.5/php-cgi` are symlinks to `/opt/php-8.5/bin` (git-ignored) |
| Applications | `www/pms-scratch` from `prepare_scratch_app.sh` (Laravel 12, Octane 2, built on 8.5); `www/php-apps` from `prepare_php_apps.sh --prefer-source --no-dev` with `COMPOSER_ALLOW_SUPERUSER=1` |
| Load client | `oha` 1.16.0 on the same host |

The host's network policy blocks `cdn.jsdelivr.net`, `api.iconify.design`,
`download.dokuwiki.org`, GitHub archive downloads and the PHP and Ubuntu PPA
package mirrors. That decides which application tests can run (below) and is
why PHP was built from source.

## Functional result

```
cargo fmt --all -- --check                                  clean
cargo clippy --all-targets --all-features -- -D warnings    clean
cargo test                                                  262 passed, 0 failed
cargo bench --no-run --features profiling                   all 11 benches link
cargo test --no-fail-fast -- --ignored                      108 passed, 5 failed
```

| Ignored suite | Result | Note |
|---|---|---|
| `php_worker` | 63 / 63 | includes the eleven Laravel/Octane tests against `www/pms-scratch` |
| `timeout_probe` | 10 / 10 | CPU and memory from `/proc` |
| `php_cgi` | 8 / 10 | all fixture tests pass; DokuWiki and FlatPress need blocked downloads |
| `php_applications` | 7 / 10 | Slim, native, PSR-7, HttpFoundation pass; the three Symfony Demo page tests need importmap vendor assets from `cdn.jsdelivr.net` |

The five failures are workspace failures, not server failures: each needs an
application the network policy keeps from being built. They are not claimed
as passing.

A release binary was also driven by hand, outside the test harness:

- **Running and recovering, on PHP 8.5:**
  - six persistent workers; static 200;
  - a 2 s `request_timeout` answered 504 at 2.005 s;
  - a worker crash answered 502, then the slot respawned;
  - 3,000 POSTs at 64-way concurrency all answered 201.
- **Rejecting bad requests, on the earlier PHP 8.3 host:**
  - three path traversal forms got 403;
  - an unknown host got 404;
  - a missing Host, `Content-Length` with `Transfer-Encoding`, and a garbage request line each got 400;
  - an oversized body got 413.
- **Worker kill and observability, on PHP 8.3:**
  - a worker killed with `kill -9` had its request requeued, and the slot respawned after the 100 ms backoff;
  - `/health`, `/ready` and `/metrics` and the JSON Lines access log matched the traffic.
- **Shutdown:** SIGINT drained and exited. After both SIGINT and SIGTERM, no PHP process remained.

## What `dev-linux` changed to get there

Each item is a separate commit with its reason; see the PR for `dev-linux`.

- Windows-only code gated with `#[cfg(windows)]` so clippy and the bench link
  gate pass off Windows.
- Tests and benches find `php/8.5/php` and `php/8.5/php-cgi` off Windows
  (`tests/support`).
- The crash and kill helpers use `kill` and `/proc`. The Linux kill waits
  until the process has stopped, as `taskkill /F` does.
- The proxy backpressure test allows for Linux loopback receive-buffer
  autotuning, which goes up to 32 MiB.
- php-cgi tests pass `output_buffering=0`, because Ubuntu's `php.ini` sets it
  to 4096.
- Bash workspace builders for both application sets:
  `prepare_scratch_app.sh` and `prepare_php_apps.sh`.
- **`TCP_NODELAY` on accepted connections, a product fix.**
  - The bug: static file responses on keep-alive connections took 44 ms each,
    a delayed-ACK period, because Nagle held the body behind the head.
  - Before: 23 RPS at C1 and 831 at C32. After: 3,261 and 11,562.
  - The regression test is
    `answers_sequential_keep_alive_requests_without_delayed_ack_stalls`.
  - The A/B is in `doc/BENCHMARKS.md`, *Downstream TCP_NODELAY*.

## Performance

`doc/BENCHMARKS.md` holds two Linux entries:

- *Downstream TCP_NODELAY*: the before/after A/B for the fix above.
- *Linux release baseline, `ece1391`*: every cell, three runs each.

Medians from the baseline:

| Path | C1 | Higher concurrency |
|---|---|---|
| `not_found` (no I/O) | 18,774 RPS, p50 0.048 ms | 110,920 RPS at C32 |
| Static 22 B file | 3,521 RPS, p50 0.258 ms | 12,181 RPS at C32 |
| Persistent PHP worker, hello/JSON | 6,408-7,847 RPS, p50 0.12-0.13 ms | 19,083 at C4 and 31,082 at C32, both with 4 workers |
| FastCGI, 4 php-cgi children | 2,439 RPS, p50 0.365 ms | 11,985 RPS at C16 |

Memory:

- Hamster held 5.6-9.6 MiB RSS across all cells.
- Each persistent PHP worker held about 27 MiB RSS.
- In the soak runs (300,000 static requests and 600,000 PHP requests, both at
  C32), every response was 200. Hamster grew by 2.0 MiB and 0.5 MiB
  respectively, and PHP RSS did not change.

These numbers come from a 4-vCPU cloud host that also runs the load client.
They describe this host; they are not a capacity claim, and they are not
comparable with the Windows rows in `doc/BENCHMARKS.md`.

## Known gaps on Linux

- **SIGTERM: closed (handler `96aa0b1`, verified on Linux 12/12/2026).**
  - SIGINT and SIGTERM both start the graceful drain, the lifecycle log
    records `draining` with `trigger` `sigterm`, and the process exits 0.
    SIGUSR1 publishes an edited configuration; SIGHUP reloads certificates.
  - `tests/unix_signals.rs` runs the built binary and sends the signals with
    `kill`. Its ignored PHP case holds a 1.5 s `/delay` request across
    SIGTERM and gets the full 200 before the process exits.
  - systemd, a non-root service user and `KillMode`: closed (12/12/2026), see
    `doc/LINUX_PACKAGING.md`. The shipped unit uses `KillMode=mixed`; the
    default `control-group` cut an in-flight PHP request with 502 on stop.
  - SIGHUP without TLS used to end the process with no drain (its handler
    was installed only for TLS). Fixed 12/12/2026; regression test
    `sighup_without_tls_leaves_the_server_running`.
- **Workers die with a killed server: closed (12/12/2026).** This used to be
  the gap beside the Windows Job Object: a `kill -9` of Hamster left a busy
  worker running until its request ended (now measured, no longer
  inferred). Each worker is started with `PR_SET_PDEATHSIG` = SIGKILL; test
  `sigkill_takes_a_busy_php_worker_with_the_server`.
- **Static files: closed on Linux (12/12/2026).**
  - They cost 268 µs of Hamster CPU per request at C1 when this page was
    written, because `resolve_file` made four `tokio::fs` round trips
    (metadata, canonicalize, open, metadata) and then streamed the body
    through a fifth.
  - Linux now resolves, validates and reads a small file in one blocking
    task, as Windows does. Interleaved A/B on one host (`doc/BENCHMARKS.md`,
    *Linux static — one blocking task*): C1 4,410 to 10,834 RPS and 227 to
    88 µs per request; C32 14,909 to 61,490 RPS and 154 to 41 µs.
- **Static containment: opened descriptor on Linux (12/12/2026).** The final
  location of the opened descriptor (`/proc/self/fd/N`) is what is checked, and
  that descriptor is served. Other Unix targets still use the pathname model
  (`src/static_files.rs`, `doc/SECURITY_REVIEW_0_9.md`).
- **The control endpoint is Windows-only.** `server.control` is a named pipe
  and is refused off Windows by design.
- **The checked-in `hamster.toml` names `php.exe`.** On Linux, run a local
  copy with `executable = "php/8.5/php"`.

## Not verified

- The effect of `TCP_NODELAY` on Windows.
- systemd on a real host or VM; it was verified in a privileged container
  (`doc/LINUX_PACKAGING.md`).
- Other distributions, distribution PHP packages (all PHP here was built from
  source), aarch64, and musl.
- TLS and reverse-proxy performance on Linux. Their functional tests pass;
  neither path was benchmarked.
- Symfony Demo pages, DokuWiki and FlatPress, which need blocked downloads.

## Reproducing

```sh
# PHP 8.5 and symlinks: doc/LOCAL_TEST_APPLICATIONS.md
fixtures/php-worker/pms/prepare_scratch_app.sh
COMPOSER_ALLOW_SUPERUSER=1 fixtures/php-apps/prepare_php_apps.sh --prefer-source --no-dev
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo bench --no-run --features profiling
HAMSTER_LARAVEL_TEST_PATH="$PWD/www/pms-scratch" HAMSTER_PHP_APPS="$PWD/www/php-apps" \
    cargo test --no-fail-fast -- --ignored --test-threads=1
cargo build --release && cargo install oha
benchmarks/linux_http.py                     # all cells, three runs each
benchmarks/linux_http.py --bin a --bin b static   # interleaved A/B of two builds
```

## Ignored suites on 12/12/2026 (phase 4)

With `php/8.5/php` pointing at Ubuntu's PHP 8.3.6 CLI and
`HAMSTER_LARAVEL_TEST_PATH` at `www/pms-scratch`: `php_worker` 63 / 63 and
`unix_signals` 2 / 2.

With `php/8.5/php` pointing at the FrankenPHP 1.12.0 `php-cli` stand-in
used for the 12/12 benchmarks, `respawn_after_idle_crash_restores_target`
fails: the request after the worker is killed gets 502 instead of being
redispatched. It fails the same way on `dev` before phase 4 and passes with
distribution PHP, so it is recorded as a property of that stand-in, not of the
server. Why that binary differs was not investigated.

`protocol_php_decoder_passes_adversarial_checks` expected 18 checks after
phase 3b added a 19th (HTTP version code 3); the expected count is corrected.


## Ignored suites on 13/12/2026 (dev `325a27e`)

Same host. With `php/8.5/php` pointing at Ubuntu's PHP 8.3.6 CLI and
`HAMSTER_LARAVEL_TEST_PATH` at `www/pms-scratch`:

```sh
cargo test --lib --test php_worker --test unix_signals -- --ignored --test-threads=4
HAMSTER_PHP_FPM=/usr/sbin/php-fpm8.3 cargo test --test php_cgi php_ -- --ignored
```

| Suite | Result | Covers since 12/12 |
| --- | --- | --- |
| library, ignored | 10 / 10 | prefork parent and children, socket directories, kill handling |
| `php_worker` | 78 / 78 | large and streamed responses, prefork, respond before cleanup, pool faults, Laravel/Octane |
| `unix_signals` | 2 / 2 | reload and stop by signal |
| `php_cgi` with PHP-FPM 8.3.6 | 25 / 25 | FastCGI over TCP and over a Unix socket |

The default `cargo test` run on the same commit: 381 passed, 0 failed.
These are the suites `doc/RELEASE_CRITERIA.md` section A names for Linux; the
Windows suites were not run (no Windows host).
