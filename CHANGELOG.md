# Changelog

All notable changes to **Hamster Wheel** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed
- **No log line about native sessions under Symfony**, which is built on them and sets their cookie itself.

## [1.2.2] - 2026-12-27

Stability and security fixes. **Upgrade if Hamster serves HTTPS, or if Laravel or Symfony code uses PHP's own sessions.** A 1.2.1 configuration keeps working unchanged, no setting is new, and none is needed.

### Added
- **A warning about a PHP without the security fixes of December 17, 2026**: at start and in `--validate`, for a worker pool whose PHP was built before them. A distribution's older version with the fixes built in is not reported. The documentation now asks for PHP 8.5.14, 8.4.29, 8.3.38, 8.2.37 or 8.6.1.

### Security
- **A Laravel or Symfony request leaves no PHP state behind**: a native session it opened is closed and forgotten, and the execution timer, `memory_limit`, `error_reporting`, locale, timezone, working directory, umask, multibyte encoding, libxml errors and the last error are put back, as at the end of a request under PHP-FPM. The PSR-15 adapter, which already closed the session, now does the rest too (doc/PHP_WORKER.md, "PHP's own state between requests").
- **HTTP/2 and HTTP/3 connections share a fixed amount of response memory** among their streams (doc/HTTP2.md and doc/HTTP3.md, "Limits").
- **A request body is charged to `max_body_memory` by what arrived**, not by what it announced, so clients that announce a body and do not send it no longer use the budget up (doc/CONFIGURATION.md).
- **Third-party GitHub Actions are pinned to a commit.**

### Changed
- **A full server makes room**: when `max_connections` is reached and a new connection waits, the one that has been idle the longest is closed. Before, nobody got in until an idle connection timed out (doc/CONFIGURATION.md).
- **Memory goes back to the system after a burst** on Linux, within about half a minute. Before, the server kept its highest use until it restarted.

### Fixed
- **PSR-15 applications answer over HTTP/2 and HTTP/3**: every request got a `400`, because the adapter was given the address with its scheme and host. HTTP/1.1 requests in that form had the same fault. Workers now get the path and query on every protocol; the host is where it always was.

## [1.2.1] - 2026-12-26

Stability and security fixes. **Upgrade if Hamster runs PHP workers or takes many connections at once.** A 1.2.0 configuration keeps working unchanged, no setting is new, and none is needed.

### Added
- **Small static files cost less CPU**: a file kept in memory is answered with its header fields kept as well, 18% fewer instructions per request (doc/BENCHMARKS.md).

### Security
- **PHP's input limits hold in every worker adapter**: fields past `max_input_vars` or nested deeper than `max_input_nesting_level` are dropped and the request goes on, in query strings, forms and multipart bodies alike, as under PHP-FPM. The server log names the limit once per worker.
- **A request an adapter cannot build is answered `400` or `500`** and the worker goes on.
- **A request method longer than 255 bytes gets `501`** from a PHP worker location.
- **Cookies are read as PHP reads them**: names are not decoded, the first of two cookies with one name counts, and `+` in a value stays a plus sign.
- **Release builds run with read-only access**: only the job that publishes may write to the repository and the registries.

### Fixed
- **The server uses the open files it is allowed**: it raises its own limit to the hard one on Linux, serves no more connections than fit, says at start when `max_connections` does not, and its listeners, the administrative one included, carry on when a connection cannot be accepted (doc/CONFIGURATION.md).
- **A worker that ends during a request is back within half a second, however often it happens**: only a worker that cannot start goes through the long waits. A request that finds no worker meanwhile waits for the new one instead of getting a `503` (doc/PHP_WORKER.md).
- **The OPcache report on Windows asks PHP again** when PHP ended on the OPcache memory that processes share there, as a worker does since 1.2.0; the report was left out (doc/PHP_SIZING.md).
- **No log line for each client that resets its connection**: over cleartext HTTP/1.1 each one wrote a warning.

## [1.2.0] - 2026-12-26

Faster Laravel, OPcache and JIT with one optional setting, slow requests in the log, restarts under systemd that refuse no connection, and security fixes. **Upgrade if Hamster runs as a reverse proxy**: see Security. The default stays one PHP worker, and a 1.1.1 configuration keeps working unchanged. Two answers differ, for requests or applications that break HTTP's rules: a FastCGI application that answers with a status outside 200 to 599 now gets the client a `502`, and a request to a PHP worker with a `Transfer-Encoding` other than `chunked` a `400`.

