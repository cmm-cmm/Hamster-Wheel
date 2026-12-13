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
