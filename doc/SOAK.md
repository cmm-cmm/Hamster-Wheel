# Soak run, Linux (2026-12-12)

One server under continuous mixed load for 60 minutes, with configuration and
certificate reloads every five minutes. The question is whether anything grows
or breaks over time: memory, descriptors, threads, worker processes, errors.
It is not a throughput comparison; the request rates below are from four
clients sharing four CPUs with the server and are only there to show that the
load was real and steady.

Raw data, one line per cycle and a summary line:
[`soak_linux_20261212.jsonl`](../benchmarks/results/soak_linux_20261212.jsonl).

## Method

`benchmarks/soak_linux.py --minutes 60 --cycle 60 --oha /root/bin/oha`

- **Binary:** release build of the phase 5 tree (`dev` at `8d69ce1` plus the
  changes in the commit that adds this file; `git describe` reported
  `8d69ce1-dirty`).
- **Host:** 4 vCPU Intel Xeon @ 2.30 GHz, Linux container, oha 1.17.0.
- **PHP:** `php/8.5/php`, the PHP 8.5.3 CLI of FrankenPHP 1.12.0 used as a
  stand-in (see `doc/BENCHMARKS.md`, 2026-12-12, "PHP worker and Laravel vs
  FrankenPHP 1.12.0"). Each worker process is about 146 MiB because of that.
- **Server:** one process. Cleartext HTTP/1.1 on 8080, TLS with HTTP/2 on
  8443 (self-signed certificate), admin on 9090. One host: `/hello` is a
  `php_worker` pool (`fixtures/php-worker/worker.php`, 4 workers, queue 64,
  `max_requests = 20000`), everything else is static from `public/`.
- **Each 60-second cycle** runs four oha clients at once:
  `h1_static` (16 keep-alive connections), `h1_churn` (4 connections, a new
  TCP connection per request), `h2_static` (2 HTTP/2 connections x 8 streams
  over TLS) and `worker` (8 connections to `/hello`).
- **Every fifth cycle** the driver sends `SIGUSR1` (configuration reload) and
  `SIGHUP` (certificate reload).
- **After each cycle** it records the server's RSS, open descriptors and
  threads, the number and total RSS of PHP worker processes, `/ready` on the
  admin listener, and per client the request count, rate, p99, non-200
  responses and errors.

oha stops each client at the end of its 60 seconds and abandons the requests
still in flight ("aborted due to deadline"). Those are counted separately as
`cut_at_deadline`, not as errors: the client cancelled them.

A `.deb` install check ran in a container on the same host during minutes 3
to 6; the dip in those cycles' rates comes from that, not from the server.

## Results

**207,213,882 requests, 0 non-200 responses, 0 client errors, 11 reloads,
clean exit (code 0) on SIGTERM.** `/ready` answered 200 after every cycle.

| Client | Requests | RPS min / median / max | p99 ms min / median / max | Cut at deadline |
|---|---:|---|---|---:|
| h1_static | 99,328,586 | 25,609 / 27,973 / 30,820 | 1.47 / 1.58 / 1.72 | 902 |
| h1_churn | 13,858,554 | 3,596 / 3,898 / 4,294 | 2.28 / 2.48 / 2.73 | 228 |
| h2_static | 71,123,008 | 18,408 / 19,933 / 22,181 | 2.05 / 2.15 / 2.39 | 934 |
| worker | 22,903,734 | 5,868 / 6,460 / 7,108 | 2.83 / 3.00 / 3.30 | 453 |

| Server | First cycle | Min | Median | Max | Last cycle |
|---|---:|---:|---:|---:|---:|
| RSS (KiB) | 12,088 | 12,088 | 13,376 | 13,700 | 13,276 |
| Open descriptors | 28 | 28 | 28 | 28 | 28 |
| Threads | 5 | 5 | 5 | 7 | 5 |
| PHP worker processes | 4 | 4 | 4 | 4 | 4 |
| PHP worker RSS total (KiB) | 584,972 | 582,796 | 584,160 | 585,744 | 584,588 |

- **Memory:** the server's RSS rose by about 1.3 MiB over the first 20
  minutes (allocator pools and TLS session state filling up) and then stayed
  between 13.2 and 13.7 MiB for the last 40; the last ten cycles' median
  (13,322 KiB) is below the peak at minute 21 (13,700 KiB). Worker RSS was flat
  (median of the first ten cycles 584,220 KiB, last ten 584,222 KiB).
- **Descriptors and threads:** 28 descriptors in every sample. Seven threads
  appeared in one sample (blocking-pool threads, which Tokio retires after
  10 seconds idle) and five otherwise.
- **Workers:** at about 380,000 worker requests per cycle and
  `max_requests = 20000`, each worker was recycled roughly every 13 seconds,
  about 1,145 recycles in the hour (22.9 million requests divided by 20,000); four workers were present in every
  sample and no worker request failed.
- **Log:** the server wrote 124 lines in the hour. The driver deleted the log
  with its temporary directory, so only the last five lines are known: three
  `failed to serve connection ... :8443: connection error` lines when the TLS
  clients were cut at their final deadline, then the two shutdown lines. The
  driver now also reports counts of each kind of line, for the next run.

## Not covered

- Windows. This run is Linux only.
- A real application. The PHP pool ran the fixture worker, not Laravel.
- Slow or hostile clients over a long period; the fuzz targets
  (`doc/FUZZING.md`) cover malformed input, not this.
- Longer than an hour, or memory pressure. A slow leak smaller than about
  1 MiB per hour would not show here.

# Soak run, Linux, every production section on (2026-12-13)

The same driver and host as above, with `--full`: the run above had none of
the sections a deployment turns on. Raw data:
[`soak_linux_20261213.jsonl`](../benchmarks/results/soak_linux_20261213.jsonl).

## Method

`benchmarks/soak_linux.py --minutes 60 --cycle 60 --oha /root/bin/oha --full --php-fpm /usr/sbin/php-fpm8.3`

- **Binary:** release build of `dev` at `74fdef7` (Merge #27), rustc 1.97.0.
- **Added to the configuration of the first run:**
  - `[server.log]` as JSON to a file, rotated at 1 MiB, 3 kept;
    `[server.access_log]` rotated at 64 MiB, 2 kept; `[server.request_id]`.
  - The static location sets `compress = ["zstd", "br", "gzip"]`,
    `compress_min_length = 64`, and two response headers (HSTS and
    `X-Content-Type-Options`). It serves a temporary site with a 16 KiB
    `page.html`, because `public/index.html` (22 bytes) is under the minimum
    and would never be compressed.
  - `php.prefork = true` on the worker pool (4 workers forked from one parent).
  - `/fpm` is a `fastcgi` location on a PHP-FPM 8.3.6 pool (`pm = static`,
    4 children, `pm.max_requests = 20000`) over a Unix socket, concurrency 8,
    running `fixtures/php-cgi/bench.php`.
- **Five clients per 60-second cycle:** the four of the first run, with
  `h1_static` now loading `/page.html` and sending
  `Accept-Encoding: gzip, br, zstd`, plus `fpm` (4 connections to `/fpm/`).
- **Before load** the driver asks for `/page.html` once per coding and records
  the `Content-Encoding` it gets back.
- Reloads every fifth cycle, and the samples after each cycle, as above.

## Result

FACT: 59 cycles in 60.2 minutes, 61,055,888 requests, no response other than
200, no client error, 11 configuration and certificate reloads, `/ready`
answered 200 after every cycle, and the server exited 0 on `SIGTERM`.

Before load, `/page.html` (16,400 bytes) came back as `zstd` (89 bytes), `br`
(76 bytes) and `gzip` (169 bytes), and uncompressed for `identity`. The page
repeats one row, so these ratios say nothing about real pages.

| Client | Requests | req/s min / median / max | p99 ms min / median / max | Cut at deadline |
|---|---:|---|---|---:|
| h1_static (compressed page) | 26,801,474 | 6,396 / 7,587 / 8,465 | 3.88 / 4.45 / 5.35 | 934 |
| h1_churn | 4,214,362 | 1,020 / 1,195 / 1,321 | 5.41 / 6.15 / 7.27 | 230 |
| h2_static | 20,727,486 | 4,854 / 5,850 / 6,611 | 5.09 / 5.94 / 7.28 | 921 |
| worker (prefork) | 5,872,575 | 1,396 / 1,661 / 1,874 | 7.81 / 8.97 / 10.97 | 464 |
| fpm (PHP-FPM, Unix socket) | 3,439,991 | 817 / 975 / 1,085 | 6.36 / 7.38 / 9.18 | 228 |

| Server | First cycle | Min | Median | Max | Last cycle |
|---|---:|---:|---:|---:|---:|
| RSS (KiB) | 18,944 | 18,012 | 19,272 | 19,884 | 18,564 |
| Open descriptors | 29 | 27 | 30 | 31 | 30 |
| Threads | 8 | 8 | 9 | 9 | 9 |
| PHP worker processes (4 + prefork parent) | 5 | 5 | 5 | 5 | 5 |
| PHP worker RSS total (KiB) | 615,420 | 614,700 | 614,740 | 615,900 | 614,740 |

- **Memory:** the server's RSS stayed between 17.6 and 19.4 MiB for the whole
  hour; the median of the last ten cycles (18,694 KiB) is below that of the
  first ten (19,128 KiB). It is about 6 MiB above the first run, which had no
  compression, logs to files, FastCGI pool or request identifiers.
- **Workers:** about 294 worker recycles (5.87 million requests at
  `max_requests = 20000`), each one a fork from the prefork parent; five
  processes in every sample and no failed worker request. The RSS total
  counts pages the forks share with the parent more than once.
- **Logs:** the access log rotated and kept exactly two old files
  (`access.jsonl.1`, `access.jsonl.2`); the server log had 125 lines and did
  not reach its 1 MiB rotation size. Of those lines, 77 are
  `failed to serve connection ... :8443: connection error` (the HTTP/2
  clients cut at their deadline at the end of each cycle, about 1.3 a cycle),
  22 reload lines, 24 certificate lines and 4 worker lines; the last two are
  the shutdown lines.
- **Rates** are lower than in the first run because five clients and a PHP-FPM
  pool now share the four CPUs and every `h1_static` response is compressed.
  They are not a throughput comparison.

## Not covered by this run

- Windows, a real application, slow or hostile clients over time, and runs
  longer than an hour, as for the first run.
- Rotation of the server log under load (it did not reach its size), and the
  redirect handler and `redirect_cleartext`, which the fixture does not use.

# Linux, 2026-12-13: the full configuration plus a proxy with a killed origin

The second run's configuration with `--proxy` added: a proxy location over two
Hamster origins with an active health check, and one origin killed and
restarted every third cycle. Raw data:
[`soak.jsonl`](../benchmarks/results/soak_proxy_20261213/soak.jsonl).

## Method

`benchmarks/soak_linux.py --minutes 60 --cycle 60 --oha /root/bin/oha --full --php-fpm /usr/sbin/php-fpm8.3 --proxy`

- **Binary:** release build of `dev` at `4a16d17` (Merge #37), rustc 1.97.0.
  The two origins run the same binary.
- **Added to the second run's configuration:** `/app` is a `proxy` location
  with `upstreams = ["http://127.0.0.1:8091", "http://127.0.0.1:8092"]`,
  `fail_timeout = 2`, and a health check on `/health` every second (timeout
  1 s, out after 2 failures, back after 2 passes). Each origin is a separate
  Hamster process serving a static site with `/app/index.html` and `/health`.
- **Six clients per 60-second cycle:** the five of the second run plus `proxy`
  (8 connections to `/app/index.html`).
- **Origin kills:** in every third cycle, 30 seconds in, the driver sends
  `SIGKILL` to the origin on 8092, waits 5 seconds, and starts it again on
  the same port.
  The proxy client's results are kept apart from the other five, with a flag
  for the cycles that killed the origin, and the proxy counters are read from
  `/metrics` after each cycle.

## Result

FACT: 59 cycles in 60.2 minutes, 59,643,071 requests. The five clients of the
second run got no response other than 200 and no client error (53,566,752
requests). The proxy client got 25 responses other than 200 out of 6,076,319,
all of them in the 19 cycles that killed an origin (0 to 3 per kill), and no
client error. 11 configuration and certificate reloads, `/ready` answered 200
after every cycle, and the server exited 0 on `SIGTERM`.

| Client | Requests | req/s min / median / max | p99 ms min / median / max | Not 200 | Cut at deadline |
|---|---:|---|---|---:|---:|
| h1_static (compressed page) | 23,902,536 | 5,654 / 6,564 / 7,953 | 4.37 / 5.01 / 5.67 | 0 | 930 |
| h1_churn | 4,006,264 | 956 / 1,106 / 1,308 | 5.87 / 6.81 / 7.58 | 0 | 233 |
| h2_static | 17,430,572 | 4,115 / 4,794 / 5,770 | 6.11 / 7.28 / 8.12 | 0 | 943 |
| worker (prefork) | 5,161,734 | 1,219 / 1,416 / 1,721 | 9.18 / 10.78 / 12.20 | 0 | 462 |
| fpm (PHP-FPM, Unix socket) | 3,065,646 | 722 / 842 / 1,024 | 7.52 / 8.80 / 10.04 | 0 | 232 |
| proxy (two origins) | 6,076,319 | 1,437 / 1,666 / 2,035 | 7.53 / 8.83 / 10.09 | 25 | 454 |

| Server | First cycle | Min | Median | Max | Last cycle |
|---|---:|---:|---:|---:|---:|
| RSS (KiB) | 20,268 | 18,928 | 20,164 | 21,292 | 19,072 |
| Open descriptors | 35 | 31 | 37 | 41 | 40 |
| Threads | 7 | 7 | 8 | 8 | 8 |
| PHP worker processes (4 + prefork parent) | 5 | 5 | 5 | 5 | 5 |
| PHP worker RSS total (KiB) | 615,580 | 615,020 | 615,080 | 615,980 | 615,080 |

Proxy counters at the end, summed over both members:
`failovers_total` 50, `connect_failures_total` 50, `upstream_failures_total`
25, `safe_retries_total` 23, `health_check_failures_total` 95,
`upstream_down` 0, `upstream_unhealthy` 0.

- **The 25 failed proxy responses** match `upstream_failures_total` (25): each
  is a request Hamster had already written to the origin when it was killed,
  so no response head came back. Hamster retries a request only when Hyper
  hands it back unsent (`safe_retries_total`, 23 here, all of which then
  succeeded), and never replays one the upstream may have started, whatever
  its method; a test in `src/proxy/tests.rs` holds that. The 50 connect
  failures each failed over to the other member, and the health check took
  the dead origin out and put it back each time (both gauges are 0 at the
  end, with the origin running again).
- **Proxy rate** during the kill cycles (median 1,691 req/s, p99 8.72 ms) is
  not below the other cycles (1,655 req/s, 8.86 ms): one origin carries the
  load for those 5 seconds without a visible drop at this load.
- **Memory:** RSS stayed between 18.5 and 20.8 MiB; the median of the last ten
  cycles (20,278 KiB) is below that of the first ten (20,880 KiB). About
  1 MiB above the second run, for the proxy's pool and its location.
- **Descriptors** moved between 31 and 41 with the proxy's idle upstream
  connections (9 at the end) and did not grow over the hour.
- **Logs:** 178 server log lines: 70 `failed to serve connection ... :8443`
  (HTTP/2 clients cut at their deadline, as in the second run), 22 reload,
  24 certificate and 4 worker lines. INFERENCE: the other 58 are the proxy's
  reports of the killed origin (a failed exchange, the health check taking it
  out, the health check putting it back, about three per kill); the driver
  keeps only the last five lines, which show these three kinds.

## Not covered by this run

- An origin that hangs instead of dying, slow upstream responses, and request
  bodies through the proxy.
- Replaying idempotent requests that an upstream may have started. nginx
  does this by default (`proxy_next_upstream error`); Hamster does not, so a
  killed origin costs the requests it had in hand.
- Everything the second run did not cover.


# Soak run, Windows, full stack plus proxy with killed origin (2026-12-14)

Native Windows counterpart to the 2026-12-13 Linux full-stack + proxy soak.
Raw per-cycle data:
[`soak_windows_20261214.jsonl`](../benchmarks/results/soak_windows_20261214.jsonl).

## Method

`python benchmarks/soak_windows.py --minutes 60 --cycle 60 --reload-every 5 --origin-kill-every 3 --output benchmarks/results/soak_windows_20261214.jsonl`

- **Binary:** MSVC release build of `dev` at `9cc8e96`, `rustc 1.98.1`, `x86_64-pc-windows-msvc`.
- **Host:** Intel Core i5-12400 (6 cores / 12 threads), 32 GiB RAM, Windows, `oha 1.17.0`.
- **PHP:** official **PHP 8.5.13 NTS x64** (`php/8.5/php.exe`, 4 persistent workers, `max_requests = 20000`, `fixtures/php-worker/worker.php`).
- **Configuration:** cleartext HTTP/1.1 + HTTPS with default HTTP/2 (`server.tls.http2 = true`) + admin listener + Windows named-pipe `[server.control]`; rotating JSON `[server.log]` (1 MiB, 3 kept), rotating `[server.access_log]` (64 MiB, 2 kept), `[server.request_id]`; static location serving a 16 KiB `page.html` with `compress = ["zstd", "br", "gzip"]` and security headers; `/app` proxy over two Hamster static origins with active `/health` check every 1 s (`fails = 2`, `passes = 2`).
- **Five clients per 60-second cycle:** `h1_static` (16 keep-alive connections to compressed `/page.html`), `h1_churn` (4 connections, `--disable-keepalive -q 80` to stay within Windows's 16,384-port / 120 s `TIME_WAIT` loopback ceiling), `h2_static` (16 concurrent HTTP/2 streams over TLS), `worker` (8 connections to `/hello`), and `proxy` (8 connections to `/app/index.html`).
- Every 5th cycle triggers `--control reload` and `--control reload-certificates` (freshly generated ECDSA certificate). Every 3rd cycle kills the second origin mid-cycle, waits 5 s, and restarts it.
- **Duration note:** stopped cleanly after **43 completed 60-second cycles (43.14 minutes)** at the owner's request because the host could not remain idle for the full 60 minutes. Graceful `--control stop` (exit code 0) and log rotation (`access.jsonl`, `.1`, `.2`) were verified in the immediately preceding 2-minute smoke run of the same script and binary (2,210,740 requests, 0 non-proxy errors, 2 reloads, 2 cert reloads, 2 origin kills, exit code 0).

## Result

FACT: 43 cycles in 43.14 minutes, **45,078,444 requests**. The four non-proxy
clients (`h1_static`, `h1_churn`, `h2_static`, `worker` — 39,506,606 requests)
had **0 non-200 responses and 0 client errors**. The `proxy` client (5,571,838
requests across 14 origin kills) had **0 client errors and 52 non-200 responses**,
matching `hamster_proxy_upstream_failures_total` (52) exactly (requests already
sent to the killed origin). 8 configuration reloads and 8 certificate reloads
succeeded via `[server.control]`, and `/ready` answered 200 after all 43 cycles.

| Client | Requests | req/s min / median / max | p99 ms min / median / max | Not 200 | Errors |
|---|---:|---|---|---:|---:|
| h1_static (compressed 16 KiB) | 14,019,662 | 4,639 / 5,580 / 5,686 | 5.13 / 5.29 / 7.67 | 0 | 0 |
| h1_churn (80 fresh TCP/s) | 206,436 | 80 / 80 / 80 | 6.87 / 7.78 / 17.65 | 0 | 0 |
| h2_static (TLS + HTTP/2) | 16,071,472 | 5,357 / 6,398 / 6,522 | 4.76 / 4.90 / 6.67 | 0 | 0 |
| worker (PHP 8.5.13 x4) | 9,209,036 | 3,144 / 3,648 / 3,708 | 4.57 / 4.69 / 6.22 | 0 | 0 |
| proxy (two origins, 14 kills) | 5,571,838 | 1,885 / 2,180 / 2,271 | 6.23 / 6.36 / 8.69 | 52 | 0 |

| Server | First cycle | Min | Median | Max | Last cycle |
|---|---:|---:|---:|---:|---:|
| Private Bytes (KiB) | 13,696 | 13,696 | 16,360 | 18,068 | 17,504 |
| Working Set (KiB) | 22,136 | 22,136 | 24,884 | 26,016 | 25,576 |
| Handles | 238 | 235 | 247 | 269 | 269 |
| Threads | 85 | 83 | 94 | 116 | 116 |
| PHP worker processes | 4 | 4 | 4 | 4 | 4 |
| PHP workers Private Bytes (KiB) | 31,304 | 31,304 | 31,352 | 31,420 | 31,348 |

Proxy counters at cycle 43: `failovers_total` 112, `connect_failures_total` 112,
`upstream_failures_total` 52, `safe_retries_total` 10,
`health_check_failures_total` 62, `upstream_down` 0, `upstream_unhealthy` 0.

- **Workers:** ~460 live worker recycles (9.21 M requests at `max_requests = 20000`),
  four PHP 8.5.13 processes present in every sample, total PHP Private Bytes
  flat (first-10 median 31,364 KiB vs last-10 median 31,350 KiB).
- **Handles & threads:** Handle count moved from 238 to 269 (+31) in exact
  1:1 lockstep with Tokio's blocking-pool thread count (85 -> 116, +31) sampled
  immediately at cycle end before Tokio's 10 s idle blocking-thread retirement;
  no socket, file, or pipe handle leak was observed.
- **Containment:** when the soak driver was terminated externally at minute 43,
  Windows's kill-on-close Job Object reclaimed all four PHP worker processes
  immediately with zero orphan processes left running.

# Soak run, Linux, HTTP/3 with the 2026-12-19 changes together (2026-12-19)

The first run with HTTP/3 under load, on one tree holding the three changes
of that day that touch the request path: FastCGI parameters without copies
(#56), the compressed-copy cache (#58) and HTTP/3 (#59), merged locally for
this run only. Raw data:
[`soak_linux_http3_20261219.jsonl`](../benchmarks/results/soak_linux_http3_20261219.jsonl).

## Method

`benchmarks/soak_linux.py --minutes 20 --cycle 60 --full --http3 --oha oha-1.17.0-http3`

- **Binary:** release build of `claude/http3` (d65f47a) merged with
  `claude/compress-cache` (58c56b2) and `claude/fastcgi-params-threads`
  (b136793); the one conflict, in `src/fastcgi.rs`, was a function signature.
- **Host:** 4 vCPU Xeon 2.10 GHz, kernel 6.18. oha 1.17.0 built with
  `--features http3`, for every client.
- **Configuration:** the `--full` stack (rotating server and access logs,
  request ids, a compressed 16 KiB page with `compress_cache` at its default
  8 MiB, PHP worker pool with `prefork`, PHP-FPM over a Unix socket) plus
  `server.tls.http3 = true`.
- **Six clients per cycle:** the five `--full` ones and `h3_static`
  (4 HTTP/3 connections to `/`). SIGUSR1 and SIGHUP every fifth cycle.
- Part of the run shared the CPUs with a fuzzer and two builds, which is why
  rates vary by about a factor of two between cycles.

## Result

FACT: 20 cycles, **29,679,961 requests, 0 non-200 responses, 0 client
errors**, 4 configuration and 4 certificate reloads, `/ready` 200 after every
cycle, exit code 0 on SIGTERM.

| Client | Requests | req/s min / max |
|---|---:|---|
| h1_static (compressed 16 KiB) | 11,574,761 | 5,483 / 12,652 |
| h1_churn | 3,552,146 | 1,710 / 3,767 |
| h2_static | 8,548,695 | 4,104 / 9,492 |
| worker (4 prefork workers) | 2,538,640 | 1,237 / 2,738 |
| h3_static | 1,980,712 | 1,005 / 2,106 |
| fpm | 1,485,007 | 721 / 1,588 |

- **Server RSS** after each cycle (KiB): 16,976, 17,336, 17,448, 17,544,
  17,672, 18,232 (x4), 18,308, 19,016 (x4), 19,076, 19,244, 19,280 (x3),
  19,292. It rose by 2.3 MiB, mostly in the first eleven minutes, and by
  0.3 MiB over the last nine.
- **Descriptors** 29-32, **threads** 8, **worker processes** 5 (four workers
  and the prefork parent) in every sample.
- **Logs:** 63 server log lines: 33 `failed to serve connection` (the
  HTTP/2 clients cut at their deadline, as in earlier runs), 8 reload,
  10 certificate and 4 worker lines. None about HTTP/3.

INFERENCE: twenty minutes is long enough to show that HTTP/3 and the
compressed-copy cache do not fail under steady mixed load, and short of what
a slow leak needs. The rise flattening after minute 11 fits caches and
allocator arenas filling (the compressed-copy cache holds one 16 KiB page in
three codings). A 60-minute run, like the earlier ones, is still to do.

# Overload, Linux (2026-12-20)

`benchmarks/overload_linux.py --seconds 10` drives one server past each of
its limits for ten seconds and checks how it fails: only the success status
and the limit's own answer, no client errors but requests oha cuts at its
deadline, 2,000 ordinary requests all served right after, and the process's
RSS, descriptors, threads and workers before and after. A fresh server per
phase, 4 vCPU host.

| Phase | Limit | Load | Answers | Client errors | Recovery | RSS before → after (KiB) |
|---|---|---|---|---|---:|---|
| `php_queue` | 2 workers, `queue_capacity = 8`, 50 ms in PHP | 64 connections | 394 × 200, 1,449,362 × 503 (p99 1.3 ms) | none | 0.08 s | 9,660 → 10,948 |
| `body_budget` | `max_body_memory = 4 MiB` | 32 connections posting 1 MiB | 146 × 201, 40,569 × 503 | none | 0.11 s | 9,352 → 34,976 |
| `connections` | `max_connections = 64` | 512 clients, a new connection per request | 505,748 × 200 (p99 7.4 ms) | none | 0.05 s | 9,288 → 13,972 |
| `slow_php` | `request_timeout = 1`, 2 workers, 3 s in PHP | 8 connections | 18 × 504, 1,245 × 503 | none | 0.38 s | 9,584 → 9,996 |

Descriptors and threads were the same before and after in every phase, and
every pool had its workers back.

## Finding, fixed: a body refusal did not say it closed the connection

The first run's `body_budget` phase had 16,271 client errors ("connection
closed before message completed") besides its 503s. A PHP worker request
refused before its body was read (the budget, a declared size over the
limit, a body timeout or an invalid body) cannot leave another request on
the connection, and Hyper closes it after the response, but the 503 did not
carry `Connection: close`. oha, like any client that pools connections, sent
its next request into the closing connection. The refusal now says
`Connection: close` (`body_admission_response` in `src/php_worker.rs`,
asserted in `the_body_budget_caps_concurrent_bodies_and_releases_every_one`),
and the same phase had no client errors.

- FACT: RSS after `body_budget` stayed higher than before (35 MiB against
  9 MiB). Five rounds of eight seconds of the same load on one server ended
  at 40.6, 45.7, 42.7, 43.2 and 45.5 MiB: it levels off rather than grows.
- INFERENCE: the allocator keeping the freed 1 MiB bodies and responses
  (up to 4 MiB admitted, four 1 MiB echoes, socket buffers) for reuse.
- Two first expectations were wrong and were changed, not the server: with
  keep-alive, the 64 admitted connections keep their slots for the whole
  run and the other 448 wait in the backlog throughout (which is what the
  limit is for), so the phase opens a new connection per request; and a
  pool whose workers are all being replaced after a timeout answers 503 at
  once instead of queueing, so `slow_php` accepts 503 and requires at least
  one 504.

# Soak run, Linux, stream ring and large bodies (2026-12-20)

`benchmarks/soak_linux.py --minutes 30 --cycle 60 --full --stream`, on the
tree of `claude/stability-checks` (dev after #71, plus the body-refusal fix
above). `--stream` is new: two more PHP pools, `/stream` (2 workers, 4
connections, 1 MiB in 16 pieces of 64 KiB through the stream ring of #68 and
#69) and `/echo` (2 workers, 4 connections, a 256 KiB POST sent back, over
the inline limit each way), next to the `--full` clients of 2026-12-13
(compressed static over HTTP/1.1, connection churn, HTTP/2, the `/hello`
pool with prefork and `max_requests`, PHP-FPM over a Unix socket), with a
configuration and certificate reload every five cycles. 4 vCPU host; the
`worker_ring` fuzz target ran beside it for the first twenty minutes. Raw
rows: `benchmarks/results/soak_stream_20261220.jsonl`.

The run was stopped by the session's 30-minute limit on background
commands a few seconds before the script's own end, so the 29 cycle lines
are recorded and the summary line (exit code, server log) is not.

| Client | Requests | req/s min / max |
|---|---:|---|
| h1_static (compressed 16 KiB) | 13,808,249 | 5,921 / 10,471 |
| h1_churn | 4,490,849 | 1,959 / 3,341 |
| h2_static | 9,964,097 | 4,284 / 7,602 |
| worker (4 prefork workers) | 2,993,681 | 1,286 / 2,262 |
| fpm | 1,773,565 | 760 / 1,337 |
| stream (1 MiB through the ring) | 1,345,131 | 580 / 1,023 |
| echo (256 KiB each way) | 848,848 | 375 / 626 |

- FACT: 29 cycles, **35,224,420 requests, 0 unexpected statuses, 0 client
  errors**, 5 configuration and 5 certificate reloads, `/ready` 200 after
  every cycle.
- FACT: server RSS after each cycle 28,852 KiB at the first, 29,928 KiB at
  the last; it rose by 0.8 MiB in the first fifteen minutes and by 0.3 MiB
  in the last fifteen. Descriptors 52-55, threads 7-9, worker processes 9
  (4 `/hello` workers and their prefork parent, 2 + 2 for the new pools) in
  every sample.
- INFERENCE: thirty minutes of the stream ring and large bodies under mixed
  load show no growth beyond what caches and allocator arenas take early,
  and no failure. The 60-minute run of the same clients follows.

# Soak run, Linux, 60 minutes on dev after #72-#74 (2026-12-20)

The 60-minute run of the 30-minute one above, on `dev` with the day's three
merges together: the real-application benchmark (#72), one write and no
`wait4` per PHP request (#73) and the stability checks with the
body-refusal fix (#74). Raw rows:
[`soak_stream60_20261220.jsonl`](../benchmarks/results/soak_stream60_20261220.jsonl).

## Method

`benchmarks/soak_linux.py --minutes 60 --cycle 60 --full --stream`, release
build of `dev` at f49ac29, 4 vCPU Xeon 2.10 GHz, kernel 6.18. Same seven
clients and the same reload every five cycles as the 30-minute run. Fuzz
targets ran on the same host for most of the hour, which is why rates vary
by up to a factor of 2.7 between cycles.

## Result

FACT: 59 cycles, **61,697,416 requests, 0 unexpected statuses, 0 client
errors**, 11 configuration and certificate reloads, `/ready` 200 after
every cycle, exit code 0 on SIGTERM, server log rotated into
`access.jsonl`, `.1` and `.2`.

| Client | Requests | req/s min / max |
|---|---:|---|
| h1_static (compressed 16 KiB) | 24,229,940 | 3,798 / 10,439 |
| h1_churn | 7,729,613 | 1,238 / 3,333 |
| h2_static | 17,442,799 | 2,787 / 7,624 |
| worker (4 prefork workers) | 5,300,536 | 844 / 2,261 |
| fpm | 3,146,220 | 497 / 1,335 |
| stream (1 MiB through the ring) | 2,345,787 | 382 / 1,018 |
| echo (256 KiB each way) | 1,502,521 | 235 / 627 |

- **Server RSS** after cycles 1, 6, 11 ... 56 (KiB): 28,248, 29,000,
  29,276, 29,368, 29,636, 29,700, 29,908, 30,160, 30,180, 30,196, 30,348,
  30,384. It rose by 1.4 MiB in the first half hour and by 0.65 MiB in the
  second.
- **PHP workers' RSS** together: 217,048 KiB after the first cycle,
  217,080 KiB after the last.
- **Descriptors** 51-55, **threads** 8-9, **worker processes** 9 in every
  sample.
- **Logs:** 157 server log lines: 103 `failed to serve connection` (the
  HTTP/2 clients cut at their deadline, as in every earlier run), 22 reload,
  24 certificate and 8 worker lines.

INFERENCE: an hour of mixed load, the stream ring and large bodies leaves no
error and no growth in descriptors, threads or workers. The main process's
RSS still rises slowly, by about 0.65 MiB in the second half hour; that is
small next to the 28 MiB baseline and fits allocator arenas, but an hour
cannot rule out a leak of a few hundred bytes a minute. A run of several
hours on a real host would.

## Not covered by this run

- HTTP/3 (`--http3`): its last soak is the 20-minute run of 2026-12-19.
- Windows: the last Windows soak is 2026-12-14.
- A real host: this is a 4 vCPU VM shared with fuzzers.

# 45-minute run with the proxy (Linux, 2026-12-22)

After 1.0, on `dev` at 881a0d7, with the proxy location added to the mixed
load: the stream ring seal of #88 had not been through a soak. Raw rows:
[`soak_proxy45_20261222.jsonl`](../benchmarks/results/soak_proxy45_20261222.jsonl).

## Method

`benchmarks/soak_linux.py --minutes 45 --full --stream --proxy`, release
build of `dev` at 881a0d7 (1.0.1), the same 4 vCPU VM, kernel 6.18,
PHP 8.3.6 with PHP-FPM 8.3 over a Unix socket. The seven clients of the runs
above plus the proxy client over two Hamster origins, one of them killed and
restarted during the run; a configuration and certificate reload every five
cycles.

## Result

FACT: 45 cycles, **53,480,291 requests, 0 unexpected statuses, 0 client
errors**; through the proxy 5,216,473 requests with 22 non-200 answers, all
in the cycles where an origin was killed (15 kills); 9 reloads; exit code 0
on SIGTERM; server log rotated into `access.jsonl`, `.1` and `.2`.

| Client | Requests |
|---|---:|
| h1_static (compressed 16 KiB) | 20,796,151 |
| h1_churn | 7,163,433 |
| h2_static | 15,110,237 |
| worker (4 prefork workers) | 4,469,863 |
| fpm | 2,656,941 |
| stream (1 MiB through the ring) | 2,031,539 |
| echo (256 KiB each way) | 1,252,127 |

- **Server RSS** after cycles 1, 7, 13 ... 43 (KiB): 29,072, 30,488,
  30,524, 30,652, 30,792, 30,824, 30,892, 30,904; 30,912 at the end. It rose
  by 1.4 MiB in the first six cycles and by 0.4 MiB over the 38 after.
- **PHP workers' RSS** together: 221,096 KiB after the first cycle and after
  the last.
- **Descriptors** 55-68 (the proxy's idle connections come and go),
  **threads** 8-9, **worker processes** 9 in every sample.
- **Logs:** 192 server log lines: 97 `failed to serve connection` (the
  HTTP/2 clients cut at their deadline), 18 reload, 20 certificate and 8
  worker lines.

`benchmarks/overload_linux.py` on the same build, all four phases passed
(raw rows: `overload_20261222.jsonl`): PHP queue full 2,528,612 `503` and
592 `200` at 64 connections, recovered in 0.08 s; body budget 59,602 `503`
and 221 `201`, recovered in 0.12 s; 512 connections all `200`; slow PHP
7,042 `503` and 28 `504`, recovered in 0.45 s.

INFERENCE: the same picture as the 60-minute run of 2026-12-20, now with the
proxy and origin restarts: no error and no growth in descriptors, threads or
workers, and RSS that grows quickly in the first minutes and then by a few
KiB a minute.

# Five hours on GitHub's runners: Linux and Windows, then Windows with kept small files (2026-12-22)

The first soaks run by `.github/workflows/soak.yml` on GitHub's shared
4-vCPU runners, where the load clients share the CPUs with the server and the
request rates are not benchmarks. Raw rows:
[`soak_linux_dev300_20261222.jsonl`](../benchmarks/results/soak_linux_dev300_20261222.jsonl),
[`soak_windows_dev300_20261222.jsonl`](../benchmarks/results/soak_windows_dev300_20261222.jsonl),
[`soak_windows_cache240_20261222.jsonl`](../benchmarks/results/soak_windows_cache240_20261222.jsonl).

## Method

- **Linux:** `dev` at 278fe71, `benchmarks/soak_linux.py --minutes 300 --full
  --stream --proxy`, Ubuntu runner, PHP 8.3 CLI and PHP-FPM from the
  distribution, oha 1.17.0.
- **Windows, dev:** `dev` at 278fe71, `benchmarks/soak_windows.py --minutes
  300`, `windows-latest` runner (AMD EPYC 9V74, 4 logical processors), the
  newest official PHP 8.5 NTS x64 zip, oha 1.17.0.
- **Windows, kept small files:** the same at bf70074 (#103, the Windows
  small-file cache, before merge), 240 minutes.

## Result

| Run | Cycles | Requests | Non-proxy errors or non-200 | Proxy non-200 | Exit |
|---|---:|---:|---:|---:|---|
| Linux, dev | 295 | 300,898,560 + 29,653,722 proxied | 0 | 160, all in kill cycles | 0 |
| Windows, dev | 296 | 173,808,173 | 60 | 595 = upstream failures | 0, but the driver exits 1 on the 60 |
| Windows, kept files | 240 | 98,662,206 | 0 | 240 = upstream failures | 0 |

- **Linux:** server RSS by sixths of the run 28.2, 28.9, 29.1, 29.2, 29.3,
  29.6 MiB; descriptors 54-69, threads 8-9, 9 worker processes and their RSS
  (350 MiB together) unchanged; 59 reloads.
- **Windows, dev:** the 60 errors are the clients' own: 14 HTTP/2 connections
  aborted (os error 10053) and 3 timeouts in cycle 6, when an origin was
  killed, then 43 HTTP/2 timeouts in cycles 158, 257 and 291. Private bytes
  by sixths 33.9, 34.6, 35.2, 35.3, 35.5, 35.6 MiB; handles 639-665; threads
  517 from the first sample to the last.
- **Windows, kept files:** no client error. Private bytes by sixths 32.5,
  33.1, 33.6, 34.0, 34.4, 34.4 MiB; handles 654-661; threads again 517
  throughout.

| Client, median per cycle | dev RPS | dev p99 ms | Kept files RPS | Kept files p99 ms |
|---|---:|---:|---:|---:|
| h1_static (16 KiB compressed page) | 429 | 180.0 | 2,362 | 13.2 |
| h2_static | 470 | 141.7 | 2,352 | 13.6 |
| h1_churn (80 new connections/s) | 80 | 158.5 | 80 | 20.7 |
| proxy | 307 | 94.7 | 930 | 16.7 |
| worker (PHP) | 8,498 | 8.2 | 1,166 | 13.4 |

FACT: on the runner, static and proxied requests went from about 140-180 ms
p99 to 13-17 ms with the small files kept, and the HTTP/2 timeouts did not
come back. The PHP worker client got fewer requests through: the clients run
flat out on four shared CPUs, and once the static and proxy clients stopped
waiting they took CPU the worker client had had to itself. #103 does not
touch the PHP worker path.

INFERENCE: the dev run's timeouts came from static requests queueing for
Tokio's blocking pool on an overloaded runner (p99 already 140-180 ms), which
the kept files take out of the path; Min's own machine on 2026-12-14 had no
error. Neither Windows run shows a leak: handles stay flat and private bytes
grow more slowly each hour (about 0.5 MiB in the last two hours of each run).
OPEN: 517 threads is Tokio's 512 blocking threads, 4 runtime threads and the
main thread, reached in the first minute of both runs, where Min's machine
had 85-116 (2026-12-14). Something holds hundreds of blocking jobs at once
even when small static files no longer use the pool; which one is not yet
found.

# Windows, four hours with the worker's stdio on named pipes (2026-12-23)

`dev` at c6ce616 (#106: a PHP worker's stdin, stdout and stderr as
overlapped named pipes on Windows, on top of #103's kept small files), the
same `soak.yml` job and runner type as the runs above,
`benchmarks/soak_windows.py --minutes 240`. Raw rows:
[`soak_windows_pipes240_20261223.jsonl`](../benchmarks/results/soak_windows_pipes240_20261223.jsonl).

FACT: 240 cycles, **127,635,649 requests, 0 non-proxy errors or non-200**;
proxy 236 non-200, equal to `hamster_proxy_upstream_failures_total`, all in
the origin-kill cycles (80 kills); 48 configuration and 48 certificate
reloads; graceful stop with exit code 0. The Linux job beside it (30 minutes,
`--full --stream --proxy`): 42,559,779 requests, 0 errors, 16 proxy non-200
in kill cycles.

| Server, Windows | Kept files only (bf70074) | Named pipes (c6ce616) |
|---|---:|---:|
| Requests in 240 minutes | 98,662,206 | 127,635,649 |
| Threads | 517 throughout | 36-38 |
| Private bytes, first and last sixth (MiB) | 32.5 / 34.4 | 9.1 / 10.1 |
| Handles | 654-661 | 150-181 |
| h1_static RPS / p99 ms (medians) | 2,362 / 13.2 | 3,203 / 9.7 |
| worker RPS / p99 ms | 1,166 / 13.4 | 1,236 / 12.0 |
| proxy RPS / p99 ms | 930 / 16.7 | 1,217 / 12.3 |

INFERENCE: the 517 threads were the blocking pool filled by the workers'
pipe I/O, as the probe on 2026-12-22 showed; with that gone the server keeps
under 40 threads and a quarter of the private memory and handles under the
same mixed load, and private bytes still grow more slowly each hour (about
0.3 MiB in the last two hours). The OPEN item of the 2026-12-22 runs is
closed.

# Before 1.2.0: a real Laravel application, and the mixed load again (2026-12-26)

1.2.0 changes how the Laravel worker runs a request
(doc/LARAVEL_WORKER_0_4.md, "The request cycle"), so this is the first soak with
a real application, and the first that checks what a request sees of others.

## Laravel

`benchmarks/soak_laravel.py` on the release branch at 3d50802, the `soak.yml`
Laravel jobs and a 4-vCPU VM. Laravel 12.78, Octane 2.28, four workers,
`APP_ENV=production`. Raw rows, one `run` name per line of the table:
[`soak_laravel_20261226.jsonl`](../benchmarks/results/soak_laravel_20261226.jsonl).

- **Load:** oha on `/login`, the welcome page, a database read, a file session
  and a 256 KiB upload, 13 connections together.
- **Checks:** four clients with cookies of their own, 60% of the visitors logged
  in, 2% of the requests made to fail. Each request reports the state it finds
  (user, session, configuration, locale, container bindings, URL root, queued
  cookies, open transactions, query log, test clock, time zone, working
  directory, log and `Context` data) and then dirties all of it.
- **Events**, one a cycle: new code and `reload-workers`, one worker killed, a
  configuration reload, nothing.

| Run | Minutes | Load requests | Checked | Wrong state | Errors | Worker RSS, first / last cycle (MiB) |
|---|---:|---:|---:|---:|---:|---|
| Linux VM, PHP 8.5.14, JIT, the same workers throughout | 25 | 4,290,577 | 1,129,852 | 0 | 0 | 342 / 345 |
| the same, JIT, `prefork`, events | 16 | 2,747,049 | 727,531 | 0 | 4 kills, 4 lost | 341 / 340 |
| the same, default settings, events | 12 | 1,731,726 | 459,759 | 0 | 3 kills, 3 lost | 238 / 240 |
| the same, OPcache, `max_requests = 3000`, events | 12 | 1,736,950 | 465,894 | 0 | 3 kills, 3 lost | 213 / 261 |
| GitHub Linux, PHP 8.3, JIT, the same workers throughout | 60 | 1,959,105 | 535,731 | 0 | 0 | 408 / 410 |
| GitHub Linux, OPcache, `prefork`, events | 60 | 2,650,008 | 724,353 | 0 | 15 kills, 13 lost | 337 / 337 |
| GitHub Linux, default settings, events | 60 | 2,775,531 | 755,690 | 0 | 15 kills, 15 lost | 376 / 377 |
| GitHub Windows, PHP 8.5.14, JIT, the same workers throughout | 60 | 4,272,107 | 1,311,852 | 0 | 0 | 150 / 150 (private) |
| GitHub Windows, default settings, events | 60 | 3,313,149 | 1,130,289 | 0 | 14 kills, 14 lost | 176 / 176 (private) |
| GitHub Windows, JIT, `max_requests = 5000`, events | 60 | 4,054,743 | 1,125,375 | 0 | 15 kills, 13 lost | 137 / 142 (private) |

- FACT: 29,530,945 load requests and 8,366,326 checked ones, no wrong state, and
  no error but the one request a killed worker held. Every reload brought the
  new code, in 0.4-0.9 s on Linux and 4-9 s on Windows, without a lost request.
- FACT: with the same workers throughout, their memory grew by 2-3 MiB for all
  four in the first minutes and then stayed; the server's own stayed at 10-12
  MiB on Linux and under 5 MiB of private bytes on Windows.
- FACT: an earlier round of 40 minutes on the VM and three of 60 on GitHub's
  Linux had no error either (14,645,225 load requests), but its check of
  logged-in visitors was at fault: the fixture set the test clock to 2001, so
  the session it saved had expired. Only the round above counts for isolation.
- **Found by it:** on Windows with OPcache on, four workers that start together
  sometimes ended one of them (`0xc0000005`). Fixed in 1.2.0: 23 of 320
  starts failed before, none of 560 after (doc/PHP_SIZING.md, "On Windows").
- Data that a request gives every view with `View::share()` is still there for
  the next one. Octane does not reset it, with its own cycle or on any server.

## Mixed load

`dev` at 4de0f65, `soak.yml`, 90 minutes each. Raw rows:
[`soak_linux_20261226.jsonl`](../benchmarks/results/soak_linux_20261226.jsonl),
[`soak_windows_20261226.jsonl`](../benchmarks/results/soak_windows_20261226.jsonl).

| Run | Requests | Non-proxy errors or non-200 | Proxy non-200 | Exit |
|---|---:|---:|---:|---|
| Linux, `--full --stream --proxy` | 121,617,162 + 11,922,331 proxied | 0 | 47, all in the 29 cycles that killed an origin | 0 |
| Windows | 36,001,401 | 0 | 87 = upstream failures, 30 kills | 0 |

- **Linux:** server RSS 27.5 MiB in the first cycle and 28.9 in the last ten;
  descriptors 55-67, 9 threads and 9 worker processes throughout.
- **Windows:** private bytes 5.3 to 9.2 MiB, most of it in the first 15 minutes,
  the shape of the four hours of 2026-12-23; handles 145-177, following the
  thread count.

Not covered: an application of any size, a database server, Redis, queues, and
days of running.