With the JIT on both sides, Laravel 12 now answers 1.46 to 1.75 times as many requests per second as FrankenPHP 1.14.1 on the same 4-vCPU host (doc/BENCHMARKS.md, 2026-12-26). Streaming 1 MiB from PHP in 64 KiB pieces stays the weakest measured case, at about 1.2 times.

### Added
- **Laravel requests take 20-30% less of PHP's time**: the Laravel worker does Octane's work around a request in one place instead of through some forty event listeners, and no longer builds every middleware twice. What is reset between requests, and in which order, is the same; a test compares both ways in 14 scenarios on Laravel 11, 12 and 13. The part that no request has a say in (the sandbox, the resets) is done while the worker waits for the next request, not while the client does. Used with Laravel 11.18-13.49 and Octane 2.21-2.28, whose code it checks at boot; other versions run as before. `HAMSTER_LARAVEL_FAST_CYCLE=0` in the pool's `env` turns it off (doc/LARAVEL_WORKER_0_4.md, "The request cycle").
- **A request goes to the worker that has just answered, also while that one cleans up** (`respond_before_cleanup`): its caches still hold the application. With one to three connections on four workers, Laravel answers 6-34% more requests per second. A cleanup that takes longer than 1 ms passes the request on to a free worker.
- **Slow PHP requests in the server log**: `slow_request_ms = 1000` under `[hosts.locations.php]` writes a line for each request answered later than that, with the time it waited for a worker and the time PHP took. Off when absent.
- **OPcache and JIT with one setting**: `HAMSTER_PHP_OPCACHE=on|jit|off`, or `opcache` under `[hosts.locations.php]`. Both are recommended and optional. PHP leaves OPcache off for command-line programs, and workers are command-line programs, so a pool on the official PHP images ran without it. `on` is OPcache alone, `jit` adds the tracing JIT with room for a framework's code (PHP's own limit of 1,024 traces is used up by one page), and both win over `php.ini`. A small Laravel application on PHP 8.5.14 answered 3-18% more requests per second with `on` and 14-31% more with `jit`. Without the setting nothing changes. Where workers share a cache (`prefork`) on a PHP without the fix for CVE-2026-150691, `jit` runs OPcache without the JIT and says why (doc/PHP_SIZING.md, "OPcache and JIT").
- **The server says whether OPcache and JIT run**: at start and in `--validate` (`php_opcache=` and `warning=` lines) each pool reports PHP's version, OPcache and JIT as PHP really runs them, and recommends OPcache when it is off and nobody chose that. It warns when a JIT turned on in `php.ini` shares its cache on a PHP without that fix. It refuses nothing. `--validate` now runs each pool's PHP for a moment to ask.
- **Restarts and crashes no longer refuse connections under systemd**: Hamster hands its TCP listeners to systemd's file descriptor store and takes them over again after a restart, so clients that connect while the new process boots its PHP workers wait and are answered. The packaged unit turns it on with `FileDescriptorStoreMax=8`; sockets from a `.socket` unit are adopted too. Nothing changes without that line, on Windows or in Docker (doc/LINUX_PACKAGING.md, "Restarts without refused connections").

### Security
- **`Proxy` request header dropped at the edge (CVE-2016-5385, httpoxy)**: `Proxy` is now stripped in Rust before routing (`src/header_names.rs`), as well as inside reverse-proxy rewriting, PHP worker request construction, and PSR-7 header mapping, so it never reaches reverse-proxy upstreams, FastCGI backends, PSR-15 apps, or custom PHP workers.
- **Reverse proxy preserves Hamster's assigned request identifier**: a client nominating the configured `[server.request_id]` header (default `X-Request-Id`) inside `Connection` can no longer strip it before the request reaches the upstream. `[server.request_id].header` now warns, at start and in `--validate`, about unusual punctuation (`_`, `.`, etc.) and server-managed headers (`Proxy`, `X-Forwarded-*`, etc.), and says what the name costs; configurations that use them still start (doc/CONFIGURATION.md).
- **Colliding unusual header spellings dropped**: when a request sends two or more unusual spellings that collapse to the same hyphenated name without sending the hyphenated form itself (such as `X_Foo-Bar` and `X-Foo_Bar`), all colliding spellings are dropped. Unique unusual names such as `api_key` remain untouched.
- **Request trailers through the reverse proxy**: the fields a client sends after a chunked body now follow the rules for request headers. Up to 1.1.1 a client could send names there that Hamster sets or removes, such as `X-Forwarded-For`, and an application that merges trailers into its headers could take them for Hamster's (doc/REVERSE_PROXY_V1.md).
- **Protocol hardening on PHP worker and FastCGI**: PHP workers now reject unsupported `Transfer-Encoding` codings (such as `gzip, chunked` or repeated `Transfer-Encoding`) with `400 Bad Request` and `Connection: close`; a FastCGI `Status:` header may only name a final status from 200 to 599, and an application that sends any other, such as `600` or `2000`, gets the client a `502`; and both FastCGI and PHP workers reject/strip `Proxy-Connection` as a hop-by-hop response header.

### Fixed
- **A server on Windows that sometimes did not start with OPcache on**: PHP processes of one user share OPcache's memory there, and one that joined while another was still setting it up ended with `0xc0000005`, and the server with it (23 of 320 starts with four workers). With the new `opcache` setting each worker now has a cache of its own, as on Linux. When a `php.ini` turns OPcache on, the first worker starts alone, and one that still ends that way is started again; the setting is the better way (doc/PHP_SIZING.md, "On Windows").
- **A `Proxy-Connection` response header from an application no longer ends in `502`**: the server refuses it from a worker, as it does `Connection`, and the PHP adapters now drop it first, as they do `Connection`.
- **`opcache.validate_timestamps=0` and `reload-workers` on Windows**: the guide said nothing extra is needed. When a `php.ini` turns OPcache on there, new workers share the running ones' cache and keep the old code, and the server has to be restarted. With the `opcache` setting, and on Linux, nothing extra is needed.

### Changed
- **Security updates are for 1.2.x** (`SECURITY.md`). Users of an older version upgrade.
- **The proxy closes a connection whose request it could not pass on**: a request with a transfer coding Hamster does not support was refused with `400` and the connection stayed open.
- **Protocol tests in CI**: HTTP/1.1 requests with an ambiguous end, and HTTP/2 conformance with h2spec (`tests/h2spec.py`).
- **hyper 1.12.0, Tokio 1.54.2, bytes 1.12.2**: among hyper's fixes, a `Connection: close` wins over a later `keep-alive`, and hop-by-hop headers survive when hyper sets one of the two. hyper stays below 1.13, which hides from the reverse proxy that an upstream sent both `Content-Length` and `Transfer-Encoding`; Hamster closes such a connection instead of reusing it.

## [1.1.1] - 2026-12-23

A security release. **Upgrade if Hamster runs as a reverse proxy in front of an application that trusts the client address, scheme or host in the `X-Forwarded-*` headers**, for example to limit logins, allow an address or write an audit log: up to 1.1.0 a client could get a value of its own past Hamster to an application that reads `_` and `-` in header names as the same. Nothing else changed since 1.1.0, and no configuration has to.

### Security
- **Header names spelled with other punctuation**: a request header that an application would read as one Hamster sets or removes, such as one with an underscore where `X-Forwarded-For` has a hyphen, is now dropped before routing, for the reverse proxy, FastCGI and PHP workers. When a request has both spellings of any other header, only the one with hyphens is passed on. Names with an underscore and no counterpart, like `api_key`, still reach the application. Affects 1.1.0 and earlier.
- **PHP workers no longer set `HTTP_PROXY` from a `Proxy` request header**, as FastCGI already did not (httpoxy, CVE-2016-5385). Corrected on 2026-12-26: this entry said that the header itself was no longer passed on. A PSR-15 application could still read it; 1.2.0 drops it.

### Changed
- **Security updates are for 1.1.x**: `SECURITY.md` still named 0.9.x. Users of an older version upgrade.

## [1.1.0] - 2026-12-23

PHP workers and memory that can be set from the environment and say what they run with, new PHP code without a restart, and a faster server on Windows. Existing configurations keep working unchanged; the default stays one worker.

### Added
- **Workers and memory from the environment**: `HAMSTER_PHP_WORKERS` and `HAMSTER_PHP_MEMORY_LIMIT` set `workers` and PHP's `memory_limit` for every PHP location (`docker run -e`), and win over the file. `workers = "auto"` gives two workers per CPU as far as memory allows, following a container's CPU and memory limits. New key `php.memory_limit`. Without any of them nothing changes: 1 worker, and PHP's own `memory_limit`, which is 128M in the official PHP images (doc/PHP_SIZING.md).
- **The server says what each PHP pool runs with**: a line at start names the worker count, the memory limit and where both came from, and it warns when `workers` was never set or when workers times `memory_limit` is more than the container or machine has. `--validate` prints the same as `php_sizing=` and `warning=` lines.
- **Load new PHP code without a restart**: SIGUSR2, or `--control reload-workers` on Windows, boots one worker on the new code and then replaces the others one at a time, prefork parent included. Laravel under load: no request lost of 5,735 (spawned) and 6,986 (`prefork`). Code that does not boot leaves the old workers serving. Do not send SIGUSR2 to 1.0.1 or earlier: it ends the server there.
- **`default = true` on one `[[hosts]]`**: that host also answers names no host has, such as the server's IP address, instead of `404 Unknown Host`. Off unless set; the example configurations in the packages and the image set it (doc/ROUTING.md).
- **Website page "PHP workers and memory"** (English and Vietnamese): the defaults, how to set both values in Docker and without it, a table by server size, how to check what runs, and what 502 and 503 mean.

### Fixed
- **A dead prefork parent could block every replacement**: when the parent of a `prefork` pool ended while more than one of its workers lived, starting the next parent waited for the old one's stderr, which those workers keep open. Worker replacement stopped until they were gone.
- **503 while the only worker was being recycled**: with `workers = 1`, requests that arrived while the worker was replaced for `max_requests`, `max_worker_age`, `max_worker_memory` or `max_idle_time` were refused. They now wait in the queue.
- **PHP failures that said only "early eof"**: the log now has the worker's exit status, PHP's message when a request needs more than `memory_limit` and how to raise it, a note when the kernel killed the worker for lack of memory, and which extension is missing when `prefork` lacks `pcntl`. A full queue and the first request for an unknown host are logged too.
- **Guides said a configuration reload loads new PHP code**: it keeps the workers and their code; see SIGUSR2 above.
- **The website's copy button covered the end of a command**: in blocks without a title it lay over the first line on narrow screens. It now has its own space.
- **The build stamp named an old tag**: release builds printed `hamster-wheel 1.0.0 (v0.9.1-145-gbfccb7f5e7ef)` because the checkout of a tag in GitHub Actions keeps the tag only as a lightweight one, which `git describe` ignores without `--tags`. `build.rs`, the release workflow, `packaging/stage.sh` and the Dockerfile's example now use `git describe --tags`, so a tagged build prints its own tag.

### Changed
- **Faster PHP workers on Windows**: a worker's stdin, stdout and stderr are now overlapped named pipes on the server's side instead of Tokio's blocking adapter over anonymous pipes, which spent a blocking-pool thread on every read and write. On a GitHub Windows runner, 4 workers serving `/hello` went from 14.1k to 25.0k requests per second at 32 connections, with 61 instead of 198 µs of server CPU per request, p99 from 7.6 to 1.7 ms, and 7 threads instead of 519. PHP sees a pipe as before; nothing to configure (doc/PHP_WORKER.md).
- **Small static files kept on Windows**: a location left at `static_io = "auto"` on a fixed local drive (or set to `inline`) now keeps small files it has read, as Linux has since 2026-12-20, and serves one again after a single attribute query of its path shows the same change time, write time, creation time, length and attributes. On a GitHub Windows runner a 22-byte GET went from 9.1k to 46.7k requests per second at 32 connections, with a sixth of the CPU per request and p99 from 5.4 to 1.5 ms. A file is kept only once it has not changed for a second; `blocking_pool` set explicitly keeps none (doc/STATIC_CONTAINMENT.md, "Kept small files").
- **Faster Laravel requests**: `laravel_worker.php` resolves Octane's own lifecycle listeners once at boot instead of letting Laravel's event dispatcher rebuild each one (reflection, container lookup) on every request; Hamster's CPU per Laravel request is 10-14% lower. Order and count of listeners are unchanged and the application's own listeners are left alone; `HAMSTER_LARAVEL_RESOLVE_LISTENERS=0` turns it off (doc/LARAVEL_WORKER_0_4.md).
- **Release builds with thin LTO and one codegen unit**: 2-13% less CPU per request on the other benchmark cells. Release builds take about twice as long to compile.
- **Laravel benchmark cells in FrankenPHP's order**: `benchmarks/frankenphp_linux.py` now runs Hamster's Laravel pool with `php.respond_before_cleanup`, the order FrankenPHP's Octane worker always uses, so both servers do the same work before the client has its answer; `--cleanup-before-response` measures Hamster's default order. The server's own default is unchanged.
- **A version is released when it reaches `main`**: the release workflow builds everything, waits for CI on the same commit, then makes the `v<version>` tag and publishes. A pushed `v*` tag still works, and a push to `main` with a version already tagged publishes nothing (doc/PACKAGING_UPGRADE_ROLLBACK.md, "Releasing").
- **CI actions on Node 24**: `actions/checkout` v7, `actions/upload-artifact` v7 and `docker/login-action` v4, which GitHub's runners were already forcing off the deprecated Node 20.

## [1.0.1] - 2026-12-22

Documentation release: the server itself is the same as 1.0.0.

### Added
- **Documentation on the website**: 13 pages in English and Vietnamese (https://hamsterwheel.konexforge.com/docs/), from a first page on screen to PHP, HTTPS, Docker and operations. The site is generated from `website/` by `python website/build.py`, and CI checks that `site/` matches.

### Fixed
- **Wrong `root` for `/build` in the guides**: `hamster.reference.toml` and the Windows, Linux and Docker guides paired `path = "/build"` with `root = ".../public/build"`. A static location looks up the whole URL path under `root`, so those files answered 404; the examples now use `.../public`.
- **Docker guide**: published ports match the listener ports (needed by the HTTPS redirect and HTTP/3), the health check runs in `bash`, `opcache` is no longer installed a second time, and PHP-FPM has a fixed address, since `fastcgi.servers` takes no host names.

## [1.0.0] - 2026-12-21

First stable release. It carries every change listed under 0.10.0 below, which was prepared but never tagged, and from now on keeps the configuration schema, command line, control commands, admin endpoints, metric names and log records stable within 1.x (doc/PACKAGING_UPGRADE_ROLLBACK.md, "Compatibility"). HTTP/3 stays opt-in.

### Added
- **The 1.x compatibility promise**: each operator- and application-facing surface is now Stable or Unstable (doc/PACKAGING_UPGRADE_ROLLBACK.md, "Compatibility"). Stable means an existing valid use keeps working with the same meaning until 2.0; new keys, fields, metrics or commands may be added. The PHP worker wire protocol and the Linux worker descriptors stay Unstable under the one-build rule. `cargo test` now fails when a configuration key listed in `doc/stable_1_0/config_keys.txt` disappears or changes type, or a metric name or label key listed in `doc/stable_1_0/metrics.txt` is no longer rendered.

### Fixed
- **A PHP worker could stop the whole server through its stream ring (Linux)**: the ring file a worker shares with Hamster (`HAMSTER_RING_FD`) could be shrunk with `ftruncate` by the worker, and Hamster's next read of a chunk in it then raised `SIGBUS` and ended the process, every pool and connection with it. The file is now sealed against shrinking and growing before the worker starts (doc/PHP_WORKER.md, "Stream ring"). Found in the 1.0 review; came with the stream ring in 0.10.0, which was never tagged.

## [0.10.0] - 2026-12-20

Prepared on `main` but never tagged or published; these changes reach users in 1.0.0.

Streamed PHP responses, HTTP/3 (opt-in), compressed static copies, the stream ring and shared body file for PHP workers on Linux, fewer system calls per PHP request, `--version` and `--help`, and the 1.0 readiness checklist.

### Added
- **`--version` and `--help`**: `hamster-wheel --version` (`-V`) prints the version and build, `--help` (`-h`) the options, both exit 0; `--config PATH` may now also follow `--validate` or `--control COMMAND` (doc/CONFIGURATION.md). A listener that cannot be bound now says which: `cannot listen on 127.0.0.1:8080 (server.listen): Address already in use` instead of `server I/O: Address already in use`.
- **Stability checks for the stream ring and overload**: a seventh fuzz target, `worker_ring`, drives a PHP worker's stream ring through any claims and releases (1,080,698 inputs, no finding); `benchmarks/overload_linux.py` drives a server past its PHP queue, body budget, connection limit and request timeout and checks how it fails; `soak_linux.py --stream` adds the stream ring and 256 KiB bodies to the soak (30 minutes, 35.2 million requests, no error; then 60 minutes on `dev`, 61.7 million requests, no error; doc/FUZZING.md, doc/SOAK.md).
- **Real application pages in the comparison benchmark**: `benchmarks/frankenphp_linux.py` gains an `app` group (with `--laravel`; `benchmarks/laravel_app.py` adds a 20-row SQLite read, a file session per client connection and a 256 KiB upload to the app) and a `symfony` group (`--symfony APP`, Symfony Demo's blog index and a blog post through `symfony_worker.php`), both against Apache with and without OPcache. Hamster 1.7-5.5 times Apache with OPcache, 10-63 times without (doc/BENCHMARKS.md, 2026-12-20).
- **Laravel cells against Apache with mod_php**: `benchmarks/frankenphp_linux.py --apache` now also serves the Laravel group (the application's own `.htaccess`, once without OPcache as XAMPP ships and once with it), loads the distribution's mod_php extensions without OPcache in every Apache cell (`--apache-php-conf-d`), and `--skip-frankenphp` leaves FrankenPHP out. Laravel, same PHP 8.3 on both sides: Hamster 4.1-5.8 times Apache with OPcache, 50-69 times without (doc/BENCHMARKS.md, 2026-12-20).
- **Apache with mod_php in the comparison benchmark**: `benchmarks/frankenphp_linux.py --apache PATH` adds the traditional PHP setup as another arm, configured as a basic XAMPP install is (prefork MPM, mod_php, Apache's default process and keep-alive settings, no OPcache), for the static, worker, stream and classic groups; its worker and stream cells run the same routes as a plain per-request script (doc/BENCHMARKS.md, 2026-12-20).
- **`benchmarks/frankenphp_linux.py --pin`**: runs every server process on one half of the CPUs and oha on the other, so the client's own CPU does not decide a server's rate on a small host; rows record the split (doc/BENCHMARKS.md, 2026-12-20).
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
- **One system call fewer per PHP worker request**: the check that a worker is still alive before a request is written no longer calls `waitpid`; it reads the readiness of the worker's pidfd that the reactor already holds (Linux). On four workers at four connections the server made about 5.7 system calls a request instead of 6.8 (strace); throughput on the 4-vCPU host is within run-to-run noise. A frame written in parts (a request body over 64 KiB, `CANCEL`, `SHUTDOWN`) goes out as one vectored write (doc/PHP_WORKER.md).
- **PHP workers copy streamed chunks straight into the ring where FFI is available**: `protocol.php` maps the stream ring with FFI and copies each chunk with `FFI::memcpy` instead of `write(2)`, which locked and unlocked every 4 KiB page of it. No setting needed in the CLI (default `ffi.enable=preload`); without FFI the worker writes the ring's file as before, and `HAMSTER_RING_FFI=0` turns it off. A 1 MiB stream in 16 pieces of 64 KiB, four workers, C16: 4,595 to 5,203 RPS shared, 3,038 to 3,644 with the server on two vCPUs (doc/PHP_WORKER.md, doc/BENCHMARKS.md, 2026-12-20).
- **Stream ring for PHP workers on Linux**: a spawned worker gets a second in-memory file (`HAMSTER_RING_FD`, 4 MiB) that Hamster maps; streamed chunks of 32 KiB or more are written there and announced with `STREAM_CHUNK_SHARED`, and the client is sent the mapped bytes without a copy through the server. A 1 MiB stream in 16 pieces of 64 KiB: 2,245 to 4,838 RPS, 1,217 to 560 µs of CPU per request; 1.18x FrankenPHP with shared CPUs, 0.95x pinned (doc/BENCHMARKS.md, doc/PHP_WORKER.md, 2026-12-20).
- **Streamed PHP chunks that are already waiting go out in one write**: a streamed worker body joins the chunks already in its channel (up to 256 KiB, never waiting for the next) into one frame. A 1 MiB body in 16 pieces of 64 KiB, four workers, C16: 1,913 to 2,337 RPS with 15% less CPU; SSE unchanged (doc/BENCHMARKS.md, 2026-12-20).
- **Small PHP worker frames back on a pipe, large payloads on a socket (Linux)**: a spawned worker's stdout is a pipe again, and the socket pair becomes a second descriptor (`HAMSTER_BULK_FD`, descriptor 4) for the payloads of frames of 32 KiB or more, announced on stdout by a length prefix with its top bit set. Small frames were dearer through a socket: SSE with 20 events, four workers, C16 20,098 to 23,599 RPS and C64 19,910 to 22,228, with 10-15% less CPU per request; 1 MiB and 4 MiB responses, 64 KiB stream pieces, uploads and small responses within noise of the socket (doc/BENCHMARKS.md, 2026-12-20). The bundled protocol does it by itself; a worker that ignores descriptor 4 writes everything to stdout.

- **Small static files kept per location (Linux)**: an inline static location keeps the files of at most 64 KiB it has read whole (8 MiB or 4,096 files per location, per configuration generation) and serves one again after a single `stat` of its request path shows the same device, inode, length and change time; anything else takes the full open-and-check path. A 22-byte file at C32 went from 18.1 to 12.9 µs of CPU per request and from 125,695 to 141,798 RPS; against RoadRunner 3.5.0 that cell is 1.49-1.51x (doc/BENCHMARKS.md, doc/STATIC_CONTAINMENT.md, 2026-12-20).
- **PHP worker responses over a Unix socket on Linux**: a spawned worker's stdout is now one end of a socket pair instead of a pipe (stdin stays a 256 KiB pipe). Four workers, C16: 1 MiB responses 2,292 to 3,095 RPS with 26% less CPU per request; small responses unchanged at one connection, within noise to 5% lower at C32 (doc/BENCHMARKS.md, 2026-12-19). No change for PHP scripts, Windows or prefork pools.
- **FastCGI requests without per-request allocations for their parameters**: the CGI parameters are written straight into the one preamble buffer (borrowed values, addresses and ports formatted on the stack, `HTTP_*` names converted in place), a cached script resolution is shared instead of cloned, and a response head that arrives in one record is parsed as a view of it. Server instructions per request fell 23% and allocations from 42 to 13; the parameter block is byte for byte what it was. When `server.threads` is absent, the processes of FastCGI servers on a loopback address or a Unix socket (`concurrency` per server) now count against the default like PHP workers do. Linux A/B: `fcgi_hello` C4 16,259 to 20,610 RPS, `fcgi_json` C16 25,017 to 28,144; classic `json` C16 against FrankenPHP 1.14.1 from 1.51-1.57x to 1.84-2.00x (doc/BENCHMARKS.md, 2026-12-19).
- **PHP worker headers without copies**: request headers are encoded into the worker frame straight from the parsed request, and response header values share the frame's buffer. On a browser page request with eight response headers the server's user-space instructions fell 24% and its allocations from 65 to 16 per request (doc/BENCHMARKS.md, 2026-12-14). The wire format is unchanged.
- **Large static files stream inline on Linux**: when a static location's `static_io` runs inline (the default `auto` on a local Linux filesystem), files above 64 KiB are now read on the connection thread instead of one blocking-pool hand-off per 128 KiB. Linux release A/B: 65 KiB C32 38,149 to 88,910 RPS, 1 MiB C32 4,757 to 8,998 RPS (doc/BENCHMARKS.md, 2026-12-14). `blocking_pool` and Windows defaults are unchanged.
- **Larger PHP worker stdin pipe on Linux**: the worker's stdin is grown to 256 KiB like its stdout, so a 1 MiB request body takes about 6 writes instead of 19. POST 1 MiB at four workers, C16: 2,109 to 2,544 RPS, 17% less server CPU (doc/BENCHMARKS.md, 2026-12-14).

### Fixed
- **Fuzz harness: a marker the request carried itself was reported as an escaped file**: a redirect with `keep_path` echoes the request path, so an input holding the marker string got it back in `Location`. A marker is now only checked for inputs that do not carry it (doc/FUZZING.md).
- **A PHP request refused before its body was read now closes the connection cleanly**: the 503 of the body memory budget, and the 413, 408 and 400 for a body over the limit, too slow or invalid, carry `Connection: close`. Hyper closed those connections anyway, but a client that pools connections sent its next request into the close and got a connection error instead of the answer (doc/SOAK.md, "Overload").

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

[1.2.2]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v1.2.1...v1.2.2
[1.2.1]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v1.1.1...v1.2.0
[1.1.1]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v0.9.1...v1.0.0
[0.9.1]: https://github.com/cmm-cmm/Hamster-Wheel/compare/v0.3.1...v0.9.1
[0.9.0]: https://github.com/cmm-cmm/Hamster-Wheel/releases/tag/v0.9.1
