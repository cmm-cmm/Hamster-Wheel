# Performance Baselines

These results are local development baselines, not cross-server performance claims. Milestone 0.0.1 is immutable and must not be retroactively changed or reinterpreted to improve later comparisons.

## Methodology

- Windows `x86_64-pc-windows-msvc` release build
- Loopback HTTP/1.1 request to `GET /`
- .NET `HttpClient`, response body fully consumed
- 1,000 warm-up requests
- 500,000 measured requests at concurrency 32
- 12 logical processors
- Server CPU is process CPU normalized against elapsed time and logical processor count

## Results

| Metric | 0.0.1 HTTP | 0.0.2 Static | Delta |
|---|---:|---:|---:|
| RPS | 119,284 | 5,962 | -95.0% |
| P50 | 0.249 ms | 5.326 ms | +2,039.0% |
| P95 | 0.413 ms | 5.904 ms | +1,329.5% |
| P99 | 0.670 ms | 6.700 ms | +900.0% |
| Normalized CPU | 29.8% | 21.6% | -8.2 pp |
| CPU time | 15.000 s | 217.156 s | +1,347.7% |
| CPU/request | 30.000 us | 434.312 us | +1,347.7% |
| Working set | 6.8 MiB | 8.9 MiB | +30.9% |
| Peak working set | 7.5 MiB | 9.8 MiB | +30.7% |

The 0.0.2 path intentionally performs filesystem metadata lookup, canonicalization, and an asynchronous file read for every request. It has no cache or OS-specific fast path. Lower normalized CPU does not mean less total work: the static run took 83.862 seconds versus 4.192 seconds and consumed substantially more CPU time per request.

## 0.0.2 Static Performance Investigation

This investigation does not replace either historical baseline above. It used the same release target, loopback HTTP/1.1 endpoint, static file, .NET client, 1,000 warm-up requests, 500,000 measured GET requests, concurrency 32, keep-alive, and machine. Important results use the median of three runs rather than the best run.

### Static Pipeline Breakdown

The profiling-only Cargo bench runs in an optimized bench profile and is excluded from the default production build. Each value is the median of three trials against a warm OS file cache.

| Stage | Median wall time/op | Increment from previous stage |
|---|---:|---:|
| A. Constant response construction | 0.127 us | reference only |
| B. Percent-decode + normalize | 0.127 us | pipeline start |
| C. B + join/precomputed-root validation | 0.840 us | 0.713 us |
| D. C + candidate metadata | 24.559 us | 23.719 us |
| E. D + target canonicalization/root containment | 64.071 us | 39.512 us |
| F. E + final metadata + HEAD response, no body read | 89.921 us | 25.850 us |
| G. Full static GET | 151.770 us | 61.849 us |

Decode/normalize contributes less than 0.1% of the sequential full-GET wall time. Filesystem work dominates: first metadata about 15.6%, target canonicalization about 26.0%, final metadata/HEAD response about 17.0%, and read/allocation/GET response about 40.8%. These are cumulative-stage differences, not syscall-level CPU measurements.

The canonical document root was already computed once in `server::serve` before the accept loop and stored in `Arc<PathBuf>`. It was never a per-request operation, so no “Precomputed Canonical Root” result was invented. The target remains canonicalized per request because that check rejects symlink and junction escapes.

### Observed Bottleneck

The main cost is filesystem work executed through Tokio's blocking pool, not URI parsing. On Windows, Tokio 1.53.1 sends `metadata`, `canonicalize`, and `read` through `spawn_blocking`. A regular GET performs candidate metadata, target canonicalization, final metadata, then `std::fs::read`; the latter opens the file, queries handle metadata to preallocate, allocates one `Vec<u8>`, and reads the body. `Bytes::from(Vec<u8>)` transfers ownership without copying the payload.

The micro-profile full GET is about 0.152 ms sequentially, while network P50 is 4.633 ms at concurrency 32. The gap suggests blocking-pool/filesystem scheduling and concurrent queueing are material, but this investigation did not directly instrument queue time.

### Changes Made

- Added a feature-gated, dependency-free A-G micro-profiler and a reproducible .NET load driver. Neither affects the default hot path.
- Changed HEAD to use the length from the final metadata result and construct an empty body. HEAD no longer calls `tokio::fs::read` or allocates the file-sized body buffer.
- Expanded path and reparse-point security tests. GET behavior, target canonicalization, root containment, and response payload were not weakened.

### Benchmark Before/After

| Metric | Historical 0.0.2 (one run) | Investigation runs | Investigation median | Observed delta |
|---|---:|---:|---:|---:|
| RPS | 5,962 | 6,743 / 6,742 / 6,898 | 6,743 | +13.1% |
| P50 | 5.326 ms | 4.633 / 4.678 / 4.564 ms | 4.633 ms | -13.0% |
| P95 | 5.904 ms | 5.606 / 5.473 / 5.343 ms | 5.473 ms | -7.3% |
| P99 | 6.700 ms | 6.319 / 5.856 / 5.925 ms | 5.925 ms | -11.6% |
| Working set | 8.9 MiB | 9.1 / 9.7 / 9.2 MiB | 9.2 MiB | +3.4% |
| Peak working set | 9.8 MiB | 9.3 / 10.0 / 9.5 MiB | 9.5 MiB | -3.1% |

Throughput ranged from 6,742 to 6,898 RPS (2.3% max-min range relative to the median). P50, P95, and P99 ranges were 2.5%, 4.8%, and 7.8%. The GET code path was not optimized by the HEAD change, so the difference from the single historical run must not be attributed to that change.

### CPU Metric Validation

The investigation takes the process CPU snapshot after warm-up and reports independently:

- Median process CPU time: 219.203 seconds
- Median wall time: 74.153 seconds
- Effective cores: `219.203 / 74.153 = 2.956`
- Normalized utilization: `2.956 / 12 = 24.6%`
- CPU time/request: `219.203 s / 500,000 = 438.406 us`

Wall-clock latency/request and process CPU time/request are different quantities. Historical CPU deltas took their initial CPU snapshot before warm-up, so they include the 1,000 warm-up requests. Those historical numbers remain unchanged, but they are not used as exact CPU before/after evidence.

### Security and Memory Impact

Tests cover `..`, `%2e%2e`, encoded slash, encoded and raw backslash, raw and encoded NUL, Windows colon/drive syntax, ADS, valid nested files, index files, GET, HEAD, unsupported methods, missing files, and keep-alive. Windows symlink and junction escape tests both created real reparse points on the investigation machine and confirmed `403 Forbidden`.

No security check was removed. The TOCTOU window between target canonicalization and the later open/read remains. Median working memory was 9.2 MiB and peak was 9.5 MiB; no cache or persistent file buffer was introduced.

### Open Questions

- How much of the network/micro-profile gap is Tokio blocking-pool queue time at concurrency 32?
- Can one opened file handle provide final-path containment, metadata, and body read while preserving Windows symlink/junction semantics and reducing TOCTOU exposure?
- How do cold OS cache, larger files, and concurrency levels change the breakdown?

### Rejected Optimizations

This investigation did not add RAM or metadata caches, mmap, TransmitFile, sendfile, a custom buffer pool/allocator, or remove target canonicalization. It also did not begin router or runtime-config work.

### Recommended Next Step

Before changing production code, measure blocking-pool queue time across a concurrency sweep (1, 2, 4, 8, 16, 32) while keeping the same security pipeline. If queueing remains dominant, evaluate a separate open-once, handle-based proof of concept that derives containment and metadata from the opened handle; require symlink/junction and TOCTOU-focused tests before considering it for production.

## Static Concurrency Investigation

This section is additive. It does not replace or modify the historical 0.0.1, 0.0.2, or prior investigation results.

### Methodology

- Windows `x86_64-pc-windows-msvc` release build, same machine and `public/index.html`
- Loopback HTTP/1.1 with keep-alive and the same .NET `HttpClient`
- Concurrency 1, 2, 4, 8, 16, 32, and 64
- 1,000 warm-up requests, then 100,000 measured requests per run
- Three fresh server processes per concurrency; tables report per-metric medians, not the best run
- CPU snapshot taken after warm-up; process CPU and wall time measured over the same 100,000 requests

The request count is lower than the 500,000-request historical baseline to keep the full 21-run matrix practical. Comparisons inside this matrix use the same count and policy. They do not rewrite the historical baseline.

### Concurrency Matrix

| Concurrency | RPS | P50 | P95 | P99 | Wall | Process CPU | Effective cores | CPU/request | Working set | Peak |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 3,716 | 0.250 ms | 0.399 ms | 0.554 ms | 26.908 s | 25.281 s | 0.940 | 252.812 us | 5.8 MiB | 5.8 MiB |
| 2 | 6,099 | 0.312 ms | 0.458 ms | 0.593 ms | 16.397 s | 28.938 s | 1.765 | 289.375 us | 6.3 MiB | 6.3 MiB |
| 4 | 7,464 | 0.523 ms | 0.705 ms | 0.845 ms | 13.397 s | 35.734 s | 2.667 | 357.344 us | 7.0 MiB | 7.0 MiB |
| 8 | 6,661 | 1.175 ms | 1.482 ms | 1.690 ms | 15.012 s | 43.266 s | 2.882 | 432.656 us | 7.4 MiB | 7.4 MiB |
| 16 | 6,361 | 2.485 ms | 2.963 ms | 3.397 ms | 15.720 s | 45.781 s | 2.912 | 457.812 us | 7.9 MiB | 8.0 MiB |
| 32 | 6,077 | 5.203 ms | 6.083 ms | 6.949 ms | 16.455 s | 48.031 s | 2.919 | 480.312 us | 9.3 MiB | 9.6 MiB |
| 64 | 6,507 | 9.782 ms | 10.756 ms | 11.506 ms | 15.369 s | 48.734 s | 3.171 | 487.344 us | 11.7 MiB | 12.0 MiB |

The complete recorded C32 batch is shown above. An earlier independent C32 repeat had a 6,541 RPS median, demonstrating material between-batch noise; it was not substituted into the matrix. The peak observed matrix throughput remains C4.

### Variance

| Concurrency | RPS max-min / median | P99 max-min / median |
|---:|---:|---:|
| 1 | 1.3% | 1.1% |
| 2 | 0.4% | 2.2% |
| 4 | 1.5% | 2.1% |
| 8 | 8.3% | 22.1% |
| 16 | 9.0% | 14.6% |
| 32 | 5.1% | 1.9% |
| 64 | 6.8% | 15.1% |

Variance rises after C4, consistent with a contended workload. This limits the precision of small differences inside the C8-C64 throughput plateau.

### Blocking Queue Observations

Profiling-only wrappers timestamp submission immediately before `spawn_blocking`, closure start/end on the blocking thread, and observation immediately after `await`. Thus:

- `queue_wait = closure_start - submitted`
- `filesystem_execution = closure_end - closure_start`
- `completion = await_observed - closure_end`
- `total_fs_stage_time = await_observed - submitted`

A no-op `spawn_blocking` control isolates queue/wake and completion/rescheduling overhead:

| Concurrency | Queue P50 | Completion P50 | Total P50 | Total P99 |
|---:|---:|---:|---:|---:|
| 1 | 5.6 us | 8.0 us | 13.7 us | 26.3 us |
| 2 | 3.3 us | 2.0 us | 6.1 us | 30.2 us |
| 4 | 1.7 us | 2.3 us | 5.0 us | 77.6 us |
| 8 | 1.9 us | 4.6 us | 7.6 us | 165.7 us |
| 16 | 2.3 us | 8.1 us | 11.8 us | 419.5 us |
| 32 | 2.4 us | 22.8 us | 26.4 us | 653.6 us |
| 64 | 2.3 us | 57.7 us | 62.1 us | 964.4 us |

Median queue wait does not grow with concurrency. Tail scheduling and async completion overhead do grow from C8 onward, but their medians remain far below the filesystem execution times.

Tokio 1.53.1 defaults to 512 maximum blocking threads and a 10-second idle-thread keep-alive. It queues a blocking task, wakes an idle thread or creates one below the cap, and applies no queue backpressure. With at most 64 request pipelines each awaiting one blocking operation at a time, this experiment stays well below the 512-thread cap. There is no evidence of hard `max_blocking_threads` saturation.

### Filesystem Stage Timings

Median execution time inside the blocking closure:

| Concurrency | Metadata candidate | Canonicalize target | Metadata canonical | Read file |
|---:|---:|---:|---:|---:|
| 1 | 14.9 us | 33.1 us | 13.5 us | 27.4 us |
| 2 | 24.1 us | 51.7 us | 23.5 us | 44.5 us |
| 4 | 70.8 us | 129.2 us | 69.3 us | 125.8 us |
| 8 | 187.0 us | 293.3 us | 189.1 us | 322.6 us |
| 16 | 450.6 us | 558.7 us | 448.6 us | 591.9 us |
| 32 | 983.7 us | 1,109.1 us | 978.9 us | 1,140.3 us |
| 64 | 2,085.4 us | 2,190.0 us | 2,074.6 us | 2,229.5 us |

All four filesystem operations slow sharply under concurrency. Canonicalization and read are most expensive at low concurrency, but by C32-C64 every filesystem operation is around 1-2.2 ms. That convergence points to shared Windows filesystem/kernel contention rather than one isolated parsing or allocation hotspot.

The complete four-operation pipeline shows the same scaling shape as HTTP latency:

| Concurrency | Pipeline P50 | Pipeline P95 | Pipeline P99 |
|---:|---:|---:|---:|
| 1 | 0.161 ms | 0.253 ms | 0.435 ms |
| 2 | 0.207 ms | 0.296 ms | 0.562 ms |
| 4 | 0.460 ms | 0.628 ms | 0.893 ms |
| 8 | 1.079 ms | 1.425 ms | 1.625 ms |
| 16 | 2.171 ms | 2.627 ms | 2.911 ms |
| 32 | 4.400 ms | 5.260 ms | 5.719 ms |
| 64 | 8.772 ms | 9.640 ms | 10.046 ms |

### Saturation Point, CPU, and Latency Scaling

Throughput scales from C1 to C4, reaching 7,464 RPS. From C4 to C8, throughput falls 10.8% while HTTP P50 rises 124.7%, CPU/request rises 21.1%, and effective CPU use rises only from 2.667 to 2.882 cores. Beyond C8, throughput remains roughly 6,000-6,500 RPS while latency approximately doubles whenever concurrency doubles.

Normalized process CPU is only 22.2% of 12 logical processors at C4 and remains around 24-26% through C64. Latency therefore increases before total CPU saturation. The practical saturation point is C4-C8. Evidence attributes it primarily to increased duration/contention inside Windows filesystem operations, with growing blocking-task completion/tail scheduling overhead as a secondary factor—not to URI normalization, a full CPU, or the blocking pool's thread cap.

### Measurement Limitations

- Tokio does not expose per-operation internal queue timestamps through the stable filesystem API. The wrapper uses the same `spawn_blocking + std::fs` shape but is not an internal Tokio queue probe. `queue_wait` includes enqueue, thread wake/create, and OS scheduling until closure entry.
- `completion` includes blocking-result handoff and async task rescheduling. `Instant` calls add small profiling overhead.
- The profiler uses one long-lived runtime and ascending concurrency, so blocking threads remain warm and may carry order effects.
- The tiny file is hot in the OS cache. Results do not represent cold cache, large files, or physical disk throughput.
- Client and server share one machine. Client work and Windows background activity contribute to run variance.
- Client-side HTTP latency contains networking and .NET scheduling in addition to server time.
- The matrix uses 100,000 requests per run, while historical baselines used 500,000; only within-matrix comparisons are exact.

### Security and Production Impact

Instrumentation and the no-op control compile only with the `profiling` feature. The default production static handler, traversal checks, encoded separator/backslash/NUL/ADS rejection, target canonicalization, root containment, and symlink/junction behavior were not changed. No runtime blocking-pool configuration was changed.

### Recommended Next Experiment

Do not tune `max_blocking_threads`: the measured concurrency is far below its cap and median queue wait is not the bottleneck. Next, run an investigation-only comparison of the same filesystem sequence on a fixed set of dedicated threads versus `spawn_blocking`, ideally with Windows ETW/WPA filesystem and context-switch traces at C4 and C8. This would separate Windows filesystem/API contention from Tokio handoff costs before considering any architectural change. No router, cache, or production open-once path should be implemented from the current evidence.

## 0.0.2-P3 Windows Filesystem Investigation

This section is additive. It does not replace the 0.0.1 or 0.0.2 baselines, and
none of these profiling-only results is a production benchmark.

### Methodology

- Windows 11 Pro build 26200, Intel Core i5-12400 (6 cores/12 logical
  processors), 32 GiB RAM, and a SATA SSD document root; Balanced power plan
- Rust 1.98.1, release `x86_64-pc-windows-msvc`, Tokio 1.53.1
- One 22-byte warm-cache file, or 4/16 equal-size copies selected round-robin
- 1,000 warm-up and 10,000 measured pipelines per trial, three trials; each
  reported value is the per-field median, never the best run
- The no-op handoff control was repeated with 500,000 operations so
  `GetProcessTimes` exceeded its observed 15.625 ms quantization
- CPU seconds are kernel plus user process time over the same measured window;
  effective cores are CPU/wall, and CPU/request is CPU seconds/request

The profiler timestamps submit, blocking-thread entry/exit, and observation
after `await`. Full current sequence uses four separate handoffs for both
executors, preserving `metadata(candidate) -> canonicalize ->
metadata(canonical) -> read`. HTTP parsing and network transport are excluded.

### Dedicated Threads vs `spawn_blocking`

Full-sequence pipeline throughput (pipelines/s):

| Request concurrency | Tokio | Dedicated 1 | Dedicated 2 | Dedicated 4 | Dedicated 8 |
|---:|---:|---:|---:|---:|---:|
| 1 | 5,155 | 5,169 | 4,793 | 4,831 | 4,672 |
| 4 | 7,966 | 9,751 | 10,990 | 8,140 | 8,658 |
| 8 | 7,203 | 9,918 | 11,176 | 7,964 | 7,382 |
| 16 | 7,222 | 9,904 | 10,955 | 8,136 | 7,530 |
| 32 | 7,013 | 9,864 | 11,711 | 8,156 | 7,561 |

The two-worker result is not accepted production tuning. It is evidence that
limiting simultaneous filesystem work helps. At C4, the focused repeat's
median summed queue/execution/total times were 23/420/483 us for Tokio versus
137/159/334 us with two
workers. At C32 they were 26/4,443/4,535 us versus 2,502/154/2,711 us. The fixed
pool deliberately converts kernel contention into visible queueing.

RPS max-min ranges for the focused paired batches were:

| Concurrency | Tokio range | Dedicated-2 range |
|---:|---:|---:|
| 1 | 1.1% | 4.9% |
| 4 | 10.8% | 1.0% |
| 8 | 1.6% | 3.0% |
| 16 | 2.6% | 4.6% |
| 32 | 4.5% | 1.2% |

The configurations were rerun rather than selecting a favorable trial.

The 500,000-operation no-op control isolates handoff and wake/resume cost:

| Concurrency | Tokio P50/P99 | Dedicated-2 P50/P99 | Tokio CPU/op |
|---:|---:|---:|---:|
| 1 | 14.5 / 31.4 us | 1.4 / 19.1 us | 19.688 us |
| 4 | 5.1 / 101.4 us | 2.0 / 9.5 us | 19.094 us |
| 8 | 7.0 / 183.6 us | 3.2 / 11.7 us | 18.281 us |
| 16 | 9.1 / 327.1 us | 6.4 / 16.1 us | 18.250 us |
| 32 | 27.5 / 677.2 us | 12.9 / 38.6 us | 20.812 us |

Tokio handoff is measurable and its tail grows, but its median is much smaller
than the full filesystem pipeline. The control observed 3, 50, 76, 228, and
325 distinct Tokio blocking thread IDs over the C1-C32 trials. These are
distinct threads used over time, not simultaneous active-thread counts; the
long-lived runtime and Tokio's ten-second idle retention amplify this number.

### Same File vs Multiple Files

Tokio full-sequence throughput, changing only candidate selection:

| Concurrency | Same file | 4 files, one dir | 16 files, one dir | 16 split dirs |
|---:|---:|---:|---:|---:|
| 1 | 5,108 | 4,729 | 4,539 | 4,241 |
| 4 | 9,234 | 14,882 | 12,639 | 10,180 |
| 8 | 7,554 | 20,128 | 17,445 | 13,539 |
| 16 repeat | 6,917 | 23,841 | 34,008 | 36,095 |
| 32 repeat | 6,724 | 19,844 | 20,864 | 21,816 |

Spreading requests across files produced a large, repeatable advantage over
one hot path: at C16 the repeat was 3.45x for four files and 4.92x for sixteen.
Directory placement is inconclusive: split directories were slower at C4/C8
but slightly faster in the C16 repeat. At C16 the within-batch RPS ranges were
9.7%, 1.3%, 13.4%, and 6.1%; an earlier C16 batch also differed materially.
This order/batch sensitivity prevents a stronger cache-manager or directory
lookup claim, while the same-file contention conclusion remains robust. The
C32 16-file same-directory RPS range was 28.0%, so its exact advantage should
not be over-interpreted.

### Filesystem Operation Scaling

Median execution inside the Tokio blocking closure, in microseconds:

| Operation | C1 | C4 | C8 | C16 | C32 | C32/C1 |
|---|---:|---:|---:|---:|---:|---:|
| Metadata only | 15.0 | 69.6 | 183.8 | 389.8 | 802.9 | 53.5x |
| Canonicalize only | 38.1 | 125.4 | 331.7 | 676.0 | 1,508.6 | 39.6x |
| Metadata + canonicalize | 58.2 | 193.4 | 505.3 | 1,035.6 | 2,249.4 | 38.6x |
| Read only | 35.8 | 131.4 | 337.5 | 759.4 | 1,380.8 | 38.6x |

Corresponding queue P50 stayed near 5-8 us for every single-operation case
(13 us for the two-operation case). Thus the large execution increase happens
after entry into the blocking closure. Metadata has the largest relative
slowdown; canonicalize and read have the highest absolute C32 cost. C32 RPS
ranges in the repeat were 1.8-14.1%; canonicalize P99 was especially noisy, so
P50 and the common cross-operation trend carry more weight than one tail run.

### CPU and Scheduling

| Concurrency | Tokio effective cores | Tokio CPU/request | Dedicated-2 cores | Dedicated-2 CPU/request |
|---:|---:|---:|---:|---:|
| 1 | 1.095 | 210.938 us | 1.131 | 235.938 us |
| 4 | 2.763 | 346.875 us | 2.131 | 192.188 us |
| 8 | 2.718 | 379.688 us | 2.253 | 200.000 us |
| 16 | 2.573 | 356.250 us | 2.191 | 200.000 us |
| 32 | 2.871 | 409.375 us | 2.104 | 179.688 us |

Neither path saturates the 12 logical processors. Tokio's no-op control proves
handoff/completion overhead and thread churn exist, especially in the tail.
However, the full-path gap is dominated by reduced time inside filesystem
calls, not the roughly 3-15 us P50 no-op handoff difference. Application-level
timestamps cannot supply context-switch counts, ready time, wait reasons, or
core migration; those require ETW.

### Windows ETW/WPA Status

WPR 10.0.26100 and WPA are installed on the investigation machine, and WPR
exposes GeneralProfile, CPU, DiskIO, and FileIO profiles. No ETL stack analysis
was treated as evidence in this run. `Doc/WINDOWS_STATIC_PROFILING.md` gives
exact C4/C8 capture commands and WPA views for CPU sampling, precise scheduling,
File I/O, Disk I/O, ready/wait time, context switches, and thread migration.
ETW benchmark numbers must remain separate because tracing adds overhead.

### Open-Once Feasibility and Security

Rust `std::fs::File` can read and query metadata from one handle, but the Rust
standard library does not expose the final path resolved by an opened Windows
handle. A credible design therefore needs Windows handle APIs such as
`GetFinalPathNameByHandleW`, explicit reparse-point semantics, and tests against
symlink/junction swaps. It could reduce operations and narrow the current
canonicalize-to-open TOCTOU window, but it is not yet proven security-equivalent.
No workaround or open-once PoC was implemented.

All new code is behind the `profiling` feature. Production path normalization,
encoded separator/backslash/NUL/colon/ADS rejection, target canonicalization,
root containment, symlink/junction protection, and Tokio runtime configuration
were not changed.

### Root Cause Update and Recommendation

**Conclusion B: Windows filesystem contention is the primary bottleneck.**
Tokio handoff is a measurable secondary cost, not the dominant one. The best
next experiment is an ETW/WPA C4-versus-C8 capture followed by a design review
of handle-based final-path validation. Do not implement production open-once,
cache, runtime thread tuning, or router work until that evidence exists.

## 0.0.3 Routing Baseline

This section is additive. Historical 0.0.1 and 0.0.2 values and all static
performance-investigation conclusions above remain unchanged. In particular,
Windows filesystem contention remains the primary static bottleneck,
`spawn_blocking` overhead remains secondary, and static throughput still peaks
at low concurrency. Milestone 0.0.3 did not optimize the static implementation.

### Architecture and Methodology

The immutable startup-built path is `HostRouter -> LocationRouter -> Handler`.
Two exact host aliases (`localhost` and `127.0.0.1`) share one location table.
`/api` selects a simple 404 placeholder and `/` selects the unchanged static
handler. No dependency was added.

A-D used a profiling-only MSVC release microbenchmark: 2,000,000 operations per
trial and three trials, reporting per-field medians and max-min wall-time range.
Headers and routing tables were created outside the timed loop. CPU time is
kernel plus user process time from `GetProcessTimes`; its 15.625 ms observed
resolution corresponds to 7.8125 ns/operation at this sample size.

E used the normal production binary, loopback HTTP/1.1, keep-alive, the same
22-byte `public/index.html`, and the .NET client. C4 used 1,000 warm-up plus
100,000 measured requests to compare with the concurrency investigation. C32
used 1,000 warm-up plus 500,000 measured requests to match the historical
static methodology. Both used three fresh server runs and per-field medians.

### Routing Layer Cost

| Case | Measured work | Wall median | Process CPU median | Wall range |
|---|---|---:|---:|---:|
| A | Constant response construction | 105.099 ns | 109.375 ns | 5.6% |
| B | HostRouter only | 38.485 ns | 39.062 ns | 18.0% |
| C | HostRouter + LocationRouter | 42.579 ns | 39.062 ns | 8.7% |
| D | Router + simple handler response | 152.149 ns | 148.438 ns | 1.4% |

B and C are standalone lookup totals, not values added to A. Location lookup
adds about 4.094 ns over host lookup. Comparing D with A, routing adds about
47.050 ns wall and 39.063 ns process CPU per request. The CPU clock cannot
resolve the smaller B-to-C delta, so equal CPU medians do not mean zero cost.

### Router + Static Handler

| C | Requests | RPS | P50 | P95 | P99 | CPU time | Effective cores | CPU/request | WS/Peak | RPS/P99 range |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 4 | 100,000 | 7,337 | 0.536 ms | 0.689 ms | 0.791 ms | 36.812 s | 2.712 | 368.125 us | 6.8/6.8 MiB | 0.6%/1.4% |
| 32 | 500,000 | 6,291 | 4.895 ms | 5.918 ms | 7.199 ms | 230.672 s | 2.902 | 461.344 us | 9.2/9.5 MiB | 10.2%/18.2% |

At C4, versus the 0.0.2 concurrency matrix, RPS changed -1.7%, P50 +2.5%,
P99 -6.4%, and CPU/request +3.0%. At C32, versus the 500,000-request static
performance-investigation median, RPS changed -6.7%, P50 +5.7%, P99 +21.5%,
and CPU/request +5.2%. The C32 batch is noisy and prior investigations already
showed material between-batch filesystem variance. Relative to the immutable
historical 0.0.2 single run, current C32 RPS is +5.5%, P50 -8.1%, P95 +0.2%,
and P99 +7.4%.

The micro-profiled ~47 ns routing cost is far too small to explain multi-ms
static latency or the C32 variance. There is no evidence that routing displaced
the established filesystem bottleneck, but the observed C32 tail regression is
recorded rather than hidden.

### Routing Semantics and Production Impact

- Exactly one Host header is required. DNS hostname matching is exact and
  ASCII case-insensitive; an optional valid `u16` port is ignored for lookup.
- Missing, duplicate, malformed, or out-of-range-port Host values return 400.
  Unknown configured hosts return 404. Wildcards are not supported.
- Locations use longest path-segment prefix: `/api` matches `/api/users` but
  not `/apix`. Prefixes are normalized, deduplicated, and sorted once.
- Runtime data is immutable behind `Arc`; lookup performs no config parsing,
  table rebuilding, hostname allocation, or global mutex acquisition.
- Static path normalization, target canonicalization, root containment, and
  traversal/symlink/junction protections were not changed.

The design is documented in `Doc/ROUTING.md`. Router micro-instrumentation is
compiled only with the `profiling` feature and is absent from normal builds.

### Recommendation

Keep the vector-based router and current handler enum for this milestone. Its
measured overhead is not significant enough to justify `matchit`, hashing, or a
custom tree. Do not begin 0.0.4 automatically; the next milestone should first
define its configuration semantics and an independent benchmark plan.

## 0.0.4 Configuration Baseline

This section is additive. It does not alter the immutable 0.0.1 HTTP baseline,
the 0.0.2 correctness baseline, any static investigation, or the 0.0.3 routing
results. Windows filesystem contention remains the main static bottleneck,
Tokio handoff remains secondary, and no production static code was optimized.

### Methodology

The profiling-only MSVC release benchmark separates in-memory TOML parsing,
semantic validation/normalization, router compilation, and total file loading.
The total uses the real `load_file` path, including config-path canonicalization
and file read. Each field is the median of three trials; total range is max-min
divided by the median. Synthetic configurations have one alias per host, four
locations per host, and exactly one static root. The static root is canonicalized
during every compile trial so startup filesystem validation remains represented.
The reproducible command is
`cargo bench --target x86_64-pc-windows-msvc --bench configuration --features profiling`.

The hot-path comparison performs 2,000,000 router-plus-simple-handler operations
per trial over three trials. Case A constructs the 0.0.3 router directly. Case B
loads the same host/location/handler graph through `RawConfig -> RuntimeConfig`
before timing. Headers, TOML, validation, path resolution, and router construction
are all outside the request loop.

### Startup Compile Timings

| Size | Hosts / locations | Parse median | Validation median | Router compile median | Total median | Total range |
|---|---:|---:|---:|---:|---:|---:|
| Small | 2 / 8 | 17.0 us | 6.0 us | 48.1 us | 144.3 us | 3,581.6% |
| Medium | 50 / 200 | 345.9 us | 70.7 us | 114.7 us | 615.1 us | 799.3% |
| Large synthetic | 500 / 2,000 | 3,640.2 us | 756.8 us | 1,039.4 us | 5,958.3 us | 11.6% |

Total samples were 121.8/144.3/5,290.1 us, 587.8/615.1/5,504.3 us, and
5,576.2/5,958.3/6,265.4 us respectively. Stages are timed with independently
prepared inputs, so their medians are diagnostic components and are not expected
to sum exactly to the independently measured total. Small and medium each had a
single roughly 5 ms file-load outlier; three samples are too few to attribute it
to cache, scanning, or background activity. The median is reported rather than
discarding that run. Even the 500-host synthetic median remains about 6 ms and
needs no optimization at this milestone.

### Routing Hot-Path Comparison

| Case | Wall samples | Wall median | CPU samples | CPU median | Wall range |
|---|---:|---:|---:|---:|---:|
| A. 0.0.3 Router + Simple Handler | 154.798 / 155.534 / 157.912 ns | 155.534 ns | 132.812 / 148.438 / 156.250 ns | 148.438 ns | 2.0% |
| B. RuntimeConfig compiled router + Simple Handler | 148.222 / 154.240 / 156.478 ns | 154.240 ns | 140.625 / 148.438 / 156.250 ns | 148.438 ns | 5.4% |

The -1.294 ns wall difference is inside the observed variance and CPU medians
are equal. Windows process CPU time advances in approximately 15.625 ms
steps here, equal to 7.8125 ns per operation at this iteration count. The result
therefore shows no measurable configuration-induced request-path regression and
does not claim that the compiled path is faster. Production extracts the same
immutable `Arc<HostRouter>` once before entering the accept loop.

### Memory and Scope

No reliable isolated working-set delta was recorded: allocator and process
startup noise would dominate these short in-process trials. Runtime storage is
linear in configured host names, aliases, and locations. TOML input and raw and
validated representations are dropped after compilation; only the immutable
socket address and compiled router graph remain reachable from
`Arc<RuntimeConfig>`.

No `ArcSwap`, reload/watch path, wildcard/regex routing, config framework, or
static optimization was added. Re-run the startup benchmark only if real-world
configuration sizes or a future reload requirement make compile latency
material; retain the current vector routers and handler enum meanwhile.

## 0.1.0 PHP Worker Prototype

This is an architectural baseline for one serialized persistent PHP process,
not a production-throughput claim. Historical HTTP, static, investigation,
routing, and configuration results above are unchanged. The run used the
locally supplied PHP 8.5.10 CLI NTS (`php/8.5/php.exe`, VS 17/VC++ 2022 x64;
excluded from Git), the
MSVC release server, loopback HTTP/1.1 keep-alive, one client connection, 100
warm-up requests, and 1,000 measured requests. Each result is the median of
three runs; ranges include every run. Reproduce with:

```powershell
cargo build --release --target x86_64-pc-windows-msvc
./benchmarks/php_worker.ps1 -Runs 3 -Requests 1000 -WarmupRequests 100
```

### Cold and Warm Behavior

| Scenario | READY/bootstrap median (range) | First request median (range) | Warm P50 median (range) |
|---|---:|---:|---:|
| PHP Hello World | 33.758 ms (32.777-39.740) | 11.646 ms (6.235-15.693) | 15.191 ms (15.153-15.194) |
| PHP small JSON | 31.119 ms (31.004-33.602) | 9.931 ms (8.229-12.137) | 15.171 ms (15.159-15.198) |

READY/bootstrap is measured inside Hamster Wheel from process spawn through the
validated READY frame. The first-request measurement also includes creation of
the benchmark client's first HTTP connection and is therefore not pure PHP
execution time. The separate listener probe was approximately 506-518 ms but is
dominated by the PowerShell synchronous connection probe and is not used as the
worker bootstrap metric.

### Warm Request Baseline

| Scenario | RPS | P50 | P95 | P99 | Wall/run | RPS range | P99 range |
|---|---:|---:|---:|---:|---:|---:|---:|
| Simple not-found handler | 9,371 | 0.102 ms | 0.169 ms | 0.231 ms | 0.107 s | 8,721-10,042 | 0.201-0.239 ms |
| PHP Hello World | 66 | 15.191 ms | 15.756 ms | 16.076 ms | 15.227 s | 65.65-65.77 | 16.036-16.163 ms |
| PHP small JSON | 66 | 15.171 ms | 15.765 ms | 16.077 ms | 15.215 s | 65.69-65.74 | 16.069-16.087 ms |

The simple result is a control for this sequential .NET client, not a
replacement for the immutable 0.0.1 baseline. Hello and JSON are effectively
identical. With one mutex-serialized worker, the approximately 15 ms warm
latency bounds throughput near 66 RPS. Process CPU is much smaller than wall
time, so the prototype is predominantly waiting on the synchronous request/
response IPC path rather than saturating CPU. This observation does not isolate
which Windows pipe wakeup or scheduling component owns that wait.

### CPU and Memory

| Scenario | Hamster CPU/request | PHP CPU/request | Combined CPU/request | Hamster WS/peak | PHP WS/peak |
|---|---:|---:|---:|---:|---:|
| Simple not-found handler | 46.875 us | 0 | 46.875 us | 6.4/6.4 MiB | n/a |
| PHP Hello World | 203.125 us | 78.125 us | 375.000 us | 6.9/6.9 MiB | 16.6/16.6 MiB |
| PHP small JSON | 406.250 us | 187.500 us | 593.750 us | 6.9/6.9 MiB | 16.7/16.7 MiB |

CPU/request uses each process's `TotalProcessorTime` delta divided by 1,000
completed requests. Windows CPU accounting advances in coarse increments at
this short sample size, so per-process and combined medians are computed
independently and may not add exactly. The three-run combined ranges were
250.000-500.000 us for Hello and 484.375-703.125 us for JSON. Working set and
peak are process-specific snapshots after the measured run.

### Acceptance and Scope

The PHP 8.5 NTS fixture passed 100 sequential HTTP requests with one PID,
`bootstrap = 1`, and request counters 1 through 100. GET/POST, URI/query,
repeated headers, binary and 256 KiB bodies, custom status/header, keep-alive,
serialized concurrent requests, startup failures, malformed/truncated frames,
timeouts, worker exit, and ready/used shutdown paths were verified. The fixture
linted with `php -l`.

The protocol buffers whole messages, limits request bodies to 1 MiB, and has no
streaming, state reset, health probe, respawn, or pool. Persistent state can leak
between requests. No FastCGI, PHP-FPM, Laravel, shell command, automatic PATH
lookup, static optimization, router replacement, or production pooling was
introduced. A future milestone should first profile the Windows pipe round-trip
and define state-reset semantics before choosing a worker-pool design.

## 0.1.1 Windows PHP Worker IPC Investigation

This additive investigation does not replace the immutable 0.1.0 baseline and
does not modify production architecture or protocol. It used the same local PHP
8.5.10 CLI NTS, an optimized MSVC profiling bench, concurrency one, and three
runs per reported field. The direct child-process suites exclude HTTP, Hyper,
router, application bootstrap, and the production worker mutex. Parent and
child CPU values use separate `GetProcessTimes` snapshots over the same window.

### End-to-End Timeline

The default timeline uses a real production-format request/response. Rust and
PHP clocks provide durations only within their own process; absolute timestamps
are never subtracted across clock domains.

| Stage | Default pipe P50 | Profiling `pipe.blocking` P50 |
|---|---:|---:|
| Rust request encode (T0-T1) | 2.5 us | 0.8 us |
| Rust write + flush completion (T1-T2) | 57.0 us | 40.6 us |
| Combined transfer/wakeup residual | 14,976.0 us | 16.6 us |
| PHP decode (T3-T4) | 23.9 us | 5.4 us |
| PHP fixture handler (T4-T5) | 1.3 us | 0.2 us |
| PHP response encode (T5-T6) | 10.4 us | 2.1 us |
| PHP write + flush (T6-T7) | 17.9 us | 1.7 us |
| Rust decode + validation (T8-T9) | 2.8 us | 0.4 us |
| Total transaction P50 | 15,136.8 us | 67.9 us |

The residual is `Rust T2-T8 - PHP T3-T7`. It combines both transfer directions,
pipe polling/wakeup, and task resumption; the protocol has no synchronized
one-way marker with which to split Rust-to-PHP from PHP-to-Rust safely. PHP
diagnostics travel on stderr after stdout completion and never enter protocol
stdout.

### Pipe Round-Trip Payload Matrix

Minimal child loops read one length-prefixed frame and echo it without HTTP
metadata or application logic. The table reports three-run medians using the
current Rust split-prefix/payload write shape.

| Payload | Rust child P50 | Rust RPS | PHP child P50 | PHP RPS |
|---:|---:|---:|---:|---:|
| 0 B | 39.4 us | 24,969 | 15,128.3 us | 69.6 |
| 16 B | 58.8 us | 16,524 | 15,159.1 us | 66.1 |
| 128 B | 72.6 us | 13,433 | 15,147.2 us | 67.3 |
| 1 KiB | 49.2 us | 18,306 | 15,123.5 us | 65.7 |
| 16 KiB | 71.2 us | 13,806 | 15,147.8 us | 65.9 |
| 64 KiB | 113.7 us | 7,729 | 15,166.0 us | 65.5 |
| 1 MiB | 1,160.3 us | 764 | 15,446.6 us | 64.0 |

PHP latency is almost payload-independent through 64 KiB, then rises only
about 0.3 ms at 1 MiB. That shape is a fixed wait, not serialization or memory
bandwidth cost. PHP `fread` counters were two reads/request at 16-1,024 B,
three at 16 KiB, nine at 64 KiB, and 129 at 1 MiB, consistent with an
approximately 8 KiB read chunk after the four-byte prefix.

### Rust-Rust, Synchronous, and Tokio Controls

At 128 B, a completely synchronous parent using ordinary process pipe handles
recorded Rust-child P50 18.9 us, P99 51.7 us, and 46,709 RPS. The same parent
and framing recorded PHP-child P50 15,090.5 us, P99 16,029.8 us, and 75.3 RPS.
Thus PHP retains the delay without Tokio, Hyper, or async scheduling.

The Tokio parent/Rust child control recorded 72.6 us P50. Tokio child stdio is
therefore a measurable tens-of-microseconds cost on this host, but it is more
than two orders of magnitude below the PHP default and is not the primary
bottleneck.

### Frame, Flush, and Buffering Experiments

All values below use a 128-byte PHP echo at concurrency one:

| Experiment | P50 |
|---|---:|
| Current: Rust split, PHP contiguous + flush | 15,142.4 us |
| Rust single contiguous request | 15,204.2 us |
| Rust `BufWriter` around split request | 15,314.0 us |
| PHP split response (two `fwrite`) | 15,198.9 us |
| PHP read buffer set to zero | 15,175.3 us |
| PHP response without `fflush` | 15,187.1 us |
| PHP requested 8 KiB write buffer + one flush | 15,179.7 us |
| `stream_set_blocking(stdin, true)` | 15,179.2 us |
| `pipe.blocking` stream context (profiling only) | 68.7 us |

For 920 small requests, the default PHP loop performed 1,841 `fread`, 920
`fwrite`, and 920 `fflush` calls. Splitting the response doubled `fwrite` to
1,840 without a meaningful latency change. `ob_get_level()` was zero;
`stream_set_write_buffer` returned `-1` (unsupported), read-buffer zero returned
`0`, and `stream_set_blocking` returned `false`. Omitting flush still delivered
responses and did not remove the delay.

### First, Warm, and Timer Distribution

| Window | Default P50/P95/P99 | Default min/max | Near 15.625 ms quantum | Blocking P50/P95/P99 |
|---|---:|---:|---:|---:|
| First request | 14,240/14,240/14,240 us | 14,240/14,240 us | 0% | 86.5/86.5/86.5 us |
| Requests 2-10 | 15,418/15,519/15,519 us | 14,755/15,539 us | 100% | 76.8/109.9/109.9 us |
| Requests 100-999 | 15,112/15,715/16,076 us | 119.6/16,442 us | 94.8% | 67.7/95.2/133.6 us |
| Requests 1000+ | 15,283/15,770/16,051 us | 156.3/16,119 us | 95.5% | 68.9/102.8/147.2 us |

The first value is the median of three separately identified first requests.
Default steady-state samples overwhelmingly cluster within 1 ms of a 15.625 ms
multiple, with occasional sub-millisecond samples when PHP reaches its read at
the favorable time. The blocking-context distribution has no quantum cluster.

### CPU versus Wall Time

For the production-format timeline, default median CPU/request was 234.375 us
in Rust and 117.188 us in PHP (351.562 us combined) versus 15,136.8 us wall
P50. The profiling blocking context used 91.146 us Rust and 26.042 us PHP
(117.188 us combined) versus 67.9 us wall P50; CPU can exceed wall because the
two processes execute on different cores and per-trial CPU accounting is
coarsely quantized. The default wall/combined-CPU gap confirms waiting rather
than CPU saturation.

### Root Cause and Scope

**Conclusion A: PHP buffering/Windows pipe polling is the primary cause.** PHP
8.5's Windows stdio stream path treats `php://stdin` as a non-blocking anonymous
pipe, polls availability with `PeekNamedPipe`, and calls `usleep(10)` when empty.
On this host that wait aligns with the approximately 15.625 ms timer quantum.
Opening the profiling stream with context option
`['pipe' => ['blocking' => true]]` bypassed the poll and reduced the same
production-format P50 by roughly 223x. A generic Windows pipe, protocol/frame
handoff, and Tokio child stdio are secondary or rejected as main causes by the
Rust and synchronous controls.

No timer resolution API, production `pipe.blocking`, socket/named-pipe
transport, worker pool, protocol change, state reset, respawn, FastCGI, or
Laravel work was added. The production worker and all 0.1.0 security/validation
semantics remain unchanged.

### Measurement Limits and Recommendation

Timeline stderr diagnostics add work after each response. Tiny-trial process
CPU has 15.625 ms accounting granularity, and medians of independent fields do
not necessarily add exactly. The PHP internal timer and Rust `Instant` are used
only for within-process durations. `read_exact`/`write_all` are API-call counts,
not guaranteed one-to-one kernel syscall counts.

The next step should be a single-variable production candidate review of
opening PHP stdin with the supported blocking-pipe stream context, including
request timeout, Ctrl+C, malformed/truncated frame, dead-worker, and shutdown
tests. Re-run both 0.1.0 HTTP and IPC baselines before accepting it. Do not add a
pool to mask the default polling delay.

## 0.1.2 Production Blocking Pipe

This section is additive. It preserves the 0.1.0 approximately 66 RPS
prototype baseline and every 0.1.1 investigation result above. The only
production behavior change is opening Windows `php://stdin` with
`['pipe' => ['blocking' => true]]` before the worker sends `READY`; the protocol,
Rust child stdio, router, configuration, and single-worker mutex are unchanged.

### Methodology

- PHP 8.5.10 CLI NTS VS17 x64 and MSVC release server on the same Windows host
- Loopback HTTP/1.1 keep-alive, concurrency one, 100 warm-up requests
- 20,000 measured requests per run, three fresh processes, per-field medians
- Process CPU deltas cover the measured requests only; memory is sampled after
  each run
- A latency sample is quantum-adjacent when it is within 1 ms of a positive
  15.625 ms multiple

Reproduce with:

```powershell
cargo build --release --target x86_64-pc-windows-msvc
./benchmarks/php_worker.ps1 -Runs 3 -Requests 20000 -WarmupRequests 100
```

### Production Before and After

| Scenario | RPS before / after | P50 before / after | P95 before / after | P99 before / after |
|---|---:|---:|---:|---:|
| Simple control | 9,371 / 19,774 | 0.102 / 0.046 ms | 0.169 / 0.076 ms | 0.231 / 0.128 ms |
| PHP Hello | 66 / 7,004 | 15.191 / 0.138 ms | 15.756 / 0.184 ms | 16.076 / 0.252 ms |
| PHP JSON | 66 / 7,204 | 15.171 / 0.132 ms | 15.765 / 0.188 ms | 16.077 / 0.260 ms |

Hello throughput improved about 106x and P50 fell about 110x; JSON improved
about 109x and 115x respectively. The simple control varies strongly at this
short sequential workload and is not a replacement for 0.0.1. The production
HTTP medians are above the 0.1.1 direct-pipe 67.9 us because they include the
client, TCP, Hyper, router, mutex, request mapping, and response construction.

### Cold, Warm, Distribution, and Variance

| Scenario | READY median | First request median | Min | P50 | P95 | P99 | Max | Quantum-adjacent |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| PHP Hello | 27.811 ms | 1.167 ms | 0.095 ms | 0.138 ms | 0.184 ms | 0.252 ms | 2.323 ms | 0.0% |
| PHP JSON | 26.312 ms | 5.637 ms | 0.085 ms | 0.132 ms | 0.188 ms | 0.260 ms | 2.658 ms | 0.0% |

Hello RPS ranged 6,788-7,241, P50 0.134-0.140 ms, and P99
0.243-0.270 ms. JSON RPS ranged 6,374-7,425, P50 0.129-0.144 ms, and P99
0.258-0.308 ms. Reported max ranges were 0.782-2.566 ms and 1.425-4.260 ms.
No measured request in any production run was quantum-adjacent, so the default
15.625/31.25 ms modes have disappeared. First request includes client
connection setup and is intentionally reported separately from READY and warm
latency. READY remains near the 0.1.0 31-34 ms range rather than being folded
into request throughput.

### CPU and Memory

| Scenario | Hamster CPU/request | PHP CPU/request | Combined | Hamster WS/peak | PHP WS/peak |
|---|---:|---:|---:|---:|---:|
| Simple | 25.781 us | 0 | 25.781 us | 6.5/6.5 MiB | n/a |
| PHP Hello | 146.094 us | 26.562 us | 170.312 us | 7.0/7.0 MiB | 16.6/16.6 MiB |
| PHP JSON | 144.531 us | 29.688 us | 178.125 us | 7.0/7.0 MiB | 16.6/16.6 MiB |

Hello wall time averages about 143 us/request and JSON about 139 us/request.
Combined process CPU can exceed wall because Rust and PHP may execute on
different cores and Windows process accounting remains quantized. The result
primarily proves removal of waiting latency; it is not presented as a CPU
optimization. Memory stays near the 0.1.0 6.9 MiB Hamster and 16.6-16.7 MiB PHP
measurements.

### Soak and Concurrency Smoke

The production soak command
`./benchmarks/php_worker_soak.ps1 -Requests 100000` completed 100,000/100,000
requests in 14.713 s (6,797 RPS). PID stayed constant, bootstrap remained one,
and the request counter advanced exactly 1 to 100,000. Hamster working set was
6.7 MiB before and 7.2 MiB after; PHP was 16.5 and 16.7 MiB. There was no
timeout, crash, deadlock, or protocol corruption.

The correctness-only concurrency smoke used 100 warm-up plus 2,000 measured
Hello requests at each level against the same one-worker process:

| HTTP concurrency | Successes | RPS | P50 | P95 | P99 | Max |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 2,000 | 4,808 | 0.194 ms | 0.284 ms | 0.380 ms | 2.747 ms |
| 2 | 2,000 | 9,241 | 0.203 ms | 0.300 ms | 0.393 ms | 2.847 ms |
| 4 | 2,000 | 8,047 | 0.474 ms | 0.643 ms | 0.758 ms | 5.775 ms |
| 8 | 2,000 | 8,233 | 0.955 ms | 1.209 ms | 1.332 ms | 1.839 ms |
| 16 | 2,000 | 8,957 | 1.721 ms | 2.267 ms | 2.511 ms | 2.731 ms |

All 10,000 measured requests succeeded; the same PID retained `bootstrap=1`
and the final counter matched 10,502 including warm-up and state probes.
Latency grows as requests queue before one serialized worker. These figures are
not a scalability benchmark and do not hide the single-worker constraint.

### Lifecycle, Correctness, and Decision

Tests cover READY-blocked shutdown, shutdown after use, BUSY drain, request
timeout, EOF, malformed and truncated response, child exit after reading only
the request prefix, unavailable-state behavior, binary payloads, repeated
headers, GET/POST/query, custom response status/headers, keep-alive, and
concurrent HTTP connections. Manual Ctrl+C checks in READY and BUSY states
left no orphan PHP process; the BUSY console case returned a controlled 502
after PHP received the console interrupt.

PHP cannot query the internal `pipe.blocking` option after `fopen`: context
options are not reflected by `stream_context_get_options`, while generic stream
metadata reports `blocked=true` for both paths. Production therefore fails
before `READY` if context creation, stream open, or STDIO validation fails, and
the zero-quantum production distribution supplies behavioral verification.
There is no silent polling fallback.

The measured bottleneck is fixed without a protocol or architecture redesign.
The evidence supports proceeding to a separate 0.2.0 worker-pool design; this
milestone does not implement it.

## 0.1.2 Review/Maintenance Correction

This section records a corrective-maintenance pass over the 0.1.2 test and
benchmark tooling. It is **not** a new benchmark baseline: no measurement in any
earlier section was rerun, reinterpreted, or replaced, and no production code
path, protocol, timeout, or methodology changed. Benchmark numbers published
above remain the record for their milestones.

### Corrections

- `SERVER_NAME` now derives from `CARGO_PKG_VERSION` instead of repeating the
  version as a literal, and the static-file test asserts against that constant.
  The 0.1.2 version bump had left `tests/static_files.rs` asserting
  `HamsterWheel/0.1.0`, so `cargo test` failed on the branch.
- `benches/php_ipc.rs` drains child stderr concurrently with the child's
  lifetime in the async peers, the synchronous suite, and the timeline peer.
  Reading stderr only after `wait()` deadlocks once a child fills the pipe
  buffer. A child that does not exit within the pipe timeout is now killed and
  reaped, and its diagnostics are still reported.
- The Windows `GetProcessTimes` CPU accounting moved behind `cfg(windows)`. Other
  platforms report `cpu_metric=unavailable` and print `unavailable` for each CPU
  field rather than a zero that would read as measured idle CPU. No dependency
  was added to obtain a portable metric.
- The suite argument is read from the first positional argument, because Cargo
  appends its own `--bench` flag; running the bench with no suite now selects
  `all` as documented.
- Timeline sample windows derive from named constants with an explicit minimum
  sample check, replacing hard-coded `99`/`999` slices that depended silently on
  `iterations = 1200`. The window boundaries themselves are unchanged.

### Verification

`cargo fmt --all -- --check`, `cargo clippy --target x86_64-pc-windows-msvc
--all-targets --all-features -- -D warnings`, `cargo test --target
x86_64-pc-windows-msvc` (42 passed), `cargo test -- --ignored` (11 PHP worker
tests passed), `cargo build --release --target x86_64-pc-windows-msvc`, and
`cargo bench --no-run --features profiling` (links all six benches) all pass.

The new `stderr` suite is a deterministic regression rather than a timing
measurement: the child writes 512 KiB to stderr — far beyond the 64 KiB Windows
pipe buffer — before echoing, then completes ten round trips.

```text
IPC_STDERR,peer=rust,mode=stderr_flood,flood_bytes=524288,received_bytes=524288,round_trips=10,status=drained
```

A production spot check on the release binary returned `200` for static and PHP
routes, `404` for `/api` and unknown hosts, `403` for traversal, and `413` above
the 1 MiB body limit. Across 60 sequential `/php` requests no sample fell in the
14.6-16.6 ms band, so the blocking-pipe path is intact; these latencies include
per-request client process startup and are not comparable to the load-driver
results above. Shutdown left no orphan `php.exe`.

### Platform Status and Acceptance

Windows `x86_64-pc-windows-msvc` is VERIFIED for 0.1.2. Cross-target
`cargo check` and `cargo clippy` for `x86_64-unknown-linux-gnu` pass from the
Windows host, so the non-Windows `cfg` paths type-check, but no native Linux
link, test, or benchmark run exists. Linux is therefore COMPILE-CHECKED ONLY
with native verification deferred to a future CI job or Linux host.

0.1.2 is accepted for the verified Windows target. Linux native verification
remains a deferred platform qualification task and is not treated as an open
defect in this milestone.

A one-run production spot check after the corrections reported
`quantum_pct=0.0` for the simple, PHP Hello, and PHP JSON scenarios at 3,000
requests each. It confirms the blocking-pipe path is intact and is explicitly
not a replacement for the 0.1.2 baselines recorded above.

## 0.2.0 Fixed PHP Worker Pool

### NON-COMPARABLE / INVESTIGATION DATA (superseded methodology)

This section is additive and does not replace the immutable 0.1.2 results.
Measurements used PHP 8.5.10 NTS, the MSVC release build, loopback HTTP/1.1,
1,000 warm-up requests, 10,000 measured requests, and three fresh server/PHP
process sets per cell. The pool config used `queue_capacity = 256`. Values are
field medians. Individual measured runs were often only about one second, which
is too short for stable Windows scheduling and process-CPU observations. These
tables are retained as investigation data, not an accepted 0.2.0 baseline.
The command below records the historical invocation; the driver has since been
corrected to duration-controlled runs and `queue_capacity = 128`, so it no
longer reproduces these exact cells.

```powershell
cargo build --release --target x86_64-pc-windows-msvc
./benchmarks/php_worker_pool.ps1 -Runs 3 -Requests 10000 -WarmupRequests 1000
```

`SCPU`, `PCPU`, and `CPU` are Hamster, total PHP, and combined microseconds per
request. `SRAM` and `PRAM` are Hamster and total PHP working set in MiB.
Queue wait was not instrumented because the current driver cannot isolate it
without adding hot-path timing solely for the benchmark.

### PHP Hello

| W | C | RPS | P50 | P95 | P99 | SCPU | PCPU | CPU | SRAM | PRAM |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 2,755 | .308 | .633 | .762 | 301.6 | 57.8 | 359.4 | 6.6 | 16.0 |
| 1 | 2 | 3,750 | .518 | .885 | 1.083 | 404.7 | 67.2 | 473.4 | 6.7 | 16.0 |
| 1 | 4 | 8,304 | .448 | .608 | 1.364 | 228.1 | 42.2 | 265.6 | 6.8 | 16.0 |
| 1 | 8 | 8,541 | .901 | 1.076 | 2.259 | 215.6 | 29.7 | 242.2 | 6.9 | 16.0 |
| 1 | 16 | 8,733 | 1.794 | 2.030 | 2.953 | 209.4 | 37.5 | 246.9 | 7.0 | 16.0 |
| 1 | 32 | 8,603 | 3.616 | 4.045 | 5.223 | 204.7 | 26.6 | 223.4 | 7.3 | 16.0 |
| 2 | 1 | 4,427 | .202 | .384 | .587 | 217.2 | 45.3 | 253.1 | 6.7 | 32.0 |
| 2 | 2 | 8,797 | .211 | .367 | .531 | 182.8 | 35.9 | 218.8 | 6.9 | 32.0 |
| 2 | 4 | 14,534 | .251 | .427 | .814 | 192.2 | 40.6 | 232.8 | 7.2 | 32.0 |
| 2 | 8 | 15,598 | .487 | .664 | 1.253 | 200.0 | 42.2 | 243.8 | 7.4 | 32.0 |
| 2 | 16 | 15,876 | .942 | 1.399 | 2.687 | 195.3 | 43.8 | 245.3 | 7.7 | 32.0 |
| 2 | 32 | 15,521 | 1.893 | 2.731 | 6.407 | 214.1 | 37.5 | 253.1 | 8.3 | 32.0 |
| 4 | 1 | 2,133 | .461 | .694 | .822 | 429.7 | 73.4 | 506.3 | 6.9 | 63.9 |
| 4 | 2 | 10,763 | .181 | .234 | .276 | 170.3 | 37.5 | 207.8 | 7.1 | 63.9 |
| 4 | 4 | 6,598 | .578 | .858 | 1.061 | 523.4 | 100.0 | 623.4 | 7.4 | 63.9 |
| 4 | 8 | 8,961 | .845 | 1.391 | 1.767 | 604.7 | 90.6 | 681.3 | 7.8 | 63.9 |
| 4 | 16 | 9,652 | 1.623 | 2.299 | 2.785 | 557.8 | 71.9 | 642.2 | 8.1 | 64.0 |
| 4 | 32 | 9,079 | 3.443 | 4.580 | 5.627 | 595.3 | 68.8 | 657.8 | 9.0 | 63.9 |
| 8 | 1 | 3,889 | .195 | .558 | .822 | 251.6 | 48.4 | 285.9 | 7.3 | 127.8 |
| 8 | 2 | 2,496 | .822 | 1.278 | 1.651 | 584.4 | 112.5 | 681.3 | 7.5 | 127.8 |
| 8 | 4 | 6,015 | .603 | .989 | 2.075 | 525.0 | 92.2 | 617.2 | 7.7 | 127.9 |
| 8 | 8 | 4,127 | 1.632 | 3.947 | 6.295 | 960.9 | 125.0 | 1,085.9 | 8.3 | 127.8 |
| 8 | 16 | 20,924 | .684 | 1.346 | 2.447 | 282.8 | 31.3 | 314.1 | 8.9 | 127.9 |
| 8 | 32 | 9,505 | 2.643 | 8.013 | 13.266 | 670.3 | 67.2 | 740.6 | 9.5 | 127.9 |

### PHP JSON

| W | C | RPS | P50 | P95 | P99 | SCPU | PCPU | CPU | SRAM | PRAM |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 2,232 | .419 | .761 | .941 | 406.3 | 65.6 | 459.4 | 6.6 | 16.0 |
| 1 | 2 | 3,885 | .504 | .893 | 1.159 | 409.4 | 56.3 | 465.6 | 6.7 | 16.0 |
| 1 | 4 | 8,352 | .453 | .589 | 1.002 | 204.7 | 29.7 | 235.9 | 6.8 | 16.0 |
| 1 | 8 | 8,717 | .897 | 1.031 | 1.542 | 212.5 | 31.3 | 243.8 | 6.9 | 16.0 |
| 1 | 16 | 8,607 | 1.797 | 2.059 | 3.206 | 204.7 | 28.1 | 235.9 | 7.3 | 16.0 |
| 1 | 32 | 8,573 | 3.624 | 4.090 | 6.514 | 221.9 | 32.8 | 251.6 | 7.5 | 16.0 |
| 2 | 1 | 2,109 | .459 | .710 | .907 | 414.1 | 75.0 | 489.1 | 6.7 | 32.0 |
| 2 | 2 | 8,856 | .210 | .342 | .529 | 184.4 | 39.1 | 212.5 | 6.9 | 32.0 |
| 2 | 4 | 14,749 | .250 | .386 | .707 | 203.1 | 43.8 | 250.0 | 7.1 | 32.0 |
| 2 | 8 | 15,389 | .481 | .676 | 1.556 | 204.7 | 51.6 | 254.7 | 7.3 | 32.0 |
| 2 | 16 | 15,146 | .983 | 1.483 | 2.994 | 207.8 | 46.9 | 254.7 | 7.6 | 32.0 |
| 2 | 32 | 15,501 | 1.919 | 2.681 | 5.786 | 190.6 | 40.6 | 231.3 | 8.0 | 32.0 |
| 4 | 1 | 3,004 | .264 | .688 | .890 | 310.9 | 50.0 | 371.9 | 6.9 | 64.0 |
| 4 | 2 | 4,435 | .435 | .610 | .782 | 396.9 | 84.4 | 471.9 | 7.1 | 64.0 |
| 4 | 4 | 6,326 | .613 | .876 | 1.069 | 543.8 | 98.4 | 646.9 | 7.4 | 64.1 |
| 4 | 8 | 9,378 | .808 | 1.322 | 1.663 | 545.3 | 84.4 | 653.1 | 7.8 | 64.0 |
| 4 | 16 | 9,262 | 1.661 | 2.377 | 2.987 | 595.3 | 82.8 | 678.1 | 8.3 | 64.0 |
| 4 | 32 | 8,696 | 3.621 | 4.759 | 5.536 | 620.3 | 67.2 | 692.2 | 8.7 | 64.1 |
| 8 | 1 | 3,085 | .323 | .514 | .825 | 317.2 | 43.8 | 360.9 | 7.3 | 128.0 |
| 8 | 2 | 4,302 | .312 | 1.017 | 1.248 | 317.2 | 79.7 | 396.9 | 7.5 | 128.0 |
| 8 | 4 | 6,091 | .636 | .891 | 1.280 | 546.9 | 114.1 | 660.9 | 7.7 | 128.0 |
| 8 | 8 | 9,379 | .775 | 1.457 | 1.960 | 550.0 | 51.6 | 601.6 | 8.3 | 128.0 |
| 8 | 16 | 10,143 | 1.394 | 2.808 | 4.657 | 601.6 | 53.1 | 671.9 | 9.1 | 128.0 |
| 8 | 32 | 19,934 | 1.379 | 3.158 | 6.150 | 312.5 | 34.4 | 334.4 | 9.3 | 128.0 |

Latency columns are milliseconds. The best observed medians were 8,733/15,876/
10,763/20,924 RPS for Hello and 8,717/15,501/9,378/19,934 for JSON at W1/W2/
W4/W8. Relative to W1, peak throughput was 1.82x/1.23x/2.40x for Hello and
1.78x/1.08x/2.29x for JSON, or about 91%/31%/30% and 89%/27%/29% per-worker
efficiency. W2 scales well; W4 is anomalously slower than W2; W8 needs C16-C32
to win. Several W8 cells varied by more than 4x between runs, so these are honest
host results, not evidence of linear scaling. Saturation begins near C8-C16 for
W1/W2, while larger pools are noisy enough that a stable saturation point cannot
be claimed.

### W1 comparison and soak

The immutable 0.1.2 concurrency smoke used 2,000 requests and one long-lived
process across its concurrency levels, while the investigation tables above
used a different parallel driver, 10,000 requests, and fresh processes per
cell. The earlier statement that W1 was materially slower at C1-C2 is withdrawn:
those figures cannot establish a regression percentage. The 3,000-request C1
spot check was also too short to replace the published 20,000-request 0.1.2
methodology. The accepted apples-to-apples W1 comparison is recorded below
after rerunning the 0.1.2 driver unchanged.

A separate release PHP worker pool-level correctness soak called
`pool.execute()` directly for 100,000 requests at W4/C32. It completed in
6.91 s while preserving all four PIDs, bootstrap count one per PID, the exact
aggregate request count, protocol synchronization, and clean reap. It is not an
end-to-end HTTP throughput benchmark; its elapsed time and derived ~14.5k RPS
must not be compared with HTTP benchmark cells. Working set was not sampled at
the start and end, so this soak makes no memory-stability claim. A distinct
external HTTP W4/C16 100,000-request run reported 11,917 RPS, P50/P95/P99
1.124/2.648/3.518 ms, Hamster/PHP/combined CPU 443.6/45.5/489.1 us per request,
and 8.6/64.0 MiB Hamster/total-PHP working set. Cancellation stress is a
correctness test, not a throughput workload; 32 marker-synchronized disconnects
left all four original workers healthy and serving.

### Accepted corrective benchmark methodology

The corrective run used the same PHP 8.5.10 NTS and Windows MSVC release target,
loopback HTTP/1.1, 1,000 sequential warm-up requests, `queue_capacity = 128`,
and three fresh Hamster/PHP process sets per cell. Each measured run continued
for at least eight seconds and at least 20,000 requests. The matrix covered
W1/W2/W4/W8, C1/C2/C4/C8/C16/C32, and Hello/JSON. Reproduce with:

```powershell
./benchmarks/php_worker_pool.ps1 -Runs 3 -Requests 20000 `
  -WarmupRequests 1000 -MinimumSeconds 8
```

`RPS min/med/max` is the spread across three runs. Latencies are milliseconds;
`SCPU`, `PCPU`, and `CPU` are median Hamster, total-PHP, and combined process
microseconds per request. `SRAM` and `PRAM` are median working set MiB. Fields
are medians independently and therefore need not sum exactly. The host still
showed distinct slow/fast modes in some cells; the spread is part of the result.

#### PHP Hello — accepted duration-controlled data

| W | C | RPS min/med/max | P50 | P95 | P99 | SCPU | PCPU | CPU | SRAM | PRAM |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 2,060/2,162/2,280 | .452 | .665 | .848 | 403.1 | 62.5 | 468.8 | 6.7 | 16.0 |
| 1 | 2 | 3,081/3,386/3,784 | .619 | .888 | 1.094 | 466.7 | 84.2 | 550.9 | 6.8 | 16.0 |
| 1 | 4 | 4,040/4,817/4,850 | .598 | 1.482 | 1.873 | 341.1 | 62.0 | 403.1 | 6.9 | 16.0 |
| 1 | 8 | 3,087/3,128/4,081 | 2.504 | 3.220 | 3.731 | 531.4 | 91.7 | 623.1 | 6.9 | 16.0 |
| 1 | 16 | 2,510/3,484/4,532 | 4.914 | 6.727 | 7.484 | 457.1 | 85.1 | 542.3 | 7.3 | 16.0 |
| 1 | 32 | 3,427/4,297/5,281 | 8.512 | 11.068 | 12.238 | 392.6 | 62.2 | 454.8 | 7.6 | 16.0 |
| 2 | 1 | 2,342/2,445/3,430 | .386 | .613 | .823 | 352.3 | 49.2 | 401.6 | 6.7 | 31.9 |
| 2 | 2 | 3,643/4,048/5,459 | .502 | .744 | .922 | 440.0 | 80.1 | 520.1 | 7.0 | 31.9 |
| 2 | 4 | 8,759/8,849/9,144 | .340 | .805 | .980 | 324.9 | 73.5 | 398.3 | 7.3 | 32.0 |
| 2 | 8 | 6,886/7,684/8,087 | 1.112 | 1.413 | 1.640 | 408.7 | 83.3 | 491.0 | 7.5 | 31.9 |
| 2 | 16 | 9,889/10,866/11,097 | 1.435 | 1.691 | 1.820 | 285.4 | 57.9 | 339.5 | 7.8 | 31.9 |
| 2 | 32 | 10,268/10,390/10,787 | 3.081 | 3.442 | 3.668 | 291.4 | 56.8 | 352.5 | 8.1 | 32.0 |
| 4 | 1 | 3,418/3,463/3,483 | .289 | .364 | .410 | 243.1 | 40.6 | 280.9 | 6.9 | 63.9 |
| 4 | 2 | 5,155/5,385/5,690 | .369 | .473 | .540 | 280.0 | 57.3 | 337.3 | 7.1 | 63.9 |
| 4 | 4 | 7,661/9,617/10,199 | .392 | .583 | .778 | 341.4 | 64.6 | 406.0 | 7.5 | 63.9 |
| 4 | 8 | 8,441/10,006/10,692 | .759 | 1.377 | 1.716 | 507.5 | 67.7 | 575.2 | 7.9 | 63.9 |
| 4 | 16 | 9,975/10,228/10,522 | 1.500 | 2.615 | 3.175 | 527.0 | 51.6 | 579.2 | 8.4 | 64.0 |
| 4 | 32 | 8,696/9,010/9,748 | 3.654 | 5.089 | 6.144 | 598.0 | 62.4 | 660.4 | 9.1 | 63.9 |
| 8 | 1 | 1,806/2,216/3,016 | .417 | .902 | 1.157 | 421.1 | 84.4 | 505.5 | 7.4 | 127.9 |
| 8 | 2 | 3,550/3,795/5,669 | .529 | .784 | .949 | 432.4 | 87.0 | 519.3 | 7.5 | 127.8 |
| 8 | 4 | 6,301/6,398/6,407 | .606 | .868 | 1.086 | 529.2 | 98.2 | 627.4 | 7.7 | 127.9 |
| 8 | 8 | 8,494/8,762/8,842 | .839 | 1.557 | 2.038 | 651.9 | 63.7 | 715.6 | 8.4 | 127.9 |
| 8 | 16 | 8,946/10,100/11,285 | 1.449 | 2.935 | 3.982 | 638.9 | 50.2 | 690.5 | 9.3 | 127.8 |
| 8 | 32 | 9,138/9,911/10,697 | 2.921 | 5.936 | 7.665 | 704.7 | 49.8 | 754.7 | 9.9 | 127.8 |

#### PHP JSON — accepted duration-controlled data

| W | C | RPS min/med/max | P50 | P95 | P99 | SCPU | PCPU | CPU | SRAM | PRAM |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 2,296/2,477/2,988 | .392 | .700 | .935 | 385.2 | 45.3 | 436.7 | 6.7 | 16.0 |
| 1 | 2 | 4,888/4,936/4,993 | .299 | .758 | 1.002 | 328.6 | 60.5 | 386.5 | 6.8 | 16.0 |
| 1 | 4 | 3,396/4,129/4,535 | 1.081 | 1.593 | 1.969 | 391.2 | 78.5 | 469.7 | 6.8 | 16.0 |
| 1 | 8 | 3,896/4,751/4,863 | 1.216 | 3.079 | 3.638 | 343.7 | 60.0 | 403.7 | 7.0 | 16.0 |
| 1 | 16 | 4,077/4,280/4,896 | 4.248 | 5.595 | 6.615 | 378.0 | 69.8 | 447.8 | 7.2 | 16.0 |
| 1 | 32 | 3,392/4,109/4,867 | 8.800 | 11.005 | 12.191 | 410.7 | 62.2 | 472.9 | 7.6 | 16.0 |
| 2 | 1 | 2,358/2,492/3,230 | .405 | .605 | .817 | 353.9 | 48.4 | 407.0 | 6.8 | 32.0 |
| 2 | 2 | 5,969/5,971/6,178 | .250 | .653 | .822 | 291.1 | 60.4 | 348.1 | 7.1 | 32.0 |
| 2 | 4 | 8,636/8,877/9,016 | .345 | .801 | .975 | 333.3 | 71.5 | 401.5 | 7.3 | 32.0 |
| 2 | 8 | 7,915/8,526/9,049 | 1.048 | 1.435 | 1.659 | 368.8 | 76.7 | 445.5 | 7.5 | 32.0 |
| 2 | 16 | 10,001/10,454/10,681 | 1.519 | 1.816 | 1.971 | 287.1 | 61.6 | 348.8 | 7.8 | 32.0 |
| 2 | 32 | 10,263/10,553/11,147 | 3.015 | 3.482 | 3.748 | 297.9 | 58.7 | 357.1 | 8.3 | 32.0 |
| 4 | 1 | 3,208/3,286/3,320 | .301 | .420 | .516 | 271.8 | 53.5 | 324.5 | 6.9 | 64.0 |
| 4 | 2 | 4,973/5,030/6,163 | .388 | .508 | .616 | 328.8 | 69.9 | 398.7 | 7.2 | 64.0 |
| 4 | 4 | 8,224/8,446/8,636 | .429 | .799 | 1.023 | 387.6 | 72.8 | 459.5 | 7.5 | 64.1 |
| 4 | 8 | 8,682/10,620/10,951 | .682 | 1.365 | 1.760 | 485.9 | 59.8 | 545.7 | 7.8 | 64.0 |
| 4 | 16 | 8,871/10,466/10,848 | 1.460 | 2.557 | 3.097 | 527.4 | 62.3 | 584.7 | 8.4 | 64.0 |
| 4 | 32 | 6,221/7,825/11,502 | 4.042 | 5.338 | 6.171 | 724.4 | 65.1 | 789.5 | 8.9 | 64.0 |
| 8 | 1 | 1,861/1,995/2,975 | .449 | .868 | 1.160 | 473.4 | 88.3 | 561.7 | 7.3 | 128.0 |
| 8 | 2 | 4,257/5,149/5,892 | .289 | .699 | .876 | 339.1 | 73.2 | 412.3 | 7.5 | 128.1 |
| 8 | 4 | 7,186/7,332/8,065 | .556 | .837 | 1.056 | 460.8 | 82.6 | 541.3 | 7.8 | 128.1 |
| 8 | 8 | 8,871/10,539/10,772 | .673 | 1.476 | 1.997 | 501.4 | 51.1 | 551.6 | 8.4 | 128.0 |
| 8 | 16 | 8,882/9,748/11,362 | 1.499 | 3.086 | 4.056 | 698.7 | 51.9 | 750.6 | 9.3 | 128.0 |
| 8 | 32 | 9,420/10,011/10,187 | 2.823 | 6.419 | 8.553 | 672.7 | 47.7 | 720.4 | 9.9 | 128.0 |

#### W1 apples-to-apples and scaling interpretation

The unchanged 0.1.2 driver was run against 0.2.0 W1 with its published
20,000-request, 100-warm-up, concurrency-one methodology. The first three-run
batch produced Hello 3,406/5,129/5,300 RPS and JSON 2,086/3,002/5,293 RPS
(min/median/max). A workload-isolated repeat produced Hello 1,984/2,009/3,408
and JSON 2,171/2,402/2,410 RPS. Historical 0.1.2 medians were 7,004 and 7,204
RPS respectively. Thus the same-methodology measurements do show lower W1
throughput, but the two contemporary batches disagree substantially; they do
not isolate a trustworthy pool-overhead percentage on this host. No 0.2.0
performance improvement is claimed.

Same-concurrency median RPS illustrates the measured scaling without mixing
different load levels:

| Workload | C | W1 | W2 | W4 | W8 |
|---|---:|---:|---:|---:|---:|
| Hello | 4 | 4,817 | 8,849 | 9,617 | 6,398 |
| Hello | 16 | 3,484 | 10,866 | 10,228 | 10,100 |
| Hello | 32 | 4,297 | 10,390 | 9,010 | 9,911 |
| JSON | 4 | 4,129 | 8,877 | 8,446 | 7,332 |
| JSON | 16 | 4,280 | 10,454 | 10,466 | 9,748 |
| JSON | 32 | 4,109 | 10,553 | 7,825 | 10,011 |

The best observed median configurations were W2/C16 at 10,866 RPS for Hello
and W4/C8 at 10,620 RPS for JSON. Those are best configurations, not scaling
efficiency claims. W2 supplied the major concurrency gain; W4 and W8 did not
improve consistently at the same concurrency. Latency increased once
concurrency exceeded useful parallelism, and PHP working set scaled at roughly
16 MiB per worker.

The earlier W4 Hamster CPU signal reproduced at higher concurrency: W4 C16 was
about 527 us/request for both workloads versus about 285-287 us for W2 C16,
with similar throughput. W4 C32 rose to 598 us (Hello) and 724 us (JSON), and
W8 C16-C32 was about 639-705 us (Hello) and 673-699 us (JSON). It did not appear
uniformly at W4 C1-C4, and host variance remains material. This is an observation
requiring later investigation, not evidence for a speculative dispatcher or
channel rewrite in 0.2.0.

## 0.3.0 Worker Lifecycle Regression Matrix

The limited 0.3 regression run used the existing duration-controlled pool
driver and the same Windows MSVC release/PHP 8.5.10 NTS environment as the
accepted 0.2 corrective data. Each cell used three fresh Hamster/PHP process
sets, 1,000 warm-up requests, at least 20,000 measured requests, at least eight
measured seconds, and `queue_capacity = 128`. Both `max_requests` and
`max_worker_age` were OFF. This is a steady-state lifecycle regression check,
not a new scaling study.

```powershell
./benchmarks/php_worker_pool.ps1 -Runs 3 -Requests 20000 `
  -WarmupRequests 1000 -MinimumSeconds 8 `
  -WorkerCounts 1 -Concurrencies 1 -Workload all
./benchmarks/php_worker_pool.ps1 -Runs 3 -Requests 20000 `
  -WarmupRequests 1000 -MinimumSeconds 8 `
  -WorkerCounts 4 -Concurrencies 16,32 -Workload all
```

| Workload | W/C | RPS min/med/max | P50 | P95 | P99 | SCPU | PCPU | CPU | SRAM | PRAM |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Hello | 1/1 | 2,572/2,904/4,588 | .376 | .485 | .642 | 336.3 | 45.7 | 382.0 | 6.7 | 16.0 |
| Hello | 4/16 | 9,945/10,314/15,815 | 1.515 | 2.267 | 2.951 | 579.5 | 67.4 | 646.9 | 8.5 | 63.9 |
| Hello | 4/32 | 8,990/9,601/11,815 | 3.293 | 4.361 | 5.184 | 645.5 | 69.3 | 716.9 | 8.9 | 63.9 |
| JSON | 1/1 | 3,434/3,526/3,950 | .251 | .452 | .605 | 299.1 | 45.4 | 344.5 | 6.7 | 16.0 |
| JSON | 4/16 | 11,743/12,634/13,595 | 1.205 | 2.178 | 2.728 | 464.9 | 56.0 | 520.9 | 8.4 | 64.0 |
| JSON | 4/32 | 11,508/11,911/12,675 | 2.828 | 3.996 | 4.756 | 510.9 | 61.4 | 575.5 | 8.7 | 64.0 |

Latency columns are milliseconds; CPU columns are microseconds per request;
RAM columns are MiB. Relative to the matching 0.2 cells, median RPS changed by
+34.3%, +0.8%, and +6.6% for Hello W1/C1, W4/C16, and W4/C32, and +42.3%,
+20.7%, and +52.2% for JSON. No cell crossed the release flag of more than 10%
steady-state regression. The Hello W1/C1 and W4/C16 spreads remain wide, so
the positive deltas are host observations, not claimed lifecycle performance
improvements.

Server CPU/request was 336 us (Hello) and 299 us (JSON) at W1/C1; 580/465 us
at W4/C16; and 646/511 us at W4/C32. This limited matrix shows no new CPU
regression attributable to dormant lifecycle management. It does not reopen
the existing W4/W8 CPU investigation.

## 0.3 Retirement Hardening — Steady-State Regression Check

Release `x86_64-pc-windows-msvc`, PHP 8.5.10 NTS, `benchmarks/php_worker_pool.ps1`,
recycling OFF, no injected failures, queue_capacity 128, three runs per cell with an
eight-second floor. Baseline and candidate were built and measured in the same session
on the same host, back to back, because this host's run-to-run spread has repeatedly
exceeded the effect being looked for.

Baseline is the pre-change working tree (60-second stability period, permanent
retirement). Candidate is the same tree with `STABILITY_RESET_PERIOD` at 15 s and
permanent retirement replaced by the bounded cooldown band.

| Workload | W/C | Baseline RPS (min/med/max) | Candidate RPS (min/med/max) | Median delta |
|---|---|---|---|---|
| Hello | 1/1 | 6080 / 6455 / 6574 | 5734 / 6235 / 6425 | -3.4% |
| JSON | 1/1 | 6354 / 6455 / 6463 | 6432 / 6489 / 6564 | +0.5% |
| Hello | 4/16 | 29000 / 30285 / 31378 | 30332 / 31606 / 31617 | +4.4% |
| JSON | 4/16 | 30648 / 31231 / 31621 | 30909 / 31574 / 31953 | +1.1% |
| Hello | 4/32 | 27691 / 31127 / 31440 | 30701 / 31206 / 32319 | +0.3% |
| JSON | 4/32 | 31122 / 31141 / 31811 | 30702 / 31904 / 32426 | +2.4% |

Latency medians, milliseconds:

| Workload | W/C | Baseline p50/p95/p99 | Candidate p50/p95/p99 |
|---|---|---|---|
| Hello | 1/1 | 0.145 / 0.211 / 0.347 | 0.147 / 0.234 / 0.329 |
| JSON | 1/1 | 0.143 / 0.221 / 0.327 | 0.141 / 0.211 / 0.337 |
| Hello | 4/16 | 0.485 / 0.859 / 1.155 | 0.463 / 0.822 / 1.129 |
| JSON | 4/16 | 0.470 / 0.834 / 1.140 | 0.466 / 0.808 / 1.115 |
| Hello | 4/32 | 0.972 / 1.541 / 2.308 | 0.977 / 1.460 / 1.926 |
| JSON | 4/32 | 0.982 / 1.479 / 1.993 | 0.962 / 1.484 / 2.009 |

Server RAM was 6.8-9.1 MiB on both trees; PHP RAM was 16.0 MiB at W1 and 64.0-64.1 MiB
at W4 on both. Combined CPU per request was 184-223 us on both trees with no ordering
by tree.

Hello W1/C1 was the only negative cell, so it was re-measured with five runs per tree:
baseline 6025/6467/6717, candidate 6221/6599/6681, a median delta of **+2.0%**. The sign
of that cell reversed between repetitions, which shows the first -3.4% was host noise
rather than a measured cost.

No cell crossed the release flag of more than 10% steady-state regression. Because the
run-to-run spread on this host is larger than every delta observed, these numbers can
only fail to detect a regression; they do not establish an improvement, and none is
claimed. The structural argument is the stronger evidence: the diff adds no operation to
a successful request. `record_success` is unchanged except for the value of a constant
it already compared against, the new `cooldown_delay` runs only from
`handle_serving_exit` on the failure path, and the `stash_idle` bound assertion is a
`debug_assert!` that compiles out of the release profile, which sets no
`[profile.release]` override and therefore leaves `debug-assertions` off.

## 0.4 Laravel Persistent Worker — Bootstrap Cost

Windows `x86_64-pc-windows-msvc`, PHP 8.5.10 NTS with OPcache, release build, four
workers, concurrency 16, requests per second. Two applications:

- **app12** — Laravel 12.69.2 skeleton with `artisan optimize` applied.
- **PMS** — a real Laravel 12.66.0 application (305 routes, JWT, Redis sessions and
  cache, remote MySQL, dompdf, PhpSpreadsheet), no config cache, supplied under the
  git-ignored `www/`.

The `cold` column rebuilds the Laravel application for every request **inside the same
worker, through the same IPC path**, with the process alive and the OPcache warm. It is
the best case a well-configured PHP-FPM deployment can reach, not `artisan serve`.
The `no reset` column is faster than `reset` but is not a legitimate baseline: it is
faster because it leaks authenticated identity between requests.

| Application | Route | cold | no reset | reset | reset vs cold |
| --- | --- | --- | --- | --- | --- |
| PMS | /up | 347 | 7429 | 6721 | 19.4x |
| PMS | /login (19 KB Blade) | 155 | 2090 | 1678 | 10.8x |
| app12 | /c/json | 1628 | 4284 | 3781 | 2.32x |
| app12 | /c/db | 1179 | 3291 | 2957 | 2.51x |
| app12 | /c/view | 1500 | 3496 | 3192 | 2.13x |

Authenticated PMS dashboard, 2,223,437 bytes, many queries against a remote MySQL,
measured sequentially rather than at pool saturation: cold p50 312.90 ms / 3.2 rps,
reset p50 238.27 ms / 4.2 rps, a gain of **1.31x**.

The gain is inversely proportional to how much real work a request does. Bootstrap is a
fixed cost of roughly 10 ms on PMS: the whole request on a trivial route, three percent
of it on the dashboard. Both figures are real and a deployment will see the range.

app12 has `artisan optimize` applied and PMS does not, so PMS's cold column re-reads
every configuration file per request; a production-tuned PMS would land between the two
applications, and that was not measured.

For scale, the trivial 0.3 worker reached 5482 rps at concurrency 1 and 35,169 at 16 on
the same host and build. Laravel, not Hamster's transport, is the limit.

Reset cost, 400 iterations per step: 0.021 ms total on app12, 0.018 ms on PMS, dominated
by `setLocale` at 0.010 ms. The reset itself is free; the measurable cost of correctness
is rebuilding what it discarded, roughly 0.25-0.46 ms on a session-using route, which a
per-request model pays as well.

Memory, least-squares slope over the second half of each soak. Two-point slopes are
unusable because PHP's cycle collector makes the series saw-tooth; an early two-point
estimate reported 130 B/request that regression over 100,000 requests showed to be zero.

| Soak | Slope |
| --- | --- |
| app12, controller routes, no reset, 100,000 requests | +0.0 B/request |
| app12, controller routes, reset, 100,000 requests | -18.0 B/request |
| app12 over HTTP, 237,477 requests, four routes | worker RSS pinned at 55.1 MB |

One genuine leak was found and it is Laravel's, not Hamster's: a cached closure route
leaks 786-1688 B per dispatch, scaling with the closure's source length, because
`Route::runCallable()` unserializes the action on every dispatch and the serializer
reconstructs it with an `include` of a stream whose op_array PHP never frees. Controller
routes leak nothing. See `doc/LARAVEL_WORKER_0_4.md`.

Bootstrap to READY: 58 ms median for app12, 71 ms for PMS, 403 ms worst observed, against
a 5000 ms `STARTUP_TIMEOUT`.

## 0.4 Laravel Persistent Worker — Production-Tuned Application

Windows `x86_64-pc-windows-msvc`, PHP 8.5.10 NTS with OPcache, release build. Medians of
three runs per cell, four workers, concurrency 16, minimum four seconds per run. The
earlier 0.4 section measured PMS with no configuration or route cache, which flattered
the persistent column; this measures both. The supplied application was not modified: it
was copied to a scratch directory and `artisan optimize` was run against the copy.

| Route | `artisan optimize` | cold rps | persistent rps | gain |
| --- | --- | --- | --- | --- |
| `/up` | no | 337 | 6,804 | 20.2x |
| `/up` | yes | 1,618 | 5,359 | 3.3x |
| `/login` | no | 158 | 1,703 | 10.8x |
| `/login` | yes | 204 | 1,552 | 7.6x |

Most of the twenty-fold figure was PMS being untuned. A production-tuned application
keeps 3.3x on a trivial route and 7.6x on a Blade page.

`artisan optimize` made the persistent worker slower on `/up`, and the cause is the
cached-closure-route leak already documented meeting Laravel's own code:
`withRouting(health: '/up')` registers the health endpoint as a closure, so the route
cache makes every dispatch unserialize it. One worker, 30,003 requests to `/up`:

| PMS build | rps | worker RSS before | worker RSS after | growth |
| --- | --- | --- | --- | --- |
| no route cache | 2,209 | 61.92 MB | 61.92 MB | 0 B/request |
| `artisan optimize` | 1,773 | 64.16 MB | 74.97 MB | +377.9 B/request |

Request-boundary reset, measured end to end after a real request rather than as a sum of
per-step timings. The earlier 0.021 ms / 0.018 ms figures in the previous section are
per-step sums and are not the cost of one call.

| Reset | p50 | p95 |
| --- | --- | --- |
| app12 `/c/json`, n=800, full reset | 0.0524 ms | 0.0848 ms |
| app12 `/c/json`, n=800, without the 0.4 Eloquent and url steps | 0.0492 ms | 0.0728 ms |
| PMS `/login`, n=400, full reset | 0.0482 ms | 0.0865 ms |
| PMS `/login`, n=400, without the 0.4 Eloquent and url steps | 0.0442 ms | 0.0694 ms |

The added steps cost 0.003-0.004 ms per request, about 0.3 percent of a 1.1 ms request.
An end-to-end throughput A/B could not resolve the difference: run-to-run variation
within one server instance reached 23 percent, which is larger than the effect. As in
0.3, this data can fail to detect a regression; it cannot prove there is none.

## 0.4 Laravel Persistent Worker — Octane Lifecycle

This additive result supersedes the old reset implementation for current 0.4
decisions; it does not rewrite either historical table. Windows release build,
PHP 8.5.10 NTS with CLI OPcache, Laravel 12.66.0 PMS scratch clone at commit
`552e27525b1161ed10b36bdd726d203ecfa3ccff`, Laravel Octane 2.19.1 and
`artisan optimize`. Both candidates used the same Rust HTTP server, protocol-v1
IPC, pool size, routes and fully consumed responses. `fresh` rebuilt Laravel on
every request while keeping PHP and OPcache alive; it is an optimistic
bootstrap baseline rather than a complete PHP-FPM emulation.

Light and login cells are medians of three fresh server runs, W4/C16, 500
warm-up and at least 5,000 measured requests. Dashboard cells are three W1/C1
runs of 10 warm-up and 100 measured authenticated requests against the real
remote MySQL dependency.

| Route | fresh RPS | Octane RPS | gain | fresh p50 | Octane p50 |
|---|---:|---:|---:|---:|---:|
| controller JSON | 751.1 | 1137.0 | 1.51x | 20.609 ms | 13.209 ms |
| Blade `/login` | 623.1 | 931.3 | 1.49x | 24.637 ms | 15.832 ms |
| authenticated dashboard | 3.28 | 3.54 | 1.08x | 301.828 ms | 273.423 ms |

The W4 persistent ranges were 1044.2–1150.4 RPS for the controller and
865.2–976.5 for login, so exact multipliers have material machine variance;
the fresh ranges did not overlap them. Remote-DB variance was larger on the
dashboard and supports only a modest-benefit conclusion. The old 3.3x, 7.6x
and 1.31x figures must not be attributed to this lifecycle.

A W1 20,000-request authenticated/anonymous alternating soak held one PID,
produced no wrong response, and had 0 B/request least-squares RSS slope over
its second half. A final cleanup-failure injection returned 502, executed its
marker once, replaced the process and served 200 on the new generation. Raw
measurements, exact conditions and reproduction commands are in
`benchmarks/results/laravel_pms_octane_0_4_20260915.md`.

Uploads, Laravel 12 over HTTP, four workers, 600 multipart requests across `/u/store`
and `/u/inspect`: every response 200, and zero temporary files left in the system
temporary directory. The request rate is not reported because the client is a serial
`fsockopen` loop written to control the exact bytes on the wire, not a load driver.

## 0.5.x Immediate Transport Identity

Windows 11 Pro build 26200, Intel Core i5-12400 (6 cores / 12 logical), 32 GiB,
`x86_64-pc-windows-msvc` release build based on `9a0bb0c`. The checked-in static
HTTP driver ran three fresh-server samples per tree, concurrency 4, 1,000 warm-up
and 50,000 measured requests per sample. The baseline was built immediately
before the source edit; the candidate was rebuilt after it.

```powershell
cargo build --release --target x86_64-pc-windows-msvc
./benchmarks/static_http.ps1 -Runs 3 -Requests 50000 -WarmupRequests 1000 -Concurrency 4
```

| Tree | median RPS | p50 | p95 | p99 | CPU us/request | working set |
|---|---:|---:|---:|---:|---:|---:|
| baseline | 8,035 | 0.487 ms | 0.633 ms | 0.743 ms | 343.125 | 7.1 MiB |
| transport identity | 8,272 | 0.479 ms | 0.597 ms | 0.678 ms | 330.312 | 6.9 MiB |

Baseline RPS ranged 7,946–8,126 (2.2 percent); candidate RPS ranged
8,151–8,384 (2.8 percent). Candidate median RPS was 3.0 percent higher, but this
is not claimed as an improvement: it is close to host variation and the
baseline p99 range was 13.3 percent. The evidence rules out a material
steady-state regression under this workload, not a small cost.

The source-level result is narrower and stronger. The change queries
`TcpStream::local_addr()` once per accepted connection, then copies two
`SocketAddr` values through dispatch. It creates no per-request allocation,
lock, syscall or proxy-header parsing. A design using request `Extensions` was
not benchmarked because inspecting `http` 1.5.0 showed that the first insertion
would allocate its lazy type map on every request; it was rejected before
implementation.

## External Research Evidence — FrankenPHP PMS Worker Mode

This is an additive research record, not a Hamster release benchmark or a
cross-server ranking. The canonical consolidated report is
[`doc/FRANKENPHP_BENCHMARK.md`](FRANKENPHP_BENCHMARK.md); independent analysis
is in
[`doc/research/FRANKENPHP_PMS_EVIDENCE.md`](research/FRANKENPHP_PMS_EVIDENCE.md).

On the same Windows 11 / 12-logical-CPU machine, FrankenPHP 1.12.7 with PHP
8.5.10 ZTS served PMS with 12 Laravel Octane workers. The consolidated evidence
covers `/login` plus four authenticated database-backed routes at C1/C5/C20,
and retains the first-round `/login` C1/C10/C50 ceiling probe. No replicated
raw sample file was supplied.

At C1, worker mode reduced observed latency by an absolute 23.1-58.8 ms/request
across the five routes. The resulting worker/classic ratio ranged from 11.0x on
`/login` to 1.3x on the expense report. This isolates persistent versus repeated
Laravel bootstrap inside the same FrankenPHP process; it does not isolate
in-process versus subprocess placement. Laravel caches raised the observed
classic C50 result from 366 to 577 RPS while the worker result remained 2,663
versus 2,643 RPS. Tuning therefore changes the fresh-bootstrap baseline but
does not turn its speedup ratio into native-runtime evidence.

Coarse `/login` normalization gives FrankenPHP about 223.5 RPS/worker at C20
and 243.8 at C50, versus Hamster's 232.8 at W4/C16. The available FrankenPHP
cells therefore straddle Hamster rather than show a stable placement advantage.
This remains an invalid product comparison because PMS commits, PHP ZTS/NTS
builds, application cache/environment settings, compression, concurrency and
session/cache configuration differ. It does show that total RPS, which mostly
scales with worker count, cannot justify a native embedding rewrite.

The heavy expense-report worker cell plateaus around 15.4-15.7 RPS from C5 to
C20 while latency grows sharply. That is evidence of application/backend
saturation, not server-runtime cost. First-request versus warm observations
also differ by as much as 65x, but the largest gaps could not be isolated from
shared Redis/application cache state. Cold behavior, warm steady state and
database saturation must therefore remain separate measurements.

No CPU breakdown, comparable private-memory accounting, replicated runs,
multi-user lifecycle qualification, recycle, crash/recovery, cleanup-failure
or long memory soak was recorded. The reported 317 MB covers one process
containing Caddy, Go, classic PHP capacity and 12 persistent workers, so it
cannot be compared with summed multi-process working sets.

## Persistent Worker Cost Gate 0–1

Windows 11 build 26200, Core i5-12400, 32 GiB, Balanced power plan. Release
MSVC Hamster at `fc75f705`, PHP 8.5.10 NTS, PMS `552e2752`, Laravel 12.66.0
and Octane 2.19.1. Each accepted cell used three fresh servers and at least ten
measured seconds. Raw evidence and rejected runs are under
[`benchmarks/results/persistent_cost_gate_0_1_20260916/`](../benchmarks/results/persistent_cost_gate_0_1_20260916/);
analysis is in
[`doc/research/PERSISTENT_WORKER_COST_GATE_0_1_RESULTS.md`](research/PERSISTENT_WORKER_COST_GATE_0_1_RESULTS.md).

Production-format blocking IPC measured 86.9 us P50. Its production blocking
payload curve was 68.6 us P50 at 16 KiB, 104.5 us at 64 KiB and 950.9 us at
1 MiB, with no Windows timer-quantum samples. The default PHP negative control
still reproduced the known 15.071 ms timer-quantum failure.

| Workload | W/C | median RPS | P50 | Rust CPU/request | PHP CPU/request | private/working set |
|---|---:|---:|---:|---:|---:|---:|
| trivial JSON | 1/1 | 5,394 | .173 ms | 161.9 us | 28.4 us | 9.6/24.0 MiB |
| trivial JSON | 4/16 | 27,134 | .542 ms | 200.1 us | 29.4 us | 36.4/76.0 MiB |
| PMS light | 1/1 | 465 | 2.048 ms | 275.0 us | 1,815.6 us | 26.3/70.1 MiB |
| PMS login | 1/1 | 365 | 2.618 ms | 321.9 us | 2,343.8 us | 28.5/73.2 MiB |
| PMS light, isolated sessions | 4/16 | 1,361 | 11.560 ms | 318.1 us | 2,519.7 us | 102.0/235.6 MiB |
| PMS login, isolated sessions | 4/16 | 1,095 | 14.016 ms | 332.1 us | 3,266.4 us | 110.7/245.3 MiB |

The comparable W1 trivial JSON interval is .185 ms, versus 2.151 ms for the
minimal Laravel controller. The 1.965 ms difference is a combined framework,
middleware and Octane-lifecycle budget; Gate 1 cannot attribute it further.
Process-private memory scaled approximately linearly from W1 to W4. System
commit was rejected as a metric because unrelated workstation activity moved
it from -576 MiB to +1,037 MiB while process-tree private bytes stayed stable.

An initial W4 harness shared one CookieContainer across all lanes and therefore
measured one concurrent Laravel session. It is retained only as diagnostic raw
evidence. Accepted W4 cells use an independent client and cookie jar per lane.
One externally contaminated shared-session run and the full repeat are also
preserved rather than silently discarded.

## 2026-09-16 — Persistent worker cost Gate 2

Gate 2 used a generated, measurement-only Laravel worker behind the existing
`profiling` feature build. It sampled PHP lifecycle boundaries at 1/64 and
dumped buffered records only after throughput and CPU counters were captured.
The accepted observer changed median throughput by -1.5% at W1 and -2.4% at
W4, both below the 3% band and normal run spread. Earlier designs that wrote
profile batches during the timed window slowed W4 by 6.7-7.8% and are retained
as rejected evidence.

On the PMS light route, PHP P50 decomposed to 1.224 ms Laravel
kernel/middleware/controller, 0.536 ms Octane lifecycle and 0.085 ms direct
Hamster PHP adapter at W1/C1. At W4/C16 these became 1.515 ms, 0.670 ms and
0.099 ms. PHP CPU/request rose from a 2.209 ms median to 2.690 ms; Rust rose
only from 0.253 ms to 0.271 ms.

A scratch-only controller without the `web` middleware group measured
0.779 ms PHP P50 at W1 and 0.866 ms at W4, while scaling from 998 to 3,977 RPS
(approximately 3.98x). The session-bearing light route scaled about 3.40x.
This locates most multi-worker efficiency loss in the PHP `web` middleware
workload, not Hamster pool/IPC, but does not isolate file sessions from the
rest of the middleware group.

Raw records, hashes, run ranges, observer failures and commands are in
`benchmarks/results/persistent_cost_gate_2_20260916/`. Detailed interpretation
is in `doc/research/PERSISTENT_WORKER_COST_GATE_2_RESULTS.md`. Gate 3 was not
opened and no production architecture or protocol was changed.

## 0.5.x Bounded HTTP/1 Admission

Windows 11 Pro build 26200, Core i5-12400 (6 cores / 12 logical), 32 GiB,
MSVC release builds. Baseline `11fd550` and the working-tree candidate used the
same .NET client, Balanced power plan, concurrency 32 and 1,000 warm-up
requests. Three fresh servers each handled 500,000 static `/` requests. Exact
per-run values and binary hashes are in
[`benchmarks/results/http_admission_0_5_20260916.md`](../benchmarks/results/http_admission_0_5_20260916.md).

```powershell
cargo build --release --target x86_64-pc-windows-msvc
./benchmarks/static_http.ps1 -Runs 3 -Requests 500000 -Concurrency 32 -WarmupRequests 1000
```

| Tree | median RPS | p50 | p95 | p99 | CPU us/request | working set |
|---|---:|---:|---:|---:|---:|---:|
| `11fd550` | 6,941 | 4.575 ms | 5.187 ms | 5.688 ms | 436.312 | 9.7 MiB |
| bounded admission | 7,268 | 4.336 ms | 4.992 ms | 5.437 ms | 422.375 | 9.2 MiB |

Baseline RPS ranged 6,811-7,170 (5.2%); candidate ranged 7,218-7,371
(2.1%). The candidate's 4.7% higher median is not attributed to the change:
this fully buffered static path is filesystem-dominated and the A/B runs were
sequential. This evidence rejects a material static-path regression but cannot
resolve a small HTTP-core cost.

The same binaries therefore ran the built-in `/api` not-found route, whose
small in-memory 404 response removes filesystem work. The driver now accepts a
request path, expected status and executable so this control is reproducible.
Seven fresh servers per tree each handled 500,000 measured requests after
20,000 warm-up requests:

```powershell
./benchmarks/static_http.ps1 -Runs 7 -Requests 500000 -Concurrency 32 `
  -WarmupRequests 20000 -RequestPath /api -ExpectedStatus 404 `
  -Executable <release-binary>
```

| Tree | median RPS | p50 | p95 | p99 | CPU us/request | working set |
|---|---:|---:|---:|---:|---:|---:|
| `11fd550` | 140,432 | 0.211 ms | 0.352 ms | 0.680 ms | 28.438 | 7.7 MiB |
| bounded admission | 137,773 | 0.214 ms | 0.358 ms | 0.685 ms | 29.656 | 7.7 MiB |

Baseline RPS ranged 139,022-141,544 (1.8%); candidate ranged
134,399-139,626 (3.8%). The candidate used 1.218 additional CPU
microseconds/request (+4.3%) and served 1.9% fewer requests/second at the
median. This is a real measurable cost on an intentionally trivial response,
not a general 4.3% application regression. The locked Hyper 1.11.1 path boxes
a Tokio sleep future for each request head and discards it after parsing; that
is the most plausible source, but no allocation profile was taken, so the
attribution remains an inference.

The cost buys a total deadline for every request head and idle keep-alive
period. Replacing it with a service-wide timeout would be incorrect because it
could cancel a possibly-started backend transaction. A custom shared timer or
I/O wrapper was not introduced without evidence that roughly 1.2 us/request on
the smallest response justifies new synchronization and lifecycle risk.

## 0.5.x Bounded PHP body reconstruction — working tree

The body-read deadline A/B is recorded in
[`benchmarks/results/http_body_0_5_20260916.md`](../benchmarks/results/http_body_0_5_20260916.md).
It used seven fresh Windows MSVC release servers per binary, 20,000 measured
requests, 2,000 warm-up requests and one client connection against the local
PHP 8.5 worker. The candidate adds no timer to empty bodies: it checks the
Hyper end-stream fast path before entering `tokio::time::timeout`.

| Scenario | baseline median RPS | candidate median RPS | baseline combined CPU us/request | candidate combined CPU us/request |
|---|---:|---:|---:|---:|
| PHP hello, empty body | 5,942 | 5,867 | 195.312 | 210.938 |
| PHP echo, small body | 5,483 | 5,546 | 228.125 | 224.219 |

FACT: the empty-body result is a 1.3% lower candidate median with substantial
run-to-run CPU variance; it is not a release-grade regression claim. The body
carrying result is 1.1% higher RPS and 1.7% lower combined CPU. The in-memory
`/api` control had 19.8-20.5% RPS spread across three runs and cannot resolve a
small core-path effect. These numbers support retaining the simple fast path and
do not justify an optimization pass before a larger body-size matrix.

## 0.5.x aggregate body-memory investigation — working tree

The bounded-body memory probe is recorded in
[`benchmarks/results/body_memory_0_5_20260916.md`](../benchmarks/results/body_memory_0_5_20260916.md).
It uses a Windows MSVC release binary, the fixture PHP worker, 1 MiB declared
bodies and a delayed endpoint. Hamster private-memory deltas for one worker and
`queue_capacity=128` were 6.52, 10.93, 21.32, 37.52 and 73.71 MiB at 4, 8, 16,
32 and 64 accepted connections respectively. With 32 connections, changing the
queue from 1 to 8 to 128 changed the delta from 6.17 to 14.78 to 37.62 MiB.

An incomplete-body probe sent only 0.5 MiB of a declared 1 MiB body on 32
connections with `queue_capacity=1`; Hamster private memory still rose 37.58 MiB
while PHP memory did not change. FACT: queue capacity cannot bound bodies that
have not reached pool admission. INFERENCE: the current aggregate bound is
primarily `max_connections * body_limit`, plus parser/frame/allocator overhead.
No byte semaphore was added because the measurement establishes the risk but not
yet the best rejection/backpressure semantics or a justified hot-path trade-off.

## 0.5.x aggregate body-memory budget prototype — working tree

Full conditions are recorded in
[`benchmarks/results/body_budget_0_5_20260916.md`](../benchmarks/results/body_budget_0_5_20260916.md).
Both arms are the same Windows MSVC release binary; `server.max_body_memory = 0`
disables the budget and restores the previous code path, so this is an A/B of
one binary rather than of two builds.

Slow-upload flood, 1 MiB declared bodies with half sent, one worker,
`queue_capacity=128`, Hamster private-memory delta:

| accepted connections | budget off | budget 16 MiB |
|---:|---:|---:|
| 32 | 36.52 MiB | 18.23 MiB |
| 64 | 72.41 MiB | 18.93 MiB |
| 128 | 140.59 MiB | 18.87 MiB |
| 256 | 278.50 MiB | 18.79 MiB |

FACT: off, the delta is linear at 1.09 MiB per accepted connection. On, it is
flat across an eightfold change in connection count, a 14.8x reduction at 256
connections.

At a fixed 128 connections the delta tracked the configured budget: 4.48 MiB at
4 MiB, 18.36 MiB at 16 MiB, 70.07 MiB at 64 MiB, against 140.59 MiB disabled —
1.09 to 1.15 times the budget. The excess is Hyper per-connection buffers and
the worker's protocol frame, which the budget deliberately does not cover.

With all 128 bodies sent whole so they sit in the bounded queue, the delta was
20.06 MiB with a 16 MiB budget against 143.93 MiB disabled.

Hot-path A/B, `php_worker.ps1`, one worker, concurrency 1, 20,000 measured
requests after 1,000 warm-up requests:

| Scenario | budget 64 MiB | budget off |
|---|---:|---:|
| PHP hello, no body (5 runs) | 7,086 rps | 7,097 rps |
| PHP echo, 12 B body (5 runs) | 6,728 rps | 6,514 rps |
| PHP echo, 12 B body (interleaved pass 1) | 6,524 rps | 6,803 rps |
| PHP echo, 12 B body (interleaved pass 2) | 6,694 rps | 6,745 rps |
| PHP echo, 64 KiB body (interleaved pass 1) | 3,703 rps | 3,733 rps |
| PHP echo, 64 KiB body (interleaved pass 2) | 3,722 rps | 3,686 rps |

FACT: the sign of the difference flips between passes and within-arm spread
reached 16% on the 12-byte POST. HONEST LIMIT: this harness can fail to detect a
regression below roughly 5%; it shows no visible cost and does not prove there
is none. The same change removed a full `Vec` copy of every reconstructed body,
which plausibly offsets the added atomics on this workload.

## 0.5 milestone review resource probes — working tree

Full procedures are recorded in
[`benchmarks/results/review_0_5_20260916.md`](../benchmarks/results/review_0_5_20260916.md).
These are resource-bound observations taken while reviewing the four 0.5 slices
as a milestone candidate, not throughput benchmarks. The probe scripts were
throwaway and are not checked in; each procedure is written out instead.

FACT: four clients that requested a 256 MiB static file and then stopped reading
held 1026.4 MiB of process-private memory against a 1.47 MiB idle baseline —
256.6 MiB per in-flight request, one complete copy of the file each. Response
bodies are outside `max_body_memory` and outside every other 0.5 limit. This is
sixteen times the entire default request-body budget, reached by four ordinary
requests.

FACT: the hold is bounded in time but not in size. With one connection slot and a
stalled 256 MiB response, a second client was served after 3.1 s at a 5-second
`header_read_timeout` and after 7.0 s at a 10-second one, and process memory
returned to 1.6 MiB. INFERENCE: Hyper's header deadline reclaims a stalled
response write, which is more than the second slice documents for it, is load
bearing, and is pinned by no test.

FACT: with `max_body_memory = 4194304` and `body_read_timeout = 20`, four clients
that declared 1 MiB each and sent one byte held the whole budget; other POSTs
received 503 for the duration while GET requests were answered 200. At the 64 MiB
default the same denial costs 64 connections.

An earlier eight-client run against a 64 MiB file measured only a 0.75 MiB delta
and is recorded as a sampling failure, not a contrary result: loopback drained
those responses faster than the 250 ms sampling interval.

## 0.6.1 concrete streaming response — working tree

Full methodology and the chunk-size comparison are in
[`benchmarks/results/streaming_response_0_6_1_20260916.md`](../benchmarks/results/streaming_response_0_6_1_20260916.md).
Windows 11, Core i5-12400, 32 GiB, MSVC release builds were used throughout.

The slow-reader probe independently reproduced the old result: a 256 MiB file
cost 256.57 MiB private memory with one client and 1026.36 MiB with four. With
128 KiB streaming frames the deltas were 0.34, 1.37, 4.96 and 9.39 MiB at 1, 4,
16 and 32 clients. The 32-client process returned to within 1.20 MiB of idle
after disconnect.

Three interleaved fresh-server release runs per cell:

| workload | baseline RPS / CPU us | streaming RPS / CPU us |
|---|---:|---:|
| 21 B static, C1 | 4,167 / 243.750 | 4,553 / 244.271 |
| 21 B static, C32 | 7,358 / 426.250 | 8,669 / 438.750 |
| 1 MiB static, C8 | 2,492 / 1,620.312 | 3,266 / 1,378.125 |

The 1 MiB p50 improved from 2.833 to 2.026 ms and p95 from 4.447 to
3.513 ms; p99 was 18.024 versus 18.264 ms and is inconclusive. Every candidate
RPS sample exceeded its paired baseline. These loopback, cache-warmed numbers
show the cost of Hamster's data path, not physical-disk throughput.

64, 128 and 256 KiB chunks were measured rather than assumed. At 32 slow
clients their private deltas were 5.34, 9.39 and 17.59 MiB. On the 1 MiB cell,
64 KiB paid the highest CPU from sixteen body reads, while 256 KiB retained 87%
more memory than 128 KiB without higher throughput. The implementation retains
128 KiB.

## 0.6.2 response write liveness — working tree

Full methodology and raw samples are in
[`benchmarks/results/response_liveness_0_6_2_20260916.md`](../benchmarks/results/response_liveness_0_6_2_20260916.md).

With `max_connections = 1`, a 256 MiB response, a non-reading client and a
two-second `write_progress_timeout`, the waiting healthy connection completed
after 2008.3 ms. The expected timeout produced zero stderr bytes. A separate
client reading about 36 KiB/s stayed connected for six seconds, three complete
timeout intervals.

Release A/B on the 22-byte loopback static path found no material C32
regression: median RPS was 9,030 baseline and 9,089 candidate, with 408.125 and
400.625 CPU us/request. Six C1 samples produced 4,546 versus 4,444 median RPS
and 245.938 versus 249.062 CPU us/request. The C1 point estimate is a 2.2% RPS
loss and 1.3% CPU increase, but within-arm RPS spread was about 10% and paired
signs were unstable after reversing run order. This supports “possible
low-single-digit C1 cost,” not a zero-cost claim or a demonstrated material
regression.

## Application request metadata / protocol v2 — working tree

Full raw samples and baseline construction are recorded in
[`APPLICATION_REQUEST_METADATA.md`](APPLICATION_REQUEST_METADATA.md). Windows
11, Core i5-12400, 32 GiB, MSVC release builds; trivial persistent PHP hello,
C1, 1,000 warm-ups and 30,000 measured requests. Four pairs alternated a v1
snapshot with current effective-authority routing against protocol v2.

| arm | RPS samples | combined CPU us/request samples | p50 ms samples |
|---|---|---|---|
| v1 | 5609, 6288, 6332, 6369 | 216.146, 195.833, 198.438, 188.542 | 0.168, 0.149, 0.146, 0.145 |
| v2 | 5715, 5751, 6408, 6285 | 209.375, 209.375, 184.896, 195.312 | 0.167, 0.165, 0.144, 0.145 |

Paired RPS and CPU signs split two/two. The repository script's upper-middle
medians are 6,332 versus 6,285 RPS. Within-arm variance is larger than that
difference. This run shows no material regression but cannot exclude a
low-single-digit cost; it is not evidence for a zero-cost claim.

## Reverse proxy v1 — working tree

Full tables, method and raw probe data:
[`../benchmarks/results/reverse_proxy_v1_20260924.md`](../benchmarks/results/reverse_proxy_v1_20260924.md).
Windows 11, Core i5-12400, 32 GiB, MSVC release, loopback. `benches/proxy.rs`
runs a Hyper upstream and a Hyper load generator in one process and Hamster as
a separate release process; three runs per cell, medians; Hamster shares the
host's 12 hardware threads with the bench process.

| cell | direct RPS / p50 ms | proxy RPS / p50 ms | Hamster CPU us/req | Hamster private MiB (end) |
|---|---|---|---:|---:|
| GET 23 B, C1 | 33,254 / 0.025 | 11,844 / 0.069 | 58.6 | 1.75 |
| GET 23 B, C32 | 70,644 / 0.424 | 62,708 / 0.499 | 64.1 | 6.01 |
| GET 64 MiB, C1 | 29.4 / 32.4 | 27.6 / 34.2 | 49,676 | 1.84 |
| POST 64 MiB, C1 | 35.3 / 26.4 | 26.5 / 34.1 | 46,445 | 1.83 |

Stalled exchanges cost 185-252 KiB each at the default 64 KiB HTTP/1 buffer
bound, independent of payload size. Raising `server.http1_max_buffer_size` to
128 KiB or more collapsed proxied large transfers on this host (417,792 bytes:
2.2 RPS, ~400 ms median, lower CPU); the collapse follows whichever reading
side is backpressured, and neither `TCP_NODELAY` nor a 1 ms timer resolution
changed it. A p95 of ~13 ms remained for proxied 1 MiB C1 at the default. A
follow-up investigation (same file, *Windows loopback send stall*) traced both
effects to one Windows loopback TCP send stall that also appears on direct
connections at a lower rate and reproduces without Hamster, Hyper or Tokio;
64 KiB stays as a measured conservative Windows default, not an optimum. A
four-pass interleaved static A/B against
`a7a31b4` showed pairwise deltas of -7.8, +0.4, +0.6 and -1.2% while the host
drifted 27%; no regression is detected, and one below about 8% would not be.

## TLS v1 — working tree

Full tables and method:
[`../benchmarks/results/tls_v1_20260925.md`](../benchmarks/results/tls_v1_20260925.md).
Windows 11, Core i5-12400, 32 GiB, MSVC release, loopback, Balanced plan.
`benches/tls.rs` runs Hamster as a separate release process with a cleartext
and a TLS listener on one static root, and a Hyper/rustls load generator in the
bench process; three runs per cell, medians. Session-to-session noise reached
20%, so TLS is compared with cleartext inside one table only.

| cell (final binary) | cleartext | TLS |
|---|---:|---:|
| keep-alive GET 23 B, C1, RPS | 5,705 | 5,816 |
| keep-alive GET 1 MiB, C1, MiB/s | 1,298 | 658 |
| keep-alive GET 64 MiB, C1, MiB/s / Hamster CPU per request | 1,580 / 43.2 ms | 1,038 / 64.7 ms |
| new connection per request, C1, conn/s / Hamster CPU per connection | 1,668 / 344 us | 651 / 786 us |
| idle keep-alive connection | 25.5 KiB | 38.5 KiB |
| stalled 1 GiB download, per connection (N=64) | 290 KiB | 243 KiB |
| 1 GiB to a 7 MiB/s reader, Hamster private max | 1.94 MiB | 2.23 MiB |

A four-round alternating A/B of the pre-TLS release binary against the TLS
build without a TLS listener detected no cleartext throughput, latency or CPU
regression at about 10% resolution (new connections at C8 were 0-5% lower in
every round, inside the noise). It did find about 4 KiB more per idle
cleartext connection while the TLS branch was inline in the connection task;
boxing that branch restored 25.3 KiB before versus 25.5 KiB after. The release
binary grew from 2,945,024 to 5,318,656 bytes.

## FastCGI operator-managed endpoints — Windows corrective pass (2026-10-01)

MSVC release build, Windows NT 10.0.26200.0, Core i5-1235U (12 logical
processors), loopback HTTP/1.1 with reused client connections. The
`benchmarks/fastcgi_windows.ps1` driver started a fresh Hamster and two fresh
operator-managed PHP 8.5.10 `php-cgi.exe -b` endpoints per run. Each endpoint
allowed one exchange; the fixture returned a validated 14-byte Hello or
28-byte JSON response from `fixtures/php-cgi/bench.php`. Each cell used 200
warm-up requests and three measured runs of at least six seconds. Errors were
counted, not omitted. CPU is process CPU time per successful HTTP response;
RAM is combined working set at the end of a run, not peak/private bytes.

| Workload / HTTP concurrency | RPS min / median / max | P50 / P95 / P99 ms (median run statistics) | Hamster / total PHP CPU µs per request | Hamster / total PHP RAM MiB | Errors |
|---|---:|---:|---:|---:|---:|
| Hello C1 | 172 / 186 / 187 | 2.9 / 24.0 / 27.7 | 1991 / 819 | 6.6 / 38.3 | 0 |
| Hello C4 | 520 / 580 / 623 | 4.8 / 24.6 / 30.1 | 2540 / 953 | 7.3 / 38.3 | 0 |
| Hello C16 | 572 / 580 / 1115 | 23.3 / 55.6 / 66.8 | 2425 / 1037 | 8.4 / 38.3 | 0 |
| Hello C32 | 498 / 708 / 1054 | 42.1 / 86.3 / 113.2 | 2596 / 809 | 9.8 / 38.3 | 0 |
| JSON C1 | 185 / 189 / 197 | 2.8 / 23.4 / 28.1 | 2062 / 714 | 6.6 / 38.3 | 0 |
| JSON C4 | 576 / 595 / 857 | 4.7 / 23.5 / 29.9 | 2504 / 1077 | 7.3 / 38.3 | 0 |
| JSON C16 | 605 / 997 / 1192 | 11.6 / 43.3 / 62.2 | 1766 / 676 | 9.0 / 38.3 | 0 |
| JSON C32 | 600 / 719 / 734 | 40.9 / 92.3 / 115.5 | 2501 / 981 | 9.2 / 38.3 | 0 |

A separate same-driver C16 run with **one** endpoint gave Hello
356 / 369 / 372 RPS and JSON 184 / 269 / 336 RPS (min/median/max); no errors.
Two endpoints improved capacity for this workload, but high run-to-run spread
at C16-C32 prevents a precise scaling claim. The driver does not isolate the
cost of a fresh backend TCP connection from PHP execution, Windows scheduling
and slot queueing. No connection-reuse optimization is justified by these
numbers alone. These small fixture responses are not an application benchmark
and are not comparable to historical persistent-worker measurements.

### Follow-up load and saturation check (2026-10-04)

Same release driver, machine, PHP fixture, loopback HTTP keep-alive and
operator-started `php-cgi.exe` as above; new binary includes the Unicode path
fix. Three fresh Hamster/PHP processes per cell, 100 warm-up requests, at
least eight measured seconds per run, `concurrency = 1` per endpoint,
`connect_timeout = 2 s`, `response_timeout = 10 s`. The one- and two-endpoint
groups ran sequentially, not interleaved; shared-host drift limits direct
scaling claims. Every measured response was validated and all cells had zero
errors. RAM is end-of-run working set, not a peak.

| Endpoints / workload / HTTP concurrency | RPS min / median / max | Median P50 / P95 / P99 ms | Median Hamster / PHP CPU µs per response | Median Hamster / PHP RAM MiB |
|---|---:|---:|---:|---:|
| 2 / Hello / C16 | 381 / 541 / 911 | 30.9 / 61.1 / 74.7 | 1597 / 643 | 9.4 / 38.3 |
| 2 / JSON / C16 | 321 / 365 / 400 | 44.0 / 74.6 / 88.2 | 2176 / 802 | 9.2 / 38.3 |
| 2 / Hello / C32 | 379 / 394 / 941 | 82.4 / 122.0 / 135.1 | 2192 / 765 | 10.0 / 38.4 |
| 2 / JSON / C32 | 764 / 871 / 962 | 32.7 / 70.3 / 87.2 | 1996 / 656 | 9.9 / 38.4 |
| 1 / Hello / C16 | 298 / 304 / 349 | 48.9 / 94.1 / 117.6 | 1849 / 642 | 7.9 / 19.4 |
| 1 / JSON / C16 | 357 / 395 / 520 | 30.6 / 92.0 / 109.6 | 1427 / 494 | 7.9 / 19.4 |
| 1 / Hello / C32 | 126 / 143 / 146 | 232.7 / 345.3 / 378.1 | 1431 / 620 | 8.9 / 19.4 |
| 1 / JSON / C32 | 141 / 142 / 169 | 226.6 / 303.1 / 325.6 | 1363 / 511 | 9.0 / 19.4 |

The C32 one-endpoint throughput collapse and latency rise are a measured
overload warning even though its 2 s slot timeout did not expire. The
two-endpoint cells also vary widely (for example Hello C16 381–911 RPS), so
these runs cannot isolate TCP connect cost, establish a reliable scaling
factor, or justify connection reuse. The fixture is intentionally tiny; an
operator should size endpoint count and timeouts against the real application.

### Windows FastCGI connect-path investigation (2026-10-04)

A profiling-only release probe (`profile_fastcgi_slot_connect_and_backend_head`
in `tests/php_cgi.rs`) used real operator-started PHP 8.5 `php-cgi.exe`,
HTTP keep-alive, and three fresh runs per cell. It timed slot admission,
backend TCP connect, FastCGI preamble write, and the wait from preamble to
CGI response head. The last stage includes endpoint scheduling and PHP, not
just script execution. At W1/C32 with the original Tokio async connect,
median HTTP latency was 220–385 ms, median slot wait 213–371 ms, connect
mean 5–11 ms with p95 around 16–21 ms, and backend-head mean below 1 ms.
Thus slot queueing dominated latency, while slow connect attempts limited
the rate at which the single slot could turn over.

A direct FastCGI client against the same `php-cgi` process had connect mean
about 0.45–1.23 ms. Ending the direct exchange at `FCGI_END_REQUEST` rather
than waiting for TCP EOF was slightly faster, disproving the proposed
early-slot-release explanation. Interleaved direct/Hamster/direct windows
reproduced a higher async-connect tail inside the Hamster path. The exact
Windows scheduler/IOCP cause is **not established**.

An interleaved profiling-only A/B swapped only the connect primitive while
keeping fresh TCP connections, the same endpoint and the same protocol.
Windows `std::net::TcpStream::connect_timeout` on Tokio's blocking pool beat
Tokio async connect in all 12 high-load paired rounds (three runs each of
W1/W2 at C16/C32), with zero errors. Example ranges: W1/C32 async 95–157
RPS versus blocking 1,926–1,983 RPS; W2/C32 async 290–593 versus blocking
1,311–3,199. Blocking-connect mean was typically 0.24–0.64 ms. These are
in-process profiling measurements, **not** production throughput figures.

The default-feature MSVC release binary was then measured by the existing
independent .NET driver, with three fresh Hamster/PHP processes per cell,
8 seconds measured, 100 warm-up requests, `connect_timeout = 2`, and no
profiling feature. All responses were validated; every cell had zero errors.
The table reports min/median/max RPS and median-run latency/CPU/RAM; RAM is
working set at run end. The one- and two-endpoint groups ran sequentially,
so host drift limits exact before/after and scaling percentages.

| Endpoints / workload / HTTP concurrency | RPS min / median / max | P50 / P95 / P99 ms | Hamster / PHP CPU µs per response | Hamster / PHP RAM MiB |
|---|---:|---:|---:|---:|
| 1 / Hello / C16 | 1,084 / 1,144 / 1,702 | 13.6 / 17.8 / 19.4 | 1,081 / 365 | 7.8 / 19.4 |
| 1 / Hello / C32 | 969 / 1,405 / 1,496 | 23.2 / 32.3 / 40.6 | 866 / 301 | 9.2 / 19.4 |
| 2 / Hello / C16 | 1,315 / 1,396 / 2,426 | 11.3 / 13.7 / 15.0 | 1,655 / 500 | 9.0 / 38.4 |
| 2 / Hello / C32 | 1,167 / 1,678 / 1,820 | 14.5 / 30.1 / 34.5 | 1,299 / 406 | 10.2 / 38.4 |
| 1 / JSON / C32 | 794 / 837 / 916 | 37.4 / 48.6 / 51.3 | 1,522 / 510 | 8.5 / 19.4 |
| 2 / JSON / C32 | 747 / 1,216 / 1,221 | 26.0 / 30.1 / 31.6 | 2,000 / 620 | 9.7 / 38.4 |

The previous table remains historical data, not rewritten. Its same-driver
W1/C32 Hello median was 143 RPS, but the runs were not interleaved; the
paired profiling A/B supports the improvement direction, not an exact
production regression/improvement percentage. Neither connection reuse nor
PHP endpoint lifecycle changed. Application workloads may have a different
dominant cost, and no native Linux result is implied.

### Windows FastCGI blocking-pool saturation follow-up (2026-10-04)

A deterministic unit probe restricted Tokio to one blocking thread and held
that thread while a FastCGI connect waited behind it. Before the correction,
the HTTP waiter expired at 114 ms but its exchange slot was still held at
368 ms. `JoinHandle::abort()` alone did not reclaim the queued closure's
captured claim. A per-connect handoff now reclaims a claim that the closure
has not taken; a separate semaphore caps queued/running blocking closures
to the location's endpoint-slot count, and excess attempts use async connect.
After correction, the 100 ms deadline returned at 109 ms and the slot was
reclaimed at 109 ms, before the blocker was released. Explicit cancellation
reclaimed a queued claim in 23–102 µs across two controlled runs. A closure
that already took the claim still retained the slot until it exited. With the
blocking-connect cap occupied,
the async fallback completed a local TCP connect in 1.5 ms without waiting
for the blocker. These are test timings, not network throughput measurements.

With a backend that accepted a complete request but stayed silent, shutdown
waited for the 400 ms response deadline, answered 504, released the slot and
finished in 412 ms; the request was not replayed. This is an application
response-stall case, not a TCP SYN-blackhole test. No firewall or unrelated
network configuration was changed.

The existing default-feature .NET release driver then ran Hello at C32,
three fresh processes per cell, 8 seconds measured, 100 warm-up requests,
`connect_timeout = 2`, PHP 8.5 NTS and zero errors:

| Endpoints | RPS min / median / max | Median P50 / P95 / P99 ms | Median Hamster / PHP CPU µs/response | Hamster / PHP RAM MiB |
|---|---:|---:|---:|---:|
| 1 | 587 / 643 / 880 | 53.9 / 69.5 / 76.6 | 1,938 / 633 | 8.7 / 19.4 |
| 2 | 240 / 910 / 1,210 | 34.2 / 51.9 / 64.6 | 2,418 / 875 | 9.8 / 38.3 |

These non-interleaved runs were substantially slower and more variable than
the preceding table, especially W2 run 3. They do **not** isolate the handoff
cost or establish a production regression. A profiling-only interleaved
async-vs-current-blocking A/B on the same PHP endpoints then favored current
blocking in 11 of 12 W1/W2 C16/C32 paired 3-second windows, all with zero
errors. At W1/C32, async was 235–373 RPS versus blocking 558–618; at
W2/C32, async was 545–754 versus blocking 1,357–1,698. The one contrary
pair was W1/C16 (async 440, blocking 425). Blocking connect p95 was around
1–1.3 ms across these windows; async frequently showed a 10–19 ms p95 tail.
This supports retaining the Windows blocking path while leaving the cause of
cross-run host variance unresolved. No exact before/after percentage is
claimed, and the in-process A/B is not the independent production driver.

## Structured access log A/B — order-balanced paired run (2026-10-12)

First measurement of `[server.access_log]` (`doc/ACCESS_LOG_0_8.md`). The two
arms differ only by the presence of that one section and are checked in as
`benchmarks/access_log_off.toml` and `benchmarks/access_log_on.toml`; the
logging arm appends JSON Lines to a file on the same disk.
`benchmarks/static_http.ps1` gained `-ConfigPath`, whose default keeps the
built-in configuration every earlier run used.

```powershell
cargo build --release --target x86_64-pc-windows-msvc
# five pairs, one run each, arms alternating; pairs 1-3 ran off first,
# pairs 4-5 ran on first
./benchmarks/static_http.ps1 -ConfigPath ./benchmarks/access_log_<arm>.toml `
  -Runs 1 -Requests 100000 -Concurrency 32 -WarmupRequests 1000
```

**Conditions, which bound what this run can claim.** Intel i5-1235U (2P+8E,
12 threads, 1.3 GHz base), Windows 11 Home 10.0.26300, measured during an
active desktop session: `LoadPercentage` was 81% before the run, with Chrome,
this agent session, `audiodg` and `RazerAppEngine` all consuming CPU. Absolute
throughput is therefore 3.0-4.0k RPS where the 0.5 admission runs on this
machine recorded 6.9-7.3k at the same concurrency. **These absolute numbers
must not be compared with any earlier entry**; only the paired arms are
comparable with each other.

| Pair | Order | off RPS | on RPS | on vs off |
|---|---|---:|---:|---:|
| 1 | off, on | 3,029 | 3,156 | +4.2% |
| 2 | off, on | 3,467 | 3,773 | +8.8% |
| 3 | off, on | 3,598 | 3,717 | +3.3% |
| 4 | on, off | 3,894 | 3,606 | -7.4% |
| 5 | on, off | 3,989 | 3,817 | -4.3% |

The three forward pairs all made the logging arm look **faster**, which cannot
be true of a change that only adds work. The ten runs in execution order were
3,029 / 3,156 / 3,467 / 3,773 / 3,598 / 3,717 / 3,606 / 3,894 / 3,817 / 3,989:
a monotonic warm-up drift that favours whichever arm ran second. Reversing the
order reversed the sign, which is what identifies the bias rather than
explaining it away.

Order-balanced over the five pairs:

| Measure | Balanced delta (on vs off) | Ordering bias |
|---|---:|---:|
| RPS | **-0.21%** | +/-5.6% |
| CPU per request | **+19.8 us (+2.0%)** on 1,001 us baseline | same drift |
| Working set | **+0.3-0.4 MiB** (10.6-10.9 vs 10.2-10.5) | drift-free |

**Conclusion.** This run rejects a material static-path regression from access
logging: the balanced RPS difference is within a fifth of a percent while the
ordering bias alone is +/-5.6%. It cannot resolve a small cost, and the CPU
figure (+2% per request) is the same order as the noise, so it is a direction,
not a measurement. The working-set increase is the queue and the writer
buffer and is the one consistent signal. A clean machine and the historical
500,000-request parameters are needed before any cost claim is made; until
then the honest statement is "no large regression found, small cost not
excluded".

**Completeness, which is not a timing claim.** The three logging runs wrote
303,000 records for 3 x (100,000 measured + 1,000 warm-up) requests, zero
`log_dropped` records, every record `"status":200`. The default 1,024-deep
queue lost nothing at this rate through the real release binary.

## Observability counters A/B — inconclusive, with the reason (2026-10-12)

Second measurement attempt of a 0.8 slice, this time the per-request counters
behind `[server.admin]` (`doc/OBSERVABILITY_0_8.md`). Arms differ only by that
one section and are checked in as `benchmarks/admin_off.toml` and
`benchmarks/admin_on.toml`; nothing scraped the administrative listener during
the runs, so the only difference on the request path is five relaxed atomics
per request and two per connection.

```powershell
cargo build --release --target x86_64-pc-windows-msvc
# five pairs, one run each; pairs 1-3 ran off first, pairs 4-5 ran on first
./benchmarks/static_http.ps1 -ConfigPath ./benchmarks/admin_<arm>.toml `
  -Runs 1 -Requests 100000 -Concurrency 32 -WarmupRequests 1000
```

Conditions: Intel i5-1235U (2 performance cores + 8 efficient cores, 12
threads, 1.3 GHz base), Windows 11 Home 10.0.26300. Unlike the access-log run
earlier the same day, the machine was quiet: `LoadPercentage` was **4%** before
the first run.

| Pair | Order | off RPS | on RPS | on vs off | off CPU us/req | on CPU us/req |
|---|---|---:|---:|---:|---:|---:|
| 1 | off, on | 5,203 | 3,768 | -27.6% | 672.7 | 1,000.2 |
| 2 | off, on | 3,821 | 4,028 | +5.4% | 968.3 | 925.5 |
| 3 | off, on | 3,916 | 4,637 | +18.4% | 908.6 | 787.5 |
| 4 | on, off | 6,062 | 5,337 | -12.0% | 598.9 | 653.9 |
| 5 | on, off | 5,445 | 5,478 | +0.6% | 630.8 | 661.3 |

Order-balanced: RPS **-3.5%** with an ordering bias of **+2.2%**, CPU
**+48.6 us/request**. Working set was 10.3-11.0 MiB with the counters off and
10.4-10.7 MiB with them on: no difference.

**This run does not resolve the cost, and the per-pair spread says why**: the
same comparison produced -27.6% and +18.4% on a quiet machine. The cause is
visible in the driver's own numbers rather than left as "variance". Across all
ten runs the **server process** used 3.44-3.77 effective cores — a 10% spread —
while throughput ranged 3,768-6,062 RPS, a 61% spread. The server was
CPU-saturated in every run and received nearly the same CPU time; what differed
was how much work that CPU delivered. On this processor that is the expected
signature of thread placement across performance and efficient cores, which the
scheduler chooses afresh for every process start, and the driver starts a fresh
server per run.

It also means `CPU_US_PER_REQUEST` here is a function of that placement, not of
per-request work: it moves inversely with throughput at nearly constant core
usage. The +48.6 us balanced CPU delta is therefore **not** attributable to the
counters, and cannot be: five relaxed atomic increments are tens of nanoseconds,
about four orders of magnitude below 48 us. For scale, 1% of this baseline is
roughly 7 us per request, so the change being measured is some three orders of
magnitude below what this driver can see on this machine.

**Conclusion.** No large regression: nothing in ten runs suggests a cost
anywhere near the measurement's own spread, and memory is unchanged. No cost
figure is claimed, and the analytical expectation (tens of nanoseconds per
request) is stated as analysis, not as a measurement.

**What a valid measurement needs here**, recorded so the next attempt does not
repeat this one: pin the server process to the performance cores, or measure on
a machine with homogeneous cores; use the in-memory `/api` route to remove
filesystem variance as the 0.5 admission comparison did; and use the historical
500,000-request parameters. The driver does not set affinity today.


## Downstream TCP_NODELAY — Linux A/B (2026-10-18)

Machine: cloud container, Ubuntu 24.04, 4 vCPU Intel Xeon @ 2.10 GHz, 16 GiB,
Linux 6.18. PHP 8.5.11 NTS built from the `php-8.5.11` tag. Release build of
`dev-linux` at `cd1dc9a` (base) against the same tree plus `set_nodelay(true)`
on accepted sockets (candidate). Client: `oha` 1.16.0 on the same host, closed
loop, keep-alive, one fresh server per run, 1,000 warm-up requests (200 for
FastCGI). Three runs per arm, interleaved A B B A A B per cell. CPU is
`/proc/<pid>/stat` user+system over the measured run divided by requests
(10 ms tick); RSS is `VmRSS` at the end of the run. No errors and no unexpected
status in any run.

The 0.5 PowerShell drivers need .NET and do not run here, so these numbers are
not comparable with the Windows rows above: different client, kernel and host.

| Cell | Requests | Arm | RPS min / median / max | Median-run P50 / P95 / P99 ms | Hamster / PHP CPU us/req | Hamster / PHP RSS MiB |
|---|---:|---|---|---|---|---|
| static 22 B, C1 | 2,000 | base | 23 / 23 / 23 | 43.98 / 44.49 / 48.04 | 680 / - | 6.2 / - |
| static 22 B, C1 | 2,000 | candidate | 2,783 / 3,261 / 3,502 | 0.271 / 0.449 / 0.656 | 270 / - | 6.2 / - |
| static 22 B, C32 | 20,000 | base | 820 / 831 / 848 | 43.97 / 47.98 / 48.14 | 279 / - | 8.3 / - |
| static 22 B, C32 | 20,000 | candidate | 11,307 / 11,562 / 11,614 | 2.690 / 4.510 / 5.621 | 210 / - | 8.9 / - |
| not_found, C1 | 100,000 | base | 19,853 / 19,910 / 20,194 | 0.045 / 0.063 / 0.089 | 24.5 / - | 6.2 / - |
| not_found, C1 | 100,000 | candidate | 18,996 / 19,385 / 20,007 | 0.046 / 0.067 / 0.096 | 25.0 / - | 5.8 / - |
| not_found, C32 | 500,000 | base | 109,541 / 118,289 / 121,455 | 0.224 / 0.567 / 0.870 | 14.4 / - | 6.8 / - |
| not_found, C32 | 500,000 | candidate | 112,247 / 116,182 / 119,045 | 0.231 / 0.558 / 0.861 | 14.2 / - | 6.6 / - |
| PHP hello, 1 worker, C1 | 20,000 | base | 7,455 / 7,737 / 7,831 | 0.117 / 0.178 / 0.266 | 89.5 / 33.0 | 6.3 / 27.1 |
| PHP hello, 1 worker, C1 | 20,000 | candidate | 6,417 / 7,434 / 7,520 | 0.121 / 0.188 / 0.290 | 91.0 / 33.5 | 5.9 / 27.0 |
| PHP hello, 4 workers, C32 | 50,000 | base | 30,124 / 30,812 / 31,040 | 0.988 / 1.402 / 2.332 | 45.8 / 28.8 | 7.8 / 108.4 |
| PHP hello, 4 workers, C32 | 50,000 | candidate | 30,226 / 31,209 / 31,941 | 0.962 / 1.449 / 2.854 | 43.0 / 28.2 | 7.4 / 108.6 |
| FastCGI JSON, 4 php-cgi children, C16 | 10,000 | base | 11,026 / 11,143 / 11,182 | 1.321 / 2.224 / 3.529 | 158 / 80 | 7.5 / 73.0 |
| FastCGI JSON, 4 php-cgi children, C16 | 10,000 | candidate | 10,948 / 11,069 / 11,852 | 1.340 / 2.210 / 3.668 | 157 / 80 | 7.2 / 74.0 |

Static file responses on Linux paid one delayed-ACK period per keep-alive
exchange: the head and the file body are separate writes, Nagle held the body
until the head was acknowledged, and the client delays that ACK by 40 ms. The
candidate removes it: 141x the base throughput at C1 and 14x at C32. Buffered
responses are a single write and did not change beyond the runs' own spread
(not_found -2.6% / -1.8%, PHP hello -3.9% / +1.3%, FastCGI -0.7%, every
candidate median inside the base min-max range or within 3% of it).

Not measured: Windows. The option now applies there too; whether Windows
static keep-alive had the same stall, and what the option changes there, was
not checked.

Static responses remain the slowest Linux cell: 270 us of Hamster CPU per
request at C1 against 25 us for not_found. The non-Windows `resolve_file`
performs four `tokio::fs` calls (metadata, canonicalize, open, metadata), each
a blocking-pool round trip, before the body's own reads; the Windows path
resolves in one blocking task. That is an observation for a later change, not
measured here.

Soak, candidate, same host, C32: 300,000 static requests at 11,178 RPS, Hamster
RSS 8.4 → 10.4 MiB; 600,000 PHP hello requests (4 workers) at 31,684 RPS,
Hamster 7.3 → 7.8 MiB and PHP 107.7 MiB unchanged. All responses 200.

## Linux release baseline — `ece1391` (2026-10-18)

Same host and conditions as the TCP_NODELAY A/B above: 4 vCPU Intel Xeon
@ 2.10 GHz, 16 GiB, Ubuntu 24.04, Linux 6.18, PHP 8.5.11 NTS, `oha` 1.16.0
on the same host. Driver: `benchmarks/linux_http.py` (checked in with this
entry), three runs per cell, a fresh server per run, 1,000 warm-up requests
(200 for FastCGI), keep-alive, nothing else running. The persistent worker
cells use `fixtures/php-worker/worker.php`; FastCGI uses one `php-cgi -b`
with `PHP_FCGI_CHILDREN=4` behind `concurrency = 4` and
`fixtures/php-cgi/bench.php`. Not comparable with the Windows rows: different
client, kernel and host.

| Cell | Requests | RPS min / median / max | Median-run P50 / P95 / P99 ms | Hamster / PHP CPU us/req | Hamster / PHP RSS MiB | Errors |
|---|---:|---|---|---|---|---:|
| static 22 B, C1 | 50,000 | 3,315 / 3,521 / 3,590 | 0.258 / 0.404 / 0.632 | 267.8 / - | 5.8 / - | 0 |
| static 22 B, C32 | 200,000 | 12,175 / 12,181 / 12,807 | 2.540 / 4.336 / 5.402 | 204.1 / - | 9.6 / - | 0 |
| not_found, C1 | 100,000 | 17,738 / 18,774 / 19,192 | 0.048 / 0.069 / 0.097 | 25.7 / - | 5.6 / - | 0 |
| not_found, C32 | 500,000 | 107,791 / 110,920 / 117,799 | 0.237 / 0.619 / 0.986 | 15.4 / - | 6.5 / - | 0 |
| PHP hello, 1 worker, C1 | 20,000 | 6,364 / 6,408 / 7,466 | 0.132 / 0.216 / 0.419 | 100.0 / 37.5 | 6.1 / 27.2 | 0 |
| PHP JSON, 1 worker, C1 | 20,000 | 7,237 / 7,847 / 7,965 | 0.117 / 0.172 / 0.252 | 88.5 / 32.5 | 5.8 / 27.2 | 0 |
| PHP echo 12 B, 1 worker, C1 | 20,000 | 6,487 / 6,697 / 6,848 | 0.137 / 0.194 / 0.257 | 127.0 / 34.5 | 6.0 / 27.2 | 0 |
| PHP hello, 4 workers, C4 | 50,000 | 19,047 / 19,083 / 19,119 | 0.189 / 0.335 / 0.498 | 70.2 / 35.0 | 6.2 / 108.5 | 0 |
| PHP hello, 4 workers, C32 | 50,000 | 30,633 / 31,082 / 32,717 | 0.970 / 1.400 / 2.758 | 44.0 / 28.6 | 7.4 / 108.7 | 0 |
| FastCGI hello, 4 children, C1 | 5,000 | 2,250 / 2,439 / 2,471 | 0.365 / 0.628 / 1.014 | 260.0 / 96.0 | 6.0 / 74.3 | 0 |
| FastCGI hello, 4 children, C4 | 10,000 | 7,954 / 8,288 / 8,382 | 0.451 / 0.727 / 0.941 | 190.0 / 85.0 | 6.3 / 74.2 | 0 |
| FastCGI JSON, 4 children, C16 | 10,000 | 11,251 / 11,985 / 12,506 | 1.248 / 2.059 / 2.719 | 152.0 / 78.0 | 7.2 / 76.1 | 0 |

The 1-worker PHP hello median (6,408) sits below the JSON cell (7,847) that
does more work; its max run (7,466) and the A/B above (7,434-7,737) place it
with the other two, so read the low median as this cell's run-to-run spread on
a shared cloud host, not as a hello-specific cost. At C1 the median exchange
is about 0.12-0.14 ms through a persistent worker and 0.37 ms through FastCGI,
which starts a fresh PHP request per exchange.

## Hamster vs FrankenPHP — Linux, same host (2026-10-18)

The first same-host comparison: both servers on one machine, the same PHP
version, interleaved, the same request mix. The earlier FrankenPHP entry above
combined cells from different runs and configurations and says it is not a
valid product comparison. The full report, written in Vietnamese like its
predecessor, is `doc/FRANKENPHP_LINUX_COMPARISON.md`.

**Conditions**

| | |
|---|---|
| Host | as in the Linux baseline above: 4 vCPU Xeon @ 2.10 GHz, Ubuntu 24.04, Linux 6.18, `oha` 1.16.0 on the same host |
| Hamster | release at `7611f32`; PHP 8.5.11 NTS |
| FrankenPHP | 1.13.1 (Caddy 2.11.7), built from its tag against a glibc `libphp.so` 8.5.11 ZTS with the same extensions |
| Repeat order | H F F H H F per cell, a fresh server per run |
| Warm-up | 1,000 requests (200 for classic) |
| CPU and RSS | whole process tree, as `benchmarks/linux_http.py` measures them |
| Driver | `benchmarks/frankenphp_linux.py` |

The official static FrankenPHP binary, run once the same way before the glibc
build, landed on the same side of every cell. No request failed or returned an
unexpected status.

**The four workloads**

| Workload | Hamster | FrankenPHP |
|---|---|---|
| Persistent worker, minimal | `fixtures/php-worker/worker.php` | an equivalent worker script |
| Classic | FastCGI to one `php-cgi` with 4 children | its in-process mode, 4 threads, on `fixtures/php-cgi/bench.php` |
| Static file | 22-byte file | Caddy `file_server` |
| Laravel 12 + Octane | `www/pms-scratch`, 4 workers | Octane's worker, 4 workers |

Laravel ran with `APP_ENV=production`, `APP_DEBUG=false`, array session and cache, and the same
`php.ini` with OPcache on for both.

Two runs of the same cells, median RPS, Hamster / FrankenPHP:

| Cell | Requests | Run 1 | Run 2 | Hamster / FrankenPHP CPU µs/req (run 1) |
|---|---:|---|---|---|
| Laravel `/login`, W4 C1 | 3,000 | 512 / 540 | 582 / 566 | 1,700 / 1,957 |
| Laravel `/login`, W4 C16 | 10,000 | 2,326 / 2,169 | 2,487 / 2,255 | 1,448 / 1,697 |
| Laravel welcome 81 KB, W4 C1 | 2,000 | 446 / 453 | 469 / 511 | 2,030 / 2,400 |
| Laravel welcome 81 KB, W4 C16 | 5,000 | 1,645 / 1,649 | 1,691 / 1,658 | 1,898 / 2,200 |
| worker hello, W1 C1 | 20,000 | 8,157 / 4,110 | 7,251 / 3,865 | 114 / 297 |
| worker JSON, W1 C1 | 20,000 | 7,212 / 3,729 | 7,412 / 3,944 | 126 / 324 |
| worker echo 12 B, W1 C1 | 20,000 | 6,300 / 3,573 | 6,117 / 3,495 | 170 / 321 |
| worker hello, W4 C4 | 50,000 | 20,490 / 14,130 | 20,148 / 14,083 | 98 / 166 |
| worker hello, W4 C32 | 50,000 | 32,465 / 16,904 | 30,171 / 18,733 | 72 / 142 |
| classic hello, C1 | 5,000 | 2,287 / 3,061 | 2,278 / 3,610 | 380 / 388 |
| classic JSON, C16 | 10,000 | 11,264 / 14,832 | 11,355 / 14,867 | 237 / 167 |
| static 22 B, C1 | 50,000 | 3,728 / 7,622 | 3,467 / 7,249 | 250 / 154 |
| static 22 B, C32 | 200,000 | 12,585 / 43,089 | 12,524 / 40,611 | 200 / 62 |

**Laravel throughput is a tie.**

- The two runs straddle parity, from 0.92x to 1.10x Hamster / FrankenPHP.
- Per-run ranges overlap.
- Hamster used 9-18% less CPU per request in all eight Laravel cells.
- FrankenPHP's one process held 125-170 MiB RSS; Hamster's process tree held 239-262 MiB with four worker processes.

**Elsewhere the gaps are large and repeat in both runs.**

- The minimal persistent worker is 1.4-2.0x faster on Hamster.
- At W1 C1, Hamster uses about 180 µs less CPU per request.
- FrankenPHP is 1.3-1.6x faster in classic mode and 2.0-3.4x faster on static files.

Latency percentiles, ranges, RSS and the static-binary run are in the report. Not measured:

- TLS, HTTP/2 and HTTP/3, or compression;
- a database-backed application;
- failure, recycle or soak behaviour;
- any host other than this one.

## Downstream TCP_NODELAY — Windows A/B (2026-10-18)

The Linux entry above measured `set_nodelay(true)` on accepted connections as
a 141x fix at C1. The option applies on Windows too and was unmeasured there,
which `AGENTS.md` requires for a hot-path change. This is that measurement.

```powershell
cargo build --release --target x86_64-pc-windows-msvc            # candidate
# base: the same tree with the one `set_nodelay` line removed
./benchmarks/static_http.ps1 -Executable <arm>.exe -ConfigPath <shared>.toml `
  -Runs 1 -Requests 20000 -Concurrency 1 -WarmupRequests 1000     # C1
./benchmarks/static_http.ps1 -Executable <arm>.exe -ConfigPath <shared>.toml `
  -Runs 1 -Requests 100000 -Concurrency 32 -WarmupRequests 1000   # C32
```

Conditions: Intel i5-1235U (2 performance cores + 8 efficient cores, 12
threads, 1.3 GHz base), Windows 11 Home 10.0.26300, 12% background load before
the run. Both arms built from this tree and differ only by that one line; both
serve the same static file through the same configuration file, with the .NET
driver's keep-alive client on the same host. Three pairs per cell, arms
alternating, pair 2 reversed so the order bias can be seen.

| Cell | Pair | Order | base RPS | candidate RPS | candidate vs base |
|---|---|---|---:|---:|---:|
| static, C1 | 1 | base first | 2,797 | 2,964 | +6.0% |
| static, C1 | 2 | candidate first | 2,973 | 3,911 | +31.6% |
| static, C1 | 3 | base first | 3,669 | 3,603 | -1.8% |
| static, C32 | 1 | base first | 4,939 | 4,708 | -4.7% |
| static, C32 | 2 | candidate first | 5,061 | 3,910 | -22.7% |
| static, C32 | 3 | base first | 5,120 | 4,890 | -4.5% |

**Windows has no delayed-ACK stall to fix.** That is the result that matters,
and it does not depend on the spread: the base arm's C1 p50 was 0.245-0.328 ms
against the candidate's 0.243-0.316 ms, where the Linux base arm sat at 44 ms.
Nagle and the client's delayed acknowledgement do not interact this way on
Windows loopback with this client, so the option buys nothing here.

At C32 every pair made the candidate slower: -4.7%, -22.7%, -4.5%. The two
same-order pairs agree at -4.6%; including the reversed pair the balanced
estimate is -13.7%, but that pair's candidate run is the slowest of all six and
ran first, so the honest reading is "a consistent cost of roughly 5%, which
this host cannot resolve more precisely". A cost is physically plausible: with
Nagle off, a head and a body go out as two packets instead of one coalesced
one, and on loopback the packet rate is the whole cost. The C1 spread (2,797 to
3,911 RPS, 40%) is the machine, as recorded in the two 0.8 entries above.

**The option is kept on Windows even so, and this is the reason.** Both arms
here are loopback, where the local stack acknowledges immediately and no
delayed-ACK period can appear. A remote Windows client delays acknowledgements
by up to 200 ms by default, and a head-then-body response is exactly the shape
that waits for one. This run cannot rule that in or out, so it cannot justify
removing a guard against a 200 ms stall to recover about 5% of a loopback
packet-rate cell. What it does justify is not claiming the Linux fix as a
Windows improvement.

Not measured: any remote client, on either platform; TLS; and the PHP and
FastCGI cells on Windows, which are single-write responses that the Linux A/B
found unaffected.


## Hamster vs FrankenPHP — Windows, same host, and the FastCGI/static fixes (2026-10-19)

Driver: `benchmarks/frankenphp_windows.py` (new), the Windows counterpart of
`frankenphp_linux.py`. Same cells plus a `baseline` group (404 with no file or
PHP) and static 64 KiB / 1 MiB. Each cell runs each arm three times in the
order A B B A A B, a fresh server per run; reported values are the median run.
Client `oha` 1.16.0 on the same host, HTTP/1.1 keep-alive. CPU is user+kernel
time of the server's process tree (plus the four `php-cgi` processes in
Hamster's classic cells) over the measured run, divided by requests.

Conditions: Windows 11 Pro 26200, 12 logical CPUs, on-access scanning enabled,
release `x86_64-pc-windows-msvc` builds. Hamster uses the repository PHP 8.5.10
NTS (`php.exe` workers, `php-cgi.exe` for classic: four processes on four
ports, `concurrency = 1` each). FrankenPHP 1.12.7 (Caddy 2.11.4, PHP 8.5.10
ZTS), `num_threads` = workers + 1, `num_threads 4` for classic, its own
`php.ini` through `PHPRC`. Laravel cells use the stand-in `www/pms-scratch`
built by `prepare_scratch_app.ps1` (not the PMS), OPcache on for both.

Run-to-run drift of the host was about 15% between groups (FrankenPHP's own
static C1 median moved from 4,749 to 4,089 between two groups), so only ratios
inside one interleaved group are compared.

### Before the changes (`4d933fc`)

| Cell | Hamster RPS | FrankenPHP RPS | Ratio | CPU us/req H / F |
|---|---:|---:|---:|---|
| static 22 B C1 | 5,769 | 4,749 | 1.21 | 174 / 225 |
| static 22 B C32 | 9,728 | 12,578 | 0.77 | 316 / 313 |
| static 64 KiB C32 | 8,234 | 9,673 | 0.85 | 424 / 411 |
| static 1 MiB C8 | 4,899 | 4,366 | 1.12 | 1,231 / 1,144 |
| worker hello W1 C1 | 6,438 | 3,797 | 1.70 | 202 / 298 |
| worker hello W4 C32 | 39,995 | 20,249 | 1.98 | 173 / 288 |
| classic hello C1 | 1,516 | 3,698 | 0.41 | 747 / 266 |
| classic json C16 | 6,844 | 18,078 | 0.38 | 825 / 330 |
| laravel /login C1 / C16 | 710 / 3,043 | 798 / 3,234 | 0.89 / 0.94 | 1,411 / 1,490, 1,428 / 1,489 |
| laravel welcome C1 / C16 | 644 / 2,421 | 706 / 2,465 | 0.91 / 0.98 | 1,438 / 1,664, 1,838 / 1,881 |

### Where the cost was

- `baseline` (404, no file, no PHP): Hamster 24-34 us of CPU per request
  against Caddy's 41-78, so the HTTP layer was never the gap.
- A direct FastCGI client against one `php-cgi`: a new connection per request
  cost 320-330 us of wall time and 120-135 us of `php-cgi` CPU; a kept
  connection (`FCGI_KEEP_CONN`) 66-72 us and 37-63 us.
- `benches/windows_filesystem -- operations`: each filesystem call through the
  blocking pool cost 37-70 us of CPU, same-file metadata stopped scaling at
  about 40,000 per second whatever the concurrency, and the full static
  resolution sequence cost 220 us at C1.
- A build that skipped FastCGI script resolution for repeated paths ran the
  classic cells 1.75x (C1) and 1.85x (C16) faster than the build with the
  first three fixes, Hamster's own CPU falling from 206-289 to 75-81 us.

### Changes measured

1. FastCGI kept connections (`keep_connections`, default on).
2. Windows static and FastCGI lookups open the candidate first and query
   metadata only if that open is refused (a metadata query is itself an open
   on Windows); a static GET of <= 64 KiB is read in the same blocking task.
3. A FastCGI response that arrived whole with its head ends its exchange
   before it is handed to Hyper.
4. FastCGI script-resolution cache (`resolve_cache`, default 1 s; owner
   decision).

### A/B against `4d933fc`, changes 1-3 (interleaved, same group)

| Cell | Base RPS | New RPS | Ratio | CPU us/req base / new |
|---|---:|---:|---:|---|
| not_found C1 / C32 (control) | 21,381 / 121,123 | 20,018 / 123,253 | 0.94 / 1.02 | 28 / 30, 29 / 31 |
| static 22 B C1 | 4,858 | 5,163 | 1.06 | 204 / 169 |
| static 22 B C32 | 9,012 | 12,072 | 1.34 | 348 / 284 |
| static 64 KiB C32 | 8,531 | 11,399 | 1.34 | 422 / 322 |
| static 1 MiB C8 | 4,637 | 4,941 | 1.07 | 1,200 / 1,172 |
| classic hello C1 | 1,527 | 3,869 | 2.53 | 712 / 250 |
| classic json C16 | 6,985 | 13,003 | 1.86 | 812 / 439 |

The control cells did not change code; their spread is the noise floor. The
A/B of all four changes against `4d933fc` was started and stopped before it
finished (see the measurement defect below) and is not reported.

### After all four changes, against FrankenPHP

| Cell | Hamster RPS | FrankenPHP RPS | Ratio | CPU us/req H / F | p99 ms H / F |
|---|---:|---:|---:|---|---|
| not_found C1 / C32 | 20,899 / 113,770 | 15,416 / 109,194 | 1.36 / 1.04 | 28 / 76, 33 / 43 | 0.12 / 0.15, 0.62 / 2.18 |
| static 22 B C1 | 5,076 | 4,184 | 1.21 | 175 / 254 | 0.42 / 0.45 |
| static 22 B C32 | 12,071 | 11,821 | 1.02 | 292 / 350 | 3.28 / 8.36 |
| static 64 KiB C32 | 11,354 | 9,680 | 1.17 | 340 / 424 | 3.65 / 27.21 |
| static 1 MiB C8 | 4,765 | 3,769 | 1.26 | 1,203 / 1,309 | 2.97 / 3.90 |
| worker hello / json / echo W1 C1 | 5,754 / 5,654 / 5,424 | 3,420 / 3,493 / 3,313 | 1.68 / 1.62 / 1.64 | 209-243 / 320-327 | 0.30 / 0.51 |
| worker hello W4 C4 | 22,428 | 11,337 | 1.98 | not reported | 0.29 / 0.69 |
| worker hello W4 C32 | 35,533 | 17,304 | 2.05 | 169 / 325 | 1.43 / 5.05 |
| classic hello C1 | 5,805 | 3,414 | 1.70 | 162 / 344 | 0.38 / 0.55 |
| classic json C16 | 23,091 | 17,423 | 1.33 | 205 / 380 | 0.99 / 1.79 |
| laravel /login C1 / C16 | 649 / 2,890 | 737 / 2,918 | 0.88 / 0.99 | 1,641 / 1,521, 1,548 / 1,616 | 2.36 / 2.20, 7.10 / 7.35 |
| laravel welcome C1 / C16 | 530 / 2,265 | 593 / 2,141 | 0.89 / 1.06 | not reported, 1,941 / 2,103 | 2.91 / 2.80, 9.18 / 10.06 |

Zero errors and zero unexpected statuses in every run. Memory, private bytes
(commit charge), which does not count shared pages once per process: Laravel
W4 94-113 MiB for Hamster against 101-127 for FrankenPHP; the 240-260 MiB
reported before for Hamster on Linux was RSS, which does. The remaining loss
is Laravel at C1 (0.88-0.89); the HTTP and FastCGI layers are not where it is
(inference: the Laravel adapter's request reconstruction in PHP; not
profiled).

**Measurement defect, found and fixed during this run.** The first version
of the driver found a server's descendants by parent process ID. Windows
reuses process IDs and keeps a child's recorded parent ID after the parent
exits, so unrelated processes were counted -- the Laravel welcome C1 and
worker W4 C4 cells reported 4,782 and 181 MiB of private bytes, and their CPU
may include foreign processes -- and, because the same tree was used to stop
the server, an unrelated application (the operator's VS Code) was killed.
The driver now stops only the process it started and counts a descendant only
if it was created after its parent. The two cells' memory and CPU are not
reported; their RPS is unaffected. Not yet re-run with the fixed driver: the
full A/B against `4d933fc`, and those two cells.

## Native Windows comparison — PHP 8.5.12-1 and new icon (2026-11-01)

The current 0.8.0 MSVC release artifact embeds Owner's Concept 02 icon.
This is a new performance baseline, **not an A/B of that icon or PHP update**.
No production request path was changed in this pass. Full method, artifact
hashes, every cell's RPS min/median/max, median P50/P95/P99, server-tree CPU,
working set/private bytes and raw evidence are in
[the measured report](../benchmarks/results/frankenphp_windows_20261101.md).

Windows 11 Home 10.0.26300, i5-1235U / 12 logical CPUs; Hamster uses isolated
official PHP 8.5.12-1 NTS; FrankenPHP 1.13.4 / Caddy 2.11.7 uses PHP 8.5.12
TS (PHP DLL matches the official Windows -1 archive). oha 1.16.0, loopback
HTTP/1.1 keep-alive. Thirteen cells, three fresh processes per arm ordered
H F F H H F, 1,000 warm-up requests (200 classic), ten seconds generating
measured requests and `-w` to drain the last requests. **3,834,582 requests,
zero errors/unexpected statuses.** The small static file is actually 23 B
(CRLF); the raw driver's legacy label is 22 B. Selected median RPS:

| Cell | Hamster | FrankenPHP |
| --- | ---: | ---: |
| static small C1 / C32 | 1390 / 3092 | 1142 / 3052 |
| static 1 MiB C8 | 1367 | 819 |
| worker Hello W1 C1 | 1519 | 867 |
| worker Hello W4 C32 | 6979 | 5148 |
| classic JSON, four slots, C16 | 3602 | 1716 |

Do not infer a stable classic speedup: FrankenPHP's three classic JSON runs
span **1119–5039**, crossing Hamster's 3313–3622 range. W4 also varies widely,
and static-small C32 is near parity. A retained F W4/C4 outlier took 39.645 s
to complete its requests; a six-run, unchanged-workload repeat with full client
summary/outer timing did not reproduce that interval (250,755 more requests,
zero errors), but did reproduce broad throughput variation. Its cause is
unresolved, not attributed to FrankenPHP. See both separate raw records;
the repeat does not replace the outlier. This shared-host run cannot support
precise universal speedup claims or direct percentages against the older
8.5.10/other host-state rows. No framework, fault/retry, TLS or Linux
qualification is implied. Operator/system PHP and Services were not replaced.

### Supplemental Laravel / heavy PHP / overload (2026-11-01)

[Full results and method](../benchmarks/results/frankenphp_windows_20261101_laravel_heavy.md),
[technical assessment and proposed next work](PERFORMANCE_ASSESSMENT_WINDOWS_20261101.md).
The same release/runtime/host, three fresh processes per arm, warm-up and
10-second measured sending windows. Laravel is a disposable 12.69.2 + Octane
2.20.0 skeleton with config/views cached, OPcache, array session/cache and
in-memory SQLite, not PMS or a business/database workload. Heavy CPU/body
functions are shared across the adapters and checked before/after each load.

| Cell | Hamster median successful RPS | FrankenPHP median successful RPS |
| --- | ---: | ---: |
| Laravel `/login` W4 C1 / C16 | 119 / 617 | 156 / 451 |
| Laravel Welcome W4 C1 / C16 | 229 / 753 | 255 / 722 |
| SHA256×20000 W4 C16 | 235 | 223 |
| POST 1 MiB → digest W4 C16 | 514 | 146 |
| Hello W4 C64 | 6916 | 3885 |
| Hello W4 C128 | 3810 | 3580 |

Laravel: 110,490 measured HTTP 200; heavy matrix: 573,648 HTTP 200 plus 589,260
controlled 503, no transport errors/other statuses. All 503s were Hamster C128:
total ~23k HTTP responses/s is **not** PHP goodput. Its goodput drops from C64;
the closed-loop client increases offered load when rejections are fast, so
use a fixed-arrival-rate experiment before changing admission policy. Mixed
200/503 latency is not successful-request latency.

Do not inherit Hello's advantage for frameworks: Welcome C1's three Hamster
runs (190–233 RPS) were below FrankenPHP's (251–260); `/login` still has broad
overlap/noise. Preserve initial failed preparation evidence: first Hamster
Laravel preflight 504 remains unexplained; the driver-generated empty Caddy
environment argument was separately reproduced/fixed and is not a backend
crash. No runtime optimization was made from these measurements. The full
report carries min/median/max, latency/CPU/memory and the persisted raw runs.

### 2026-11-01 — Windows Node.js core HTTP supplement

[Full method, spread, latency/CPU/RAM and interpretation](../benchmarks/results/node_windows_20261101.md),
[54 raw runs](../benchmarks/results/node_windows_20261101.jsonl),
[runtime/binary/source identities](../benchmarks/results/node_windows_20261101.jsonl.meta.json).
Node 26.10.0 core HTTP/cluster, isolated PHP 8.5.12-1 NTS, release MSVC Hamster,
oha 1.16.0, same Windows i5-1235U host. Nine cells, three fresh process trees
per arm, H N N H H N, 1000-request warm-up and ten seconds sending with -w.
6,431,035 expected responses (3,477,322 HTTP 200; 2,953,713 HTTP 404), zero
transport/unexpected status errors; all 54 pre/post response checks passed.

Median expected-status RPS H/N: 404 C1 10467/8253, C32 52534/26894; static
23 B C32 4368/4081, 1 MiB C8 1523/1149; Hello W1/C1 2455/7572, W4/C32
12733/30594; JSON W4/C32 13215/36084; SHA256x20000 W4/C16 384/96;
POST 1 MiB digest W4/C16 792/1061. Report retains every run and independent
median percentiles/resources; Node POST throughput is higher but median
P95/P99 are worse. Do not claim one winner for all workloads or percentiles.

The current checkout already had PHP frame-write changes before the Node
pass. Release rebuilt to SHA256
D1E2B14CF48611844762B5C1B3CC6D13EEAD8DA0D87825A6803071FC63F74163,
different from the earlier FrankenPHP rows. No direct three-way same-binary
comparison or attribution of old/new differences to that change is valid.
This pass changed benchmark tooling/docs, not production runtime code.

Node includes a cluster primary + N workers even W1; 404/static use one Node
HTTP worker vs Hamster's default multithread Tokio. CPU quotas, safety
policies, admission and process boundaries are not equivalent. Both sides
serve identical success bodies, but 404 differs (Hamster 9 B, Node empty).
Node static is a fixture allowlist, not a qualified general-purpose server.
Lower Hamster end RAM here is not a peak/leak result or a minimum-Node claim.
No Laravel-to-Node framework equivalence or Linux result is asserted.

### 2026-11-01 — FrankenPHP retest, current Hamster binary

[Report](../benchmarks/results/frankenphp_windows_20261101_current.md),
[first 42 timed rows](../benchmarks/results/frankenphp_windows_20261101_current.jsonl),
[remaining 36](../benchmarks/results/frankenphp_windows_20261101_current_remaining.jsonl),
[cold phase probe](../benchmarks/results/frankenphp_windows_20261101_cold_probe.json).
Same D1E2... release binary as Node pass, FrankenPHP 1.13.4 / PHP 8.5.12,
NTS PHP 8.5.12-1, oha 1.16.0, Windows i5-1235U. Thirteen predeclared cells,
H F F H H F, three fresh trees/arm, warm-up 1000 and ten-second oha -w.
78 timed runs, 5,125,180 expected responses, zero transport/unexpected status
errors in timed data, 78 pre/post checks passed. Independent medians and
RPS min/median/max are in the report; no older baseline is rewritten.

Median H/F RPS: Hello W1/C1 2396/1234, W4/C32 14331/7290; JSON W4/C32
14484/5672; POST 1 MiB 897/343; CPU 456/404 (ranges overlap). Laravel login
C1 274/322, C16 1644/1119; Welcome C1 423/441, C16 884/930 (overlap).
Static 23 B C32 4097/4333 also overlaps; static 1 MiB C8 2074/1324.
Do not inherit Hello's result for frameworks or equate lower private bytes
with lower summed WS. Configuration retains W workers plus W+1 spare
FrankenPHP classic threads. No three-way interleaved Node comparison.

**One extra H Laravel preflight failed 504**, before warm-up/timed rows of
that cell. Driver aborted; continuation used a new clone/processes, no
transparent replay. Report this failure alongside steady-state data.
Three diagnostic-only fresh H4 trees on one scratch app gave 200 in
3725.75/133.40/73.54 ms; gateway took 3505.56/120.87/48.63 ms and included
120 additional files each. This localizes a slow first framework path in
the probe, NOT the root cause of the original five-second failure. Default
request_timeout stayed five seconds. No production optimization/fix made.

### 2026-11-01 — Laravel analysis: response boundary and script-lifetime controls

[Analysis/proposal](LARAVEL_WINDOWS_PERFORMANCE_ANALYSIS_PROPOSAL_20261101.md),
[probe evidence](../benchmarks/results/laravel_windows_analysis_20261101_probes.json).
No new throughput score. A marker-gated Symfony Response::send probe on the
actual FrankenPHP runtime delivered the full response before callback tail
completion. H's response commit follows all Octane/external cleanup. The
boundary difference is confirmed; its share of measured latency is not.

The Octane 2.20 PHP worker script defaults MAX_REQUESTS to 1000, independently
of engine max_requests=0. Runtime control with unset MAX_REQUESTS and 4200
Laravel requests produced 8 starts / 4 script ends at exactly 1000, all 200.
The prior driver did not pin the script cap or record historical effective env/
recycle counts. Preserve historical RPS as observed configurations; do not
interpret them as an isolated adapter comparison at equal generation lifetime.
Pin/record the cap for future controls. Zero is not OFF in that script's loop.
Probe statuses/counters are lifecycle evidence, not an additional benchmark.

### 2026-12-12 — Linux static: one blocking task and opened-descriptor containment

Raw: [`linux_static_ab_20261212.jsonl`](../benchmarks/results/linux_static_ab_20261212.jsonl).
Host: cloud container, 4 vCPU Intel Xeon @ 2.30 GHz, 15 GiB RAM, Linux,
rustc 1.97.0, oha 1.17.0 on the same host. `benchmarks/linux_http.py --runs 3
--bin base --bin candidate static`: A B B A A B per cell, fresh server per run,
warm-up 1,000, file `public/index.html` (22 B). Base is `dev` at `58a2943`;
candidate is the same tree with the non-Windows `resolve_file` change. Both
release builds. Every response 200, no transport errors.

| Cell | Binary | RPS min / median / max | p50 / p99 ms | Hamster CPU µs/req | RSS MiB |
|---|---|---|---|---:|---:|
| static 22 B C1 | base | 4,287 / **4,410** / 4,759 | 0.214 / 0.373 | 227 | 7.3 |
| | candidate | 10,115 / **10,834** / 11,625 | 0.085 / 0.178 | 88 | 6.5 |
| static 22 B C32 | base | 14,044 / **14,909** / 15,789 | 2.096 / 4.253 | 154 | 11.2 |
| | candidate | 60,374 / **61,490** / 63,805 | 0.490 / 1.240 | 41 | 9.0 |

The same A/B on the FastCGI cells (`fcgi`, php-cgi 8.3.6, 4 children) moved
within noise (C1 9,052 / 9,494; C4 22,021 / 21,773; C16 28,123 / 30,184 RPS
median, base / candidate), as expected: FastCGI resolution already ran in one
blocking task.

### 2026-12-12 — Hamster vs FrankenPHP 1.14.1, Linux, same host

Raw: [`frankenphp_linux_20261212.jsonl`](../benchmarks/results/frankenphp_linux_20261212.jsonl).
`benchmarks/frankenphp_linux.py` unchanged: H F F H H F per cell, fresh
server per run, same host as above. Hamster is the candidate build above.
FrankenPHP is the official static release binary `frankenphp-linux-x86_64`
v1.14.1 (Caddy 2.11.9, embedded PHP 8.6.0 ZTS), SHA-256 `b1684408…61428ad`.
**Not like for like on PHP:** Hamster's workers and php-cgi are the host's
PHP 8.3.6 NTS, FrankenPHP embeds PHP 8.6.0. Static cells involve no PHP.
Median RPS of three runs; p99 and resources from the median run.

| Cell | Hamster RPS | FrankenPHP RPS | H/F | p99 ms H / F | CPU µs/req H / F | RSS MiB H / F |
|---|---:|---:|---:|---|---|---|
| static 22 B C1 | 11,587 | 8,483 | 1.37 | 0.18 / 0.28 | 83 / 147 | 7 / 73 |
| static 22 B C32 | 50,420 | 56,592 | 0.89 | 1.47 / 6.36 | 50 / 50 | 9 / 73 |
| worker hello W1 C1 | 9,807 | 5,336 | 1.84 | 0.18 / 0.40 | 100 / 232 | 38 / 102 |
| worker json W1 C1 | 9,217 | 6,105 | 1.51 | 0.19 / 0.40 | 105 / 201 | 38 / 103 |
| worker echo 12 B W1 C1 | 8,511 | 4,283 | 1.99 | 0.19 / 0.57 | 133 / 262 | 38 / 103 |
| worker hello W4 C4 | 26,039 | 17,124 | 1.52 | 0.33 / 0.71 | 76 / 140 | 132 / 110 |
| worker hello W4 C32 | 37,552 | 20,112 | 1.87 | 2.49 / 4.92 | 60 / 126 | 132 / 111 |
| classic hello C1 | 11,117 | 4,280 | 2.60 | 0.15 / 0.48 | 70 / 280 | 77 / 103 |
| classic json C16 | 31,792 | 20,376 | 1.56 | 0.85 / 2.57 | 65 / 124 | 93 / 106 |

Static C32 still trails in throughput with a much lower tail. The classic
cells turned from 0.76 (18/10, PHP 8.5.11 on both sides, FrankenPHP glibc
build) to 1.56 here; FastCGI connection reuse (`3c438fe`) and the different
PHP builds both changed since, so this run does not attribute the swing.
Laravel was not measured in this run: the host has no prepared application.

### 2026-12-12 — static file work inline on the connection thread (Linux)

Raw: [`linux_static_io_ab_20261212.jsonl`](../benchmarks/results/linux_static_io_ab_20261212.jsonl).
`benchmarks/linux_http.py static`, three runs per binary, same host as above.
Base is dev `805ec95` (one blocking-pool task per request). Candidate adds
`static_io`, default `auto`, which runs the open, the containment check and
the small read on the connection's runtime thread when the root is on a local
filesystem; the test root is on ext4, so the candidate ran inline.

A one-off probe before the change (same driver, `not_found` cells as the
ceiling of the HTTP stack) put the cost: dev served 11,786 / 58,520 RPS at
C1 / C32, the same code with the blocking-pool hand-off removed served
21,383 / 118,276, and the `not_found` handler served 25,937 / 184,038. The
hand-off cost about 55 µs of Hamster CPU per request at C1; the system calls
themselves fit in the remaining 8 µs over `not_found`.

| Cell | Binary | RPS min / median / max | p50 / p99 ms | Hamster CPU µs/req | RSS MiB |
|---|---|---|---|---:|---:|
| static 22 B C1 | base | 11,200 / **11,399** / 11,743 | 0.084 / 0.133 | 85 | 6.0 |
| | candidate | 19,560 / **19,575** / 20,046 | 0.047 / 0.084 | 28 | 6.3 |
| static 22 B C32 | base | 47,074 / **48,132** / 59,297 | 0.639 / 1.472 | 54 | 8.3 |
| | candidate | 95,732 / **102,293** / 113,990 | 0.269 / 1.037 | 23 | 7.1 |

### 2026-12-12 — Hamster static vs FrankenPHP 1.14.1 after `static_io`

Raw: [`frankenphp_linux_static_io_20261212.jsonl`](../benchmarks/results/frankenphp_linux_static_io_20261212.jsonl).
`benchmarks/frankenphp_linux.py static`, same method and FrankenPHP binary as
the 1.14.1 run above; Hamster is the `static_io` candidate.

| Cell | Hamster RPS | FrankenPHP RPS | H/F | p99 ms H / F | CPU µs/req H / F | RSS MiB H / F |
|---|---:|---:|---:|---|---|---|
| static 22 B C1 | 20,764 | 12,120 | 1.71 | 0.08 / 0.18 | 27 / 99 | 6 / 70 |
| static 22 B C32 | 111,167 | 58,874 | 1.89 | 0.97 / 5.21 | 22 / 49 | 7 / 74 |

### 2026-12-12 — PHP worker and Laravel vs FrankenPHP 1.12.0, same PHP 8.5.3

Raw: [`frankenphp_linux_php85_20261212.jsonl`](../benchmarks/results/frankenphp_linux_php85_20261212.jsonl).
`benchmarks/frankenphp_linux.py worker laravel`, same host and method.

- **Why 1.12.0:** Laravel 12.x does not boot on PHP 8.6 (the embedded PHP of
  FrankenPHP 1.14.1). PHP 8.6 raises an `E_WARNING` for session handlers
  without `create_sid()`/`validateId()`, and Laravel turns warnings into
  exceptions during Octane's worker boot. FrankenPHP 1.12.0 is the newest
  official static release found with PHP 8.5 (8.5.3, Caddy 2.11.2), SHA-256
  `6b1d36a1…985a663ff`.
- **Same PHP on both sides:** Hamster's `php/8.5/php` (git-ignored) was a
  wrapper running `frankenphp php-cli` from that same binary, so both arms ran
  PHP 8.5.3 ZTS with the same extensions and the same `php.ini`.
- **RSS is not comparable in this run:** each Hamster worker process is a whole
  FrankenPHP binary (Go runtime and Caddy included) used as a PHP CLI, about
  140 MiB each. With an ordinary PHP CLI the W4 worker cells measured 132 MiB
  in the 1.14.1 run above.
- **Laravel:** the scratch application from
  `fixtures/php-worker/pms/prepare_scratch_app.sh` (Laravel 12, Octane 2,
  tymon/jwt-auth), no config or route cache on either side. The driver now
  pins Octane's `MAX_REQUESTS` to 1,000,000 (Octane's FrankenPHP worker script
  otherwise restarts every 1,000 requests; Hamster's Laravel worker does not
  recycle on a count) and passes the Laravel environment to the FrankenPHP
  process too, because releases before 1.14 do not expose worker `env` values
  through `getenv()`.

| Cell | Hamster RPS | FrankenPHP RPS | H/F | p99 ms H / F | CPU µs/req H / F |
|---|---:|---:|---:|---|---|
| worker hello W1 C1 | 10,659 | 6,682 | 1.60 | 0.16 / 0.33 | 92 / 188 |
| worker json W1 C1 | 10,893 | 6,550 | 1.66 | 0.16 / 0.37 | 90 / 190 |
| worker echo 12 B W1 C1 | 8,631 | 6,719 | 1.28 | 0.17 / 0.30 | 128 / 164 |
| worker hello W4 C4 | 27,924 | 22,576 | 1.24 | 0.28 / 0.52 | 73 / 104 |
| worker hello W4 C32 | 41,941 | 29,767 | 1.41 | 1.51 / 3.34 | 53 / 83 |
| laravel /login W4 C1 | 808 | 902 | 0.90 | 1.61 / 1.79 | 1160 / 1230 |
| laravel /login W4 C16 | 2,978 | 2,949 | 1.01 | 7.70 / 10.12 | 1157 / 1269 |
| laravel welcome W4 C1 | 637 | 770 | 0.83 | 2.16 / 2.05 | 1480 / 1465 |
| laravel welcome W4 C16 | 2,023 | 2,223 | 0.91 | 11.32 / 11.86 | 1562 / 1662 |

Hamster uses less CPU per Laravel request in three of four cells but trails at
one connection. Hamster's Laravel worker holds the response until Octane's
cleanup (terminate, sandbox flush, upload removal) has succeeded, so a client
at C1 waits for cleanup; FrankenPHP's Octane client sends first and cleans up
after.

**Experiment, not shipped.** Raw:
[`frankenphp_linux_laravel_early_commit_experiment_20261212.jsonl`](../benchmarks/results/frankenphp_linux_laravel_early_commit_experiment_20261212.jsonl).
The same run with `laravel_octane_client.php` edited to write the response
frame as soon as Octane produced it (cleanup after, as FrankenPHP does):

| Cell | Hamster RPS | FrankenPHP RPS | H/F |
|---|---:|---:|---:|
| laravel /login W4 C1 | 874 | 852 | 1.03 |
| laravel /login W4 C16 | 3,837 | 3,209 | 1.20 |
| laravel welcome W4 C1 | 795 | 677 | 1.17 |
| laravel welcome W4 C16 | 2,225 | 2,093 | 1.06 |

FrankenPHP's own medians moved by up to 12% between these two runs, so read the
ratios with that noise. The edit drops the guarantee in the worker's header
comment: Rust would treat the worker as free once the response arrived, so a
request sent to it while a cleanup was failing could get a 502. Shipping it
safely needs a protocol step that tells Rust when cleanup has finished, separately from the response; that is an owner decision and is not
part of this change.

### 2026-12-12 — static validators, conditional requests and ranges (Linux)

Raw: [`linux_static_validators_ab_20261212.jsonl`](../benchmarks/results/linux_static_validators_ab_20261212.jsonl).
`benchmarks/linux_http.py --runs 5 static`, three rounds, order alternated
(round 2 runs base first). Base is the `static_io` build from dev `728da48`.
Candidate adds `ETag`, `Last-Modified` and `Accept-Ranges` to every file
response (about 85 bytes more per response) and checks the conditional and
`Range` headers. Same 4-core host as above, root on ext4 (inline).

A timing probe on the response builder before the run: building the
validators with `format!` cost 290 ns per response; writing them by hand cost
74 ns. The whole 200 response went from 146 ns to about 300 ns. Reserving
header-map room up front made both slower (178 / 350 ns), so it was dropped.

| Round | Cell | Binary | RPS min / median / max | p50 / p99 ms | Hamster CPU µs/req |
|---|---|---|---|---|---:|
| 1 | static 22 B C1 | candidate | 22,556 / **22,788** / 23,275 | 0.041 / 0.070 | 25.2 |
| | | base | 21,615 / **22,416** / 24,346 | 0.042 / 0.073 | 24.6 |
| 1 | static 22 B C32 | candidate | 112,525 / **117,205** / 137,494 | 0.232 / 0.885 | 20.8 |
| | | base | 113,688 / **131,137** / 144,643 | 0.207 / 0.805 | 18.2 |
| 2 | static 22 B C1 | base | 22,954 / **23,406** / 24,619 | 0.040 / 0.068 | 24.0 |
| | | candidate | 21,086 / **23,085** / 23,540 | 0.040 / 0.069 | 25.0 |
| 2 | static 22 B C32 | base | 107,031 / **119,989** / 139,094 | 0.226 / 0.901 | 19.6 |
| | | candidate | 100,809 / **119,973** / 135,573 | 0.223 / 0.921 | 19.9 |
| 3 | static 22 B C1 | candidate | 19,933 / **22,189** / 22,561 | 0.043 / 0.072 | 25.4 |
| | | base | 19,296 / **21,774** / 22,879 | 0.043 / 0.073 | 25.8 |
| 3 | static 22 B C32 | candidate | 96,821 / **104,822** / 129,837 | 0.259 / 1.045 | 23.1 |
| | | base | 100,042 / **113,733** / 137,117 | 0.242 / 0.908 | 21.0 |

FACT: at C1 the two are within run-to-run noise (−1.4% to +1.9%). At C32
round 2 is a tie and rounds 1 and 3 put the candidate 8–11% lower, inside a
min–max spread of about 30% for both binaries; Hamster CPU per request is
about 1.6 µs higher at C32 on average. INFERENCE: most of that is writing and
parsing the larger response on a host where oha shares the four cores, not the
120–170 ns of header building. The same headers are what Caddy's file server
sends, so the FrankenPHP comparison below is like for like.

### 2026-12-12 — Hamster static vs FrankenPHP 1.14.1 with validators

Raw: [`frankenphp_linux_static_validators_20261212.jsonl`](../benchmarks/results/frankenphp_linux_static_validators_20261212.jsonl).
`benchmarks/frankenphp_linux.py static` (order H F F H H F), Hamster is the
validators candidate. Both now send `ETag`, `Last-Modified` and
`Accept-Ranges: bytes`, and both answer `If-None-Match` with 304 and a single
`Range` with 206 (checked with curl on the same file).

| Cell | Hamster RPS | FrankenPHP RPS | H/F | p99 ms H / F | CPU µs/req H / F | RSS MiB H / F |
|---|---:|---:|---:|---|---|---|
| static 22 B C1 | 19,334 | 10,074 | 1.92 | 0.08 / 0.24 | 29 / 119 | 6 / 70 |
| static 22 B C32 | 120,019 | 63,586 | 1.89 | 0.90 / 4.72 | 20 / 45 | 7 / 74 |

### 2026-12-12 — precompressed sidecars (Linux)

Raw: [`linux_static_precompressed_ab_20261212.jsonl`](../benchmarks/results/linux_static_precompressed_ab_20261212.jsonl),
[`linux_static_precompressed_cost_20261212.jsonl`](../benchmarks/results/linux_static_precompressed_cost_20261212.jsonl).
Same 4-core host. Base is the validators build (dev `c511547`); candidate adds
`precompressed`. The driver's static location does not set the key, so this
A/B checks that the unconfigured path did not move (`linux_http.py --runs 5
static`, two rounds, order reversed in the second):

| Round | Cell | Binary | RPS min / median / max | p99 ms | Hamster CPU µs/req |
|---|---|---|---|---|---:|
| 1 | static 22 B C1 | candidate | 19,983 / **22,866** / 23,656 | 0.070 | 25.6 |
| | | base | 19,464 / **22,323** / 23,212 | 0.072 | 26.0 |
| 1 | static 22 B C32 | candidate | 109,037 / **111,159** / 124,575 | 0.900 | 21.9 |
| | | base | 99,845 / **114,504** / 123,466 | 0.862 | 21.4 |
| 2 | static 22 B C1 | base | 18,764 / **20,473** / 21,346 | 0.074 | 27.6 |
| | | candidate | 19,452 / **19,732** / 21,841 | 0.079 | 28.4 |
| 2 | static 22 B C32 | base | 91,364 / **113,794** / 131,386 | 0.921 | 21.2 |
| | | candidate | 96,872 / **122,912** / 140,502 | 0.885 | 19.4 |

The configured path, measured directly with oha 1.17.0 (`-n 50000 -c 1`, one
server process, three runs per cell, no separate warm-up) against a location
with `precompressed = ["br", "gzip"]`:

| Cell | RPS (three runs) | median |
|---|---|---:|
| `a.html`, no `Accept-Encoding` | 20,046 / 20,794 / 20,950 | 20,794 |
| `a.html`, `br`, sidecar `a.html.br` served | 20,680 / 20,864 / 21,039 | 20,864 |
| `b.html`, `br`, no sidecar (one failed open) | 21,962 / 22,100 / 22,617 | 22,100 |

FACT: no cell differs beyond run-to-run noise; the extra open for a sidecar
does not show at this resolution. The third cell ran last and was the
fastest, which is the host warming, not a cheaper path.

### 2026-12-12 — HTTPS and HTTP/2 against FrankenPHP (Linux)

Raw: [`tls_linux_http2_20261212.jsonl`](../benchmarks/results/tls_linux_http2_20261212.jsonl),
[`linux_static_http2_ab_20261212.jsonl`](../benchmarks/results/linux_static_http2_ab_20261212.jsonl).
Same 4-core host; oha 1.17.0 on the same machine with `--insecure`.
`benchmarks/tls_linux.py`: both servers on one self-signed P-256 certificate,
each with its own default TLS settings, runs ordered H F F H H F with a fresh server
and a 1,000-request warm-up each; RPS listed min / median / max of three, p99,
CPU and RSS from the median run. Hamster has `server.tls.http2 = true` and
serves `public/` (22 B `index.html`); FrankenPHP 1.14.1 `file_server` on the
same directory, and for the worker cell the same worker script as
`frankenphp_linux.py` with 4 workers. Connections are kept open, so handshakes
are not in the numbers. "h2 4x8" means 4 connections with 8 concurrent
streams each.

| Cell | Hamster RPS | FrankenPHP RPS | median ratio | p99 ms (H / F) | CPU µs/req (H / F) | RSS MiB (H / F) |
|---|---|---|---:|---|---|---|
| static 22 B h1 C1 | 18,110 / 19,074 / 20,861 | 9,343 / 11,478 / 11,697 | 1.66 | 0.08 / 0.21 | 29.8 / 104.0 | 9 / 72 |
| static 22 B h1 C32 | 89,155 / 91,936 / 97,460 | 57,597 / 62,086 / 62,897 | 1.48 | 1.17 / 5.97 | 26.2 / 45.8 | 11 / 77 |
| static 22 B h2 1x1 | 15,086 / 15,586 / 15,932 | 4,253 / 4,400 / 4,516 | 3.54 | 0.10 / 0.63 | 37.8 / 290.0 | 9 / 72 |
| static 22 B h2 4x8 | 71,379 / 77,453 / 80,171 | 23,573 / 24,944 / 25,171 | 3.11 | 0.92 / 4.59 | 33.0 / 115.4 | 11 / 80 |
| static 22 B h2 1x32 | 43,606 / 45,863 / 46,722 | 16,173 / 18,116 / 19,826 | 2.53 | 1.36 / 4.31 | 42.0 / 130.9 | 12 / 78 |
| worker hello W4 h2 4x8 | 36,628 / 38,392 / 38,523 | 18,685 / 19,889 / 20,444 | 1.93 | 1.39 / 3.89 | 64.2 / 124.6 | 582 / 114 |

FACT: Hamster leads every cell, by 1.5x on HTTPS/1.1 at C32 up to 3.5x on a
single HTTP/2 stream; FrankenPHP spends 1.7x to 7.7x the CPU per request on
the static cells.
FACT: the worker cell's Hamster RSS (582 MiB) is the sum over five processes,
and each PHP CLI worker counts its own mappings, including shared ones; it is
not comparable to FrankenPHP's single-process figure. Whether it differs from
earlier W4 rows, which used another PHP build, was not checked.
HYPOTHESIS: FrankenPHP's low single-stream HTTP/2 rate (4,400 RPS, 290 µs CPU
per request) is Go's HTTP/2 server cost on this host; not profiled.

Cleartext HTTP/1.1 A/B to check the serving path did not move
(`linux_http.py --runs 5 static`; base = dev 11bb945 with precompressed
sidecars, candidate = this change; second round in reverse order):

| Round | Cell | Binary | RPS min / median / max | p99 ms | Hamster CPU µs/req |
|---|---|---|---|---:|---:|
| 1 | static 22 B C1 | candidate | 20,180 / **21,576** / 23,948 | 0.074 | 26.4 |
| 1 | static 22 B C1 | base | 20,589 / **22,063** / 23,543 | 0.070 | 26.0 |
| 1 | static 22 B C32 | candidate | 100,732 / **115,077** / 122,122 | 0.914 | 20.5 |
| 1 | static 22 B C32 | base | 104,512 / **119,251** / 123,078 | 0.935 | 20.0 |
| 2 | static 22 B C1 | base | 19,133 / **20,351** / 21,734 | 0.079 | 27.2 |
| 2 | static 22 B C1 | candidate | 18,310 / **20,724** / 22,216 | 0.079 | 27.4 |
| 2 | static 22 B C32 | base | 98,391 / **104,327** / 113,276 | 1.004 | 23.2 |
| 2 | static 22 B C32 | candidate | 99,873 / **101,119** / 108,981 | 1.027 | 24.3 |

FACT: C1 differs by -2.2% and +1.8% and C32 by -3.5% and -3.1% across the two
rounds; earlier rounds on this host spread up to 8% at C32. No regression is
claimed or ruled out below that resolution.

### 2026-12-12 — Laravel: respond before cleanup (Linux)

Raw: [`frankenphp_linux_laravel_respond_before_cleanup_20261212.jsonl`](../benchmarks/results/frankenphp_linux_laravel_respond_before_cleanup_20261212.jsonl)
(48 rows, field `run` 1-6).

- **Command:** `python3 benchmarks/frankenphp_linux.py --frankenphp <fp-v1.12.0>
  --oha <oha> --laravel www/pms-scratch --respond-before-cleanup laravel`, run six
  times back to back after `cargo build --release`. Each run alternates three
  rounds per server per cell, so the 18 Hamster rounds of a cell can be paired
  with the FrankenPHP round taken next to them.
- **Host, binaries, PHP and application:** as in the FrankenPHP 1.12.0 entry
  above (4 vCPU, kernel 6.18, the same FrankenPHP binary as PHP CLI on both
  sides, the same `php.ini`, the same scratch Laravel 12 / Octane 2 app).
- **Hamster:** this branch on dev `4b8a66b` with `php.respond_before_cleanup =
  true`. FrankenPHP has no such switch; its Octane worker always answers before
  cleanup.
- **What changed since the "Experiment, not shipped" table above:**
  1. The response is sent before cleanup through the protocol's
     `RESPONSE_BEFORE_CLEANUP` / `CLEANUP_DONE` kinds, so the server knows when
     the worker may run the next request.
  2. The worker's stdout pipe is grown to 256 KiB on Linux. Profiling one
     worker serving the 80 KiB welcome page, PHP's write of the response frame
     took about 100 µs through the default 64 KiB pipe and about 50 µs after.
  3. `protocol.php` copies the response body once instead of three times and
     reads integers with `unpack` offsets instead of `substr`.
  4. A request that arrives while a worker cleans up is written to its pipe
     during the cleanup when its frame is at most 32 KiB, so PHP starts on it
     right after `CLEANUP_DONE`.
  5. Idle workers are taken last in, first out. In separate W4 C1 runs (not the
     driver) this moved `/login` from 1,011-1,034 to 1,138-1,155 RPS and the
     welcome page from 735-847 to 914-966 RPS.

Medians over all 18 rounds; "paired" is the median of the 18 per-round
Hamster/FrankenPHP ratios, and "wins" counts rounds where Hamster was faster.

| Cell | Hamster RPS | FrankenPHP RPS | H/F | paired | wins | p99 ms H / F | CPU µs/req H / F |
|---|---:|---:|---:|---:|---:|---|---|
| laravel /login W4 C1 | 1,006 | 946 | 1.06 | 1.05 | 12/18 | 1.46 / 1.58 | 1078 / 1152 |
| laravel /login W4 C16 | 3,368 | 2,962 | 1.14 | 1.12 | 18/18 | 7.78 / 9.68 | 1051 / 1239 |
| laravel welcome W4 C1 | 766 | 738 | 1.04 | 1.03 | 15/18 | 1.85 / 2.17 | 1448 / 1552 |
| laravel welcome W4 C16 | 2,440 | 2,263 | 1.08 | 1.08 | 18/18 | 9.98 / 12.22 | 1442 / 1664 |

No errors or unexpected statuses on either side.

FACT: Hamster's median is ahead in all four cells, and at C16 it was faster in
every round. FACT: at C1 the margin (3-6%) is smaller than the run-to-run
spread on this host; per-run ratios ranged 0.92-1.20 for `/login` C1 and
0.99-1.23 for welcome C1, so a single run can show either server ahead.

INFERENCE: at C1 the remaining time is Laravel itself. An instrumented copy of
the worker serving the welcome page with one worker spent about 1,090 µs of
about 1,160 µs per request inside Octane's `handle`, about 30 µs decoding the
request and building the Symfony request, about 75 µs encoding and writing the
response (47 µs of it the pipe write), and waited about 20 µs for the next
request.

- **RSS:** still not comparable (about 700 MiB against 210 MiB), for the reason
  given in the 1.12.0 entry: each Hamster worker is a whole FrankenPHP binary
  used as a PHP CLI.
- **Not measured here:** the default mode (`respond_before_cleanup` off). Items
  2, 3 and 5 also apply to it.

### 2026-12-13 — Runtime compression against FrankenPHP `encode` (Linux)

Raw: [`frankenphp_linux_compress_20261213.jsonl`](../benchmarks/results/frankenphp_linux_compress_20261213.jsonl)
(36 rows; field `run` is 1-3, or `baseline` for the run without compression;
field `frankenphp` names the release used).

- **Host:** not the host of the earlier entries. The container was rebuilt on
  a 4 vCPU "Intel Xeon Processor @ 2.10GHz", kernel 6.18.44. Laravel cells
  run at roughly half the absolute RPS of the 2.30 GHz host, for both servers;
  only ratios taken on this host are compared below.
- **Hamster:** branch `claude/runtime-compression` on dev `63354da`, release
  build, `compress = ["zstd", "br", "gzip"]` on the location.
- **FrankenPHP:** `encode zstd br gzip` in the site block. The compress cells
  use 1.14.1 (Caddy 2.11.9) serving the file with `file_server`; the Laravel
  cells use 1.12.0 (PHP 8.5.3) as in the earlier Laravel entries, with
  `php.respond_before_cleanup = true` on Hamster.
- **Requests:** oha 1.17.0 with `Accept-Encoding: gzip, deflate, br, zstd`
  (Chrome's), so both servers answer with zstd. Checked by hand with curl on
  the page this branch generates: Hamster sends 13,588 bytes of zstd with an
  exact `Content-Length` and a weak ETag, FrankenPHP 13,682 bytes chunked.
  The page is cut from `doc/CONFIGURATION.md`, so its bytes follow that file.
- **Commands:** `python3 benchmarks/frankenphp_linux.py --frankenphp <fp-v1.14.1>
  --oha <oha> compress` once; `... --frankenphp <fp-v1.12.0> --laravel
  www/pms-scratch --respond-before-cleanup --compress laravel` three times;
  the same without `--compress` once as the baseline on this host.

Medians of all rounds of a cell (3 rounds per server per run).

| Cell | Hamster RPS | FrankenPHP RPS | H/F | p99 ms H / F | CPU µs/req H / F | rounds |
|---|---:|---:|---:|---|---|---:|
| compress html 32 KiB zstd C1 | 2,262 | 958 | 2.36 | 0.98 / 2.23 | 327 / 1100 | 3 |
| compress html 32 KiB zstd C32 | 11,510 | 6,252 | 1.84 | 6.73 / 42.20 | 298 / 558 | 3 |
| laravel /login W4 C1, compressed | 557 | 515 | 1.08 | 3.59 / 3.32 | 1790 / 2023 | 9 |
| laravel /login W4 C16, compressed | 2,198 | 2,114 | 1.04 | 11.37 / 13.65 | 1606 / 1754 | 9 |
| laravel welcome W4 C1, compressed | 353 | 278 | 1.27 | 5.50 / 6.22 | 2900 / 3675 | 9 |
| laravel welcome W4 C16, compressed | 1,521 | 1,052 | 1.45 | 15.95 / 28.15 | 2324 / 3140 | 9 |
| laravel /login W4 C1, baseline | 568 | 553 | 1.03 | 3.55 / 2.96 | 1787 / 1910 | 3 |
| laravel /login W4 C16, baseline | 2,384 | 2,173 | 1.10 | 10.31 / 12.78 | 1481 / 1714 | 3 |
| laravel welcome W4 C1, baseline | 404 | 462 | 0.87 | 4.75 / 4.28 | 2495 / 2305 | 3 |
| laravel welcome W4 C16, baseline | 1,655 | 1,593 | 1.04 | 14.37 / 15.52 | 2130 / 2304 | 3 |

No errors or unexpected statuses on either side.

FACT: with compression on both sides Hamster is ahead in every cell, by 2.36x
and 1.84x on the 32 KiB page and 1.27x and 1.45x on the 80 KiB Laravel
welcome page. Per-run ratios for the compressed welcome page were 1.29, 1.42,
1.18 (C1) and 1.28, 1.42, 1.44 (C16).

FACT: turning compression on cost Hamster 13% of its welcome-page RPS at C1
(404 to 353) and FrankenPHP 40% (462 to 278); on `/login`, whose page is
smaller, neither moved beyond the run-to-run spread.

FACT: the single baseline run on this host had Hamster behind on the welcome
page at C1 (0.87). On the 2.30 GHz host 18 paired rounds put it ahead (1.04,
per-run 0.99-1.23). One run of three rounds does not settle which holds on
this host; it is to be measured again before any claim about it.

### 2026-12-13 — Fewer server threads beside PHP workers, direct dispatch (Linux)

Raw: [`frankenphp_linux_threads_fp1141_20261213.jsonl`](../benchmarks/results/frankenphp_linux_threads_fp1141_20261213.jsonl),
[`frankenphp_linux_threads_fp1120_20261213.jsonl`](../benchmarks/results/frankenphp_linux_threads_fp1120_20261213.jsonl).
Same host as the runtime-compression entry above (4 vCPU Xeon @ 2.10 GHz).

Two changes on branch `claude/worker-throughput`:

- **Thread count.** Without `server.threads` the server now runs on the CPUs
  that the PHP workers leave over, at least 2: on this host with 4 workers,
  2 threads instead of 4. Configurations without PHP workers keep one thread
  per CPU.
- **Direct dispatch.** A request that finds no job queued ahead of it hands
  its job to an idle worker itself instead of waking the dispatcher task.

**Cause, measured before the change** (dev `93e4635`, `php_w4` from
`benchmarks/linux_http.py`, oha on the same host, `/proc/<pid>/stat` around
one 40,000-request run): at 4 connections the server spent 29.5 µs user and
33.0 µs system CPU per request, the four PHP workers 26.2 and 6.2 µs. The
server, which only moves bytes, cost more than PHP. With
`TOKIO_WORKER_THREADS` set, the same binary served 24.9k req/s on 1 thread,
23.4k on 2 and 21.1k on 4, and spent 18.0 / 25.0 / 26.0 µs user per request.

**A/B, same host, binaries interleaved** (5 runs each, median req/s; `dev` is
`93e4635`, `direct` adds direct dispatch, `both` adds the thread default):

| Cell | dev | direct | both | both / dev |
|---|---:|---:|---:|---:|
| worker hello W1 C1 | 7,171 | 8,718 | 8,473 | 1.18 |
| worker hello W4 C4 | 19,826 | 20,339 | 22,555 | 1.14 |
| worker hello W4 C32 | 29,986 | 28,138 | 35,068 | 1.17 |

**Against FrankenPHP after the change** (`benchmarks/frankenphp_linux.py`,
3 rounds per server, median; p99 in µs; CPU µs per request, server and PHP):

FrankenPHP 1.14.1 (PHP 8.6 embedded; Hamster runs PHP 8.5.3 from FrankenPHP 1.12.0's binary):

| Cell | Hamster | FrankenPHP | H/F | before | p99 µs H / F | CPU µs H / F |
|---|---:|---:|---:|---:|---|---|
| static 22 B C1 | 12,649 | 5,650 | 2.24 | 1.97 | 424 / 593 | 43 / 212 |
| static 22 B C32 | 71,555 | 33,054 | 2.16 | 1.94 | 1,655 / 8,779 | 33 / 86 |
| worker hello W1 C1 | 6,067 | 3,475 | 1.75 | 1.71 | 784 / 931 | 107 / 348 |
| worker json W1 C1 | 6,110 | 3,457 | 1.77 | 1.61 | 783 / 881 | 106 / 352 |
| worker echo 12 B W1 C1 | 6,837 | 3,356 | 2.04 | 1.70 | 374 / 839 | 136 / 344 |
| worker hello W4 C4 | 19,336 | 13,139 | 1.47 | 1.40 | 567 / 1,041 | 103 / 183 |
| worker hello W4 C32 | 37,099 | 16,275 | 2.28 | 1.73 | 1,411 / 6,087 | 72 / 153 |
| classic hello 4 C1 | 6,974 | 2,728 | 2.56 | 2.24 | 567 / 858 | 102 / 444 |
| classic json 4 C16 | 21,677 | 14,256 | 1.52 | 1.66 | 2,003 / 3,708 | 103 / 175 |

FrankenPHP 1.12.0 (both sides PHP 8.5.3):

| Cell | Hamster | FrankenPHP | H/F | before | p99 µs H / F | CPU µs H / F |
|---|---:|---:|---:|---:|---|---|
| worker hello W1 C1 | 8,187 | 4,232 | 1.93 | 1.61 | 407 / 710 | 87 / 288 |
| worker json W1 C1 | 7,213 | 4,221 | 1.71 | 1.57 | 552 / 752 | 96 / 289 |
| worker echo 12 B W1 C1 | 7,364 | 4,385 | 1.68 | 1.56 | 359 / 575 | 124 / 270 |
| worker hello W4 C4 | 21,063 | 15,055 | 1.40 | 1.32 | 489 / 931 | 94 / 158 |
| worker hello W4 C32 | 38,523 | 19,650 | 1.96 | 1.65 | 1,449 / 5,258 | 67 / 125 |

"before" is the ratio of the same cell measured on this host with dev
`93e4635` earlier the same day (`base` runs, not committed as separate files;
the table above them in this entry has the A/B).

FACT: worker hello at 4 workers and 32 connections went from 1.65-1.73x to
1.96-2.28x FrankenPHP. FACT: at 4 workers and 4 connections it is 1.40-1.47x,
still under the 1.5x target. FACT: absolute numbers for both servers moved
by up to 30% between runs on this host (static C1 FrankenPHP 8,017 then
5,650), so only ratios taken in the same run are compared.
INFERENCE: what remains at 4 connections is wake-up latency between the
server, the worker processes and oha on 4 shared CPUs, not CPU: Hamster used
103 µs of CPU per request against FrankenPHP's 183.

### 2026-12-13 — Laravel page of one million rows, no pagination (Linux)

Asked for: a Laravel page that means something, in place of the welcome page:
one million database rows on one page, without pagination.

**The page.** `benchmarks/laravel_rows.py` fills `bench_rows` in the scratch
application's SQLite database with 1,000,000 deterministic rows (id, name,
email, city, amount, date) and adds `GET /rows`, which reads them with the
query builder's `cursor()` and renders every row into one HTML table with
Blade. The page is 139,609,930 bytes. The `rows` group of
`benchmarks/frankenphp_linux.py` runs that script and measures the page.

**What it needed first.** Hamster could not serve it: a response was one
protocol frame of at most 8 MiB, so the page failed (and the default 5 s
`request_timeout` ended it first). A worker now sends a larger response as
`PART`/`LAST_PART` frames that Hamster joins back, up to the new
`php.max_response_size` (default 512 MiB); see `doc/PHP_WORKER.md`,
"Responses larger than a frame". The harness's Hamster Laravel pool sets
`request_timeout = 120`. FACT: `curl` received the same 139,609,930 bytes from
both servers (`cmp` found no difference).

**Setup.** Same host as the entries above (4 vCPU Xeon @ 2.10 GHz, 16 GB),
FrankenPHP 1.12.0, whose PHP 8.5.3 is also the binary Hamster's workers run.
FrankenPHP 1.14.1 embeds PHP 8.6, which this application does not boot under
(a deprecation in `ArraySessionHandler` stops the Octane worker), so it is not
used here. 4 workers each, `memory_limit = 512M`, OPcache on, order H F F H H
F, warmup of one request per connection; C1 measures 5 requests per run, C4 8.
Raw rows: `benchmarks/results/frankenphp_linux_laravel_rows_20261213.jsonl`.

| Cell | Run | Hamster | FrankenPHP | H/F | CPU s per request H / F | RSS MiB H / F |
|---|---|---:|---:|---:|---|---|
| 1M rows W4 C1 | 1 | p50 6.71 s | p50 6.68 s | 1.00 | 6.76 / 6.57 | 777 / 232 |
| 1M rows W4 C1 | 2 | 0.149 req/s | 0.160 req/s | 0.93 | 6.72 / 6.19 | 706 / 270 |
| 1M rows W4 C4 | 1 | p50 8.75 s | p50 8.76 s | 1.00 | 8.12 / 8.40 | 791 / 268 |
| 1M rows W4 C4 | 2 | 0.544 req/s | 0.487 req/s | 1.12 | 7.00 / 7.76 | 741 / 299 |

Run 1 had the harness's integer rounding of req/s, so its ratio is of p50
latency (F/H). Run 2 keeps three decimals below 10 req/s.

FACT: both servers spend 6-9 seconds of CPU on each request, and the two
runs put Hamster at 0.93-1.12x FrankenPHP. FACT: a bare
`fp-v1.12.0 php-cli -r 'sleep(4);'` holds 145 MiB RSS (115 MiB anonymous, 30
MiB shared memory) before running any PHP code, and Hamster runs four such
processes; Hamster's own server process held 7 MiB after serving the page.
INFERENCE: nearly all of the time is PHP (the query, Blade and building the
140 MB string), which is the same code on the same PHP in both servers, so the
server's share is too small for a 1.5x difference to come from it; the
difference between runs is this host's noise. INFERENCE: the RSS gap is
mostly the static FrankenPHP binary used as Hamster's PHP CLI; a distribution
`php-cli` starts far smaller. FACT: at C1 Hamster used 3-8% more CPU per
request in both runs. INFERENCE: part of that is copying the 140 MB body
several times on its way out (the encoded frame in PHP, each part, the join
and the decode in Hamster), which can be reduced.


### 2026-12-13 — Fewer copies of a large PHP response (Linux)

**Change.** A response sent in `PART` frames is read straight into one buffer
sized from the length its RESPONSE head declares, instead of through a buffer
per part that was then copied into a growing one; and the decoded body is a
view into that buffer (`bytes::Bytes`) instead of a second copy. The PHP side
is unchanged.

**Method.** The same `/rows` page as the entry above (139,609,930 bytes), the
Hamster Laravel pool of that entry (4 workers, PHP 8.5.3 from FrankenPHP
1.12.0, `request_timeout = 120`), one connection. Two release binaries, before
(dev at 2fd2084) and after, run interleaved for 4 rounds; each round starts the
server, sends 4 warmup requests, then measures 4 sequential requests: CPU
seconds of the server process and of its worker processes from `/proc`, and
wall time. Peak memory is the server process's `VmHWM` after two requests, two
starts each.

| Binary | Server CPU s per request (4 rounds) | Worker CPU s per request | Wall s per request | Server VmHWM MiB |
|---|---|---|---|---:|
| before | 0.290, 0.297, 0.287, 0.300 | 7.00, 6.80, 6.66, 7.86 | 7.29, 7.09, 6.93, 8.12 | 305, 305 |
| after | 0.147, 0.145, 0.158, 0.158 | 7.10, 7.01, 6.91, 6.89 | 7.33, 7.22, 7.12, 7.10 | 140, 140 |

FACT: the server's CPU per request roughly halved (median 0.294 to 0.153 s)
and its peak memory fell from 305 to 140 MiB, one copy of the page; both
binaries sent identical bytes (same MD5). FACT: wall time did not change
beyond this host's noise (medians 7.19 and 7.17 s), because the worker's PHP
CPU (about 7 s) is nearly all of it.

### 2026-12-13 — Where the memory goes on the one-million-row page (Linux)

**Question.** Min asked why Hamster holds more memory than FrankenPHP on the
`/rows` page while serving it no faster.

**Method.** The `/rows` setup of the entries above (4 workers, PHP 8.5.3 from
the static FrankenPHP 1.12.0 binary for both servers). Each run starts the
server, warms it with 8 requests to `/`, records the RSS and PSS of the
server's process tree (PSS counts a shared page once), samples both every 0.1
s while two sequential `/rows` requests run, records them again after, and
reads each process's `VmHWM`. Two rounds, interleaved: before (dev at 2fd2084,
server and PHP adapter), after (the copy reduction above plus the PHP adapter
keeping a large response as head and body), FrankenPHP. One more run puts the
distribution's `php8.3` behind the after build, for memory only: it is a
different PHP version and its speed is not compared. Raw output:
`benchmarks/results/laravel_rows_memory_20261213.txt`.

| Server | Idle PSS MiB | Peak PSS MiB (sampled) | After PSS MiB | VmHWM MiB per process |
|---|---:|---:|---:|---|
| Hamster before | 703, 704 | 956, 982 | 740, 741 | server 305; workers 174, 174, 174, 445 |
| Hamster after | 704, 705 | 957, 948 | 709, 710 | server 140; workers 174, 174, 174, 446 |
| FrankenPHP 1.12.0 | 202, 202 | 426, 464 | 212, 212 | one process 478 |
| Hamster after, php8.3 | 180 | 437 | 185 | server 140; workers 334, 62, 62, 62 |

FACT: idle, each Hamster worker on the static binary holds 174 MiB (121 MiB
anonymous, 53 MiB OPcache shared memory), and a bare `php-cli` of that binary
holds 145 MiB before running any code, against 15 MiB for the distribution's
`php8.3`. FrankenPHP pays that once for all four PHP threads; Hamster, with one
process per worker, pays it four times. FACT: the PHP heap peak of one `/rows`
request is 276 MiB in both servers (`memory_get_peak_usage(true)` logged from
the route, then removed). FACT: Hamster's server process now peaks at 140 MiB,
one copy of the page, and drops back to 1 MiB after; before it peaked at 305
MiB and kept 32 MiB. FACT: the worker's peak did not change with the PHP
adapter change (445-446 MiB), because rendering the page already peaks higher
than the body plus its frame did. INFERENCE: the remaining gap is the
per-process baseline of this static PHP build (3 x 174 MiB more than one
shared copy) plus the 140 MiB the server holds while it sends the page; with
an ordinary PHP build the same pool idles at 180 MiB PSS, below FrankenPHP.

### 2026-12-13 — Streaming a large PHP response to the client (Linux)

**Question.** The entry above left Hamster's server holding one 140 MiB copy
of the `/rows` page while it sent it. Does passing the body on as the worker
writes it remove that, and what does it cost?

**Method.** The `/rows` setup of the entries above. Before: dev at 6dee1f8,
which joins a response sent in parts into one buffer and then sends it. After:
the server sends the head as soon as it is read and passes the body on in
pieces of at most 1 MiB. Memory with `memprof.sh` (two rounds each, then
FrankenPHP once), time to first byte with curl (two rounds of three requests),
and CPU and wall time with `abrows.sh` (three interleaved rounds of three
requests). A first build used 128 KiB pieces; its server CPU was higher than
before, so the pieces were raised to 1 MiB and everything was measured again.
Raw output: `benchmarks/results/laravel_rows_stream_20261213.txt`.

| | Before | After (1 MiB pieces) |
|---|---:|---:|
| Server process VmHWM | 140 MiB, 140 MiB | 12 MiB, 12 MiB |
| Peak RSS of the whole tree (sampled) | 956, 963 MiB | 937, 858 MiB |
| Server CPU per `/rows` | 0.157, 0.157, 0.153 s | 0.097, 0.080, 0.083 s |
| Wall per `/rows` | 6.89, 6.79, 7.17 s | 7.23, 6.53, 6.66 s |

FACT: the server process now peaks at 12 MiB instead of one copy of the page,
and its CPU per request fell by about 45%. FACT: with 128 KiB pieces the
server spent 0.19-0.22 s per request against 0.13-0.14 s before in the same
runs; 1 MiB pieces were 0.077-0.080 s. Each piece wakes the connection's task
once, so fewer, larger pieces cost less. FACT: both builds send the same bytes
(same MD5) with the same `Content-Length`. FACT: wall time and time to first
byte stay inside this host's noise (first byte 6.2-6.9 s for both): PHP
renders for about 6.5 s, and the body now crosses the pipe after the first
byte instead of before it. INFERENCE: the sampled peak of the whole tree moves
less than the server's 128 MiB because the four workers' own peaks dominate
it and 0.1 s sampling misses short spikes; what remains is the per-worker
baseline of the static PHP build described above.

### 2026-12-13 — Forking workers from one booted PHP process (Linux)

**Question.** The memory entry above found that each Hamster worker holds its
own 174 MiB copy of the booted Laravel application, so four workers cost 704
MiB PSS against 202 MiB for FrankenPHP. Does `php.prefork = true`, which boots
the application once and forks the workers from it, close that gap, and does
it cost throughput?

**Method.** The `/rows` Laravel setup and `memprof.sh` of the entries above,
four workers, release builds: before is dev at 2ba107b, after is the same
tree with `php.prefork = true`. Memory was measured twice, in two separate
runs of all three servers. Throughput with `benchmarks/frankenphp_linux.py
worker laravel`, once with `--prefork` and once without, each against
FrankenPHP 1.12.0 in the same run; the script now also reports PSS. Raw
output: `benchmarks/results/prefork_laravel_memory_20261213.txt` (second
memory run) and `benchmarks/results/prefork_linux_20261213.jsonl`.

| Laravel, 4 workers | Idle PSS MiB | Peak PSS MiB (sampled) | After PSS MiB |
|---|---:|---:|---:|
| Hamster, spawned workers | 704, 704 | 963, 965 | 713, 712 |
| Hamster, `php.prefork = true` | 196, 197 | 457, 408 | 206, 204 |
| FrankenPHP 1.12.0 | 203, 202 | 475, 460 | 208, 210 |

| Cell (median rps) | Prefork | FrankenPHP | Ratio | Spawned | FrankenPHP | Ratio |
|---|---:|---:|---:|---:|---:|---:|
| worker hello W1 C1 | 8213 | 5272 | 1.56 | 8523 | 5105 | 1.67 |
| worker json W1 C1 | 8344 | 5209 | 1.60 | 9335 | 5060 | 1.84 |
| worker echo 12 B W1 C1 | 7186 | 4606 | 1.56 | 7083 | 4670 | 1.52 |
| worker hello W4 C4 | 24155 | 16335 | 1.48 | 22969 | 15893 | 1.45 |
| worker hello W4 C32 | 36877 | 21251 | 1.74 | 36609 | 19311 | 1.90 |
| laravel /login W4 C1 | 613 | 604 | 1.01 | 612 | 647 | 0.95 |
| laravel /login W4 C16 | 2413 | 2369 | 1.02 | 2439 | 2287 | 1.07 |
| laravel welcome W4 C1 | 525 | 525 | 1.00 | 507 | 515 | 0.98 |
| laravel welcome W4 C16 | 1907 | 1806 | 1.06 | 1840 | 1785 | 1.03 |

FACT: with prefork the four-worker Laravel pool idles at 196-197 MiB PSS, from
704, and at or below FrankenPHP in both runs; RSS stays near 750 MiB because
RSS counts every shared page once per process. FACT: each forked worker holds
20-26 MiB of the OPcache shared memory resident against 53 MiB for a spawned
one, and the parent keeps 50 MiB. FACT: the W4 Laravel cells report 195-217
MiB PSS during load with prefork and 696-723 MiB without. FACT: no cell had an
error or an unexpected status in either run, and `/rows` returned the same
139,609,930 bytes. FACT: a forked worker reports READY 5-9 ms after `FORK`
(debug build, measured from the log during the functional check).
INFERENCE: the throughput differences between the two runs are this host's
noise; the Laravel cells, bound by PHP's own CPU time, stay near 1.0x
FrankenPHP with or without prefork, so the option changes memory, not speed.

## 2026-12-13 — Prefork pool under faults; per-request future size

**Method.** `benchmarks/fault_soak_linux.sh 600`, release builds, four forked
workers with `request_timeout = 1`, `max_requests = 300` and
`max_worker_age = 20`. For ten minutes: `/hello` on 16 connections, one
`/crash` every 10 s, one `/delay?ms=1500` a second (killed by the timeout), a
forked worker killed with SIGKILL every 20 s and the prefork parent every
60 s. Before is dev at 1ebee65 with the change below to `Handler::serve`;
after adds the failure-history fix. Raw output:
`benchmarks/results/prefork_fault_soak_20261213.txt`.

| 10 minutes | Before | After |
|---|---:|---:|
| `/hello` rps | 7,040 | 17,883 |
| `/hello` 200 / 502 | 4,224,296 / 5 | 10,729,999 / 13 |
| 503 on any route | 257 | 0 |
| Highest consecutive failures on a slot | 14 | 4 |
| "no live worker" log lines | 6 | 0 |
| Five `/hello` after the load | 503 x5, 0 workers | 200 x5 |
| Server RSS, max | 9.2 MB | 9.0 MB |
| Server descriptors, max | 41 | 42 |
| Workers and socket directories left after SIGTERM | 0, 0 | 0, 0 |

FACT: before, a slot's failure history was forgiven only once one generation
had stayed READY for 15 s; with `max_requests` under load and timeouts every
second no generation did, so the rare counted failures added up, slots
reached the cooldown band (14 consecutive failures) and the run ended with no
live worker and the next one two minutes away. FACT: after, history is
forgiven 15 s after the first READY following the last counted failure; the
highest count was 4, no slot entered the cooldown and `/hello` kept its rate.
FACT: server RSS and descriptors stayed flat in both runs. The 502s on
`/hello` are requests in flight on a worker that was killed.

A server killed with SIGKILL left its socket directory in `/tmp` (seen once
on this host). The directory is now held with `flock`, and the next server
that starts a prefork pool removes this user's unlocked ones older than a
minute; checked by killing a server, ageing its directory and starting
another. The PHP processes of a killed server exited within two seconds.

**Per-request future.** `Handler::serve` was as large as its largest branch
(FastCGI 2,848 bytes, proxy 1,952), so every PHP request's future was
4,712 bytes and hyper copies it as it stores and polls it. Boxing the two
network branches makes it 3,144 bytes. Under callgrind (one worker, 5,000
`/hello` at C1) the server ran 195.1 M instructions against 197.7 M, 1.3%
fewer, and `memcpy` 20.7 M against 23.1 M. Boxing the whole request future
as well added a `malloc` and saved nothing, so it was left out. An A/B with
`cpu.sh` (three rounds, W4 prefork, 100,000 requests): C4 22,796 against
23,517 rps for the build before, C32 36,021 against 36,251. INFERENCE: no
throughput change outside this host's noise; the server's ~54 µs of CPU per
request is mostly kernel time (sockets, pipes, context switches between
processes), so the hello W4 C4 cell stays near 1.45-1.48x FrankenPHP and the
Laravel cells near 1.0x, where PHP itself spends 1.4-1.7 ms per request.

### 2026-12-13 — Decoding a request in the PHP worker (Linux)

**Question.** The hello W4 C4 cell stayed at 1.45-1.48x FrankenPHP while the
server's own CPU per request no longer moved. Where does the rest of a
request's time go, and can it be cut?

**Method.** Per-process accounting (utime and stime from
`/proc/PID/stat` for the server and for its PHP children, 60,000 `/hello` at
W4 C4, `php.prefork = true`, release build of dev at 6d3d374) split each side
into user and kernel time. `benchmarks/php_protocol_cost.php` times
`hamster_decode_request()` and `hamster_encode_response()` alone on the frame
a `/hello` from oha produces. `strace -c` on one forked worker counted its
system calls. The comparison with FrankenPHP 1.12.0 is
`benchmarks/frankenphp_linux.py --prefork worker`, run twice; raw output, one line per
cell and server with its run number, in
`benchmarks/results/php_protocol_20261213.jsonl`. PHP is the FrankenPHP
php-cli 8.5.3 behind `php/8.5/php`, without OPcache, as in every hello cell.

FACT: a PHP worker spent 22-24 µs of user CPU and 9-11 µs of kernel CPU per
`/hello`; the server spent 25-29 µs user and 24-32 µs kernel. FACT:
decoding the request took 4,740 ns of that and encoding the response 810 ns.
The decoder called a helper per field (`hamster_u16()`, `hamster_take()`,
`hamster_need()` and `inet_ntop()` for both addresses), about seventy PHP
calls per request.

**Change.** `protocol.php` reads each field in place, keeps the text of the
last 256 addresses it converted, packs the response head with one `pack()`
per header, reads a frame with one `fread()` when the stream holds it whole,
and writes it without the substring copy that only a short write needs. The
frames on the wire are unchanged; the helpers stay for code that uses them.
New checks in `protocol_test.php` refuse every truncated prefix of a request
and compare the packed head with the field helpers' bytes; they pass against
the old `protocol.php` as well.

| `php_protocol_cost.php` | Before | After |
|---|---:|---:|
| decode request | 4,740 ns | 1,882 ns |
| encode response | 810 ns | 497 ns |

| W4 C4, three A/B rounds | Before | After |
|---|---:|---:|
| rps | 21,642 / 19,902 / 20,530 | 24,002 / 22,098 / 23,165 |
| PHP user µs per request | 23 / 23 / 24 | 14 / 16 / 17 |
| server user + kernel µs per request | 56 / 60 / 58 | 53 / 57 / 56 |

| Cell (median rps) | Run 1 Hamster | FrankenPHP | Ratio | Run 2 Hamster | FrankenPHP | Ratio |
|---|---:|---:|---:|---:|---:|---:|
| worker hello W1 C1 | 8302 | 4561 | 1.82 | 8323 | 5053 | 1.65 |
| worker json W1 C1 | 7559 | 4666 | 1.62 | 8916 | 5175 | 1.72 |
| worker echo 12 B W1 C1 | 6584 | 3733 | 1.76 | 7120 | 4466 | 1.59 |
| worker hello W4 C4 | 23543 | 15401 | 1.53 | 25322 | 16313 | 1.55 |
| worker hello W4 C32 | 39078 | 20261 | 1.93 | 39846 | 19591 | 2.03 |

FACT: PHP's user time per request fell by about 7 µs and every worker cell
was at or above 1.5x FrankenPHP in both runs; the W4 C4 cell, at 1.45-1.48x
in the entries above, was 1.53x and 1.55x. FACT: a forked worker makes one
`poll`, one `recvfrom` and one `sendto` per request; the `poll` is PHP's
socket stream checking its timeout before each read. Reading with
`socket_recv()` instead saved about 0.4 µs per round trip in a socketpair
test, so it was left out: it would bypass the stream that adapters are given.
mimalloc as the server's allocator was also tried (three A/B rounds at C4 and
two at C32) and gave no difference outside this host's noise, so it was not
added. The Laravel cells were not run again; PHP spends 1.4-1.7 ms per
request there and the decoder's 3 µs cannot move them. INFERENCE: the W4 C4
margin over 1.5x is a few percent on a host whose runs vary by about 10%; the
remaining time is mostly the wake-ups between oha, the server and the worker
process, which an out-of-process worker cannot avoid.

### 2026-12-13 — Classic PHP through PHP-FPM on a Unix socket (Linux)

Host: 4 vCPU Xeon 2.10 GHz VM, runs vary by about 10%. Release build at the
commit that adds `unix:` FastCGI servers. Command:
`benchmarks/frankenphp_linux.py --frankenphp fp-v1.12.0 --oha oha --fpm /usr/sbin/php-fpm8.3 classic`
(runs 1 and 2), then the same without `--fpm` (run 3, `php-cgi` with
`PHP_FCGI_CHILDREN=4` on TCP). Each cell runs both servers three times in the
order H F F H H F and reports the median. Hamster: `fastcgi` location,
`concurrency = 4`, kept connections; PHP-FPM pool `pm = static`,
`pm.max_children = 4`, `output_buffering = 0`. FrankenPHP 1.12.0
`php_server` with `num_threads 4`. Script `fixtures/php-cgi/bench.php`.
Rows: `benchmarks/results/fastcgi_fpm_20261213.jsonl`.

| Cell (median rps) | Backend | Hamster | FrankenPHP | Ratio | Hamster p99 ms | FrankenPHP p99 ms |
|---|---|---:|---:|---:|---:|---:|
| classic hello 4 C1, run 1 | PHP-FPM unix | 6261 | 2986 | 2.10 | 0.70 | 0.94 |
| classic json 4 C16, run 1 | PHP-FPM unix | 17850 | 10571 | 1.69 | 2.20 | 4.99 |
| classic hello 4 C1, run 2 | PHP-FPM unix | 4400 | 2155 | 2.04 | 0.72 | 1.15 |
| classic json 4 C16, run 2 | PHP-FPM unix | 14456 | 8139 | 1.78 | 2.64 | 5.93 |
| classic hello 4 C1, run 3 | php-cgi TCP | 6110 | 2763 | 2.21 | 0.76 | 0.98 |
| classic json 4 C16, run 3 | php-cgi TCP | 22665 | 13326 | 1.70 | 1.75 | 3.60 |

FACT: with PHP-FPM behind a Unix socket Hamster's classic cells were 1.69x to
2.10x FrankenPHP's classic mode in both runs, with no unexpected status and
no errors. FACT: the PHP versions differ: PHP-FPM and `php-cgi` are the host's
PHP 8.3.6, FrankenPHP embeds PHP 8.5.3; the Hamster arm's CPU and memory
include the PHP-FPM or `php-cgi` processes. FACT: run 3 was not interleaved
with runs 1 and 2, so its absolute numbers are not a PHP-FPM against `php-cgi`
comparison; each ratio compares servers measured side by side.

Transport alone, same pool and Hamster configuration, `bench.php` at C16 for
10 s after a 2 s warm-up, alternating (`oha -z 10s -c 16`):

| Round | Unix socket rps / p99 ms | TCP loopback rps / p99 ms |
|---|---:|---:|
| 1 | 19,995 / 2.25 | 23,185 / 1.97 |
| 2 | 22,620 / 1.73 | 23,781 / 1.72 |

FACT: TCP loopback was ahead by 16% and 5% in two rounds; with about 10%
spread between rounds on this host, two rounds do not settle the difference.
Rows are in the same results file (`"cell": "transport"`). INFERENCE: the Unix socket is not a speed
option here; it is for deployments that want the pool reachable only through
file permissions. Not measured: `keep_connections = false`, pools larger than
four workers, PHP 8.5 under PHP-FPM.

## TLS handshakes, full and resumed, against FrankenPHP (Linux, 2026-12-13)

Method:  `benchmarks/tls_handshake_linux.py` (Linux,
4 vCPU, release build, FrankenPHP 1.14.1 for comparison, ECDSA P-256
certificate, 22-byte static page). Every request is a new TCP and TLS
connection; four Python `ssl` client processes run on the same machine for
10 s, three runs per arm, median shown. Results:
`benchmarks/results/tls_handshake_linux_20261213.jsonl`.

FACT, server CPU per connection (whole process tree, from /proc):

| Cell | Hamster default | Hamster `session_cache = 0` | Hamster tickets | FrankenPHP | FrankenPHP / Hamster |
| --- | --- | --- | --- | --- | --- |
| TLS 1.3, full | 418 µs | 382 µs | 415 µs | 662 µs | 1.58x |
| TLS 1.3, resumed | 355 µs | 390 µs (not resumed) | 365 µs | 550 µs | 1.55x |
| TLS 1.2, full | 386 µs | 371 µs | 403 µs | 648 µs | 1.68x |
| TLS 1.2, resumed | 212 µs | 385 µs (not resumed) | 231 µs | 396 µs | 1.86x |

Connections per second (median): TLS 1.3 full 2,323 against 2,050, resumed
3,547 against 2,859; TLS 1.2 full 2,375 against 2,049, resumed 6,402 against
4,195. Resident memory 11 MiB against 74 MiB. Every resumed arm resumed 100%
of connections and no run had a failed connection.

INFERENCE: the Python client uses most of the CPU, so connections per second
understate the server difference and CPU per connection is the fair measure.
Sending tickets costs a full handshake about 35 µs (`session_cache = 0` sends
none), which a single resumption more than repays. The cache and tickets cost
the same within noise, so the default stays the cache; tickets matter when
clients spread over several processes or machines behind one name.

Options and their semantics: `doc/TLS_OPTIONS.md`.

## Every cell against FrankenPHP, and where Laravel's time goes (Linux, 2026-12-13)

Host: 4 vCPU Xeon 2.10 GHz VM, runs vary by about 10%. Release build of dev
at 5cbc1ad. Commands, run one after another with nothing else on the host:
`benchmarks/frankenphp_linux.py --frankenphp frankenphp-1.14.1 --oha oha --fpm /usr/sbin/php-fpm8.3 static worker classic compress`,
then `... --frankenphp frankenphp-1.12.0 --respond-before-cleanup laravel`
(Laravel needs 1.12, see the Laravel sections above), then
`benchmarks/tls_linux.py`. Each cell runs both servers three times in the
order H F F H H F; the median is shown. CPU is the whole process tree, PHP
workers and PHP-FPM included, per request. Rows:
`benchmarks/results/full_linux_20261213/`.

| Cell | Hamster rps | FrankenPHP rps | Ratio | CPU per request, H / F | Ratio |
| --- | ---: | ---: | ---: | ---: | ---: |
| static 22 B C1 | 17,347 | 8,425 | 2.06 | 33 / 142 µs | 4.30 |
| static 22 B C32 | 94,056 | 48,408 | 1.94 | 25 / 59 µs | 2.34 |
| worker hello W1 C1 | 9,995 | 4,958 | 2.02 | 72 / 248 µs | 3.46 |
| worker json W1 C1 | 9,875 | 5,082 | 1.94 | 74 / 241 µs | 3.28 |
| worker echo 12 B W1 C1 | 8,537 | 4,507 | 1.89 | 110 / 252 µs | 2.29 |
| worker hello W4 C4 | 25,869 | 14,966 | 1.73 | 74 / 160 µs | 2.17 |
| worker hello W4 C32 | 42,766 | 19,325 | 2.21 | 60 / 129 µs | 2.13 |
| classic hello 4 C1 (PHP-FPM) | 8,580 | 4,725 | 1.82 | 92 / 262 µs | 2.85 |
| classic json 4 C16 (PHP-FPM) | 23,120 | 16,370 | 1.41 | 94 / 155 µs | 1.65 |
| compress 32 KiB zstd C1 | 2,709 | 1,181 | 2.29 | 279 / 911 µs | 3.27 |
| compress 32 KiB zstd C32 | 13,431 | 7,499 | 1.79 | 256 / 468 µs | 1.82 |
| HTTPS static h1 C1 | 16,260 | 7,632 | 2.13 | 35 / 159 µs | 4.49 |
| HTTPS static h1 C32 | 83,505 | 43,778 | 1.91 | 28 / 64 µs | 2.30 |
| HTTPS static h2 1x1 | 12,723 | 3,449 | 3.69 | 46 / 370 µs | 7.97 |
| HTTPS static h2 4x8 | 62,071 | 20,627 | 3.01 | 38 / 140 µs | 3.64 |
| HTTPS static h2 1x32 | 39,846 | 14,563 | 2.74 | 47 / 166 µs | 3.57 |
| HTTPS worker h2 4x8 | 34,516 | 13,479 | 2.56 | 73 / 182 µs | 2.48 |
| Laravel /login W4 C1 | 678 | 606 | 1.12 | 1,483 / 1,723 µs | 1.16 |
| Laravel /login W4 C16 | 2,647 | 2,318 | 1.14 | 1,350 / 1,606 µs | 1.19 |
| Laravel welcome W4 C1 | 508 | 510 | 1.00 | 1,965 / 2,115 µs | 1.08 |
| Laravel welcome W4 C16 | 2,067 | 1,791 | 1.15 | 1,738 / 2,032 µs | 1.17 |

FACT: no cell had an error or an unexpected status. FACT: classic json C16
was 1.69-1.78x against FrankenPHP 1.12 earlier today and is 1.41x against
1.14.1, whose classic mode is faster (16,370 against 10,571-13,326 rps); Hamster
still uses 1.65x less CPU there.

### Memory: the test PHP binary, not the pool

FACT: in the run above each Hamster PHP worker held about 145 MiB (worker W4:
578 MiB PSS against FrankenPHP's 109). The PHP used, `php/8.5/php`, runs
FrankenPHP 1.12.0's static binary as `php-cli`, and that binary is packed with
UPX: `/proc/PID/smaps` of an idle `php-cli` shows 115 MiB anonymous memory and
30 MiB in `/memfd:upx`, all private, so nothing is shared between workers.
The host's PHP 8.3.6 CLI idles at 31 MiB RSS of which 7.5 MiB is private.
The worker group run again with `php/8.5/php` pointing at it
(`worker_php83.jsonl`):

| Cell | Hamster rps | FrankenPHP rps | Ratio | PSS, H / F |
| --- | ---: | ---: | ---: | ---: |
| worker hello W1 C1 | 9,563 | 4,721 | 2.03 | 35 / 103 MiB |
| worker echo 12 B W1 C1 | 8,231 | 4,243 | 1.94 | 35 / 102 MiB |
| worker hello W4 C4 | 27,754 | 15,243 | 1.82 | 59 / 109 MiB |
| worker hello W4 C32 | 42,670 | 19,365 | 2.20 | 60 / 111 MiB |

With the same PHP 8.3 the four Laravel workers took 173-198 MiB PSS against
FrankenPHP's 207-248 (`laravel_83.jsonl`). INFERENCE: with a PHP that is not
self-unpacking, a Hamster pool uses about half FrankenPHP's memory for small
workers and less for Laravel; `php.prefork` shares the booted application on
top of that.

### Where a Laravel request's time goes

Scripts: `benchmarks/laravel_profile/` (run with
`APP_ENV=production APP_DEBUG=false SESSION_DRIVER=array CACHE_STORE=array LOG_CHANNEL=stderr`
and `PHPRC` at its `php.ini`). App: the Laravel 12 + Octane test app,
PHP 8.5.3 ZTS, opcache on, one process, 2,000 requests after warm-up.

FACT, CPU per request inside PHP for `/login`:

| Part | µs |
| --- | ---: |
| Octane `Worker::handle` in total | 834 |
| of which `RequestReceived` listeners (Octane's per-request isolation) | 207 |
| of which the HTTP kernel's `handle` | 487 |
| of which `terminate` | 113 |
| The bare kernel on a booted app, no Octane isolation | 457 |

The welcome page: 1,196 µs through Octane, 717 µs bare. Calling the
listeners directly costs 144 µs, so the event dispatcher adds about 60 µs.
Under load (C16, `/proc` per process) the Hamster server process spends
about 145 µs per request and its four PHP workers about 1,200 µs; inside the
worker, Hamster's adapter (decode, response build, flush) takes about 95 µs.
FrankenPHP's whole tree spends 1,606 µs.

What was tried, Hamster against FrankenPHP 1.12.0, rps ratio for
`/login C1`, `/login C16`, `welcome C1`, `welcome C16`:

| Variant | Ratios | Rows |
| --- | --- | --- |
| PHP 8.5.3 ZTS, defaults | 1.18, 1.05, 0.98, 1.08 | `laravel_base.jsonl` |
| PHP 8.3.6 NTS for Hamster | 1.04, 1.10, 0.97, 1.18 | `laravel_83.jsonl` |
| JIT (tracing, 128 MiB) on both | 1.05, 1.06, 0.96, 1.10 | `laravel_jit.jsonl` |
| JIT on both, respond before cleanup | 1.08, 1.14, 1.00, 1.13 | `laravel_jit-rbc.jsonl` |
| A fork per request from the booted app | 6.8 ms per request, dropped | `forkreq.php` |

INFERENCE: both servers run the same Octane code, and PHP is about 90% of
the CPU of a Laravel request on either. Even if Hamster's own share were
zero, FrankenPHP's 1,606 µs against PHP's 1,200 µs caps the gain at about
1.3x on this host. Embedding PHP in the Hamster process would remove at
most the 145 + 95 µs above, about 1.45x, and is a large project. The one
bigger lever is Octane's isolation (about 400 µs of the 834), which keeps
one request's state from leaking into the next; replacing it with something
cheaper trades safety for speed and is not done. A direct call of the
listeners in place of the dispatcher would save about 60 µs (4-5%) but
depends on Octane's internals. The 1M-rows page measured earlier is
the same story: PHP and the database take the 6-8 s, the servers tie.

## WebSocket through the proxy against FrankenPHP (Linux, 2026-12-13)

FACT, measured on branch `proxy-websocket` (from `dev` 0e67c89), 4 vCPU.
Hamster's `proxy` location with `websocket = true` against FrankenPHP
1.14.1's Caddy `reverse_proxy`, both in front of the same origin. To keep the
load generator and origin from setting the pace, both are small Rust
programs (`benchmarks/websocket/`): the origin answers 101 and echoes bytes,
the client opens CONNS tunnels and sends SIZE bytes then waits for the echo,
ROUNDS times per tunnel. Neither proxy parses frames, so raw bytes measure
the tunnel itself. Pinning: proxy on CPUs 0-1 (`taskset`), origin on 2,
client on 3. Seven repetitions, server order alternating; medians. Proxy CPU
is `utime + stime` from `/proc` before and after each run.

| Cell | Round trips/s, Hamster | FrankenPHP | Ratio | Proxy CPU per round trip, Hamster | FrankenPHP | Ratio |
| --- | --- | --- | --- | --- | --- | --- |
| 1 tunnel, 64 B | 12,634 | 11,564 | 1.09 | 38.5 µs | 61.0 µs | 1.58 |
| 32 tunnels, 64 B | 93,281 | 76,304 | 1.22 | 19.9 µs | 20.1 µs | 1.01 |
| 32 tunnels, 16 KiB | 61,521 | 63,205 | 0.97 | 31.1 µs | 26.3 µs | 0.84 |
| 512 tunnels, 64 B | 98,105 | 77,605 | 1.26 | 20.3 µs | 21.2 µs | 1.04 |

Rows: `benchmarks/results/websocket_linux_20261213/tunnel.jsonl`.

Memory, FACT: 5,000 idle tunnels raised Hamster's RSS from 31 to 73 MiB
(about 8.6 KiB per tunnel) and FrankenPHP's from 72 to 634 MiB (about 115
KiB per tunnel). After the runs above, RSS peaked at 40 MiB for Hamster and
196 MiB for FrankenPHP.

Syscalls per round trip, FACT (`strace -c`, 32 tunnels, 16 KiB): Hamster 2
`sendto` and 2 `recvfrom`, FrankenPHP 2 `write` and 4 `read` (half of them
`EAGAIN`). INFERENCE: the 16 KiB cell is not lost to extra syscalls; the
remaining difference is user-space and scheduling cost not measured here.
Run-to-run spread is wide on this shared host (one single run of the
32-tunnel 64 B cell gave 99,088 against 76,534), which is why only medians
are quoted.

A second set with Node.js on both ends (`ws` 8 echo server, `ws` client,
not pinned; `node_ws.jsonl`) is bound by Node: throughput ratios 0.92-1.08,
proxy CPU per round trip 1.11-1.54x lower for Hamster, RSS 25 against 129 MiB.
A browser-style handshake through Hamster reached the origin with
`X-Forwarded-For: 127.0.0.1` and `X-Forwarded-Proto: http`.

## Re-run after the TLS options, body limit and WebSocket work (Linux, 2026-12-13)

Why: PRs #29 to #31 changed serving code after the full comparison above
(5cbc1ad), and the release criteria ask for the comparison again when that
happens. Host and method as above: 4 vCPU VM, release builds, one run after
another with nothing else on the host, FrankenPHP 1.14.1.

Commands:
`benchmarks/frankenphp_linux.py --frankenphp frankenphp-1.14.1 --oha oha static worker`
on the security-review branch (dev `ae0e13b` plus the client-certificate
check), then
`benchmarks/linux_http.py --runs 3 --bin hamster-5cbc1ad --bin hamster-branch static php`
and, after the per-request extension change below,
`benchmarks/linux_http.py --runs 5 --bin 5cbc1ad --bin branch --bin branch-with-fix static`.
Rows: `benchmarks/results/rerun_linux_20261213b/`.

FACT, against FrankenPHP (median of three, order H F F H H F):

| Cell | Hamster rps | FrankenPHP rps | Ratio | CPU per request, H / F | Ratio |
| --- | ---: | ---: | ---: | ---: | ---: |
| static 22 B C1 | 19,761 | 6,080 | 3.25 | 29 / 210 µs | 7.34 |
| static 22 B C32 | 80,847 | 51,605 | 1.57 | 30 / 56 µs | 1.89 |
| worker hello W1 C1 | 9,402 | 3,444 | 2.73 | 79 / 369 µs | 4.70 |
| worker json W1 C1 | 9,045 | 3,532 | 2.56 | 82 / 357 µs | 4.35 |
| worker echo 12 B W1 C1 | 8,027 | 3,135 | 2.56 | 116 / 378 µs | 3.25 |
| worker hello W4 C4 | 20,870 | 11,492 | 1.82 | 95 / 214 µs | 2.24 |
| worker hello W4 C32 | 34,402 | 14,595 | 2.36 | 76 / 175 µs | 2.32 |

Every cell is above 1.5x in throughput and in CPU per request. Both servers
measured lower than in the full comparison on several worker cells
(FrankenPHP W1 C1 4,958 then 3,444), so the host was slower during this run.

FACT, Hamster against itself, interleaved (median rps; min to max):

| Cell | 5cbc1ad | branch | branch + fix |
| --- | ---: | ---: | ---: |
| static 22 B C1 (3 runs) | 20,349 | 19,759 | |
| static 22 B C32 (3 runs) | 86,134 | 78,992 | |
| php hello W1 C1 (3 runs) | 10,115 | 9,968 | |
| php hello W4 C4 (3 runs) | 24,768 | 25,391 | |
| php hello W4 C32 (3 runs) | 37,246 | 37,257 | |
| static 22 B C1 (5 runs) | 16,441 | 17,667 | 17,161 |
| static 22 B C32 (5 runs) | 88,107 | 94,092 | 87,396 |

INFERENCE: the three builds are within the run-to-run spread (static C32
ranges 70k to 102k across runs of one binary), so #29 to #31 cost nothing
measurable on these cells. Reading the code for the C32 dip still found one
avoidable cost: every HTTP/1 request got the WebSocket tunnel slot as a
request extension, and the first extension allocates a map. The slot is now
attached only to requests that carry `Upgrade`.

## Proxy with several upstreams (Linux, 2026-12-13)

Host: 4 vCPU Linux VM, loopback, oha. Files in
`benchmarks/results/proxy_upstreams_20261213/`.

**Failover under load (FACT).** One proxy location with
`upstreams = [A, B]` and `fail_timeout = 10`; A and B are small threaded
Python HTTP/1.1 servers (`upstream.py`). `oha -z 12s -c 16`, and B was killed
4 s in. Result: 4,391 responses, all 200, success rate 100%. The 16 "aborted
due to deadline" lines are the requests still in flight when oha's 12 s ended,
which oha always reports for `-z`; they are not server errors. After the run,
B showed `connect_failures_total 3`, `failovers_total 3`, `upstream_down 1`,
and A showed 0 for all three. B was restarted; after `fail_timeout` six
requests split 3 A / 3 B and `upstream_down` was back to 0. Throughput here is
the Python servers' limit (about 370 rps) and says nothing about Hamster.

**Single-upstream cost (FACT, then INFERENCE).** The same single-upstream proxy
configuration (`single.toml`, origin a Hamster static server) with the dev
binary (c89e821) and the branch binary, interleaved, 10 runs each,
`oha -z 8s -c 32`: dev median 37,404 rps (33,058-47,173), branch median 36,010
rps (34,170-38,694), ratio 0.963. In the second batch of 12 runs alone the
means were 36.7k (dev) and 36.9k (branch). Runs of one binary vary by more
than the gap, so the difference is within noise. With one member the branch
adds no atomic operation to choosing the member and nothing to a reused pooled
connection; only opening a new connection adds one relaxed load. That agrees
with the reading.

**Active health check (FACT).** Same two Python upstreams, now answering
`/health` with 200 or, while a flag file exists, 503 while the application
path keeps answering 200 (`upstream_with_health.py`, `health_check.toml`:
interval 1 s, timeout 1 s, fails 2, passes 2). With both healthy, six requests
split 3 A / 3 B. With B's `/health` at 503 for 3 s, `upstream_unhealthy` was 1
for B, one warning was logged, and six requests all went to A. With B's
`/health` back at 200 for 3 s, `upstream_unhealthy` was 0, one information
line was logged, and requests split 3 / 3 again. The single health-check
failure counted on A is the first probe at startup, which ran before the
Python server was listening; with `fails = 2` it changed nothing.

## Static path checks without component walks (Linux, 2026-12-13)

Results: `benchmarks/results/static_path_20261213/`. Same 4 vCPU host, client
and server on it, FrankenPHP 1.14.1.

**What changed.** Per request, a static file was checked against its root by
walking `std::path` components twice (containment after the open, then the
`deny_paths` / dotfile check, which also built a `Vec<String>` of the final
path's segments), its URL was decoded into owned strings twice (routing, then
the file path), and the `Host` was split into labels. Callgrind attributed
about 11% of user-space instructions to the component walks. Now containment
and the deny check decide on the bytes when the final location is the root
followed by `/` (the kernel's answer for the descriptor and the canonical
root always are) and fall back to the component walk otherwise; plain URL
segments are borrowed, not copied; the host check is one pass over the bytes.
Unit tests compare each fast path with the code it replaced over the same
cases, including roots with a trailing slash, `.` segments, `www-other`
siblings, non-UTF-8 names and every short host string over an edge alphabet.

**Instructions (FACT).** 3000 requests for `/index.html` at `-c 4` under
callgrind, totals including start-up: dev (bbd19da) 101.0 M, branch 86.9 M,
about 4,700 fewer instructions per request, roughly 15% of the user-space
work measured before.

**Throughput, branch against dev (FACT).** `linux_http.py static`,
interleaved. Batch of 6 runs: C32 median 111,794 to 121,800 rps (+9%), CPU per
request 20.45 to 18.45 µs; C1 17,243 to 18,248 rps. Batch of 12 runs: C32
106,687 to 111,214 rps (+4%), CPU per request 21.55 to 20.45 µs; C1 20,550 to
20,185 rps (within noise). Run-to-run spread on this host is ±15%, so the
honest reading is a gain of a few percent at C32 and none measurable at C1
(INFERENCE).

**Against FrankenPHP (FACT).** `frankenphp_linux.py static`, twice. Static
22 B C32: 100,372 vs 50,335 rps (1.99×), then 110,044 vs 53,600 (2.05×).
Static 22 B C1: 20,294 vs 8,396 (2.42×), then 19,847 vs 8,024 (2.47×). Hamster
CPU per request at C32 was 23.0 µs against FrankenPHP's 56.75 µs; RSS 8.6 MiB
against 75.6 MiB. The earlier 1.57× for this cell was measured on a busier
afternoon of the same host; part of the difference between 1.57× and about
2× is the host, not this change (INFERENCE).

## FastCGI record reads without a zeroed buffer (Linux, 2026-12-13)

Results: `benchmarks/results/fastcgi_read_20261213/`.

**Where the classic cells stand (FACT).** `frankenphp_linux.py worker classic
compress` against FrankenPHP 1.14.1 on dev 62dc824: worker 1.82× (W4 C4) to
2.90× (echo W1 C1), compress 1.83× and 2.04×, classic hello C1 2.30×, classic
json C16 1.36× (22,867 against 16,870 rps). The classic cells go through
`php-cgi` 8.3 over TCP with 4 children; FrankenPHP runs PHP in its own
threads.

**What callgrind showed (FACT).** Under classic json load, 37% of Hamster's
user-space instructions were `memset` from `RecordReader::poll_record`: every
call, including each one that found no data yet, cleared a 16 KiB stack array
before reading into it, then copied the bytes into the record buffer. It now
reads straight into the buffer's spare capacity. Totals for 3000 requests:
216.4 M instructions before, 144.1 M after (start-up included). A unit test
feeds records of 0 to 40,000 bytes, a padded record and a cut stream through
reads of 1 byte to 70,000 bytes at a time.

**What it changed in time (FACT, then INFERENCE).** `linux_http.py fcgi`,
interleaved, 10 runs each: hello C1 median 8,552 to 8,898 rps, hello C4
21,771 to 22,087, json C16 26,300 to 26,690; Hamster CPU per request 48 to
54, 59 to 58 and 52 to 53 µs. That is within noise: clearing 16 KiB is many
instructions but few cycles with AVX stores. With the process CPU split by
`/proc`, Hamster used about 50 µs per classic json request and the four
`php-cgi` children about 31 µs; Hamster on static files uses about 20 µs. The
difference is the second connection per request (to `php-cgi`) and the
queueing of 16 clients onto 4 backend slots. A Unix socket to `php-cgi`
measured the same as TCP (three interleaved pairs: 49-56 µs against 50-61 µs).

**Correction to the instruction totals above (FACT).** The 144.1 M reading
was taken at `-c 16` while the 216.4 M one was at `-c 4`. Measured again at
`-c 4`, the same load as before, the total after the change is 135.5 M, a
37% reduction, which matches the 80.3 M of `memset` removed.


## Windows 0.9.0 baseline, POST body growth fix, and `+crt-static` A/B (2026-12-14)

**Conditions.** Windows (`x86_64-pc-windows-msvc`), Intel Core i5-12400 (6 cores
/ 12 threads), 32 GiB RAM, `rustc 1.98.1`, official **PHP 8.5.13 NTS x64**
(`php.exe` and `php-cgi.exe`), client `oha 1.17.0` (`-w`, 6 s timed runs after
warm-up of 100–2,000 requests), release builds, loopback. Base binary: `dev` at
`da85f44` (with `server.tls.http2 = true` by default).

### Windows 0.9.0 baseline (`da85f44`, median of 3 runs, 0 errors)

| Cell | Median RPS | Min – Max RPS | p50 (ms) | p99 (ms) | Host CPU (µs/req) | Private RAM (MiB) |
|---|---:|---|---:|---:|---:|---:|
| Static 22 B, HTTP/1.1 C1 | 5,404.6 | 5,400.5 – 5,558.1 | 0.172 | 0.342 | 155.56 | 2.14 |
| Static 22 B, HTTP/1.1 C32 | 11,245.6 | 11,158.3 – 11,271.6 | 2.799 | 3.649 | 263.57 | 7.24 |
| Static 22 B, TLS + HTTP/2 C1 | 4,422.5 | 4,279.4 – 4,671.8 | 0.210 | 0.405 | 175.38 | 2.32 |
| Static 22 B, TLS + HTTP/2 C32 | 10,482.2 | 9,678.9 – 10,767.4 | 2.999 | 3.748 | 299.05 | 7.61 |
| PHP worker Hello, W4 C1 | 7,220.6 | 6,980.9 – 7,422.1 | 0.124 | 0.267 | 119.14 | 2.83 |
| PHP worker Hello, W4 C32 | 37,142.0 | 36,204.8 – 38,280.6 | 0.784 | 1.779 | 126.92 | 5.58 |
| PHP worker POST 1 MiB digest, W4 C16 | 1,201.0 | 1,061.9 – 1,266.5 | 12.485 | 28.662 | 4,139.76 | 8.84 |
| FastCGI (`php-cgi` x4) Hello C1 | 6,310.6 | 6,240.8 – 6,345.3 | 0.138 | 0.307 | 65.82 | 2.42 |
| FastCGI (`php-cgi` x4) JSON C16 | 22,304.3 | 22,204.8 – 22,324.7 | 0.705 | 0.947 | 96.48 | 6.92 |

### A/B 1: `read_http_body` single-growth past `BODY_GROWTH_FLOOR` (5 interleaved pairs)

**What changed.** On a POST with a declared `Content-Length`, `http_request`
already reserved `declared` bytes against `BodyBudget`, yet `read_http_body`
started at 8 KiB and doubled seven times (8 -> 16 -> ... -> 1,024 KiB) for a
1 MiB body. `next_body_capacity` still caps zero/trickle clients at 8 KiB, but
once real bytes pass 8 KiB it jumps straight to `declared` in one allocation.

| Cell | Base (`da85f44`) med RPS (spread) | Candidate med RPS (spread) | Ratio | Host CPU (µs/req) | Errors |
|---|---:|---:|---:|---:|---:|
| PHP worker POST 1 MiB, W4 C16 | 1,490.3 (1,452.4 – 1,521.8) | **1,821.8** (1,633.7 – 1,877.1) | **1.222×** | 3,826.6 -> **2,281.0 (−40.4%)** | 0 / 0 |
| PHP worker Hello, W4 C32 | 49,080.8 (45,218.1 – 49,914.1) | 48,841.7 (43,567.8 – 50,075.1) | 0.995× | 120.6 -> 123.6 (+2.5%) | 0 / 0 |

FACT: non-overlapping spread on POST 1 MiB (base max 1,521.8 vs candidate min
1,633.7 RPS) with 40.4% lower host CPU per request and no measurable change on
body-free requests.

### A/B 2: Windows `+crt-static` vs dynamic CRT (5 interleaved pairs)

Binary size: `10,260,480` B (dynamic) vs `10,456,064` B (`+crt-static`),
**+195.6 KiB (+1.9%)**, removing the `VCRUNTIME140.dll` runtime requirement on
clean Windows machines.

| Cell | Dynamic CRT med RPS (spread) | `+crt-static` med RPS (spread) | Ratio | Host CPU delta | Errors |
|---|---:|---:|---:|---:|---:|
| Static 22 B, C32 | 11,106.6 (10,041.1 – 11,458.6) | 11,250.1 (11,078.6 – 11,356.5) | 1.013× | −0.8% | 0 / 0 |
| PHP worker Hello, W4 C32 | 49,460.4 (47,027.4 – 50,124.6) | 50,018.6 (49,225.8 – 50,187.3) | 1.011× | −0.0% | 0 / 0 |
| PHP worker POST 1 MiB, W4 C16 | 1,909.1 (1,847.6 – 1,924.1) | 1,907.8 (1,872.3 – 1,914.6) | 0.999× | +0.4% | 0 / 0 |

FACT: `+crt-static` is statistically indistinguishable from the dynamic CRT
build across all three cells, so the Windows release ZIP uses `+crt-static`
to ship a self-contained executable.

## Large, cold and 1 MiB bodies; large files read inline (Linux, 2026-12-14)

Raw: [`linux_io_ab_20261214.jsonl`](../benchmarks/results/linux_io_ab_20261214.jsonl).
Host: cloud container, 4 vCPU, Linux 6.18, ext4 on a virtio disk, rustc
1.97.0, oha 1.17.0 on the same host, PHP 8.3.6 NTS CLI for the worker cells.
`benchmarks/linux_io.py --runs 3 --bin base --bin candidate`: A B B A A B per
cell, fresh server per run, median of three. Base is `dev` at `85910fc`;
candidate streams a file larger than 64 KiB with reads on the connection
thread when the location's `static_io` runs inline (`auto` on this ext4 root),
instead of one blocking-pool hand-off, a 128 KiB zero fill and a copy out of
Tokio's file buffer per 128 KiB. Every response 200, no transport errors.
CPU is Hamster's own, per request.

| Cell | Base RPS min / **median** / max | Candidate RPS min / **median** / max | p99 ms B / C | CPU µs B / C | RSS MiB B / C |
|---|---|---|---|---|---|
| static 64 KiB C1 | 18,277 / **18,468** / 19,096 | 18,698 / **18,950** / 19,095 | 0.09 / 0.08 | 31 / 32 | 8.3 / 8.2 |
| static 64 KiB C32 | 91,213 / **92,527** / 94,053 | 93,434 / **93,623** / 93,919 | 1.22 / 1.15 | 25 / 25 | 9.6 / 9.1 |
| static 65 KiB C1 | 11,535 / **11,789** / 12,021 | 17,734 / **18,518** / 19,325 | 0.13 / 0.08 | 81 / 31 | 8.4 / 8.2 |
| static 65 KiB C32 | 38,083 / **38,149** / 38,561 | 86,248 / **88,910** / 92,190 | 1.75 / 1.13 | 72 / 24 | 13.6 / 9.4 |
| static 1 MiB C1 | 1,454 / **1,667** / 1,713 | 2,471 / **2,477** / 2,533 | 0.95 / 0.61 | 594 / 380 | 8.9 / 8.6 |
| static 1 MiB C32 | 4,672 / **4,757** / 4,774 | 8,610 / **8,998** / 9,001 | 11.71 / 8.78 | 581 / 264 | 19.0 / 9.6 |

FACT: below 64 KiB nothing changed (the file is read whole when it is
opened). Above it, the base paid one blocking-pool round trip per 128 KiB:
a 65 KiB file cost 2.9x the CPU of a 64 KiB one and served 2.4x fewer
requests at C32. The candidate removes that step: 65 KiB now costs what
64 KiB does, and 1 MiB serves 1.5x (C1) and 1.9x (C32) the requests with
36% (C1) and 55% (C32) less CPU. FACT: memory stays bounded by the HTTP/1 write buffer, not the
file: 64 connections each asking for a 256 MiB file and reading nothing held
the server at 16 MiB RSS inline and 28 MiB on the blocking pool (6 MiB idle).

**Cold files.** 65,536 files of 16 KiB, each evicted with
`posix_fadvise(DONTNEED)` before the run and each requested once in a shuffled
order; "mixed" adds a second client on a cached 22-byte file at C4 for as
long as the cold load lasts. These files take the small-file path, so base and
candidate are the same code here; the interesting axis is `static_io`.

| Cell (base / candidate medians) | RPS | p99 ms | CPU µs | Cached client RPS, p99 ms, max ms |
|---|---|---|---|---|
| cold 16 KiB C16, inline | 56,168 / 56,254 | 0.61 / 0.60 | 37 / 36 | |
| cold 16 KiB C16, blocking_pool | 48,239 / 47,945 | 0.89 / 0.92 | 52 / 52 | |
| hot 16 KiB C16, inline | 99,025 / 98,580 | 0.51 / 0.57 | 24 / 25 | |
| hot 16 KiB C16, blocking_pool | 58,677 / 57,333 | 0.74 / 0.75 | 42 / 43 | |
| cached 22 B C4 alone | 62,264 / 62,118 | 0.14 / 0.14 | 24 / 24 | |
| mixed, inline | 50,796 / 50,542 | 0.65 / 0.64 | 43 / 43 | 29,059 / 28,780; 0.53 / 0.53; 4.2 / 5.0 |
| mixed, blocking_pool | 39,077 / 38,185 | 1.03 / 1.08 | 66 / 68 | 18,287 / 18,430; 0.80 / 0.84; 4.2 / 5.6 |

FACT: the eviction worked (a cold read cost 12 µs more CPU and 57% of the
throughput of a cached one), and on this disk inline stayed ahead of the
blocking pool cold as well, including for the cached client beside the cold
load. LIMIT: a cold read here is a virtio request answered from the host's
cache, tens of microseconds. A spinning disk or a throttled volume was not
measured; that is the case `blocking_pool` exists for.

**PHP worker, 1 MiB bodies (control, four workers, C16).** POST to `/hello`
(request body only) 2,208 / 2,266 RPS, Hamster 603 / 587 µs, PHP 620 / 587
µs; GET `/big?bytes=1048576` (response only) 2,875 / 2,824 RPS, Hamster 593 /
617 µs, PHP 397 / 400 µs; POST to `/large` (both) 1,363 / 1,336 RPS, Hamster
1,067 / 1,103 µs, PHP 850 / 877 µs. Unchanged, as expected. `strace -c -f`
on the server over 500 requests at C4 (FACT): a 1 MiB request body went to
the worker in about 19 `write` calls of about 55 KiB, each waiting for PHP to
drain a 64 KiB pipe, with 1,930 `futex` calls; a 1 MiB response came back in
about 6 `read` calls and left in one `writev` of 323 µs. INFERENCE: the
request direction is bound by the pipe's 64 KiB capacity and the wake-ups it
forces; `F_SETPIPE_SZ` on the worker's stdin is the next experiment, not done
here.

## PHP worker stdin pipe at 256 KiB (Linux, 2026-12-14)

Raw: [`linux_pipe_ab_20261214.jsonl`](../benchmarks/results/linux_pipe_ab_20261214.jsonl).
Same host and client as the entry above, PHP 8.3.6 NTS CLI, four workers
(one for the W1 cells), release builds. Base is `dev-linux` at `d3f0962`
(stdout pipe already 256 KiB, stdin at the kernel's 64 KiB). `stdin_256k`
also grows stdin to 256 KiB with `F_SETPIPE_SZ`; `pipes_1m` grows both pipes
to 1 MiB and was measured only to size the choice. `linux_io.py --runs 5
payload` and `linux_http.py --runs 3 php`, binaries interleaved, medians.
Every response 200, no transport errors.

| Cell | Binary | RPS min / **median** / max | p50 / p99 ms | Hamster µs | PHP µs |
|---|---|---|---|---:|---:|
| POST 1 MiB /hello W4 C16 | base | 1,971 / **2,109** / 2,161 | 7.50 / 10.63 | 667 | 633 |
| | stdin_256k | 2,392 / **2,544** / 2,670 | 6.11 / 9.18 | 550 | 570 |
| | pipes_1m | 2,531 / **2,678** / 2,705 | 5.78 / 10.05 | 507 | 583 |
| GET 1 MiB /big W4 C16 | base | 2,679 / **2,804** / 2,921 | 5.66 / 7.56 | 603 | 407 |
| | stdin_256k | 2,746 / **2,825** / 3,296 | 5.57 / 7.85 | 627 | 397 |
| | pipes_1m | 2,903 / **3,066** / 3,191 | 5.11 / 7.96 | 597 | 433 |
| POST 1 MiB /large W4 C16 | base | 1,213 / **1,256** / 1,291 | 12.60 / 16.72 | 1,193 | 937 |
| | stdin_256k | 1,417 / **1,447** / 1,487 | 10.83 / 15.31 | 1,067 | 833 |
| | pipes_1m | 1,492 / **1,564** / 1,711 | 10.01 / 15.26 | 1,000 | 853 |
| php_hello W1 C1 | base / stdin_256k | 12,150 / 12,348 | 0.12 / 0.13 (p99) | 40 / 39 | 22 / 21 |
| php_json W1 C1 | base / stdin_256k | 12,321 / 12,429 | 0.12 / 0.12 | 38 / 38 | 23 / 22 |
| php_echo 12 B W1 C1 | base / stdin_256k | 10,331 / 9,920 (ranges 10,148–10,480 / 9,308–10,156) | 0.15 / 0.16 | 65 / 68 | 24 / 25 |
| php_hello W4 C4 | base / stdin_256k | 36,219 / 36,894 | 0.21 / 0.21 | 37 / 37 | 17 / 18 |
| php_hello W4 C32 | base / stdin_256k | 59,584 / 60,049 | 0.79 / 0.78 | 31 / 29 | 13 / 15 |

FACT: with 1 MiB request bodies the 256 KiB stdin served 21% (`/hello`) and
15% (`/large`) more requests with non-overlapping ranges, and Hamster's CPU per
request fell 17% and 11%. `strace -c -f` on the server over 500 POSTs of 1 MiB
at C4: `write` calls 9,485 to 2,972 and `futex` 1,930 to 433. FACT: the
response-only cell and the small-request cells moved within their ranges
(the 12-byte echo median is 4% lower, with overlapping ranges). FACT: 1 MiB
pipes added about 5% on the POST cells over 256 KiB. INFERENCE: not worth
four times the kernel memory per pipe; at 1 MiB, two pipes per worker for 64
workers is 128 MiB, past the default `pipe-user-pages-soft` of 64 MiB, after
which the kernel refuses the larger size. The client side still reads a 1 MiB
body in about 17 `recvfrom` calls; not changed here. Prefork workers use a
Unix socket and were not measured.

## PHP worker recycle plan, memory and idle keys OFF (Linux, 2026-12-14)

Raw: [`linux_recycle_ab_20261214.jsonl`](../benchmarks/results/linux_recycle_ab_20261214.jsonl).
Same host and client as the two entries above (4 vCPU Xeon, oha 1.17.0, PHP
8.3.6 NTS CLI), release builds. Base is `dev` at `d06836b`; `cand` replaces
the per-generation recycle check with `RecyclePlan` (adds
`max_worker_memory` and `max_idle_time`, both OFF here, as in the benchmark
configs). `linux_http.py --runs 3 php`, binaries interleaved A B B A A B,
medians. Every response as expected, no transport errors.

| Cell | Binary | RPS min / **median** / max | Hamster µs | PHP µs |
|---|---|---|---:|---:|
| php_hello W1 C1 | base | 12,965 / **13,006** / 13,064 | 36.0 | 20.5 |
| | cand | 12,682 / **12,769** / 13,136 | 37.0 | 20.5 |
| php_json W1 C1 | base | 12,159 / **12,674** / 13,013 | 37.5 | 21.0 |
| | cand | 12,525 / **12,577** / 13,269 | 37.5 | 20.5 |
| php_echo 12 B W1 C1 | base | 10,802 / **11,216** / 11,550 | 61.0 | 21.5 |
| | cand | 11,082 / **11,114** / 11,125 | 62.0 | 21.5 |
| php_hello W4 C4 | base | 36,766 / **38,567** / 40,412 | 35.2 | 16.4 |
| | cand | 37,926 / **39,061** / 39,475 | 35.0 | 16.2 |
| php_hello W4 C32 | base | 59,451 / **62,718** / 65,426 | 27.4 | 13.6 |
| | cand | 60,235 / **60,847** / 65,132 | 28.0 | 14.4 |

FACT: every cell's ranges overlap; medians moved between -3.0% and +1.3%
with no consistent direction, and Hamster CPU per request is within 1 µs.
INFERENCE: no measurable cost with the new keys OFF. With
`max_worker_memory` on, the added work is one `/proc/<pid>/status` read per
worker at most once a second, not per request; it was not benchmarked.

## X-Sendfile against a 1 MiB body through the worker protocol (Linux, 2026-12-14)

Raw: [`linux_sendfile_20261214.jsonl`](../benchmarks/results/linux_sendfile_20261214.jsonl).
Same host and client as the entries above, PHP 8.3.6 NTS CLI, four workers,
release build of `dev-linux` with `php.sendfile_root`. `linux_io.py --runs 5
payload`, one binary, medians of five runs, 3,000 requests at C16 each.
Every response 200, no transport errors. `/big` has PHP build and send a
1 MiB body; `/sendfile?path=1m.bin` has PHP answer with `X-Sendfile` naming a
1 MiB file under `sendfile_root`, which Hamster serves inline from the page
cache.

| Cell | RPS min / **median** / max | p50 / p99 ms | Hamster µs | PHP µs | Hamster RSS MiB |
|---|---|---|---:|---:|---:|
| GET 1 MiB /big W4 C16 | 2,742 / **2,873** / 2,961 | 5.48 / 7.35 | 617 | 397 | 11.0 |
| GET 1 MiB X-Sendfile W4 C16 | 4,923 / **5,295** / 5,410 | 3.00 / 4.72 | 367 | 23 | 9.6 |
| POST 1 MiB /hello W4 C16 | 2,484 / **2,649** / 2,669 | 5.88 / 9.14 | 507 | 570 | 16.6 |
| POST 1 MiB /large W4 C16 | 1,379 / **1,416** / 1,439 | 11.13 / 15.64 | 1,057 | 843 | 21.8 |

FACT: naming the file instead of sending it served 84% more requests at 1 MiB,
with PHP CPU per request down from 397 to 23 µs and Hamster's from 617 to
367 µs, since the bytes no longer cross the worker pipe and are no longer
collected in memory before the response starts. FACT: the POST cells are
the existing payload cells on this binary, within the ranges of the stdin
pipe entry above. INFERENCE: the gain grows with file size and with the
cost of reading the file in PHP; for files of a few KiB it is small, and a
static location remains cheaper still where no application check is needed.

## PHP worker request headers encoded in place (Linux, 2026-12-14)

Raw: [`linux_request_headers_ab_20261214.jsonl`](../benchmarks/results/linux_request_headers_ab_20261214.jsonl).
Same host and client as the entries above (4 vCPU Xeon, oha 1.17.0, PHP
8.3.6 NTS CLI), release builds. Base is `dev-linux` at `753953d`;
`borrowed_headers` moves the request's method, target and `HeaderMap` into
the worker request and encodes them into the frame in place, instead of
copying each header name and value into its own `Vec` first.
`linux_http.py --runs 5 php php_browser`, binaries interleaved A B B A A B,
medians. `php_browser` is new in this change: the same `/hello` with the
thirteen headers (about 800 bytes) a desktop browser sends for a page.
Every response as expected, no transport errors.

| Cell | Binary | RPS min / **median** / max | p99 ms | Hamster µs | PHP µs |
|---|---|---|---:|---:|---:|
| php_hello W1 C1 | base | 12,328 / **12,855** / 13,117 | 0.123 | 38.5 | 20.5 |
| | borrowed_headers | 12,447 / **12,997** / 13,375 | 0.122 | 35.5 | 20.5 |
| php_json W1 C1 | base | 11,996 / **12,191** / 12,427 | 0.135 | 38.5 | 21.5 |
| | borrowed_headers | 12,020 / **12,316** / 12,905 | 0.138 | 38.0 | 21.0 |
| php_echo 12 B W1 C1 | base | 10,356 / **10,854** / 11,028 | 0.138 | 61.5 | 23.5 |
| | borrowed_headers | 10,328 / **10,705** / 11,129 | 0.138 | 61.5 | 23.5 |
| php_hello W4 C4 | base | 33,877 / **36,605** / 37,771 | 0.222 | 37.0 | 17.6 |
| | borrowed_headers | 37,073 / **38,267** / 39,294 | 0.206 | 34.8 | 16.6 |
| php_hello W4 C32 | base | 61,844 / **62,345** / 62,781 | 0.894 | 28.4 | 14.0 |
| | borrowed_headers | 59,376 / **63,381** / 67,292 | 0.781 | 26.8 | 14.0 |
| php_hello browser W1 C1 | base | 10,716 / **11,194** / 11,756 | 0.136 | 40.0 | 25.5 |
| | borrowed_headers | 10,723 / **11,793** / 11,957 | 0.133 | 39.0 | 24.0 |
| php_hello browser W4 C32 | base | 49,600 / **50,461** / 51,876 | 1.034 | 35.2 | 17.6 |
| | borrowed_headers | 50,420 / **55,005** / 56,067 | 1.090 | 31.2 | 17.0 |

FACT: with browser headers at four workers and 32 connections the median
rose 9% and Hamster CPU per request fell 11% (35.2 to 31.2 µs); the ranges
touch (base max 51,876, candidate min 50,420). FACT: the oha-header cells
moved between -1.4% and +4.5% with overlapping ranges. FACT: callgrind on
the base at W4 C8 counted 25 allocations per `/hello` request with oha's four
headers, 8 of them the per-header copies, and about 36,000 instructions per
request in the server's user space. FACT: `strace -c` over 30,000 requests
counted one each of `recvfrom`, `write` (pipe), `read` (pipe), `writev`
(socket) and `wait4` per request, and 0.43 `futex`. INFERENCE: the
remaining per-request system calls are the minimum for one pipe round trip
plus the `wait4` that proves a worker had not exited before its request was
written, which the never-retry rule depends on; it was kept.

## PHP worker response headers shared with the frame (Linux, 2026-12-14)

Raw: [`linux_response_headers_ab_20261214.jsonl`](../benchmarks/results/linux_response_headers_ab_20261214.jsonl).
Same host, client and PHP as the entry above. Base is `borrowed_headers`
from that entry (`6cb4350`); `shared_response_headers` decodes a response's
header names and values as ranges of the frame and turns each value into a
`HeaderValue` that shares the frame's buffer, instead of copying name and
value into two `Vec`s and then again into the `HeaderValue`.
`linux_http.py --runs 5 php_browser php`, interleaved, medians. `php_browser`
gains `/page_headers`: the browser request of the entry above, answered with
the eight headers of a Laravel page (two cookies). Every response as
expected, no transport errors.

| Cell | Binary | RPS min / **median** / max | p99 ms | Hamster µs | PHP µs |
|---|---|---|---:|---:|---:|
| php_hello browser W1 C1 | base | 11,136 / **11,267** / 11,840 | 0.142 | 39.0 | 27.0 |
| | shared_response_headers | 11,162 / **11,448** / 11,564 | 0.124 | 39.5 | 25.0 |
| php_hello browser W4 C32 | base | 52,324 / **53,707** / 60,361 | 0.963 | 32.0 | 17.4 |
| | shared_response_headers | 51,917 / **54,488** / 56,566 | 0.968 | 30.0 | 17.8 |
| php_page_headers browser W4 C32 | base | 48,579 / **50,205** / 54,653 | 0.994 | 33.8 | 18.6 |
| | shared_response_headers | 49,600 / **55,162** / 58,387 | 0.992 | 31.4 | 17.0 |
| php_hello W1 C1 | base | 12,267 / **12,731** / 13,106 | 0.135 | 37.0 | 20.5 |
| | shared_response_headers | 12,197 / **12,721** / 12,956 | 0.126 | 37.0 | 21.0 |
| php_json W1 C1 | base | 11,980 / **12,907** / 13,077 | 0.115 | 37.0 | 20.5 |
| | shared_response_headers | 11,813 / **12,194** / 12,720 | 0.120 | 39.0 | 21.5 |
| php_echo 12 B W1 C1 | base | 10,430 / **10,964** / 11,216 | 0.134 | 61.0 | 23.5 |
| | shared_response_headers | 10,164 / **10,953** / 11,319 | 0.148 | 62.5 | 22.5 |
| php_hello W4 C4 | base | 35,489 / **36,639** / 37,610 | 0.228 | 35.2 | 17.4 |
| | shared_response_headers | 35,110 / **36,036** / 38,094 | 0.210 | 36.6 | 18.4 |
| php_hello W4 C32 | base | 58,758 / **61,542** / 63,635 | 0.730 | 28.8 | 15.2 |
| | shared_response_headers | 57,337 / **61,231** / 65,191 | 0.941 | 28.0 | 14.6 |

Deterministic count, callgrind, the server's user space over 4,000
`/page_headers` requests with nine browser headers at C8, four workers,
after 1,000 warm-up requests:

| Binary | Instructions per request | Allocations per request |
|---|---:|---:|
| `753953d` (before either change) | 63,347 | 65.0 |
| `borrowed_headers` (`6cb4350`) | 54,450 | 39.0 |
| `shared_response_headers` | 48,384 | 16.0 |

FACT: the two changes together cut the server's user-space instructions per
browser page request by 24% and its allocations by 75%. FACT: in RPS the
`/page_headers` median rose 10% and Hamster CPU fell 7%, but every cell's
ranges overlap, including `php_json W1 C1`, whose median fell 5.5% on a
response with one header, which this change cannot make slower. INFERENCE:
at this host's noise level (W1 C1 medians have ranged 12,191 to 12,907 for
the same code in the entries above) the RPS cells resolve neither change on
its own; the instruction and allocation counts do.

## TLS and HTTP/2 against cleartext, 22 B and 1 MiB (Linux, 2026-12-14)

Raw: [`linux_tls_h2_20261214.jsonl`](../benchmarks/results/linux_tls_h2_20261214.jsonl).
Same host and client as the entries above (4 vCPU Xeon, 15 GiB, oha 1.17.0
sharing the four vCPUs with the server), release build of `dev-linux` at
`0c87a68`. `linux_io.py --runs 3 tls`: one static site served on 8080 in
cleartext and on 8443 with a self-signed P-256 certificate made by the
script, the server's default TLS settings. HTTP/1.1 and HTTP/2 both over TLS; oha opens one connection per
concurrent client in both, so h2 here measures framing and stream cost,
not multiplexing. 200,000 requests for 22 B, 20,000 for 1 MiB, C32,
medians of three runs. Every response 200, no transport errors.

| Cell | RPS min / **median** / max | p50 ms | p99 ms | Hamster µs/req |
|---|---|---:|---:|---:|
| 22 B, HTTP/1.1 cleartext | 128,287 / **130,411** / 133,184 | 0.198 | 0.988 | 18.8 |
| 22 B, HTTP/1.1 TLS | 114,666 / **117,682** / 120,377 | 0.218 | 1.011 | 19.7 |
| 22 B, HTTP/2 TLS | 83,010 / **85,227** / 88,753 | 0.312 | 1.395 | 29.0 |
| 1 MiB, HTTP/1.1 cleartext | 7,124 / **8,136** / 8,270 | 3.591 | 9.987 | 290 |
| 1 MiB, HTTP/1.1 TLS | 3,924 / **3,973** / 4,085 | 7.875 | 18.287 | 462 |
| 1 MiB, HTTP/2 TLS | 3,197 / **3,292** / 3,416 | 9.130 | 19.577 | 519 |

Deterministic count, callgrind over the server's user space, 4,000 22-byte
requests at C8 on warm connections: about 40,000 instructions per request
over TLS HTTP/1.1 and about 73,000 over HTTP/2. `strace -c` counted the same
seven system calls per request for both.

FACT: on small responses TLS costs this server about 1 µs of CPU per
request and 10% of throughput at C32, where the client's own TLS work
shares the CPU. FACT: HTTP/2 costs about 9 µs more per request than
TLS HTTP/1.1 and 28% of throughput; the extra instructions are in the
`h2` crate (HPACK, stream state, the per-stream task it spawns), not in
Hamster's handler graph, and no system call is added. FACT: on 1 MiB
bodies TLS halves throughput: encryption is about 170 µs of the 462 µs
per request, and the cleartext path's zero-copy advantage is gone.
INFERENCE: nothing in Hamster's own code stands out on these paths; the
HTTP/2 gap belongs to the protocol library and is the cost of a feature
the roadmap requires, so it is recorded rather than worked on for 1.0.

## Concurrency sweep and declared saturation points (Linux, 2026-12-14)

Raw: [`linux_saturation_20261214.jsonl`](../benchmarks/results/linux_saturation_20261214.jsonl).
Same host, client and build as the entry above, PHP 8.3.6 NTS CLI.
`linux_saturation.py --runs 3`: each cell is measured at concurrency 1, 2,
4 and so on, three runs per step, median per step. Requests per step grow
with concurrency (static `max(20000, 2000·c)`, one worker
`max(10000, 500·c)`, four workers `max(20000, 1000·c)`). The PHP sweeps
stop at 64 because the pools run with `queue_capacity = 64`: past workers
plus 64 waiting connections the pool answers 503 by design, and the sweep
counts only responses PHP served. The **saturation point** is the lowest
concurrency whose median reaches 95% of the cell's peak median. Every
response 200, no transport errors.

| Cell | C1 | C4 | C8 | C16 | C32 | C64 | C128 | C256 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| static 22 B | 22,744 | 61,570 | 80,030 | 102,016 | 124,238 | 127,095 | 136,821 | 142,538 |
| PHP `/hello`, 1 worker | 11,146 | 15,958 | 17,105 | 17,599 | 16,833 | 17,331 | | |
| PHP `/hello`, 4 workers | 12,500 | 35,619 | 52,789 | 51,262 | 58,235 | 56,698 | | |

| Cell | Peak median RPS (at C) | Saturation point | p50 / p99 ms there | p50 / p99 ms at the last step |
|---|---|---:|---|---|
| static 22 B | 142,538 (C256) | C128, 136,821 | 0.832 / 2.659 | 1.388 / 4.301 (C256) |
| PHP, 1 worker | 17,599 (C16) | C8, 17,105 | 0.454 / 0.655 | 3.660 / 5.421 (C64) |
| PHP, 4 workers | 58,235 (C32) | C32, 58,235 | 0.529 / 0.964 | 1.105 / 1.616 (C64) |

FACT: past its saturation point each cell holds its throughput while
latency grows with the queue, linearly for PHP (one worker: p50 doubles
with each doubling of concurrency from C8), with no collapse and no
error up to the queue limit. FACT: four workers on four vCPUs, with the
client on the same vCPUs, give 3.3 times one worker's throughput.
INFERENCE: on this host the declared operating points are C128 for small
static files and C8 per PHP worker; above them extra concurrency only adds
waiting. They describe this four-vCPU shared host, not a dedicated server,
and the sweep is the procedure to repeat on the target machine.


## v0.9.1 against dev-linux after the 0.9.x improvements (Linux, 2026-12-14)

Raw: [`linux_v091_vs_dev_linux_20261214.jsonl`](../benchmarks/results/linux_v091_vs_dev_linux_20261214.jsonl).

**Builds and host.**
- Base: the released `v0.9.1` (`e17545b`). Candidate: `dev-linux` at `abc06d4`. Both release builds made on the host.
- The server code that differs between them is exactly these commits:
  - `364ce04`: large static files inline;
  - `af7240d`: 256 KiB PHP stdin pipe;
  - `031ac2c`: memory and idle recycling, off here;
  - `753953d`: X-Sendfile, off here;
  - `6cb4350`: request headers encoded in place;
  - `654aa44`: response headers shared with the frame;
  - `fc56dfe`: `sd_notify`, inert without `NOTIFY_SOCKET`.
- Same 4 vCPU Xeon, 15 GiB, oha 1.17.0 sharing the four vCPUs with the server, PHP 8.3.6 NTS CLI and `php-cgi` for the FastCGI cells.

**Procedure.**
- Both binaries run the same benchmark scripts and fixtures from `dev-linux`.
- Binaries interleaved A B B A A B in every cell.
- `linux_http.py --runs 5 static simple php php_browser fcgi`.
- `linux_io.py --runs 3 --skip X-Sendfile large payload tls`. v0.9.1 cannot start the X-Sendfile cell's configuration; that cell's own A/B is the entry "X-Sendfile against a 1 MiB body".
- Medians. "Change" is the median RPS ratio; "ranges overlap" marks cells where the min–max ranges of the two binaries overlap.
- Every response as expected, no transport errors.

### Small requests (`linux_http.py`)

| Cell | v0.9.1 RPS min / **median** / max | dev-linux RPS min / **median** / max | Change | p99 ms (v0.9.1 → now) | Hamster µs (v0.9.1 → now) | Hamster RSS MiB (v0.9.1 → now) |
|---|---|---|---:|---|---|---|
| static 22 B C1 | 22,277 / **22,673** / 23,563 | 21,320 / **22,871** / 23,420 | +0.9% (ranges overlap) | 0.071 → 0.069 | 25.0 → 24.0 | 8.0 → 8.4 |
| static 22 B C32 | 142,195 / **143,494** / 145,015 | 136,538 / **140,782** / 147,015 | -1.9% (ranges overlap) | 0.862 → 0.793 | 17.1 → 16.9 | 8.8 → 8.8 |
| not_found C1 | 25,122 / **27,897** / 28,235 | 25,969 / **27,143** / 28,334 | -2.7% (ranges overlap) | 0.058 → 0.061 | 18.0 → 18.8 | 7.9 → 8.2 |
| not_found C32 | 182,189 / **189,635** / 203,555 | 160,618 / **176,345** / 193,945 | -7.0% (ranges overlap) | 0.532 → 0.572 | 9.9 → 9.9 | 8.7 → 9.0 |
| php_hello W1 C1 | 12,906 / **12,993** / 13,258 | 13,208 / **13,279** / 13,382 | +2.2% (ranges overlap) | 0.119 → 0.113 | 36.0 → 34.5 | 8.3 → 8.5 |
| php_json W1 C1 | 12,749 / **13,199** / 13,396 | 12,906 / **13,216** / 13,532 | +0.1% (ranges overlap) | 0.114 → 0.124 | 37.5 → 34.5 | 8.4 → 8.5 |
| php_echo 12 B W1 C1 | 11,036 / **11,240** / 11,466 | 11,154 / **11,381** / 11,793 | +1.3% (ranges overlap) | 0.133 → 0.130 | 61.0 → 59.0 | 8.6 → 8.6 |
| php_hello W4 C4 | 36,889 / **38,576** / 38,903 | 37,711 / **38,851** / 39,415 | +0.7% (ranges overlap) | 0.201 → 0.204 | 35.4 → 34.0 | 8.6 → 8.7 |
| php_hello W4 C32 | 57,999 / **62,674** / 66,215 | 58,195 / **63,904** / 67,579 | +2.0% (ranges overlap) | 0.852 → 0.819 | 28.4 → 26.8 | 9.2 → 9.7 |
| php_hello browser W1 C1 | 11,042 / **11,365** / 11,474 | 11,847 / **12,061** / 12,130 | +6.1% | 0.154 → 0.121 | 40.5 → 38.5 | 8.2 → 8.6 |
| php_hello browser W4 C32 | 50,863 / **53,855** / 56,607 | 52,407 / **56,698** / 61,930 | +5.3% (ranges overlap) | 0.878 → 0.853 | 32.8 → 29.8 | 9.5 → 9.8 |
| php_page_headers browser W4 C32 | 47,850 / **48,823** / 51,302 | 52,036 / **53,910** / 58,530 | +10.4% | 0.971 → 1.055 | 38.4 → 31.0 | 9.4 → 10.0 |
| fcgi_hello K4 C1 | 11,384 / **11,996** / 12,455 | 11,169 / **11,623** / 12,291 | -3.1% (ranges overlap) | 0.138 → 0.131 | 42.0 → 44.0 | 8.4 → 8.4 |
| fcgi_hello K4 C4 | 27,670 / **29,716** / 30,661 | 28,061 / **30,121** / 31,056 | +1.4% (ranges overlap) | 0.255 → 0.257 | 44.0 → 44.0 | 9.1 → 9.2 |
| fcgi_json K4 C16 | 35,753 / **37,217** / 37,740 | 33,758 / **37,051** / 37,578 | -0.4% (ranges overlap) | 0.867 → 1.164 | 38.0 → 38.0 | 9.3 → 9.7 |

### Large files, 1 MiB PHP bodies, TLS and HTTP/2 (`linux_io.py`)

| Cell | v0.9.1 RPS min / **median** / max | dev-linux RPS min / **median** / max | Change | p99 ms (v0.9.1 → now) | Hamster µs (v0.9.1 → now) | Hamster RSS MiB (v0.9.1 → now) |
|---|---|---|---:|---|---|---|
| static 64 KiB C1 | 17,875 / **17,875** / 18,108 | 17,837 / **17,993** / 19,082 | +0.7% (ranges overlap) | 0.086 → 0.091 | 33.0 → 33.0 | 8.4 → 8.6 |
| static 64 KiB C32 | 77,001 / **82,068** / 92,221 | 83,628 / **86,805** / 90,465 | +5.8% (ranges overlap) | 1.453 → 1.307 | 26.8 → 26.4 | 9.2 → 9.4 |
| static 65 KiB C1 | 11,169 / **11,294** / 11,794 | 17,969 / **18,502** / 18,599 | +63.8% | 0.139 → 0.081 | 84.0 → 31.0 | 8.5 → 8.5 |
| static 65 KiB C32 | 35,402 / **36,768** / 38,035 | 84,486 / **84,929** / 91,298 | +131.0% | 1.879 → 1.384 | 74.0 → 25.6 | 13.6 → 9.5 |
| static 1 MiB C1 | 1,315 / **1,527** / 1,637 | 2,310 / **2,425** / 3,764 | +58.8% | 0.925 → 0.597 | 652 → 390 | 9.1 → 8.7 |
| static 1 MiB C32 | 4,309 / **4,423** / 4,515 | 8,434 / **8,776** / 8,808 | +98.4% | 15.121 → 8.794 | 606 → 266 | 19.7 → 10.0 |
| POST 1 MiB /hello W4 C16 | 2,095 / **2,141** / 2,199 | 2,559 / **2,677** / 2,864 | +25.0% | 10.560 → 9.364 | 627 → 510 | 9.1 → 11.7 |
| GET 1 MiB /big W4 C16 | 2,407 / **2,672** / 2,825 | 2,560 / **2,736** / 2,917 | +2.4% (ranges overlap) | 10.454 → 8.413 | 630 → 620 | 14.6 → 12.9 |
| POST 1 MiB /large W4 C16 | 1,169 / **1,175** / 1,266 | 1,321 / **1,365** / 1,445 | +16.2% | 19.473 → 16.138 | 1243 → 1117 | 17.9 → 25.4 |
| 22 B http/1.1 cleartext C32 | 123,002 / **126,740** / 130,841 | 127,384 / **132,980** / 133,107 | +4.9% (ranges overlap) | 0.919 → 0.910 | 17.9 → 17.8 | 10.4 → 10.6 |
| 22 B http/1.1 TLS C32 | 112,186 / **116,291** / 123,142 | 112,246 / **117,766** / 123,274 | +1.3% (ranges overlap) | 1.012 → 0.995 | 20.0 → 20.2 | 12.4 → 12.6 |
| 22 B h2 TLS C32 | 88,158 / **91,354** / 93,794 | 83,709 / **89,289** / 89,829 | -2.3% (ranges overlap) | 1.483 → 1.221 | 26.4 → 27.6 | 12.7 → 13.0 |
| 1 MiB http/1.1 cleartext C32 | 4,026 / **4,106** / 4,319 | 7,567 / **7,718** / 7,780 | +88.0% | 12.918 → 9.558 | 667 → 300 | 18.3 → 11.3 |
| 1 MiB http/1.1 TLS C32 | 2,449 / **2,647** / 2,711 | 3,733 / **4,009** / 4,163 | +51.5% | 22.035 → 20.280 | 798 → 450 | 22.7 → 13.0 |
| 1 MiB h2 TLS C32 | 2,323 / **2,414** / 2,481 | 3,153 / **3,196** / 3,445 | +32.4% | 26.526 → 20.101 | 852 → 547 | 21.5 → 15.5 |

### Deterministic count

Callgrind over the server's user space: 4,000 `/page_headers` requests with the thirteen `BROWSER_HEADERS` of `linux_http.py`, C8, four workers, after 1,000 warm-up requests. The earlier entry used nine headers, so its absolute numbers differ.

| Binary | Instructions per request | `malloc` calls per request |
|---|---:|---:|
| v0.9.1 (`e17545b`) | 72,693 | 79.0 |
| dev-linux (`abc06d4`) | 54,327 | 22.0 |

### Findings

**Static files above 64 KiB.**
- FACT: they are where the release moved most:
  - 65 KiB at C32: 36,768 → 84,929 RPS (2.3x);
  - 1 MiB at C32: 4,423 → 8,776 RPS (2.0x);
  - 1 MiB over TLS HTTP/1.1: +51%;
  - 1 MiB over HTTP/2: +32%.
- FACT: Hamster CPU per 1 MiB response fell from 606 to 266 µs.
- FACT: the server's RSS at the end of the 1 MiB C32 run fell from 19.7 to 10.0 MiB.
- FACT: at 64 KiB, which v0.9.1 already read inline, nothing moved beyond the noise.

**1 MiB PHP request bodies.**
- FACT: POST of 1 MiB through the worker protocol:
  - `/hello` (body ignored): +25%;
  - `/large` (body read back): +16%;
  - p99 lower in both.
- FACT: a 1 MiB response body (`GET /big`) did not move. The stdin pipe change only affects the direction towards the worker.
- FACT: the server's RSS after the POST cells was higher: 9.1 → 11.7 MiB and 17.9 → 25.4 MiB.
- INFERENCE, not measured further: larger pipe writes let more of each body wait in user space at once, and the allocator keeps it. A 256 KiB pipe can hold up to 256 KiB per worker in the kernel, which RSS does not count.

**PHP requests with many headers.**
- FACT: the browser-shaped requests gained:
  - `/page_headers` W4 C32: +10%, Hamster CPU 38.4 → 31.0 µs;
  - `/hello` browser W1 C1: +6%, p99 0.154 → 0.121 ms.
- FACT: in both cells the ranges do not overlap.
- FACT: callgrind counts 25% fewer instructions and 72% fewer allocations per such request.
- FACT: requests with oha's four headers gained 0–2% in RPS, inside the noise, and 1.5–3 µs of Hamster CPU.

**Paths these commits do not touch.**
- FACT: static 22 B, `not_found`, FastCGI and small TLS/HTTP/2 requests did not change beyond the noise. Every one of those cells has overlapping ranges.
- FACT: `not_found` C32 shows a −7% median with an identical 9.9 µs of Hamster CPU per request, and its ranges overlap.
- FACT: two p99s rose:
  - `fcgi_json` K4 C16, 0.867 → 1.164 ms, on code that did not change;
  - `/page_headers`, 0.971 → 1.055 ms, while its median latency fell.
- INFERENCE: on this host, with the client on the same four vCPUs, one p99 sample per binary is not a resolved difference.

**Overall.**
- INFERENCE: nothing in this comparison is a regression that the CPU counts or the ranges support.
- The gains are where the changes were aimed:
  - large static files, over TLS too;
  - request bodies sent to PHP;
  - header-heavy PHP pages.
- X-Sendfile, measured separately, takes a 1 MiB download from 2,873 to 5,295 RPS when an application uses it.


## Windows `static_io` A/B (`blocking_pool` vs `inline`, small and large files, 2026-12-15)

Raw: [`windows_static_io_ab_20261215.jsonl`](../benchmarks/results/windows_static_io_ab_20261215.jsonl).

**Build and host.**
- Release build `target/x86_64-pc-windows-msvc/release/hamster-wheel.exe` on `dev-win` (`rustc 1.98.1`, `hamster-wheel` 0.9.1 + 0.9.x `dev` improvements including inline large-file streaming `364ce04`).
- Windows 11 Pro 10.0.26300 (Build 26300), Intel Core i5-12400 (6 cores / 12 logical), 31.8 GiB RAM, Balanced power plan, Microsoft Defender Real-Time Protection enabled.
- Load driver: `benchmarks/static_http.ps1` (.NET `SocketsHttpHandler`, HTTP/1.1 keep-alive, same host).

**Procedure.**
- Each cell ran interleaved `blocking_pool`, `inline`, `inline`, `blocking_pool`, `blocking_pool`, `inline` (3 trials per mode, medians reported) against a temporary document root containing `index.html` (22 B) and 64 KiB, 65 KiB and 1 MiB binary files.
- Warm-up: 1,000 requests for 22 B, 500 for 64–65 KiB, 100 for 1 MiB. Every response returned `200`.

| Cell | `blocking_pool` RPS min / **median** / max | `inline` RPS min / **median** / max | Change | p50 ms (`bp` → `inline`) | p99 ms (`bp` → `inline`) | CPU µs/req (`bp` → `inline`) | Working set MiB (`bp` → `inline`) |
|---|---|---|---:|---|---|---|---|
| 22 B C1 (20k) | 5,467 / **5,646** / 5,943 | 7,078 / **7,166** / 7,278 | +26.9% | 0.169 → 0.126 | 0.313 → 0.280 | 160.9 → 113.3 | 7.6 → 7.5 |
| 22 B C4 (40k) | 12,502 / **12,830** / 12,896 | 14,001 / **14,196** / 14,280 | +10.6% | 0.314 → 0.277 | 0.462 → 0.486 | 218.4 → 161.7 | 8.4 → 8.0 |
| 22 B C8 (50k) | 14,798 / **14,856** / 15,193 | 14,688 / **14,730** / 14,986 | -0.8% (overlap) | 0.541 → 0.531 | 0.778 → 0.822 | 237.5 → 203.4 | 9.7 → 8.8 |
| 22 B C32 (50k) | 12,188 / **13,359** / 14,216 | 13,881 / **14,249** / 14,282 | +6.7% (overlap) | 2.359 → 2.236 | 3.196 → 3.733 | 256.3 → 199.4 | 11.7 → 9.4 |
| 64 KiB C1 (10k) | 4,449 / **4,452** / 4,645 | 5,905 / **6,095** / 6,254 | +36.9% | 0.210 → 0.142 | 0.453 → 0.388 | 176.6 → 123.4 | 7.7 → 7.5 |
| 64 KiB C32 (20k) | 11,633 / **12,226** / 12,890 | 13,112 / **13,400** / 13,882 | +9.6% | 2.529 → 2.372 | 4.096 → 3.988 | 266.4 → 228.1 | 14.0 → 10.0 |
| 65 KiB C1 (10k) | 4,289 / **4,424** / 4,564 | 6,013 / **6,036** / 6,052 | +36.4% | 0.217 → 0.143 | 0.423 → 0.358 | 204.7 → 120.3 | 7.9 → 7.6 |
| 65 KiB C32 (20k) | 10,510 / **11,776** / 11,794 | 11,564 / **11,568** / 11,732 | -1.8% (overlap) | 2.638 → 2.753 | 4.340 → 4.652 | 378.9 → 288.3 | 16.3 → 9.8 |
| 1 MiB C1 (1.5k) | 1,108 / **1,172** / 1,195 | 703 / **756** / 886 | -35.5% | 0.771 → 0.502 | 1.375 → 15.272 | 916.7 → 552.1 | 7.8 → 7.5 |
| 1 MiB C32 (4k) | 2,324 / **3,176** / 3,590 | 2,755 / **3,907** / 3,928 | +23.0% (overlap) | 9.287 → 6.798 | 25.946 → 26.160 | 1523.4 → 1156.3 | 12.7 → 10.3 |

**Findings.**
- **Tokio hand-off is not the Windows static ceiling.** Removing the blocking-pool hand-off (`inline`) cuts server CPU by 22–30% and lifts C1 throughput by +27% (22 B) and +36% (64–65 KiB), yet by C8 both modes plateau at ~14.7–14.9k RPS. That confirms the Windows static bottleneck sits in the OS open / `GetFinalPathNameByHandleW` / minifilter path rather than Tokio scheduling.
- **Large files at C32 vs C1.** Inline large-file streaming lowers CPU (1523 → 1156 µs) and working set (peak 20.5 → 14.0 MiB) at 1 MiB C32 (+23% median RPS), and removes the 64→65 KiB CPU step at C1 (123 → 120 µs). At 1 MiB C1, however, `inline` dropped from 1,172 to 756 RPS with p99 jumping from 1.38 ms to 15.27 ms while p50 fell (0.77 → 0.50 ms), showing a ~15 ms stall on single-connection synchronous reads.
- **Policy confirmed.** `static_io = "auto"` stays on `blocking_pool` on Windows. Elevated WPR/ETW capture (`doc/WINDOWS_STATIC_PROFILING.md`) remains open to attribute the ~15k RPS kernel/Defender ceiling.


## Windows concurrency sweep and declared saturation points (2026-12-15)

Raw: [`windows_saturation_20261215.jsonl`](../benchmarks/results/windows_saturation_20261215.jsonl).

**Build, host and procedure.**
- Same release binary and Windows 11 Pro host (i5-12400 6C/12T, 31.8 GiB RAM, Defender enabled, PHP 8.5.13 NTS x64).
- Script: `benchmarks/windows_saturation.ps1 -Cells static, static_inline, php_w1, php_w4 -Runs 3` (.NET `SocketsHttpHandler`, 1,000-request warm-up per trial, 3 runs per step, median trial by RPS).
- `static` (`blocking_pool`, default) and `static_inline` (`static_io = "inline"`) sweep C1–C256 on `/` (22 B); `php_w1` and `php_w4` (`queue_capacity = 64`) sweep C1–C64 on `/hello`.
- Declared saturation point: lowest concurrency reaching ≥ 95% of peak median RPS. Every cell recorded **0 transport errors and 0 unexpected statuses** across all 96 trials.

### Declared saturation summary

| Cell | Peak median RPS (at C) | Declared saturation | Sat p50 / p99 ms | Highest C | Last median RPS | Last p50 / p99 ms | Median spread |
|---|---:|---|---|---:|---:|---|---:|
| `static` (default `blocking_pool`) | 16,208 (C8) | **C8** — 16,208 RPS | 0.495 / 0.704 | C256 | 12,949 | 19.410 / 26.522 | 6.2% |
| `static_inline` (`static_io = "inline"`) | 16,022 (C8) | **C4** — 15,939 RPS | 0.245 / 0.439 | C256 | 14,592 | 17.222 / 36.869 | 3.4% |
| `php_w1` (1 PHP 8.5.13 worker) | 20,148 (C32) | **C4** — 20,028 RPS | 0.195 / 0.322 | C64 | 19,644 | 3.175 / 4.217 | 3.8% |
| `php_w4` (4 PHP 8.5.13 workers) | 63,102 (C64) | **C16** — 61,287 RPS | 0.229 / 0.633 | C64 | 63,102 | 0.948 / 2.274 | 4.1% |

### Per-step medians

| Concurrency | `static` RPS (p50 / p99 ms, CPU µs, RSS MiB) | `static_inline` RPS (p50 / p99 ms, CPU µs, RSS MiB) | `php_w1` RPS (p50 / p99 ms, server/php µs) | `php_w4` RPS (p50 / p99 ms, server/php µs) |
|---:|---|---|---|---|
| 1 | 6,214 (0.154 / 0.292, 138.5, 7.6) | 7,429 (0.120 / 0.344, 100.0, 7.4) | 9,109 (0.104 / 0.224, 125.0 / 31.2) | 9,199 (0.104 / 0.217, 112.5 / 18.8) |
| 2 | 9,835 (0.198 / 0.329, 156.2, 7.9) | 13,690 (0.133 / 0.278, 70.8, 7.6) | 16,162 (0.119 / 0.233, 114.1 / 21.9) | 18,402 (0.104 / 0.195, 93.8 / 18.8) |
| 4 | 14,486 (0.278 / 0.409, 207.3, 8.2) | **15,939** (0.245 / 0.439, 158.3, 8.0) | **20,028** (0.195 / 0.322, 110.9 / 17.2) | 32,918 (0.118 / 0.201, 108.6 / 25.8) |
| 8 | **16,208** (0.495 / 0.704, 202.1, 9.4) | 16,022 (0.490 / 0.742, 186.5, 8.4) | 19,888 (0.389 / 0.651, 114.1 / 29.7) | 54,075 (0.140 / 0.280, 94.5 / 20.3) |
| 16 | 14,134 (1.109 / 1.572, 253.9, 10.4) | 14,801 (1.080 / 1.517, 202.1, 9.0) | 19,752 (0.791 / 1.071, 103.1 / 12.5) | **61,287** (0.229 / 0.633, 111.7 / 25.0) |
| 32 | 14,085 (2.255 / 2.946, 261.7, 11.2) | 15,280 (2.088 / 3.476, 181.2, 9.3) | 20,148 (1.551 / 2.142, 116.2 / 20.5) | 62,640 (0.463 / 1.541, 100.1 / 20.0) |
| 64 | 13,809 (4.563 / 6.099, 258.3, 13.9) | 14,925 (4.225 / 8.249, 192.4, 10.3) | 19,644 (3.175 / 4.217, 122.1 / 17.6) | 63,102 (0.948 / 2.274, 94.5 / 19.5) |
| 128 | 12,929 (9.726 / 14.115, 260.7, 16.4) | 14,569 (8.649 / 18.054, 188.0, 11.6) | — | — |
| 256 | 12,949 (19.410 / 26.522, 265.0, 23.3) | 14,592 (17.222 / 36.869, 188.7, 14.7) | — | — |

**Findings.**
- **PHP workers hold flat past saturation with no 15.625 ms timer-quantum regression.** `php_w1` saturates at C4 (20,028 RPS, p99 0.322 ms; working set 8.6 MiB server / 16.3 MiB PHP) and stays flat through C64 (19,644 RPS, p99 4.217 ms). `php_w4` saturates at C16 (61,287 RPS, p99 0.633 ms) and peaks at 63,102 RPS at C64 (p99 2.274 ms; working set 11.6 MiB server / 65.1 MiB PHP across 4 workers).
- **Static saturation confirms the ~16k RPS Windows ceiling and `blocking_pool` tail-latency advantage.** Both `static` (peak 16,208 RPS at C8) and `static_inline` (peak 16,022 RPS at C8, saturated by C4) top out at the same ~16k RPS ceiling and hold stable throughput through C256 without errors. Past saturation (C64–C256), `blocking_pool` keeps substantially tighter p99 latency than `inline` (6.10 vs 8.25 ms at C64; 14.12 vs 18.05 ms at C128; 26.52 vs 36.87 ms at C256), reinforcing `blocking_pool` as the Windows default.


## Windows static ETW profile (C4 and C8, 2026-12-15)

Captured following `doc/WINDOWS_STATIC_PROFILING.md` on the same Windows 11 Pro host (Build 26300, Intel Core i5-12400 6C/12T, 31.8 GiB RAM, Balanced power plan, Microsoft Defender Real-Time Protection enabled) with the uninstrumented release binary `target/x86_64-pc-windows-msvc/release/hamster-wheel.exe`. ETL files were analyzed locally with `xperf` + `ntkrnlmp.pdb` and deleted afterward (never committed).

**Capture conditions and observer overhead.**
- Command: elevated `wpr -start GeneralProfile -start FileIO -start Minifilter -filemode` around `benchmarks/static_http.ps1 -Runs 1 -Requests 100000 -Concurrency 4` (and `-Concurrency 8`), 1,000 warm-up requests, default built-in config (`static_io = "blocking_pool"`, `/` = `public/index.html`, 22 B).
- Attached filesystem minifilters on `D:` (`fltmc instances -v D:`): `UCPD` (385250.5), `WdFilter` (328010, Microsoft Defender), `bfs` (150000), `Wof` (40700), `FileInfo` (40500).
- Observer effect: enabling verbose `FileIO` + `Minifilter` stack walks logged 2.42M minifilter callbacks in C4 (0 dropped events; RPS 5,858 vs 12,830 uninstrumented) and dropped 9.56M events in C8 (RPS 7,826 vs 14,856 uninstrumented). Symbol resolution with `ntkrnlmp.pdb` confirmed 57.2% (C4) and 59.2% (C8) of `hamster-wheel.exe` sampled CPU was ETW stack-walking overhead (`RtlpLookupFunctionEntryForStackWalks`, `RtlpUnwindPrologue`, `EtwpLogKernelEvent`). All CPU shares below exclude those ETW stack-walk functions; the C4 trace (0 lost events) establishes exact per-request IRP counts and C4→C8 steady-state deltas.

**Per-request kernel I/O and minifilter cost (C4, 101,000 total requests including warm-up; 0 physical disk I/O on `index.html`).**
- **Physical disk I/O:** `0` events for `public/index.html` in both C4 and C8 (100% warm cache).
- **8 `FileIo` IRPs per 22-byte HTTP request** (2-second steady-state window 5s–7s, 11,783 requests at C4; 10,360 requests at C8):
  - `1× Create` (`File::open`): mean **30.3 µs → 45.0 µs** (C4 → C8, +49%)
  - `2× QueryInfo:FileNameInformation` + `1× QueryInfo:FileNormalizedNameInformation` (all three issued inside one `GetFinalPathNameByHandleW(FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)` call): **20.7 → 100.1 µs** (4.8×) and **23.1 → 74.9 µs** (3.2×)
  - `1× QueryInfo:FileAllInformation` (`file.metadata()`, returning `STATUS_BUFFER_OVERFLOW` `0x80000005` on the trailing name buffer): **19.6 → 74.2 µs** (3.8×)
  - `1× Read`: **20.4 → 87.4 µs** (4.3×)
  - `1× Cleanup`: **20.3 → 80.4 µs** (4.0×)
  - `1× Close`: **17.6 → 30.3 µs** (1.7×)
- **24 minifilter callbacks per request** (2,423,990 callbacks across 101,000 C4 requests): `fileinfo.sys` (16/req: 8 `QUERY_INFORMATION`, 2 `CREATE`, 2 `READ`, 2 `CLEANUP`, 2 `CLOSE`), `Wof.sys` (6/req), `WdFilter.sys` (5/req: 2 `CREATE`, 2 `READ`, 1 `CLEANUP`), `bfs.sys` (2/req), `UCPD.sys` (1/req).
- **Microsoft Defender service (`MsMpEng.exe`)** consumed **9.7% (C4)** and **8.2% (C8)** of all non-idle system CPU (comparable to the load generator `pwsh.exe` at 13.2% / 8.8%), even though every request served the same cached 22-byte static file.

**CPU, thread activity and lock contention (2-second steady-state window 5s–7s).**

| Metric | C4 (0 dropped events) | C8 | C4 → C8 |
|---|---:|---:|---|
| Active hot threads in `hamster-wheel.exe` | 10 (5 blocking + 5 async) | 18 (10 blocking + 8 async) | +8 threads |
| Blocking-pool share of server CPU (`cswitch`) | 76.1% | 81.5% | +5.4 pp |
| Non-ETW CPU share: `ntoskrnl.exe` / FS+minifilters / `hamster-wheel.exe` / net | 55.3% / 13.0% / 14.0% / 7.0% | 59.6% / 12.3% / 12.1% / 6.4% | kernel share rises |
| `hw-blocking` waits on `Executive` (count / mean / p95 µs) | 11,258 / 21.4 / 44 | 34,254 / 119.4 / 513 | 3.0× count, 5.6× mean |
| `hw-blocking` waits on `WrResource` (count / mean / p95 µs) | 5,678 / 20.6 / 39 | 32,776 / 119.3 / 599 | 5.8× count, 5.8× mean |
| `ReadyThread` wakeups: `hw-blocking → hw-blocking` | 20,560 (1.74/req) | 73,319 (7.08/req) | **3.6× (lock convoy)** |
| `ReadyThread` wakeups: `hw-async → hw-blocking` (Tokio handoff) | 13,273 (1.13/req) | 11,924 (1.15/req) | flat (~1.14/req) |
| Context switches in / cross-core migrations | 32,402/s / 62.0% | 55,958/s / 69.8% | +73% switches |
| Thread ready time (mean / p50 / p99 µs) | 10.3 / 10 / 22 | 36.9 / 11 / 615 | p99 28× |

**Interpretation (per `doc/WINDOWS_STATIC_PROFILING.md` checklist).**
- **Primary cause: NTFS / Filter Manager kernel lock contention (`Executive` + `WrResource`) on the hot file (`index.html`).** Blocking-pool threads serialize behind each other inside `FileNameInformation`, `FileNormalizedNameInformation`, `FileAllInformation`, `Read` and `Cleanup`, creating a 3.6× jump in `hw-blocking → hw-blocking` wakeups and a 3.2×–4.8× jump in per-IRP duration between C4 and C8 while Tokio handoffs stay fixed at ~1.14/request.
- **Secondary amplification: scheduling churn from lock wakeups** raises context switches (+73%), cross-core migrations (62% → 70%) and p99 ready time (22 → 615 µs) at C8, while `MsMpEng.exe` (Defender) adds ~8–10% system-wide CPU load.
- **Conclusion:** This closes the open Windows ETW profiling investigation and aligns completely with the uninstrumented `static_io` A/B above: moving I/O inline cannot break the ~16k RPS ceiling because every request still executes the same 8 kernel `FileIo` IRPs and 24 minifilter callbacks against one hot FCB. Future post-1.0 Windows static speedups will require either reducing per-request `QueryInfo` IRPs or introducing containment-preserving handle/metadata caching.

## FastCGI: CGI parameters without allocations, threads beside local `php-cgi` (Linux, 2026-12-19)

Raw: [`benchmarks/results/fastcgi_20261219/`](../benchmarks/results/fastcgi_20261219/).

**Host.** 4 vCPU Intel Xeon @ 2.10 GHz, kernel 6.18, 15 GiB, shared virtual machine (not the
host of the 2026-12-13/14 entries, so compare only within this entry). `php-cgi` 8.3.6 with
`PHP_FCGI_CHILDREN=4`, `PHP_FCGI_MAX_REQUESTS=0`; PHP-FPM 8.3.6; FrankenPHP 1.14.1 (PHP 8.6.0),
the official static binary. Release builds; "before" is `dev` at `63bf2e2`.

**Why this cell.** Classic `json` at 4 processes and 16 connections was the only cell of the
FrankenPHP comparison below 1.5x (1.36x on 2026-12-14, accepted then as a property of the
FastCGI design). On this host the same `dev` measured 1.51x. `strace -c` gave Hamster 6.7
system calls per request, none of them avoidable without dropping the idle-connection check;
Callgrind gave **45,931 user-space instructions and 42 allocations per request**, most of them
in building the CGI parameters: `format!` per header, `to_string` for two addresses and two
ports, a copy of every header value, a separate parameter buffer copied again into the
preamble, and the script's three strings cloned out of the resolution cache.

**Changes.**
- The preamble is built in one buffer: BEGIN_REQUEST, then the parameters written straight after
  a placeholder for their PARAMS record header, filled in once the length is known (a block over
  65,535 bytes is split into records afterwards).
- Parameter values are borrowed; addresses and ports are formatted on the stack; `HTTP_*` names
  are converted in place; values are taken as they are when they are visible ASCII and through
  `String::from_utf8_lossy` otherwise, as before. A header set with a `_` in a name falls back to
  the earlier collect-then-join path, so `X-A` and `X_A` still end up joined in one variable.
- A resolved script is shared (`Arc`) with `SCRIPT_FILENAME` and `PATH_TRANSLATED` computed once
  at resolution, so the cache hands it out without cloning.
- The response head is a view of the first STDOUT record when it arrives whole in it, and header
  values are views of it (`HeaderValue::from_maybe_shared`); the blank-line search scans line
  feeds only.
- `server.threads`, when absent, now counts the processes of local FastCGI servers as it counts
  PHP workers: `concurrency` for every server on a loopback address or a Unix domain socket. On
  4 CPUs with one local `php-cgi` server at `concurrency = 4`, that is 2 threads instead of 4.

Two unit tests pin the behaviour: the parameter block is compared byte for byte with the earlier
builder over five requests (HTTP/1.0, 1.1 and 2, IPv4 and IPv6 including a mapped address,
HTTPS, repeated `Cookie` and other fields, `Proxy`, a Latin-1 value, a 300-byte value, a tab,
`PATH_INFO`, names with `_`), and the blank-line search is compared with the earlier one over
every string of up to 8 bytes of `\r`, `\n`, `a`, `:` plus 20,000 longer ones.

**Instructions** (Callgrind, server user space, 3,000 requests `/bench.php?workload=json`, C4,
1 thread):

| | Before | After |
|---|---:|---:|
| Instructions per request | 45,931 | 35,355 (-23%) |
| Allocations per request | 42 | 13 |

**Threads** (`dev` before the change, `threads` set explicitly, `json` C16, medians of 3):
1 thread 23,700 RPS, 2 threads 33,678, 3 threads 31,485, 4 threads (the old default) 31,028.
At C4 `hello`, 2 threads gave 23,959 RPS against 21,187 for 4; at C1 the two were within noise
(9,811 and 9,231).

**A/B with `benchmarks/linux_http.py fcgi`** (5 runs each, alternating, default threads):

| Cell | Before RPS | After RPS | Hamster µs/request before → after | p99 ms before → after |
|---|---:|---:|---:|---:|
| `fcgi_hello` K4 C1 | 8,199 | 8,405 (+3%) | 58 → 56 | 0.26 → 0.22 |
| `fcgi_hello` K4 C4 | 16,259 | 20,610 (+27%) | 82 → 56 | 0.51 → 0.41 |
| `fcgi_json` K4 C16 | 25,017 | 28,144 (+12%) | 62 → 47 | 1.17 → 1.15 |

No unexpected status and no error in any run. The script reported no `php-cgi` CPU on this host,
so the table has Hamster's only.

**Against FrankenPHP 1.14.1** (`benchmarks/frankenphp_linux.py classic`, medians of 3, runs
interleaved H F F H H F):

| Cell | Before | After, run 1 | After, run 2 | After, PHP-FPM (`--fpm`) |
|---|---:|---:|---:|---:|
| classic `hello` 4 C1 | 1.79x | 2.12x | 2.25x | 2.51x |
| classic `json` 4 C16 | 1.57x (1.51x in the `all` run) | 1.84x | 2.00x | 1.86x |

Absolute medians after: `hello` C1 10,347 and 9,885 RPS against 4,891 and 4,392; `json` C16
33,515 and 34,469 against 18,217 and 17,208. The FrankenPHP side moves by ±10% between runs on
this host; every Hamster run of the cell is above every FrankenPHP run.

Not run: the two `HAMSTER_PHP_APPS` tests in `tests/php_cgi.rs` (DokuWiki and FlatPress); this
host's network policy refuses `download.dokuwiki.org`. The other 25 tests of that file passed
against `php-cgi` and PHP-FPM over TCP and a Unix socket.

## Hamster, FrankenPHP and RoadRunner on one host (Linux, 2026-12-19)

Raw: [`benchmarks/results/roadrunner_20261219/three_way_linux.jsonl`](../benchmarks/results/roadrunner_20261219/three_way_linux.jsonl).
Command: `benchmarks/frankenphp_linux.py --frankenphp … --roadrunner … static worker compress classic`.

**Servers.**
- Hamster: release build of `dev` at `63bf2e2`, workers on PHP 8.3.6 CLI.
- FrankenPHP 1.14.1, the official static binary (PHP 8.6.0 embedded), as in the earlier entries.
- RoadRunner 3.5.0 (2026-12-15, the latest release), the official `roadrunner-3.5.0-linux-amd64.tar.gz`
  (SHA-256 `0a5ca942…a3d2a`). Its workers run `benchmarks/roadrunner/worker.php` on the same PHP 8.3.6
  CLI as Hamster's, through `spiral/roadrunner-http` 4.x `HttpWorker` (no PSR-7 objects), with the
  packages pinned in `benchmarks/roadrunner/composer.lock`.

**Host.** The 4-vCPU Xeon @ 2.10 GHz of the entry above, same day. Each cell ran H F R R F H H F R,
a fresh server per run, medians of 3. FrankenPHP's numbers on this host moved by up to 40% between
this run and the one above (classic `hello` C1 2,940 against 4,891 RPS), so compare within a run.

**Which cells RoadRunner has.**
- Static: the `static` middleware. It hands a directory request to PHP, so RoadRunner is asked for
  `/index.html`, the same 22-byte file the other two serve for `/`. No metadata cache (`cache_ttl`
  unset), as in the other two.
- Worker: `pool.num_workers` 1 or 4, the same routes and bodies as the other two.
- Compress: the `compression` middleware (new in 3.5.0) in front of `static`. All three answer the
  same `Accept-Encoding` with zstd at the library's default level: 13,443 bytes from Hamster, 14,304
  from RoadRunner.
- Classic: none. RoadRunner accepts FastCGI from a web server but does not run per-request scripts.
- Laravel and rows: none here. They would need an Octane application set up for RoadRunner, which
  this host does not have.

| Cell | Hamster | FrankenPHP | RoadRunner | H/F | H/R | CPU µs/request H / F / R | p99 ms H / F / R |
|---|---:|---:|---:|---:|---:|---:|---:|
| static 22 B C1 | 18,028 | 6,917 | 9,106 | 2.61x | 1.98x | 30 / 182 / 135 | 0.10 / 0.33 / 0.24 |
| static 22 B C32 | 99,117 | 49,093 | 77,688 | 2.02x | 1.28x | 24 / 59 / 33 | 1.18 / 7.06 / 4.27 |
| worker hello W1 C1 | 10,133 | 4,572 | 3,002 | 2.22x | 3.38x | 72 / 274 / 396 | 0.18 / 0.49 / 0.71 |
| worker json W1 C1 | 9,510 | 3,424 | 2,717 | 2.78x | 3.50x | 79 / 364 / 429 | 0.18 / 0.59 / 0.78 |
| worker echo 12 B W1 C1 | 8,309 | 3,409 | 2,033 | 2.44x | 4.09x | 111 / 344 / 541 | 0.22 / 0.64 / 0.91 |
| worker hello W4 C4 | 27,333 | 13,690 | 7,201 | 2.00x | 3.80x | 70 / 175 / 352 | 0.31 / 0.87 / 1.44 |
| worker hello W4 C32 | 43,903 | 18,210 | 10,553 | 2.41x | 4.16x | 58 / 136 / 275 | 1.20 / 5.41 / 5.45 |
| classic hello 4 C1 | 9,346 | 2,940 | n/a | 3.18x | n/a | 50 / 412 / n/a | 0.22 / 0.65 / n/a |
| classic json 4 C16 | 26,686 | 16,297 | n/a | 1.64x | n/a | 54 / 155 / n/a | 1.13 / 3.40 / n/a |
| compress html 32 KiB zstd C1 | 2,950 | 1,421 | 2,031 | 2.08x | 1.45x | 264 / 770 / 578 | 0.64 / 1.13 / 1.01 |
| compress html 32 KiB zstd C32 | 14,213 | 9,013 | 13,234 | 1.58x | 1.07x | 241 / 389 / 261 | 5.85 / 32.94 / 22.13 |

CPU is the whole process tree (server and PHP workers) per request. Memory (PSS, MiB, H / F / R):
static 5-6 / 69-76 / 77-79; worker W1 26 / 102 / 77; worker W4 55-56 / 109-112 / 112-114; compress
8-13 / 89-136 / 80-93. No run of any server returned an unexpected status or an error.

**Findings.**
- PHP worker cells in the table above: Hamster is 3.4x to 4.2x RoadRunner, but that RoadRunner ran
  without `ext-protobuf`. It sends each request's context to PHP as protobuf, and without the C
  extension `composer require spiral/roadrunner-http` decodes it with the pure-PHP `google/protobuf`
  package: 38.7 µs for this benchmark's 150-byte context, against 0.8 µs with the extension
  (20,000 decodes in PHP). The rerun below loads the extension and is the comparison to use.
- Static C32: RoadRunner (Go `net/http`) is 1.28x behind Hamster and 1.58x ahead of FrankenPHP.
  Its CPU per request (33 µs) is close to Hamster's (24 µs).
- Compress C32: within 7%. Both servers spend nearly all their CPU in zstd at the same level
  (241 against 261 µs per request), so the cell measures the compressor more than the server.
- Below 1.5x against RoadRunner: static C32 (1.28x), compress C1 (1.45x) and compress C32 (1.07x).
  Against FrankenPHP every cell of this run is above 1.5x.

**Worker cells again, RoadRunner with `ext-protobuf`.** Raw:
[`three_way_worker_ext_protobuf.jsonl`](../benchmarks/results/roadrunner_20261219/three_way_worker_ext_protobuf.jsonl).
`ext-protobuf` 5.37.1, the version of the `google/protobuf` package the lock pins, built with
`phpize` from `php/ext/google/protobuf` of the official protobuf repository at tag `v37.1`, and
loaded into RoadRunner's workers only (`--roadrunner-protobuf`). Same host, same day, right after
the run above.

| Cell | Hamster | FrankenPHP | RoadRunner | H/F | H/R | CPU µs/request H / F / R | p99 ms H / F / R |
|---|---:|---:|---:|---:|---:|---:|---:|
| worker hello W1 C1 | 11,224 | 5,796 | 5,909 | 1.94x | 1.90x | 66 / 216 / 216 | 0.13 / 0.39 / 0.30 |
| worker json W1 C1 | 11,789 | 5,203 | 5,666 | 2.27x | 2.08x | 64 / 242 / 226 | 0.13 / 0.46 / 0.33 |
| worker echo 12 B W1 C1 | 9,801 | 4,488 | 5,062 | 2.18x | 1.94x | 98 / 258 / 250 | 0.18 / 0.60 / 0.41 |
| worker hello W4 C4 | 28,841 | 16,802 | 13,736 | 1.72x | 2.10x | 68 / 144 / 172 | 0.26 / 0.71 / 0.73 |
| worker hello W4 C32 | 47,600 | 18,882 | 21,126 | 2.52x | 2.25x | 56 / 131 / 127 | 0.98 / 5.13 / 3.17 |

No unexpected status or error. The extension roughly doubled RoadRunner (W1 `hello` 3,002 to 5,909
RPS, 396 to 216 µs CPU per request), more than the 38 µs of decoding alone: an estimate made from
the decode cost before this rerun, that Hamster would stay about 3x ahead, was wrong. With the
extension, RoadRunner and FrankenPHP are close on worker cells, and Hamster is 1.90x to 2.25x
RoadRunner. INFERENCE: the remaining gap is RoadRunner's second hop, Go `net/http` to the goridge
pipe and back, against Hamster's one frame each way, plus the PHP side building a payload per
response.

## Compressed copies of static files (Linux, 2026-12-19)

Raw: [`benchmarks/results/compress_cache_20261219/`](../benchmarks/results/compress_cache_20261219/).

**Why.** In the three-way run of the same day (FrankenPHP 1.14.1 and RoadRunner 3.5.0), the
`compress html 32 KiB zstd` cells were Hamster's weakest: 1.45x and 1.07x against RoadRunner. Every
server spent nearly all its CPU in zstd at the same level (241 against 261 µs per request at C32),
compressing the same unchanged page on every request.

**Change.** A `static` location with `compress` keeps the compressed copy of each file it serves
whole, per encoding, keyed on the file's version (device, inode, status change time, length), up to
`compress_cache` bytes (default 8 MiB, 0 for none; files up to 1 MiB; Unix only). See
`doc/COMPRESSION.md`, "Cache". A file rewritten with the same length and its old modification time
put back is compressed again: `compressed_copies_follow_the_file_not_its_dates` in
`tests/static_files.rs` checks it, and fails when the change time is left out of the key.

**A/B** (same host, `dev` at `63bf2e2` against this branch, 5 runs each, alternating, Hamster
CPU per request):

| Cell | Before RPS | After RPS | CPU µs/request before → after | p99 ms before → after |
|---|---:|---:|---:|---:|
| compress 32 KiB zstd C1 | 2,700 | 16,371 (6.1x) | 288.5 → 38.0 | 0.71 → 0.11 |
| compress 32 KiB zstd C32 | 13,392 | 77,520 (5.8x) | 257.3 → 31.1 | 5.98 → 1.43 |
| static 22 B C1 | 18,671 | 18,641 | 30.0 → 30.0 | 0.092 → 0.093 |
| static 22 B C32 | 101,598 | 99,086 | 23.4 → 23.8 | 1.05 → 1.05 |

The 22-byte static cells, which have no compression, moved within the run-to-run spread (C32 runs
spanned 98,896 to 105,249 before and 96,081 to 102,965 after).

**Against FrankenPHP and RoadRunner** (`frankenphp_linux.py --roadrunner … compress`, the harness of
PR #57, medians of 3):

| Cell | Hamster | FrankenPHP | RoadRunner | H/F | H/R | CPU µs/request H / F / R |
|---|---:|---:|---:|---:|---:|---:|
| compress 32 KiB zstd C1 | 15,237 | 1,179 | 1,677 | 12.92x | 9.09x | 38.5 / 907.5 / 692.0 |
| compress 32 KiB zstd C32 | 82,420 | 8,612 | 13,092 | 9.57x | 6.30x | 28.6 / 403.2 / 264.0 |

FrankenPHP's `encode` and RoadRunner's `compression` middleware compress on every request and keep
no copy, so these cells now compare caching against recompressing, not two compressors. A
location that serves precompressed sidecars (`precompressed`) skips compression in all three
servers' terms; this cache is for assets nobody precompressed.

## HTTP/3 against HTTP/1.1 and HTTP/2, Hamster and FrankenPHP (Linux, 2026-12-19)

Command: `benchmarks/http3_linux.py --frankenphp frankenphp-1.14.1 --oha oha-1.17.0-http3 --seconds 8`
(branch `claude/http3`). Results: `benchmarks/results/http3_20261219/`.

- Host: 4 vCPU Xeon 2.10 GHz, kernel 6.18, client (oha built with
  `--features http3`, which uses quinn and h3) on the same four vCPUs.
- Both servers serve the same two files over TLS from one throwaway ECDSA
  P-256 certificate on 127.0.0.1:8443: Hamster `server.tls.http3 = true`,
  FrankenPHP 1.14.1 (Caddy) `protocols h1 h2 h3`, `file_server`.
- Each cell: H F F H H F, a fresh server per run, 8 s each; medians of three.
  CPU is the server's process tree per request; RSS at the end of the run.
- oha counts requests cut by the end of the run as errors: at most one per
  connection per run here, in both servers' rows.

| File | Protocol | C | Hamster RPS | FrankenPHP RPS | H/F | Hamster CPU/req | FrankenPHP CPU/req | Hamster p99 | FrankenPHP p99 |
|---|---|---|---|---|---|---|---|---|---|
| 22 B | HTTP/1.1 | 16 | 79,291 | 52,311 | 1.52x | 28.8 µs | 49.7 µs | 0.65 ms | 3.21 ms |
| 22 B | HTTP/1.1 | 64 | 94,093 | 55,871 | 1.68x | 25.4 µs | 48.9 µs | 1.97 ms | 10.28 ms |
| 22 B | HTTP/2 | 16 | 61,672 | 18,787 | 3.28x | 36.7 µs | 138.4 µs | 0.80 ms | 4.11 ms |
| 22 B | HTTP/2 | 64 | 71,480 | 19,147 | 3.73x | 32.6 µs | 143.4 µs | 2.76 ms | 11.88 ms |
| 22 B | HTTP/3 | 16 | 39,856 | 15,767 | 2.53x | 62.4 µs | 160.2 µs | 1.04 ms | 4.31 ms |
| 22 B | HTTP/3 | 64 | 48,835 | 17,298 | 2.82x | 52.2 µs | 157.0 µs | 2.62 ms | 11.39 ms |
| 100 KB | HTTP/1.1 | 16 | 29,742 | 18,869 | 1.58x | 66.0 µs | 119.4 µs | 1.28 ms | 4.21 ms |
| 100 KB | HTTP/1.1 | 64 | 34,904 | 21,774 | 1.60x | 57.0 µs | 108.1 µs | 4.95 ms | 11.41 ms |
| 100 KB | HTTP/2 | 16 | 21,477 | 8,579 | 2.50x | 94.2 µs | 285.6 µs | 1.75 ms | 6.31 ms |
| 100 KB | HTTP/2 | 64 | 25,653 | 9,226 | 2.78x | 79.1 µs | 277.9 µs | 6.25 ms | 21.26 ms |
| 100 KB | HTTP/3 | 16 | 9,845 | 5,461 | 1.80x | 225.8 µs | 457.3 µs | 3.74 ms | 8.65 ms |
| 100 KB | HTTP/3 | 64 | 11,712 | 6,172 | 1.90x | 191.2 µs | 420.9 µs | 10.23 ms | 25.74 ms |

RSS at the end of a run: Hamster 12–17 MiB over TCP, 14–31 MiB over HTTP/3;
FrankenPHP 75–108 MiB.

- FACT: every cell is above the owner's 1.5x goal; HTTP/3 is 1.80–2.82x.
- FACT: on both servers HTTP/3 costs more CPU per request than HTTP/2: for
  Hamster 1.6–1.7x on the 22 B file and 2.4x on 100 KB. Each QUIC packet
  (at most 1,452 bytes here) is encrypted and sent on its own, where TLS over
  TCP encrypts 16 KiB records and the kernel segments them.
- INFERENCE: HTTP/3's gains are on lossy and high-latency networks (no
  head-of-line blocking across streams, faster connection setup), which a
  loopback benchmark cannot show. These numbers bound its CPU cost.

**HTTP/1.1 and PHP against `dev` (same day, same host).** The change moves
every request through one `RequestService` and one request body type, so the
TCP paths were measured against `dev` 63bf2e2, alternating arms, cleartext
HTTP/1.1, oha `-n`:

| Cell | dev median (range) | this branch median (range) |
|---|---|---|
| static 22 B C1, 7 runs | 20,610 (19,669–21,042) | 20,239 (19,445–20,683) |
| static 22 B C32, 5 runs | 105,154 (104,012–111,311) | 105,723 (103,019–108,960) |
| PHP worker W1 `/hello` C1, 7 runs | 11,556 (11,189–11,874) | 11,668 (11,212–12,235) |
| PHP worker W4 `/hello` C16, 5 runs | 49,733 (47,359–50,624) | 48,399 (47,369–51,893) |

- FACT: every pair of ranges overlaps. callgrind, static 22 B C1: 29,272 →
  29,556 instructions per request (+1.0%), the rest being inlining moved
  between functions.
- FACT: a first build wrapped the shared service's future in a second one
  for hyper; that copied the request state once more (+665 instructions per
  request in `memcpy`) and C1 cells were 3.6–4.2% slower with ranges apart.
  The future is now returned as is.

### 2026-12-19 — Streamed PHP responses against FrankenPHP (Linux)

Asked for: streaming. A PHP worker can now send a response of unknown length
piece by piece (`STREAM_HEAD`/`STREAM_CHUNK`/`STREAM_END`, doc/PHP_WORKER.md,
"Streamed responses"). The `stream` group of `benchmarks/frankenphp_linux.py`
compares it with FrankenPHP's worker writing the same pieces with `echo` and
`flush()`.

**Setup.** Same 4 vCPU host as the entries above, FrankenPHP 1.14.1, four
workers each, order H F F H H F, a fresh server per run. `/sse?chunks=20` is
an opening comment and 20 events of 16 bytes, each flushed;
`/stream?chunks=16&bytes=65536` is 1 MiB in 16 flushed pieces. Raw rows:
`benchmarks/results/frankenphp_linux_stream_20261219.jsonl`.

| Cell | Hamster RPS (runs) | FrankenPHP RPS (runs) | H/F | p99 ms H / F | CPU µs per request H / F |
|---|---|---|---:|---|---|
| SSE 20 events W4 C16 | 22,406 / 24,235 / 25,492 | 12,413 / 12,441 / 12,690 | 1.95 | 1.09 / 3.70 | 108 / 200 |
| SSE 20 events W4 C64 | 23,095 / 23,669 / 25,089 | 10,778 / 13,468 / 14,211 | 1.76 | 3.74 / 12.17 | 107 / 180 |
| 1 MiB in 64 KiB pieces W4 C16 | 1,910 / 1,940 / 2,108 | 4,445 / 4,719 / 4,764 | 0.41 | 10.9 / 8.4 | 1,503 / 523 |

- FACT: event streams run at 1.76-1.95x FrankenPHP, with a third of its p99
  and about half its CPU per request; the ranges do not overlap.
- FACT: a stream of large pieces runs at 0.41x. So does a large response that
  is not streamed: `GET /big?bytes=1048576` on the same pool gave about 1,700
  RPS at C16. The stream is not the cause.
- FACT: per 1 MiB response, the server process spent about 720 µs of system
  time and the PHP worker about 330 µs; FrankenPHP spent about 320 µs of
  system time in all. FrankenPHP's PHP runs inside the server and writes to
  the socket once; Hamster's worker writes the body into a pipe, the server
  reads it out and then writes it to the socket.
- FACT: on this host one GiB through a pipe with `dd` costs 0.77 s of system
  time, about 750 µs per MiB for the writer and reader together. A small
  Python copy loop of 64 KiB writes measured 1.5 GB/s through a default pipe,
  2.4 GB/s through a 1 MiB pipe and 5.0 GB/s through a Unix socket pair, with
  the reader spending 655, 432 and 167 µs of system time per MiB.
- FACT: the same 1 MiB stream through a pool with `prefork = true`, whose
  workers talk over a Unix socket, gave 2,621 RPS against 2,020 for the pipe
  pool, with 620 against 850 µs of server system time.
- INFERENCE: large bodies are bound by the copy between processes. Moving
  workers from pipes to a Unix socket pair is the next I/O change to try;
  it narrows the gap but does not close it, because the body still crosses
  one more process boundary than in FrankenPHP.

### 2026-12-19 — PHP worker stdout over a Unix socket pair (Linux)

Asked for: I/O. A large PHP response was bound by the copy through the
worker's stdout pipe (a 1 MiB response ran at 0.41x FrankenPHP in the stream
benchmarks). This compares `dev` (63bf2e2) with a spawned worker whose stdout,
stdin or both are a Unix socket pair, release builds, 4 vCPU host, four or one
`fixtures/php-worker/worker.php` workers, oha, runs alternated. CPU is the
whole process tree. Raw rows:
`benchmarks/results/worker_socket_ab_20261219.jsonl`.

**Why.** On this host a 64 KiB write loop measured 1.5 GB/s through a default
pipe, 2.4 GB/s through a 1 MiB pipe and 5.0 GB/s through a socket pair; the
reader spent 655, 432 and 167 µs of system time per MiB.

| Cell | dev RPS | stdout socket | stdin socket | both | CPU µs dev / stdout |
|---|---:|---:|---:|---:|---|
| GET 1 MiB W4 C16 | 2,292 | 3,095 (+35%) | 2,327 | 3,111 (+29%*) | 1,273 / 937 |
| POST 1 MiB echoed W4 C16 | 1,308 | 1,378 (+5%) | 1,350 | 1,676 (+31%*) | 2,085 / 2,000 |
| GET 64 KiB W4 C16 (5 runs) | 28,505 | 28,713 (+1%) | | 27,508* | 95 / 93 |
| hello W1 C1 | 12,424 | 12,544 (+1%) | 11,215 (−10%) | 11,145 (−12%*) | 61 / 61 |
| json W1 C1 (5 runs) | 11,545 | 11,554 (0%) | | 11,543* | 67 / 66 |
| hello W4 C32 (5 runs) | 53,765 | 50,887 (−5%) | 50,515 | 48,196 (−11%*) | 50 / 52 |

\* from the first comparison, dev against both directions, whose own dev
medians were 2,417, 1,276, 26,077, 12,650, 12,070 and 53,949.

- FACT: a socket on stdout takes a 1 MiB response from 2,292 to 3,095 RPS
  with 26% less CPU per request; the ranges do not overlap.
- FACT: a socket on stdin costs a small request about 12 µs of CPU and 10%
  of its rate at one connection, and gains a 1 MiB upload 3%.
- FACT: with only stdout on a socket, small requests at one connection did
  not change; at four workers and C32, five runs each put it 5% lower
  (49,834-51,551 against 51,254-54,705), with 2 µs more CPU, and a second
  pair of runs read 51,872/54,023 against 54,258/53,782.
- Decision: stdout only. Large responses gain a third, small ones are at
  worst a few percent at saturation, where Hamster is 2.2x FrankenPHP.
- INFERENCE: a 1 MiB response is still below FrankenPHP, whose PHP writes
  to the client socket from inside the server; the body still crosses one
  more process boundary here.

### 2026-12-19 — Large PHP response bodies through a shared in-memory file (Linux)

Follows the stdout socket entry above, and is measured against it: the
socket build (the base of this change) and the same build with the shared
body file, release builds, same host, four or one workers of
`fixtures/php-worker/worker.php` from this change, oha, runs alternated. Raw
rows: `benchmarks/results/worker_shared_body_ab_20261219.jsonl`.

| Cell | socket RPS (runs) | shared file RPS (runs) | Change | CPU µs socket / shared |
|---|---|---|---:|---|
| GET 1 MiB W4 C16 | 2,816 / 3,017 / 3,044 | 3,437 / 3,633 / 3,659 | +20% | 977 / 780 |
| GET 64 KiB W4 C16 | 26,508 / 26,663 / 27,185 | 26,666 / 26,762 / 27,502 | 0% | 103 / 98 |
| POST 1 MiB echoed W4 C16 (5 runs) | 1,468-1,520, median 1,480 | 1,420-1,454, median 1,430 | −3% | 1,865 / 1,865 |
| hello W4 C32 (5 runs) | median 47,078 | median 50,044 | not on this path | 57 / 52 |

- FACT: a 1 MiB response costs 20% less CPU and serves 20% more requests.
- FACT: a 1 MiB upload echoed back serves 3% fewer, with the same CPU; the
  ranges are 14 requests per second apart.
- FACT: reading the body on a blocking thread instead (`spawn_blocking` from
  256 KiB) gave +4% on GET and −9% on POST, so the read stays on the
  connection's thread: about 100 µs for 1 MiB, 1 ms for 8 MiB, which is why
  a shared body is capped at 2 MiB.
- FACT: against FrankenPHP 1.14.1 writing 1 MiB with one `echo` and
  `flush()`, three alternated runs each at C16: Hamster 3,482 / 3,423 /
  3,469, FrankenPHP 3,744 / 3,819 / 3,667, 0.93x. From `dev` (about 2,300)
  the two I/O changes together are +51% on this cell.
- INFERENCE: the POST cell loses a little because the 100 µs read holds up
  the uploads that the same connection thread is reading.

### 2026-12-20 — Small worker frames on a pipe, large payloads on a socket (Linux)

Asked for: every cell at 1.5x FrankenPHP or more. Measured on `dev`
(22ecc05), SSE with 20 events had fallen from 1.76x to 1.46x FrankenPHP at
C64 since the stdout socket. This compares `dev` (stdout on a socket pair),
`dev` with stdout back on a pipe, and this change (stdout a pipe, payloads of
frames of 32 KiB or more on a socket pair, `HAMSTER_BULK_FD`), release
builds, 4 vCPU host, four or one `fixtures/php-worker/worker.php` workers,
oha, runs alternated. CPU is the whole process tree per request. Raw rows:
`benchmarks/results/worker_bulk_ab_20261220.jsonl`.

**Why.** Kernel profile (perf) of the server during SSE: a socket allocates,
charges and frees a buffer for every write, a pipe appends a small write to a
page it holds. `cpu2` split for SSE C64: socket server 30 µs user / 32 µs
system and PHP 26 / 19; pipe server 30 / 22 and PHP 28 / 9. Large writes
are the other way round (the stdout socket entry of 2026-12-19).

| Cell | socket (dev) RPS | pipe RPS | split RPS | CPU µs socket / split |
|---|---:|---:|---:|---|
| SSE 20 events W4 C16 (5 runs) | 20,098 | 22,701 | 23,599 (+17%) | 126 / 108 |
| SSE 20 events W4 C64 (5 runs) | 19,910 | 23,990 | 22,228 (+12%) | 135 / 116 |
| hello W1 C1 | 11,380 | 11,652 | 11,747 | 62 / 60 |
| json W1 C1 | 11,748 | 11,525 | 12,173 | 61 / 59 |
| hello W4 C32 | 46,951 | 46,877 | 48,599 | 55 / 53 |
| GET 1 MiB W4 C16 | 2,785 | | 3,281 | 990 / 830 |
| GET 4 MiB W4 C16 (5 runs) | 406 | 299* | 414 | 7,680 / 7,633 |
| stream 16 × 64 KiB W4 C16 | 2,144 | 1,991* | 2,370 | 1,230 / 1,113 |
| POST 1 MiB echoed W4 C16 (5 runs) | 1,202 | | 1,191 | 2,220 / 2,250 |

\* from the first comparison, before the split build's fixes below.

- FACT: SSE gains 12-17% with 10-15% less CPU per request; the split build
  is within noise of the plain pipe there, and the ranges of five runs
  overlap between them.
- FACT: large bodies and streamed 64 KiB pieces stay at the socket's speed,
  where the plain pipe was 7-26% slower; small responses and uploads do not
  change.
- FACT: two things in the first split build cost large bodies 20%: PHP opens
  a socket descriptor as a socket stream, which writes with a timeout (each
  write that fills the socket returned `EAGAIN` and waited in `poll()`;
  fixed with `stream_set_timeout($socket, -1)`), and the reader initialized
  the caller's whole unfilled buffer before every socket read (now read
  through `ReadBuf::take`). Returning one frame part per read cost small
  responses 7%; a read now returns every frame the pipe buffer holds.
- FACT: against FrankenPHP 1.14.1, three alternated runs each: SSE C16
  22,199 / 12,086 (1.84x), SSE C64 23,159 / 14,057 (1.65x), 1 MiB in one
  piece 3,574 / 3,913 (0.91x), 1 MiB in 16 pieces of 64 KiB 2,251 / 4,033
  (0.56x).
- INFERENCE: the two 1 MiB cells cannot reach 1.5x this way. Profiled at
  C16, sending the body to the client (`tcp_sendmsg`) costs both servers
  about the same, and is most of FrankenPHP's 430-610 µs per request; here
  the body also crosses from PHP to the server, which costs the reader about
  as much again (`unix_stream_recvmsg` 25% of server CPU) plus the worker's
  writes. Closing the gap would need the body to reach the client socket
  without passing through the server.

### 2026-12-20 — Small static files kept per location (Linux)

Asked for: every cell at 1.5x or more. On `dev` (22ecc05) a 22-byte static
file at C32 ran 1.19x RoadRunner 3.5.0 (128,772 / 108,561), and 1.03-1.17x
in two reruns today. Each GET made six system calls (`openat`, `statx`,
`readlink` of `/proc/self/fd/N`, `read`, `close`, and the response `writev`);
perf put `pid_revalidate`, `__d_lookup_rcu` and `down_read_killable` among
the top kernel symbols. This compares the build before the change with
`SmallFileCache` (doc/STATIC_CONTAINMENT.md, "Kept small files"), release
builds, 4 vCPU host, `public/index.html`, oha, five runs alternated. Raw
rows: `benchmarks/results/static_small_file_cache_20261220.jsonl`.

| Cell | before RPS (median) | kept RPS (median) | Change | CPU µs before / kept |
|---|---:|---:|---:|---|
| static 22 B C32 | 125,695 (108,549-142,945) | 141,798 (129,537-152,839) | +13% | 18.1 / 12.9 |
| static 22 B C1 | 20,774 (20,372-21,930) | 23,111 (21,544-23,794) | +11% | 25.6 / 21.6 |

`benchmarks/frankenphp_linux.py static` with the change, twice (median of
three runs each):

| Cell | Hamster | FrankenPHP | RoadRunner | vs FrankenPHP | vs RoadRunner |
|---|---:|---:|---:|---:|---:|
| static 22 B C1, run 1 | 21,009 | 10,624 | 14,924 | 1.98x | 1.41x |
| static 22 B C1, run 2 | 23,904 | 10,735 | 13,504 | 2.23x | 1.77x |
| static 22 B C32, run 1 | 162,701 | 62,766 | 109,186 | 2.59x | 1.49x |
| static 22 B C32, run 2 | 147,442 | 59,787 | 97,818 | 2.47x | 1.51x |

- FACT: a kept file costs one `statx` by path; CPU per request fell 29% at
  C32 and 16% at C1.
- FACT: `tests/containment_race.rs` with `HAMSTER_RACE_SECONDS=15` in
  release, both `static_io` modes, passed: no byte from outside the root.
- FACT: at C32 Hamster now spends 12.9 µs per request and RoadRunner 23-25;
  oha takes about half of the four vCPUs at these rates, which is why the
  rate ratio (about 1.5x) is smaller than the CPU ratio (1.8-1.9x).
- INFERENCE: the C32 cell sits at the 1.5x line on this host, inside its
  run-to-run spread; the rest of Hamster's time is mostly the kernel's TCP
  work and Tokio's wake-ups, not the file.

### 2026-12-20 — Streamed chunks that are already waiting, sent in one write (Linux)

Asked for: every cell at 1.5x or more. A 1 MiB body streamed in 16 pieces of
64 KiB cost the server about 870 µs of system time per request, against 387
for the same megabyte as one shared body; `strace` showed one `writev` per
piece, and the gap was in `tcp_sendmsg`. `WorkerBody` now joins the chunks
already waiting in its channel (at most 256 KiB, never waiting for one) into
one frame. Release builds, 4 vCPU host, four workers, oha, three runs
alternated against `dev` (ae62ffe). Raw rows:
`benchmarks/results/stream_join_ab_20261220.jsonl`.

| Cell | dev RPS (median) | joined RPS (median) | CPU µs dev / joined |
|---|---:|---:|---|
| stream 16 × 64 KiB C16 | 1,913 | 2,337 (+22%) | 1,377 / 1,170 |
| SSE 20 events C64 | 23,267 | 23,073 | 110 / 115 |
| SSE 20 events C16 | 23,204 | 22,631 | 112 / 117 |

- FACT: against FrankenPHP 1.14.1, three alternated runs: stream 16 × 64
  KiB 2,292 / 4,792 (0.48x), 1 MiB in one piece 3,127 / 3,190 (0.98x), SSE
  C64 28,251 / 15,481 (1.82x).
- FACT, the ceiling on this host: a static 1 MiB file served by nginx 1.24
  with `sendfile` (no PHP, no copy into user space) ran 6,329-6,682 RPS at
  C16, Hamster's static handler 4,979-6,235, while FrankenPHP's PHP-built
  1 MiB ran 3,900-5,100. With the server on two vCPUs and oha on the other
  two (`taskset`), Hamster against FrankenPHP: 1 MiB in one piece 1.03x, in
  16 pieces 0.60x, SSE C64 2.88x; static 22 B C32 against RoadRunner 2.49x.
- INFERENCE: a PHP-built 1 MiB body cannot reach 1.5x FrankenPHP on this
  host, since even a static file with no PHP stays within 1.3-1.7x of it;
  the client's own reading of 1 MiB per request takes much of the four
  vCPUs.

## Hamster, FrankenPHP and RoadRunner, shared and pinned CPUs (Linux, 2026-12-20)

`benchmarks/frankenphp_linux.py --pin` runs every server process on the first
half of the CPUs and oha on the second, through `taskset`; without it they
share all four vCPUs, as before. On this host oha takes about half of the
machine for small responses, so in the shared mode the server that needs
less CPU cannot turn all of it into requests. Build: `dev` (ae62ffe, with
#63-#65) plus the stream change of #66; FrankenPHP 1.14.1; RoadRunner 3.5.0
with ext-protobuf; classic cells on PHP-FPM over a Unix socket. Medians of
three runs per server, alternated. Raw rows:
`benchmarks/results/threeway_shared_20261220.jsonl` and
`benchmarks/results/threeway_pinned_20261220.jsonl`.

| Cell | Hamster / FrankenPHP shared | pinned | Hamster / RoadRunner shared | pinned |
|---|---:|---:|---:|---:|
| static 22 B C1 | 2.50x | 2.32x | 2.14x | 1.66x |
| static 22 B C32 | 2.22x | 4.12x | 1.38x | 2.30x |
| worker hello W1 C1 | 2.02x | 2.19x | 2.47x | 2.02x |
| worker json W1 C1 | 2.62x | 2.41x | 1.86x | 1.92x |
| worker echo 12 B W1 C1 | 1.98x | 1.99x | 1.94x | 1.60x |
| worker hello W4 C4 | 1.74x | 2.46x | 1.96x | 1.77x |
| worker hello W4 C32 | 2.36x | 2.75x | 2.06x | 1.84x |
| stream sse 20 events W4 C16 | 1.88x | 2.49x |  |  |
| stream sse 20 events W4 C64 | 2.07x | 2.33x |  |  |
| stream 1 MiB in 64 KiB pieces W4 C16 | 0.53x | 0.49x |  |  |
| classic hello 4 C1 | 1.83x | 2.33x |  |  |
| classic json 4 C16 | 1.79x | 2.29x |  |  |
| compress html 32 KiB zstd C1 | 11.48x | 10.43x | 8.29x | 7.36x |
| compress html 32 KiB zstd C32 | 10.86x | 16.52x | 7.69x | 11.40x |

- FACT: shared, two cells are under 1.5x: static 22 B C32 against
  RoadRunner (1.38x; 1.49-1.51x in two runs earlier the same day) and the
  1 MiB stream (0.53x). Pinned, only the 1 MiB stream is (0.49x).
- FACT, the ceiling of the 1 MiB cell, pinned the same way: nginx 1.24
  serving a static 1 MiB file with `sendfile` ran 4,004-4,190 RPS at C16;
  FrankenPHP's PHP-built 1 MiB stream ran 4,103 (median); Hamster's static
  handler 3,132-3,237. Shared, nginx ran 6,329-6,682 against FrankenPHP's
  3,990.
- INFERENCE: pinned, FrankenPHP is already at the rate nginx reaches with
  zero-copy `sendfile` on this host, so no server could be 1.5x faster on
  this cell here; the limit is moving 1 MiB through loopback TCP on two
  vCPUs. Hamster is at about half of it, which is where the remaining work
  is.

### 2026-12-20 — Streamed chunks through a shared ring (Linux)

Asked for: the 1 MiB stream cell at 1.5x FrankenPHP. A worker now writes
streamed chunks of 32 KiB or more into a 4 MiB ring in memory that Hamster
maps, and Hamster sends the client views of it (doc/PHP_WORKER.md, "Stream
ring"). Release builds, 4 vCPU host, four workers, oha C16, three runs
alternated; the base is `dev` with #66 (chunks already waiting joined into
one write). Raw rows: `benchmarks/results/stream_ring_20261220.jsonl`.

| Build | 1 MiB in 16 × 64 KiB, RPS (runs) | CPU µs |
|---|---|---:|
| bulk socket (#66) | 2,207 / 2,245 / 2,255 | 1,217 |
| ring, one view per chunk | 3,305 / 3,869 / 4,512 | 713 |
| ring, chunks already read in joined into one view | 4,733 / 4,838 / 4,928 | 560 |

- FACT: against FrankenPHP 1.14.1, shared CPUs: 4,741 / 4,025 (1.18x), CPU
  587 / 610 µs per request; pinned (server on two vCPUs, oha on two): 3,197
  / 3,349 (0.95x). SSE C64 in the same runs: 1.78x shared, 2.49x pinned.
- FACT: the cell's ceiling pinned is nginx serving a static 1 MiB file with
  `sendfile`, 4,004-4,190 RPS (entry above).
- INFERENCE: Hamster now spends what FrankenPHP spends on this cell, most of
  it the kernel's TCP send of 1 MiB, which any server pays; 1.5x would need
  half of that, below what nginx does with no PHP at all.

### 2026-12-20 — Streamed chunks copied into the ring with FFI (Linux)

Asked for: the 1 MiB stream cell, the lowest of the comparison, without
settings an operator has to change. Where PHP has FFI, `protocol.php` now maps
the stream ring and copies each chunk with `FFI::memcpy` instead of
`write(2)` (doc/PHP_WORKER.md, "Stream ring"). Release build of `dev` after
#68, 4 vCPU host, four workers, `/stream?chunks=16&bytes=65536`, oha C16, a
2 s warm-up then 6 s measured, `HAMSTER_RING_FFI=0` and the default
alternated.

| CPUs | Ring written with `write(2)`, mean RPS | With `FFI::memcpy`, mean RPS | Runs each |
|---|---:|---:|---:|
| shared | 4,595 | 5,203 | 10 |
| server on vCPUs 0-1, oha on 2-3 | 3,038 | 3,644 | 6 |

- FACT: FFI was ahead in 7 of 10 shared pairs and 5 of 6 pinned ones; this
  cell varies by up to 40% between runs on this host.
- FACT: PHP CPU per request, three runs each: 190-305 µs with `write(2)`
  (sys 122-203 µs), 167-198 µs with FFI (sys 17-22 µs).
- FACT: a minimal C server on the same host, one thread per connection
  writing each 64 KiB piece into a memfd and then to the socket, served
  4,136 RPS; filling a pipe and `splice`-ing it to the socket instead, 4,238
  (three runs each). Zero-copy sending was dropped on that.
- FACT: against FrankenPHP 1.14.1 with `benchmarks/frankenphp_linux.py
  stream`, two runs each: shared 5,625 / 4,218 (1.33x) and 5,273 / 4,269
  (1.24x); `--pin` 4,526 / 3,576 (1.27x) and 3,691 / 3,190 (1.16x). SSE in
  the same runs 2.04x shared, 2.52-3.12x pinned. Raw rows:
  `benchmarks/results/stream_ring_ffi_20261220.jsonl`.

### 2026-12-20 — Apache with mod_php as a fourth arm (Linux)

Asked for: the traditional PHP setup, Apache with PHP configured as a basic
XAMPP install is, beside FrankenPHP and RoadRunner. `frankenphp_linux.py
--apache /usr/sbin/apache2` (Apache 2.4.58, libapache2-mod-php8.3, PHP 8.3.6):
prefork MPM, mod_php, StartServers 5, MinSpareServers 5, MaxSpareServers 10,
MaxRequestWorkers 250, MaxConnectionsPerChild 0, KeepAlive On,
MaxKeepAliveRequests 100, KeepAliveTimeout 5, no OPcache and no
distribution conf.d, no access log, `output_buffering=0`. Its worker and
stream cells run the FrankenPHP worker's routes as a per-request script, its
classic cells `fixtures/php-cgi/bench.php`; Hamster's classic cells go
through PHP-FPM (`--fpm`, four static workers, Unix socket). Release build of
`dev` after #69, 4 vCPU host, each arm three times alternating. Raw rows:
`benchmarks/results/apache_four_way_20261220.jsonl`.

Shared CPUs, median RPS of three runs (Hamster's ratio to each):

| Cell | Hamster | FrankenPHP | RoadRunner | Apache + mod_php |
|---|---:|---:|---:|---:|
| static 22 B C1 | 20,011 | 7,801 (2.57x) | 11,369 (1.76x) | 14,264 (1.40x) |
| static 22 B C32 | 100,420 | 53,282 (1.88x) | 88,192 (1.14x) | 55,148 (1.82x) |
| worker hello W1 C1 | 9,083 | 4,835 (1.88x) | 5,150 (1.76x) | 7,545 (1.20x) |
| worker json W1 C1 | 9,871 | 4,539 (2.17x) | 5,060 (1.95x) | 7,119 (1.39x) |
| worker echo 12 B W1 C1 | 8,435 | 4,235 (1.99x) | 4,210 (2.00x) | 6,422 (1.31x) |
| worker hello W4 C4 | 26,073 | 14,833 (1.76x) | 13,687 (1.90x) | 40,916 (0.64x) |
| worker hello W4 C32 | 39,083 | 18,623 (2.10x) | 21,454 (1.82x) | 25,600 (1.53x) |
| stream sse 20 events W4 C16 | 20,478 | 10,375 (1.97x) | — | 15,189 (1.35x) |
| stream sse 20 events W4 C64 | 19,274 | 10,891 (1.77x) | — | 14,974 (1.29x) |
| stream 1 MiB in 64 KiB pieces W4 C16 | 5,330 | 4,087 (1.30x) | — | 3,714 (1.44x) |
| classic hello 4 C1 | 9,030 | 4,776 (1.89x) | — | 11,203 (0.81x) |
| classic json 4 C16 | 31,110 | 16,458 (1.89x) | — | 35,852 (0.87x) |
| compress html 32 KiB zstd C1 | 17,961 | 1,606 (11.18x) | 2,164 (8.30x) | — |
| compress html 32 KiB zstd C32 | 93,007 | 8,902 (10.45x) | 13,859 (6.71x) | — |

Servers on vCPUs 0-1, oha on 2-3 (`--pin`):

| Cell | Hamster | FrankenPHP | RoadRunner | Apache + mod_php |
|---|---:|---:|---:|---:|
| static 22 B C1 | 20,604 | 8,816 (2.34x) | 11,956 (1.72x) | 14,227 (1.45x) |
| static 22 B C32 | 100,856 | 32,138 (3.14x) | 54,540 (1.85x) | 44,123 (2.29x) |
| worker hello W1 C1 | 10,253 | 4,052 (2.53x) | 5,675 (1.81x) | 7,922 (1.29x) |
| worker json W1 C1 | 11,346 | 4,858 (2.34x) | 5,263 (2.16x) | 6,508 (1.74x) |
| worker echo 12 B W1 C1 | 9,281 | 3,823 (2.43x) | 5,547 (1.67x) | 7,946 (1.17x) |
| worker hello W4 C4 | 30,121 | 11,854 (2.54x) | 16,476 (1.83x) | 19,013 (1.58x) |
| worker hello W4 C32 | 34,098 | 12,118 (2.81x) | 19,344 (1.76x) | 20,625 (1.65x) |
| stream sse 20 events W4 C16 | 16,792 | 7,256 (2.31x) | — | 10,230 (1.64x) |
| stream sse 20 events W4 C64 | 18,101 | 7,479 (2.42x) | — | 8,799 (2.06x) |
| stream 1 MiB in 64 KiB pieces W4 C16 | 4,325 | 3,561 (1.21x) | — | 3,535 (1.22x) |
| classic hello 4 C1 | 9,048 | 3,854 (2.35x) | — | 10,138 (0.89x) |
| classic json 4 C16 | 28,367 | 11,242 (2.52x) | — | 33,668 (0.84x) |
| compress html 32 KiB zstd C1 | 18,161 | 1,703 (10.66x) | 2,459 (7.39x) | — |
| compress html 32 KiB zstd C32 | 98,676 | 5,644 (17.48x) | 8,193 (12.04x) | — |

- FACT: CPU per request, shared run: classic hello Hamster with PHP-FPM
  90 µs, Apache 48 µs; classic json 78 and 54 µs; worker hello W4 C4 70
  and 71 µs; worker hello W1 C1 79 and 105 µs.
- FACT: under 1.5x against Apache: worker hello W4 C4 shared (0.64x), both
  classic cells in both modes (0.81-0.89x), SSE shared (1.29-1.35x), worker
  W1 C1 cells (1.17-1.39x but json pinned), static C1 (1.40-1.45x) and the
  1 MiB stream (1.22-1.44x).
- FACT: static 22 B C32 against RoadRunner was 1.14x shared in this run
  (Hamster 100,420), against 1.44-1.53x in the three runs earlier the same
  day (Hamster 117,093-135,413); this cell moves with oha's share of the host.
- INFERENCE: mod_php answers in the process that read the request, with no
  hop to another process; for a script of a few lines that costs less than
  Hamster's frame round trip to a worker or to PHP-FPM, even with PHP
  compiling the script on every request. With four shared vCPUs Apache's
  prefork children use all of them at C4, while Hamster's four workers wait on
  the server between requests; with the servers on two vCPUs Hamster leads
  1.58x.

### 2026-12-20 — Real application pages against Apache with mod_php (Linux)

Asked for: pages that do what an application does on each request, beyond a
login page, against the traditional setup. `frankenphp_linux.py --apache
/usr/sbin/apache2 --skip-frankenphp --laravel /tmp/pms-scratch --symfony
/tmp/sfdemo app symfony`, once with shared CPUs and once with `--pin`.

- **Laravel** (the scratch app, Laravel 12.77): `laravel_app.py` adds a
  `bench_items` table of 10,000 rows to its SQLite database and three routes
  in the `web` group. `/bench/db` reads 20 rows by primary key and returns
  JSON. `/bench/session` reads and writes a file session through Laravel's
  `FileSessionHandler` (a visit counter and a small cart); the session
  belongs to the client connection, so each keep-alive connection is one
  returning visitor. `/bench/upload` takes a 256 KiB multipart file and
  returns its size and SHA-256.
- **Symfony**: Symfony Demo 2.9.0 (Symfony 7.4, Doctrine ORM, Twig, SQLite;
  the last release for PHP 8.3), `APP_ENV=prod`, container warmed and assets
  compiled. Its JavaScript vendor packages could not be fetched on this host,
  so they are empty files; pages render the same HTML. The blog index runs
  the paginated Doctrine query of the latest posts with their tags; the blog
  post page loads one post with its comments.

Hamster: four workers (`laravel_worker.php`, `symfony_worker.php`), PHP
8.3.6 CLI with OPcache. Apache 2.4.58 prefork with mod_php 8.3.6, set up as
in the Laravel entry above (the distribution's extensions; once without
OPcache, once with it), Symfony through `FallbackResource /index.php`.
Apache without OPcache got 500 requests a run. 4 vCPU host, three runs each,
alternating; pinned: servers on vCPU 0-1, oha on 2-3. Every request of every
arm answered 200. Raw rows: `benchmarks/results/real_apps_shared_20261220.jsonl`
and `real_apps_pinned_20261220.jsonl`.

| Cell | CPUs | Server | RPS | Hamster's ratio | p50 ms | p99 ms | CPU µs/req |
|---|---|---|---:|---:|---:|---:|---:|
| laravel db 20 rows W4 C1 | shared | Hamster | 628 | — | 1.55 | 2.97 | 1,450 |
| laravel db 20 rows W4 C1 | shared | Apache + mod_php, no OPcache | 12 | 52.33x | 81.40 | 134.72 | 82,560 |
| laravel db 20 rows W4 C1 | shared | Apache + mod_php, OPcache | 122 | 5.15x | 7.86 | 12.87 | 6,437 |
| laravel db 20 rows W4 C16 | shared | Hamster | 1,970 | — | 7.85 | 12.28 | 1,393 |
| laravel db 20 rows W4 C16 | shared | Apache + mod_php, no OPcache | 35 | 56.29x | 443.48 | 906.19 | 83,280 |
| laravel db 20 rows W4 C16 | shared | Apache + mod_php, OPcache | 434 | 4.54x | 34.18 | 66.99 | 5,610 |
| laravel file session W4 C16 | shared | Hamster | 1,713 | — | 9.17 | 13.58 | 1,487 |
| laravel file session W4 C16 | shared | Apache + mod_php, no OPcache | 38 | 45.08x | 409.18 | 1220.25 | 76,740 |
| laravel file session W4 C16 | shared | Apache + mod_php, OPcache | 434 | 3.95x | 33.89 | 78.31 | 5,508 |
| laravel upload 256 KiB W4 C4 | shared | Hamster | 817 | — | 4.26 | 10.20 | 3,007 |
| laravel upload 256 KiB W4 C4 | shared | Apache + mod_php, no OPcache | 41 | 19.93x | 83.38 | 174.18 | 70,140 |
| laravel upload 256 KiB W4 C4 | shared | Apache + mod_php, OPcache | 386 | 2.12x | 9.05 | 20.89 | 6,070 |
| symfony blog index W4 C1 | shared | Hamster | 101 | — | 9.09 | 16.84 | 9,635 |
| symfony blog index W4 C1 | shared | Apache + mod_php, no OPcache | 9.969 | 10.13x | 93.46 | 160.22 | 99,760 |
| symfony blog index W4 C1 | shared | Apache + mod_php, OPcache | 56 | 1.80x | 17.80 | 24.95 | 17,815 |
| symfony blog index W4 C16 | shared | Hamster | 319 | — | 49.25 | 68.87 | 9,118 |
| symfony blog index W4 C16 | shared | Apache + mod_php, no OPcache | 25 | 12.76x | 594.53 | 3429.38 | 116,820 |
| symfony blog index W4 C16 | shared | Apache + mod_php, OPcache | 176 | 1.81x | 88.09 | 156.97 | 16,748 |
| symfony blog post W4 C16 | shared | Hamster | 348 | — | 44.93 | 63.21 | 8,370 |
| symfony blog post W4 C16 | shared | Apache + mod_php, no OPcache | 27 | 12.89x | 566.62 | 3412.87 | 108,260 |
| symfony blog post W4 C16 | shared | Apache + mod_php, OPcache | 176 | 1.98x | 90.06 | 139.89 | 16,734 |
| laravel db 20 rows W4 C1 | pinned | Hamster | 564 | — | 1.64 | 3.20 | 1,607 |
| laravel db 20 rows W4 C1 | pinned | Apache + mod_php, no OPcache | 11 | 51.27x | 83.06 | 123.31 | 84,820 |
| laravel db 20 rows W4 C1 | pinned | Apache + mod_php, OPcache | 124 | 4.55x | 7.63 | 13.23 | 6,357 |
| laravel db 20 rows W4 C16 | pinned | Hamster | 1,255 | — | 12.46 | 18.74 | 1,563 |
| laravel db 20 rows W4 C16 | pinned | Apache + mod_php, no OPcache | 20 | 62.75x | 777.10 | 1602.88 | 97,060 |
| laravel db 20 rows W4 C16 | pinned | Apache + mod_php, OPcache | 229 | 5.48x | 67.66 | 138.30 | 6,836 |
| laravel file session W4 C16 | pinned | Hamster | 1,258 | — | 12.50 | 18.11 | 1,523 |
| laravel file session W4 C16 | pinned | Apache + mod_php, no OPcache | 25 | 50.32x | 627.65 | 871.25 | 77,380 |
| laravel file session W4 C16 | pinned | Apache + mod_php, OPcache | 296 | 4.25x | 50.88 | 104.21 | 5,292 |
| laravel upload 256 KiB W4 C4 | pinned | Hamster | 648 | — | 5.95 | 12.35 | 2,853 |
| laravel upload 256 KiB W4 C4 | pinned | Apache + mod_php, no OPcache | 29 | 22.34x | 136.10 | 164.67 | 67,720 |
| laravel upload 256 KiB W4 C4 | pinned | Apache + mod_php, OPcache | 302 | 2.15x | 12.72 | 21.78 | 5,413 |
| symfony blog index W4 C1 | pinned | Hamster | 134 | — | 7.26 | 10.80 | 7,270 |
| symfony blog index W4 C1 | pinned | Apache + mod_php, no OPcache | 12 | 11.17x | 84.81 | 101.74 | 85,000 |
| symfony blog index W4 C1 | pinned | Apache + mod_php, OPcache | 79 | 1.70x | 12.95 | 14.32 | 12,560 |
| symfony blog index W4 C16 | pinned | Hamster | 263 | — | 59.15 | 95.13 | 7,592 |
| symfony blog index W4 C16 | pinned | Apache + mod_php, no OPcache | 21 | 12.52x | 752.62 | 979.73 | 94,160 |
| symfony blog index W4 C16 | pinned | Apache + mod_php, OPcache | 155 | 1.70x | 100.74 | 186.65 | 12,818 |
| symfony blog post W4 C16 | pinned | Hamster | 265 | — | 58.27 | 86.84 | 7,516 |
| symfony blog post W4 C16 | pinned | Apache + mod_php, no OPcache | 21 | 12.62x | 769.83 | 922.96 | 96,020 |
| symfony blog post W4 C16 | pinned | Apache + mod_php, OPcache | 146 | 1.82x | 107.70 | 179.20 | 13,644 |

- FACT: against Apache with OPcache Hamster served 4.5-5.5 times the
  requests on the database page, 3.9-4.2 times on the session page, 2.1
  times on the upload and 1.7-2.0 times on Symfony Demo; against Apache
  without OPcache 10-63 times.
- FACT: Symfony Demo's own work is most of each request. The same kernel
  handling the blog index 300 times in one PHP process took 6.8 ms a request
  with the distribution's `php.ini` and 8.4 ms with this benchmark's
  (`PHPRC` points at a file that does not set `zend.assertions = -1`, so
  `assert()` calls run, in every arm alike). Hamster's workers used 7.3-9.6
  ms of CPU a request, Apache with OPcache 12.6-17.8 ms, which boots the
  kernel again each time.
- FACT: in the upload, SHA-256 of 256 KiB took 0.9 ms of PHP and creating,
  writing and removing the temporary file 0.38 ms (measured alone); the
  adapter's multipart parser took 27 µs. Hamster's CPU per request rose from
  1.4 ms on the database page to 2.9-3.0 ms.
- INFERENCE: the ratio falls as the application's own work per request
  rises, since a persistent worker saves the boot and nothing else. On these
  pages every cell stayed above 1.5x Apache with OPcache.

### 2026-12-20 — Laravel against Apache with mod_php (Linux)

Asked for: the Laravel cells against the traditional setup, with the same PHP
on both sides. `frankenphp_linux.py --apache /usr/sbin/apache2
--skip-frankenphp --laravel /tmp/pms-scratch laravel` (the scratch app of
`prepare_scratch_app.sh`; FrankenPHP left out, its embedded PHP 8.6 cannot
boot it). Hamster: four `laravel_worker.php` workers, PHP 8.3.6 CLI with
OPcache. Apache 2.4.58: prefork and mod_php 8.3.6 as a basic XAMPP install
(Laravel's own `public/.htaccess` through mod_rewrite, AllowOverride All),
the distribution's mod_php extensions, once without OPcache (XAMPP's default)
and once with it. Same `APP_ENV=production` environment for every arm.
Apache without OPcache got 500 requests a run. 4 vCPU host, three runs each,
alternating. Raw rows: `benchmarks/results/apache_laravel_20261220.jsonl`.

| Cell | CPUs | Server | RPS | Hamster's ratio | p50 ms | p99 ms | CPU µs/req |
|---|---|---|---:|---:|---:|---:|---:|
| laravel /login W4 C1 | shared | Hamster | 827 | — | 1.10 | 2.33 | 1,093 |
| laravel /login W4 C1 | shared | Apache + mod_php, no OPcache | 14 | 59.07x | 66.86 | 114.30 | 67,420 |
| laravel /login W4 C1 | shared | Apache + mod_php, OPcache | 143 | 5.78x | 6.41 | 15.40 | 5,380 |
| laravel /login W4 C16 | shared | Hamster | 2,415 | — | 6.39 | 10.63 | 1,111 |
| laravel /login W4 C16 | shared | Apache + mod_php, no OPcache | 39 | 61.92x | 401.25 | 933.86 | 74,960 |
| laravel /login W4 C16 | shared | Apache + mod_php, OPcache | 451 | 5.35x | 33.15 | 71.74 | 4,943 |
| laravel welcome W4 C1 | shared | Hamster | 735 | — | 1.29 | 2.38 | 1,245 |
| laravel welcome W4 C1 | shared | Apache + mod_php, no OPcache | 12 | 61.25x | 76.70 | 112.72 | 77,620 |
| laravel welcome W4 C1 | shared | Apache + mod_php, OPcache | 142 | 5.18x | 6.68 | 12.01 | 5,505 |
| laravel welcome W4 C16 | shared | Hamster | 1,820 | — | 8.52 | 13.19 | 1,476 |
| laravel welcome W4 C16 | shared | Apache + mod_php, no OPcache | 36 | 50.56x | 427.79 | 789.24 | 81,220 |
| laravel welcome W4 C16 | shared | Apache + mod_php, OPcache | 442 | 4.12x | 31.62 | 68.86 | 5,416 |
| laravel /login W4 C1 | pinned | Hamster | 847 | — | 1.10 | 2.46 | 1,053 |
| laravel /login W4 C1 | pinned | Apache + mod_php, no OPcache | 14 | 60.50x | 69.64 | 103.41 | 70,380 |
| laravel /login W4 C1 | pinned | Apache + mod_php, OPcache | 152 | 5.57x | 6.35 | 10.17 | 5,083 |
| laravel /login W4 C16 | pinned | Hamster | 1,596 | — | 9.78 | 15.01 | 1,242 |
| laravel /login W4 C16 | pinned | Apache + mod_php, no OPcache | 23 | 69.39x | 651.35 | 1002.60 | 83,500 |
| laravel /login W4 C16 | pinned | Apache + mod_php, OPcache | 296 | 5.39x | 52.59 | 102.20 | 5,386 |
| laravel welcome W4 C1 | pinned | Hamster | 618 | — | 1.59 | 3.17 | 1,445 |
| laravel welcome W4 C1 | pinned | Apache + mod_php, no OPcache | 11 | 56.18x | 76.75 | 138.04 | 84,980 |
| laravel welcome W4 C1 | pinned | Apache + mod_php, OPcache | 136 | 4.54x | 7.31 | 11.67 | 5,810 |
| laravel welcome W4 C16 | pinned | Hamster | 1,240 | — | 12.64 | 18.75 | 1,574 |
| laravel welcome W4 C16 | pinned | Apache + mod_php, no OPcache | 22 | 56.36x | 718.35 | 980.31 | 90,160 |
| laravel welcome W4 C16 | pinned | Apache + mod_php, OPcache | 276 | 4.49x | 57.90 | 105.63 | 5,580 |

- FACT: Hamster served 4.1-5.8 times the requests of Apache with OPcache and
  50-69 times those of Apache without it, with about a fifth of the CPU per
  request of Apache with OPcache (1,053-1,574 µs against 4,943-5,810 µs).
- INFERENCE: mod_php boots Laravel again on every request (about 5 ms of CPU
  with OPcache, 67-90 ms without); Hamster's workers keep it booted, which is
  where a persistent worker pays on a real application.

The other Apache cells were run again with the distribution's mod_php
extensions loaded, as a PHP install has them (the run above this entry loaded
none). Hamster against Apache, median RPS of three runs; raw rows:
`benchmarks/results/apache_extensions_20261220.jsonl`.

| Cell | Hamster RPS shared | Apache RPS shared | Ratio shared | Hamster RPS pinned | Apache RPS pinned | Ratio pinned |
|---|---:|---:|---:|---:|---:|---:|
| static 22 B C1 | 20,125 | 14,299 | 1.41x | 21,053 | 14,010 | 1.50x |
| static 22 B C32 | 100,832 | 45,562 | 2.21x | 83,491 | 49,920 | 1.67x |
| worker hello W1 C1 | 10,212 | 8,033 | 1.27x | 10,667 | 7,866 | 1.36x |
| worker json W1 C1 | 9,924 | 7,902 | 1.26x | 10,804 | 7,985 | 1.35x |
| worker echo 12 B W1 C1 | 7,246 | 6,501 | 1.11x | 12,719 | 8,284 | 1.54x |
| worker hello W4 C4 | 27,795 | 37,437 | 0.74x | 29,612 | 18,965 | 1.56x |
| worker hello W4 C32 | 35,252 | 19,152 | 1.84x | 33,967 | 18,879 | 1.80x |
| stream sse 20 events W4 C16 | 18,398 | 10,732 | 1.71x | 16,947 | 10,145 | 1.67x |
| stream sse 20 events W4 C64 | 16,159 | 12,571 | 1.29x | 15,485 | 11,743 | 1.32x |
| stream 1 MiB in 64 KiB pieces W4 C16 | 3,842 | 3,032 | 1.27x | 4,961 | 2,644 | 1.88x |
| classic hello 4 C1 | 8,674 | 10,379 | 0.84x | 9,424 | 11,701 | 0.81x |
| classic json 4 C16 | 23,935 | 28,302 | 0.85x | 27,626 | 30,337 | 0.91x |

- FACT: within run-to-run noise of the run without extensions; the classic
  cells stay below 1 (0.81-0.91x) and worker hello W4 C4 with shared CPUs at
  0.74x.

## 1.0 review: Hamster, FrankenPHP and RoadRunner again (Linux, 2026-12-21)

Asked for: a check of every cell against the 1.5x goal before 1.0. Build:
release of `dev` at `0133523` plus the stream ring seal of #88 (merged as
`7528097`); FrankenPHP 1.14.1 (its own PHP 8.6.0); RoadRunner 3.5.0 with
`ext-protobuf` 5.37.1 built from the `v37.1` tag; oha 1.16.0; Hamster's
workers on PHP 8.3.6; classic cells on PHP-FPM 8.3 over a Unix socket.
4 vCPU cloud VM, 15 GiB. `benchmarks/frankenphp_linux.py all`, three runs per
server alternated, medians; once with every process on all four vCPUs, once
with `--pin`. Raw rows: `benchmarks/results/review_1_0_shared_20261221.jsonl`
and `benchmarks/results/review_1_0_pinned_20261221.jsonl`.

| Cell | Hamster / FrankenPHP shared | pinned | Hamster / RoadRunner shared | pinned |
|---|---:|---:|---:|---:|
| static 22 B C1 | 2.26x | 1.92x | 1.69x | 1.48x |
| static 22 B C32 | 1.95x | 3.64x | 1.20x | 2.22x |
| worker hello W1 C1 | 1.92x | 2.02x | 1.76x | 1.81x |
| worker json W1 C1 | 1.87x | 2.01x | 1.86x | 1.87x |
| worker echo 12 B W1 C1 | 1.57x | 1.65x | 1.68x | 1.63x |
| worker hello W4 C4 | 1.56x | 2.27x | 1.69x | 1.67x |
| worker hello W4 C32 | 1.99x | 2.66x | 1.70x | 1.82x |
| stream sse 20 events W4 C16 | 2.00x | 2.28x |  |  |
| stream sse 20 events W4 C64 | 1.71x | 2.40x |  |  |
| stream 1 MiB in 64 KiB pieces W4 C16 | 1.33x | 1.11x |  |  |
| classic hello 4 C1 | 1.53x | 1.70x |  |  |
| classic json 4 C16 | 1.70x | 2.46x |  |  |
| compress html 32 KiB zstd C1 | 10.32x | 12.07x | 6.93x | 6.80x |
| compress html 32 KiB zstd C32 | 9.79x | 14.60x | 7.05x | 10.58x |

- FACT: against FrankenPHP every cell is at 1.5x or more in both modes but
  the 1 MiB stream: 1.33x shared (5,702 / 4,301 RPS), 1.11x pinned (4,266 /
  3,831). The closest of the others are classic hello C1 1.53x, worker hello
  W4 C4 1.56x and worker echo 1.57x shared.
- FACT: against RoadRunner two cells are under 1.5x: static 22 B C32 shared
  1.20x (122,204 / 101,910 RPS; Hamster spent 13.5 µs of CPU a request,
  RoadRunner 24.4) and static 22 B C1 pinned 1.48x (23,456 / 15,832).
- FACT, noise: the three runs of one server in one cell differ by up to 32%
  (Hamster static C32 shared: 105,868-139,716 RPS); most cells within 10%.
  The same cells moved by 5-20% against the run of 2026-12-20.
- FACT: the Laravel cells could not run against this FrankenPHP: its PHP
  8.6 turns a deprecation in Laravel 12's `DatabaseSessionHandler`
  (`create_sid()`) into an exception while Octane's FrankenPHP worker boots,
  so FrankenPHP never opens its port. Hamster's Laravel rows on PHP 8.3 ran
  without error (`/login` W4 C16 3,385 RPS, welcome W4 C16 2,634 RPS). A
  FrankenPHP built on PHP 8.3 or 8.4 would be needed for that comparison.
- INFERENCE: the stream cell is the one the 1.5x goal still misses; the
  entry "Hamster, FrankenPHP and RoadRunner, shared and pinned CPUs" above
  places its ceiling at what nginx reaches with `sendfile` on this host.
  The RoadRunner static C32 shared cell is bound by the client on a shared
  host: Hamster used half of RoadRunner's CPU a request, and pinned the
  ratio is 2.22x.

### 2026-12-21 — FrankenPHP on PHP 8.5 (Linux)

Asked for: FrankenPHP on PHP 8.5 instead of the 8.6 its 1.14.1 release binary
embeds, so the Laravel cells can run. FrankenPHP 1.14.1 with PHP 8.5.13 (ZTS)
from the official image `dunglas/frankenphp:1.14.1-php8.5-bookworm`, its
binary run on the host with the image's own libraries. Hamster's workers on the
system PHP 8.3.6 (NTS), as in the entry above; in the last column Hamster's
Laravel workers run that image's PHP 8.5.13 CLI too, so both sides run the same
PHP. Same host, `dev` at `6c0cd0d` (1.0.0), three runs per server alternated,
medians. Static and compress cells do not run PHP and were not repeated. Raw
rows: `benchmarks/results/review_1_0_fp_php85_*_20261221.jsonl` and
`benchmarks/results/review_1_0_laravel_php85_both_20261221.jsonl`.

| Cell | H/F shared | H/F pinned | H/F shared, both on PHP 8.5 |
|---|---:|---:|---:|
| worker hello W1 C1 | 2.01x | 2.22x |  |
| worker json W1 C1 | 2.03x | 2.34x |  |
| worker echo 12 B W1 C1 | 1.65x | 1.70x |  |
| worker hello W4 C4 | 1.82x | 2.64x |  |
| worker hello W4 C32 | 1.89x | 3.06x |  |
| stream sse 20 events W4 C16 | 1.92x | 2.61x |  |
| stream sse 20 events W4 C64 | 1.84x | 2.70x |  |
| stream 1 MiB in 64 KiB pieces W4 C16 | 1.33x | 1.15x |  |
| classic hello 4 C1 | 1.76x | 2.07x |  |
| classic json 4 C16 | 1.99x | 2.39x |  |
| laravel /login W4 C1 | 1.18x | 1.20x | 1.31x |
| laravel /login W4 C16 | 1.16x | 1.07x | 1.19x |
| laravel welcome W4 C1 | 1.13x | 1.05x | 1.19x |
| laravel welcome W4 C16 | 1.14x | 1.15x | 1.21x |

- FACT: the worker, SSE and classic cells stay at 1.65x or more in both modes;
  the 1 MiB stream is 1.33x shared and 1.15x pinned, as against FrankenPHP's PHP 8.6.
- FACT: the four Laravel cells are 1.05x-1.20x with Hamster on PHP 8.3, and
  1.19x-1.31x with both on PHP 8.5.13. With both on 8.5, Hamster spent 860-1,296
  µs of CPU per request against FrankenPHP's 1,258-1,700 µs (22-37% less).
- INFERENCE: a Laravel request spends about a millisecond in PHP itself, which
  the server does not run faster; the server's own share is what Hamster cuts.
  1.5x on these cells would need PHP to run the application faster, not a
  faster server.

### 2026-12-22 — Where the Laravel and 1 MiB stream cells stop (Linux)

Asked for: the two cells still under 1.5x FrankenPHP after 1.0 (Laravel and
the 1 MiB stream), measured again, their causes, and what would move them.
Release build of `dev` at `881a0d7`; FrankenPHP 1.14.1 with PHP 8.5.13 (ZTS)
from the official image, as in the entry above; oha 1.17.0; same 4 vCPU VM.
`benchmarks/frankenphp_linux.py laravel` four times (three runs per server
alternated, medians), once per Hamster arm below, and `stream` once shared and
once with `--pin`. Raw rows: `benchmarks/results/ceiling_*_20261222.jsonl`.

| Cell | ZTS 8.5 | ZTS 8.5, respond before cleanup | NTS 8.5.13, respond before cleanup | NTS 8.5.13 |
|---|---:|---:|---:|---:|
| laravel /login W4 C1 | 1.15x | 1.31x | 1.13x | 1.19x |
| laravel /login W4 C16 | 1.19x | 1.21x | 1.28x | 1.24x |
| laravel welcome W4 C1 | 1.21x | 1.23x | 1.24x | 1.04x |
| laravel welcome W4 C16 | 1.16x | 1.26x | 1.20x | 1.23x |

NTS 8.5.13 is the official `php:8.5.13-cli` image, the same patch release as
FrankenPHP's PHP; FrankenPHP itself can only run ZTS. FrankenPHP's own medians
moved by up to 20% between the four runs (`/login` C1 791-898 RPS).

| Cell | Shared CPUs | CPU µs H / F | Pinned | CPU µs H / F |
|---|---:|---|---:|---|
| stream 1 MiB in 64 KiB pieces W4 C16 | 1.25x (5,953 / 4,779) | 403 / 507 | 1.22x (4,059 / 3,337) | 487 / 517 |
| stream sse 20 events W4 C16 | 1.86x | 122 / 210 | 2.24x | 116 / 211 |
| stream sse 20 events W4 C64 | 1.89x | 110 / 188 | 2.29x | 118 / 216 |

**Laravel: where a request's CPU goes.** Hamster at C16 (`/login`, NTS,
respond before cleanup), CPU of the server process and of the four workers
read from `/proc` separately, and the worker's own loop timed with `hrtime`
in a copy of `laravel_worker.php`:

| Part | µs per request |
|---|---:|
| Octane `Worker::handle` (sandbox, 40 `RequestReceived` listeners, kernel, terminate) | 825-870 |
| of which writing the response frame (`respond`) | 43 |
| adapter outside it: decode 10-12, build request 17-19, Hamster cleanup 10-12, commit 11-13, rest 6 | 55-60 |
| server process (user 58-63, system 59-63) | 117-126 |
| worker system time | 49-59 |

FrankenPHP, its Octane stub timed the same way around `$worker->handle`:
969-1,256 µs a request inside `handle` (which includes its `Response::send`),
and 1,292-1,404 µs of CPU for the whole process. The same Octane code runs
15-25% longer on FrankenPHP's ZTS embed than on Hamster's CLI worker.

- FACT: in one PHP process with no server (`benchmarks/laravel_profile/phases.php`)
  the same `/login` is 625 µs: listeners through the event dispatcher 152 µs
  (the same 40 listeners called directly: 95 µs), kernel 357, terminate 99.
- FACT: pinning each worker to its own vCPU changed neither RPS nor CPU
  (two alternated runs each, C1 and C16).
- FACT: the server makes about seven system calls per request (two `writev`,
  1.5 `epoll_wait`, one `recvfrom`, 1.4 `read`, 0.7 `futex`, 0.4 `write`).
  The hello W4 C32 cell spends about 53 µs a request in total, PHP included.
- INFERENCE: the server's 120 µs here is mostly waking up: each Laravel
  request leaves the server idle for a millisecond between the client's
  request and the worker's answer, where the hello cells keep it busy.
- INFERENCE: with FrankenPHP at about 1,330 µs a request, 1.5x needs Hamster
  at about 890 µs, while Octane's `handle` alone is 825-870 µs in Hamster's
  workers. Even a server and adapter that cost nothing would give about
  1.55x by CPU; a realistic server (70-90 µs) and adapter (35-40 µs) give
  about 1.35-1.4x. Reaching 1.5x needs less PHP work per request than
  Octane does, not a faster server.

> Correction, 2026-12-26: the next paragraph takes the static file for the
> most this host can deliver. It is not: `sendfile` itself is slow here, and
> writes from memory reach twice FrankenPHP. See "Laravel past 1.5x, and what
> the 1 MiB stream can reach" (2026-12-26).

**1 MiB stream: the host's ceiling.** Same build, four workers on PHP 8.3.6
with FFI, C16, server and workers measured separately, two alternated runs:

| Cell | RPS | server user / system µs | workers user / system µs |
|---|---:|---|---|
| stream 1 MiB in 64 KiB pieces (PHP) | 5,610 / 5,687 | 62 / 235, 58 / 245 | 132 / 20, 123 / 23 |
| the same 1 MiB as a static file (`sendfile`, no PHP) | 5,866 / 6,017 | 43 / 352, 33 / 347 | — |

- FACT: Hamster's PHP stream reaches 94-96% of Hamster's own static file
  path; the static file against FrankenPHP's PHP stream of the same run is
  1.23-1.26x.
- FACT: on loopback the sender's system time includes the receiving side's
  TCP work, so most of the server's 235-352 µs is the kernel delivering the
  megabyte to oha, in either server.
- INFERENCE: with oha taking about 260 µs of the four vCPUs per response,
  1.5x FrankenPHP (about 7,200 RPS) would need the server and PHP together
  at about 300 µs a request, below what the kernel's own `sendfile` costs on
  this host. No change inside Hamster reaches it here; the rest of the gap
  in the PHP path is the workers' 123-132 µs, worth about 5% at most. The cell
  would separate the servers more over a real network, where the receiving
  side's work is not charged to the server.

## Lessons from mature servers: LTO and resolved Octane listeners (Linux, 2026-12-22)

Asked for: more performance, learning from mature servers. Research notes:
`doc/research/MATURE_SERVERS_20261222.md`. Two changes on branch
`claude/perf-mature-servers`: a release profile with thin LTO and one codegen
unit, and Octane's own listeners resolved once at boot in
`laravel_worker.php`. Before: `dev` at `a14b925`, default profile. After: the
branch at `998fa78`. FrankenPHP 1.14.1 with PHP 8.5.13 (ZTS) from the official
image; Hamster's worker cells on PHP 8.3.6, its Laravel pool on the official
`php:8.5.13-cli` (NTS); classic cells on PHP-FPM 8.3 over a Unix socket; oha
1.17.0; 4 vCPU VM, 15 GiB, shared CPUs. `benchmarks/frankenphp_linux.py --fpm
static worker stream classic compress` and `... --laravel laravel`, three runs
per server alternated, medians; the whole before suite, then the whole after
suite. Raw rows: `benchmarks/results/mature_{before,after}_{main,laravel}_20261222.jsonl`.

| Cell | Before RPS H / F | Ratio | After RPS H / F | Ratio | Hamster CPU µs before → after |
|---|---:|---:|---:|---:|---:|
| static 22 B C1 | 24,303 / 10,959 | 2.22x | 25,352 / 11,160 | 2.27x | 23 → 21 |
| static 22 B C32 | 136,584 / 58,141 | 2.35x | 138,734 / 59,934 | 2.31x | 14 → 13 |
| worker hello W1 C1 | 12,752 / 6,726 | 1.90x | 12,739 / 6,633 | 1.92x | 62 → 61 |
| worker json W1 C1 | 12,270 / 6,658 | 1.84x | 13,130 / 6,773 | 1.94x | 65 → 60 |
| worker echo 12 B W1 C1 | 10,209 / 6,016 | 1.70x | 10,844 / 6,238 | 1.74x | 96 → 90 |
| worker hello W4 C4 | 33,632 / 18,879 | 1.78x | 35,046 / 19,388 | 1.81x | 59 → 56 |
| worker hello W4 C32 | 49,197 / 23,216 | 2.12x | 52,955 / 23,713 | 2.23x | 54 → 47 |
| stream sse 20 events W4 C16 | 22,256 / 10,323 | 2.16x | 24,273 / 10,927 | 2.22x | 114 → 112 |
| stream sse 20 events W4 C64 | 22,573 / 11,848 | 1.91x | 23,625 / 10,813 | 2.18x | 117 → 113 |
| stream 1 MiB in 64 KiB pieces W4 C16 | 6,684 / 5,223 | 1.28x | 6,819 / 5,110 | 1.33x | 387 → 380 |
| classic hello 4 C1 | 10,787 / 6,203 | 1.74x | 10,875 / 6,216 | 1.75x | 78 → 76 |
| classic json 4 C16 | 36,158 / 19,764 | 1.83x | 36,887 / 20,866 | 1.77x | 69 → 67 |
| compress html 32 KiB zstd C1 | 21,917 / 1,531 | 14.32x | 24,276 / 1,612 | 15.06x | 27 → 24 |
| compress html 32 KiB zstd C32 | 112,980 / 9,008 | 12.54x | 117,314 / 9,641 | 12.17x | 18 → 17 |
| laravel /login W4 C1 | 877 / 765 | 1.15x | 988 / 828 | 1.19x | 1,207 → 1,080 |
| laravel /login W4 C16 | 3,252 / 2,606 | 1.25x | 3,588 / 2,797 | 1.28x | 1,135 → 1,022 |
| laravel welcome W4 C1 | 710 / 618 | 1.15x | 815 / 676 | 1.21x | 1,480 → 1,275 |
| laravel welcome W4 C16 | 2,554 / 2,039 | 1.25x | 2,976 / 2,203 | 1.35x | 1,420 → 1,226 |

- FACT: Hamster's CPU per request (server and workers) is 2-13% lower on every
  non-Laravel cell and 10-14% lower on the Laravel cells.
- FACT, noise: FrankenPHP, unchanged between the suites, moved by up to 8%
  (`/login` C1 765 then 828 RPS); ratios move by that much on their own, the
  CPU per request is the steadier measure.
- FACT: in one PHP process (`/login`, 10,000 requests, three alternated runs on
  one CPU) dispatching `RequestReceived` took 139-141 µs through Laravel's
  dispatcher and 95-97 µs with Octane's listeners resolved.
- FACT: still under 1.5x FrankenPHP: the four Laravel cells (1.19-1.35x) and
  the 1 MiB stream (1.33x).
- Profile A/B, five alternated runs per cell with `linux_http.py` (rows
  `mature_lto_ab_20261222.jsonl`): thin LTO with one codegen unit against the
  default profile lowered server CPU per request by 3-14% on the PHP cells
  (hello W4 C32 37.0 → 31.8 µs) and was within noise on the static cells.
  mimalloc on top (`mature_mimalloc_ab_20261222.jsonl`) gave -4% to +7% RPS and
  doubled the server's RSS (8 → 18 MiB); not adopted.

### 2026-12-22 — RoadRunner again, and one runtime thread against two (Linux)

Asked for: RoadRunner measured again after the LTO and Octane listener
changes, and a test of whether a thread-per-core runtime (as Actix, or
Pingora without work stealing) is worth building. Build: release of `dev` at
`348f35e` (PR #99). RoadRunner 3.5.0, the official release archive, workers on
PHP 8.3.6 with `ext-protobuf` 5.37.1 built from the `v37.1` tag; FrankenPHP
1.14.1 with PHP 8.5.13 (ZTS); oha 1.17.0; same 4 vCPU VM.
`benchmarks/frankenphp_linux.py --roadrunner … static worker compress`, once
with shared CPUs and once with `--pin`, three runs per server alternated,
medians. Raw rows: `benchmarks/results/mature_rr_{shared,pinned}_20261222.jsonl`.

| Cell | H/F shared | H/F pinned | H/R shared | H/R pinned | CPU µs H / F / R, shared |
|---|---:|---:|---:|---:|---:|
| static 22 B C1 | 2.26x | 2.13x | 1.75x | 1.62x | 21 / 107 / 82 |
| static 22 B C32 | 2.04x | 4.08x | 1.32x | 2.63x | 14 / 53 / 29 |
| worker hello W1 C1 | 2.07x | 2.13x | 1.89x | 2.00x | 64 / 208 / 196 |
| worker json W1 C1 | 1.96x | 2.10x | 2.00x | 1.92x | 58 / 184 / 190 |
| worker echo 12 B W1 C1 | 1.75x | 1.89x | 1.82x | 2.00x | 84 / 161 / 194 |
| worker hello W4 C4 | 1.76x | 2.39x | 1.87x | 1.86x | 54 / 119 / 125 |
| worker hello W4 C32 | 2.16x | 2.81x | 1.98x | 1.96x | 46 / 102 / 98 |
| compress html 32 KiB zstd C1 | 14.27x | 13.02x | 9.27x | 8.51x | 23 / 623 / 442 |
| compress html 32 KiB zstd C32 | 12.02x | 19.61x | 8.34x | 13.74x | 16 / 379 / 257 |

- FACT: against RoadRunner one cell is under 1.5x: static 22 B C32 with shared
  CPUs, 1.32x (110,590 / 83,528 RPS; 1.20x on 2026-12-21). Hamster spent 14
  µs of CPU a request there, RoadRunner 29; pinned the same cell is 2.63x.
  Every other cell against either server is 1.62x or more.
- FACT, `perf` and `strace -c -f` on that cell (C32, 20,000 requests): three
  system calls a request (`recvfrom`, `statx`, `writev`); the largest user-space
  items are `malloc`/`free` (about 5%), `memmove` (4%) and the timers of the
  header read and write progress deadlines (about 3%); the rest is the kernel.
- INFERENCE: with the client on the same four vCPUs, the shared-CPU static
  cells are bound by the client; the CPU per request (2.1x less than
  RoadRunner) is the server's own margin.

**One runtime thread against two.** `server.threads` 1 against the default
(2 on this host with four PHP workers), same build, three alternated runs of a
fixed duration, CPU of the whole process tree per request:

| Cell | 1 thread RPS | 2 threads RPS | 1 thread CPU µs | 2 threads CPU µs |
|---|---:|---:|---:|---:|
| worker hello W4 C32 | 36,876 | 56,610 | 44.4 | 46.3 |
| laravel /login W4 C16 (PHP 8.5.13) | 3,548 | 3,551 | 1,007 | 1,043 |
| laravel /login W4 C1 (PHP 8.5.13) | 975 | 951 | 1,088 | 1,116 |

- FACT: one thread saves 3-4% of CPU per request, which bounds what avoiding
  wake-ups between runtime threads can give; it cannot serve the hello cell
  at C32 (35% fewer requests per second).
- INFERENCE: a thread-per-core runtime would save at most about that 3-4%,
  under the 10% this change would need to be worth its load-balancing risk.
  Not built.

### 2026-12-22 — New methods tried for the cells under 1.5x (Linux)

Asked for: since the mature servers offered nothing more, try methods of our
own on the cells still under 1.5x (Laravel and the 1 MiB stream against
FrankenPHP, static 22 B C32 with shared CPUs against RoadRunner). Release of
`dev` at `f22170c`, same 4 vCPU VM, Laravel pool on PHP 8.5.13 NTS. A/B runs
alternate the arms with a fresh server each run, fixed duration, CPU of the
whole process tree per request; medians.

**One report less per Laravel request.** With `respond_before_cleanup` a
worker writes its response, cleans up, then writes CLEANUP_DONE in a write of
its own. A prototype held CLEANUP_DONE back whenever the next request was
already waiting on the input, and sent it in the same write as the next
response, so the server would be woken once per request instead of twice.

| `/login` W4 C16, five runs each | RPS | CPU µs per request |
|---|---:|---:|
| CLEANUP_DONE written at once (current) | 3,617 | 1,016 |
| held back and sent with the next response | 3,598 | 1,024 |

- FACT: `strace -c` on one worker confirmed one `write` per request instead of
  two (2,744 writes for 2,713 requests), with one extra `pselect6`.
- FACT: no change in RPS or CPU beyond noise. Not kept.

**Where the server's Laravel time goes.** `strace -c -f` on the server, 8,000
`/login` requests at C16: per request 2 `writev`, 1.6 `epoll_wait`, 1.45
`read`, 1 `recvfrom`, 0.8 `futex`, 0.4 `write`. `perf`: 17% of the server's
samples in `finish_task_switch` and 15% in `_raw_spin_unlock_irqrestore`
(waking another task), 56% of samples in the kernel overall.

- INFERENCE: with one runtime thread instead of two the server saves about
  36 µs of a Laravel request (entry above: 1,043 → 1,007 µs), so wake-ups
  between runtime threads are about a third of the server's share; the rest
  is the system calls above. One thread costs the hello C32 cell 35% of its
  requests, so it cannot be the default.

**The 1 MiB stream.** `strace -c -f`, 2,000 responses at C16: about 3 `writev`
and 1 `read` of the stream ring per 1 MiB response, so the pieces are already
written in about 350 KiB batches; nothing is left to batch.

- INFERENCE, not measured: `MSG_ZEROCOPY` or `splice` from the ring would not
  help on loopback, where the kernel copies the data into the receiving socket
  anyway; `splice` measured +2.5% on 2026-12-20 and was dropped.

**Laravel garbage collection.** In one process, 4,000 `/login` requests after
300 to warm up: no automatic GC run (`gc_status()`), so collecting garbage
outside the request is no lever.

- FACT: Octane's most expensive `RequestReceived` listeners, called directly,
  are FlushLocaleState 25 µs, FlushLogContext 16, FlushMonologState 11 and
  FlushSessionState 11 µs. They are the isolation between requests; skipping
  any of them could leak one request's state into the next. Not touched.
- INFERENCE: nothing measured here moves the three cells to 1.5x on this host.
  Hamster's own share of a Laravel request is about 200 µs of 1,020
  (server about 105, worker system time about 50, adapter about 50); even all
  of it gone would give about 1.6x by CPU, and what was tried moved none of it.

## Windows static: small files kept, checked by one path query (GitHub Windows runner, 2026-12-22)

Small static files are now kept on Windows as on Linux (`SmallFileCache`,
doc/STATIC_CONTAINMENT.md, "Kept small files"): a hit costs one
`NtQueryFullAttributesFile` of the path on the connection's thread instead of
the open, `GetFinalPathNameByHandleW`, metadata query, read, cleanup and close
on the blocking pool (8 file-system requests and 24 filter callbacks per GET
in the 2026-12-15 ETW profile above).

- Host: GitHub `windows-latest` runner, AMD EPYC 9V74, 4 logical processors,
  shared with the load client; not Min's machine, whose earlier ceiling was
  about 16k RPS. Only the A/B ratio within one job is meaningful.
- Workflow `.github/workflows/bench-windows.yml`: release builds of `dev`
  (234e3f5, base) and the change (head) on the same runner, then
  `benchmarks/static_http.ps1 -Runs 1` (22 B `/` = `public/index.html`,
  built-in configuration, `static_io = auto`, 2,000 warm-up requests;
  40,000 requests at C1, 100,000 at C8 and C32), base and head interleaved,
  five rounds. Medians of five; CPU is the server process only.
- Noise check: the same workflow with `dev` against `dev` (278fe71) gave
  ratios of 1.00 for requests per second at C1, C8 and C32 and 1.00-1.03 for
  CPU per request.

| Cell | dev RPS | Kept RPS | Ratio | dev CPU µs/req | Kept CPU µs/req | dev p99 ms | Kept p99 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| C1 | 4,423 | 10,056 | 2.27x | 198.4 | 55.5 | 0.277 | 0.129 |
| C8 | 8,011 | 43,741 | 5.46x | 298.0 | 50.6 | 1.430 | 0.360 |
| C32 | 9,082 | 46,664 | 5.14x | 309.5 | 49.7 | 5.444 | 1.452 |

- FACT: every round of every cell moved the same way (head C32 44,171-47,159
  RPS against base 8,796-9,181).
- INFERENCE: on this runner the file-system path was over 80% of the server's
  CPU per small GET; with it gone the remaining cost is HTTP and the socket,
  as on Linux. A first GET of each file, a file changed in the last second, a
  conditional or ranged GET, a file over 64 KiB, a location with
  precompressed sidecars and an explicit `static_io = "blocking_pool"` still
  take the old path and its old cost.

## Note: Laravel memory against FrankenPHP (2026-12-22 rows)

Checked against the raw rows of "Lessons from mature servers" above
(`benchmarks/results/mature_after_laravel_20261222.jsonl`): in every Laravel
cell Hamster's process tree takes more PSS than FrankenPHP's, so the smaller
memory of the hello and static cells does not carry over to Laravel.

| Cell | Hamster PSS MiB | FrankenPHP PSS MiB |
|---|---:|---:|
| /login W4 C1 | 163.8 | 135.1 |
| /login W4 C16 | 172.3 | 143.2 |
| welcome W4 C1 | 173.0 | 153.8 |
| welcome W4 C16 | 188.8 | 178.8 |

Hamster runs four separate PHP processes, each with its own Laravel
application, where FrankenPHP's four threads share one process.

## Windows PHP worker: overlapped named pipes for the worker's stdio (GitHub Windows runner, 2026-12-23)

A worker's stdin, stdout and stderr on Windows became overlapped named pipes
on the server's side (doc/PHP_WORKER.md, "Windows worker stdio: overlapped
named pipes"), in place of Tokio's blocking adapter over anonymous pipes.

- Host: GitHub `windows-latest`, AMD EPYC 9V74, 4 logical processors, shared
  with the load client. Official PHP 8.5 NTS x64 from windows.php.net,
  `fixtures/php-worker/worker.php`, 4 workers, `/hello`.
- `benchmarks/support/windows_php_ab.ps1` in `.github/workflows/bench-windows.yml`:
  release builds of `dev` (49631d0, base) and the change (head), oha 1.17.0 for
  20 s per cell after 2,000 warm-up requests, base and head interleaved,
  three rounds; medians. Server CPU is the Hamster process alone, PHP CPU the
  four workers together; threads are the median of one sample a second.
- What first showed it: `benchmarks/support/windows_threads.ps1` on `dev`, one
  load at a time for 30 s: idle 15 threads; static 22 B at C16 about 11;
  static 200 KB at C16 about 83; PHP `/hello` at C8 about 305; at C32 516,
  Tokio's 512 blocking threads plus the runtime's.

| Cell | dev RPS | Pipes RPS | Ratio | dev server µs/req | Pipes server µs/req | dev p99 ms | Pipes p99 ms | dev threads | Pipes threads |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| W4 C1 | 4,423 | 8,157 | 1.84x | 222.7 | 57.5 | 0.304 | 0.189 | 15 | 7 |
| W4 C8 | 14,149 | 25,016 | 1.77x | 194.5 | 61.3 | 3.013 | 0.544 | 407 | 7 |
| W4 C32 | 14,082 | 25,034 | 1.78x | 197.5 | 61.2 | 7.627 | 1.668 | 519 | 7 |

- PHP's own CPU per request did not move (24-28 µs either way).
- The static cells in the same job, five interleaved rounds: 1.00x, 1.01x
  and 1.02x requests per second, 0.96-1.01x CPU per request.
- The ignored PHP worker suite on the head build on that runner: 79 passed,
  0 failed.
- INFERENCE: on Windows most of Hamster's CPU per PHP request was the
  blocking adapter's thread hand-offs, not the protocol; the worker path now
  costs about what the static path does.

## Next steps after 1.1.0 (Linux, 2026-12-23)

Prototypes and settings measured for `doc/research/NEXT_STEPS_20261223.md`.
Raw rows: `benchmarks/results/next_steps_20261223.jsonl`, one `set` per table.

- Host: 4-vCPU Xeon VM, load client (oha 1.17.0) on the same host. Hamster is a
  release build of `dev` (c4f5872). A new server for every run, arms alternated,
  medians of 2-7 runs. Laravel 12 with Octane, four workers, 16 connections
  unless stated.
- Runs of one arm usually spread 0-10%; one function-JIT arm 40%, static at 32
  connections about 20%, the FrankenPHP cells up to 19%.

**OPcache and JIT for CLI workers** (PHP 8.5.14, `opcache_jit_8.5.14_*`). RPS
relative to OPcache off; PSS is the whole process tree.

| Setting | /login | welcome | /hello | PSS /login | PSS /login, prefork |
|---|---:|---:|---:|---:|---:|
| OPcache off | 3,123 | 2,251 | 53,279 | 146 MiB | 81 MiB |
| OPcache | 1.03x | 1.18x | 1.01x | 176 MiB | 85 MiB |
| tracing JIT | 1.14x | 1.31x | 1.11x | 228 MiB | 100 MiB |
| function JIT | 0.89x | 1.05x | 1.09x | 260 MiB | 108 MiB |

- FACT: prefork did not change the speed by more than the noise; function JIT
  adds about 3 s to boot.

**Laravel against FrankenPHP 1.14.1** (`frankenphp_*`; Hamster RPS over
FrankenPHP RPS, `benchmarks/frankenphp_linux.py`). Hamster runs PHP 8.5.14, or a
self-built 8.5.13 in the last column; FrankenPHP its own 8.5.13 ZTS.

| Cell | no JIT | JIT in both | JIT in both, PGO-built PHP in Hamster |
|---|---:|---:|---:|
| /login W4 C1 | 1.19x | 1.28x | 1.32x |
| /login W4 C16 | 1.29x | 1.30x | 1.41x |
| welcome W4 C1 | 1.35x | 1.22x | 1.38x |
| welcome W4 C16 | 1.32x | 1.30x | 1.47x |

**PGO-built PHP** (`php_pgo_8.5.13`, same compiler and flags): /login 1.07x,
welcome 1.06x; with tracing JIT 1.24x against 1.14x and 1.21x against 1.12x.

**PGO-built Hamster** (`server_pgo`): server CPU per request 0.88x on /hello,
static 22 B C32 and /login; RPS 1.09x, 0.99x and 1.05x; 1 MiB stream 1.00x. The
training load used the same pages, so this is the best case.

**Pages that wait** (`waiting_pages`: a Laravel route that sleeps 20 ms, 64
connections):

| Workers | RPS | PSS |
|---|---:|---:|
| 4 | 183 | 221 MiB |
| 8 | 362 | 416 MiB |
| 32 | 1,120 | 1,580 MiB |
| 8, prefork | 374 | 109 MiB |
| 32, prefork | 1,497 | 198 MiB |
| 64, prefork | 2,817 | 317 MiB |

**Shared response cache, prototype** (`response_cache_prototype`): a Laravel
page with `Cache-Control: public, max-age=60` goes from 3,657 to 81,938 RPS,
CPU per request from 968 to 24 µs, p99 from 7.8 to 0.39 ms. Not in the product.

## PGO build of Hamster: held-out loads (Linux, 2026-12-23, not kept)

The gain in "PGO-built Hamster" above was measured on the pages the profile was
made from. Here the profile and the measured loads differ. Raw rows:
`benchmarks/results/server_pgo_holdout_20261223.jsonl`.

- Same host as above, `dev` at e41d33a, rustc 1.97.0. Base and PGO binaries
  alternate, five rounds for the first profile and seven for the second; medians
  of the server's own CPU per request, PGO over base. Spread within one arm
  4-27% (one arm 49%).
- Profile A: static 22 B and PHP `/hello` over HTTP/1.1. Profile B: these two, the
  proxy, a 1 KB PHP POST, static over TLS, and both pages over HTTP/2.

| Load | Profile A | Profile B |
|---|---:|---:|
| PHP `/hello` | 0.88 (trained) | 0.88 (trained) |
| static 22 B | 0.87 (trained) | 0.94 (trained) |
| static 200 KB | 0.94 | 0.99 |
| static page, zstd | 0.89 | 0.87 |
| static, 304 | 0.85 | 0.93 |
| proxy | 0.97 | 0.89 (trained) |
| PHP POST | 0.89 | 0.87 (trained) |
| static over TLS, HTTP/1.1 | 0.97 | 0.87 (trained) |
| static over TLS, HTTP/2 | **1.10** | 0.84 (trained) |
| PHP over TLS, HTTP/2 | **1.05** | 0.84 (trained) |

Laravel, never in a profile, with profile B, server and PHP together, seven
runs: `/login` 1.005 CPU and 0.997 RPS, welcome 0.986 and 1.026, inside the
noise.

- FACT: a protocol the profile leaves out gets slower, because the compiler
  treats its code as cold.
- Decision: not kept. A Laravel page, where the server is a tenth of the CPU,
  does not get measurably faster. Against that, every release would build twice
  and run a training load on three platforms, the packages would no longer be
  reproducible (`doc/LINUX_PACKAGING.md`), and each feature missing from the
  training load could get slower unnoticed.

## Security hardening A/B: Proxy/header normalization, request_id, worker TE and FastCGI status (GitHub Linux and Windows runners, 2026-12-24)

Release-build A/B check after merging `fix/security-headers-proxy` (`ae10f44`,
head) against pre-fix `dev` (`19844b1`, base). Changes on the request/response
path: edge drop of `Proxy` and colliding unusual header spellings in
`src/header_names.rs`, `request_id::Assigned` preservation in `src/proxy.rs`,
rejection of unsupported `Transfer-Encoding` in `src/php_worker.rs`, and final
`200..=599` status + `Proxy-Connection` hardening in `src/fastcgi.rs`.

### Linux A/B (`ubuntu-latest`, GitHub Actions run `51482721958`)

- Host: GitHub `ubuntu-latest`, Intel Xeon 6973P-C, 4 vCPU, shared with the
  load client. PHP 8.5.4 NTS (`php-cli` + `php-cgi`), `oha 1.17.0`.
- Driver: `benchmarks/linux_http.py --runs 5` via
  `.github/workflows/bench-linux.yml`, release builds of `19844b1` (base) and
  `ae10f44` (head) interleaved `A B B A A B` per cell; warm-up 1,000 requests
  (200 for FastCGI); 0 unexpected status codes and 0 errors across all 15 cells.
  Medians across 5 runs; `Overlap` indicates whether the base and head
  min..max RPS ranges overlapped.

| Cell | Base RPS | Head RPS | Ratio | Overlap | Server µs/req (`b→h`) | p99 ms (`b→h`) | RSS MiB (`b→h`) |
|---|---:|---:|---:|:---:|---:|---:|---:|
| static 22 B C1 (50k) | 27,805 | 28,565 | 1.03x | yes | 15.4 → 15.2 | 0.059 → 0.060 | 8.4 → 8.2 |
| static 22 B C32 (200k) | 158,329 | 159,549 | 1.01x | yes | 9.9 → 10.3 | 0.475 → 0.543 | 9.3 → 9.2 |
| not_found C1 (100k) | 28,804 | 29,400 | 1.02x | yes | 14.1 → 13.7 | 0.059 → 0.058 | 8.0 → 8.2 |
| not_found C32 (500k) | 171,593 | 169,987 | 0.99x | yes | 7.9 → 8.4 | 0.386 → 0.459 | 9.1 → 9.1 |
| php_hello W1 C1 (20k) | 10,935 | 11,480 | 1.05x | yes | 26.5 → 27.5 | 0.125 → 0.125 | 8.4 → 8.1 |
| php_json W1 C1 (20k) | 10,351 | 11,028 | 1.07x | yes | 26.5 → 27.5 | 0.130 → 0.126 | 8.4 → 8.6 |
| php_echo 12 B W1 C1 (20k) | 9,227 | 9,121 | 0.99x | yes | 42.0 → 38.5 | 0.146 → 0.144 | 8.6 → 8.6 |
| php_hello W4 C4 (50k) | 33,820 | 33,714 | 1.00x | yes | 28.8 → 28.6 | 0.200 → 0.199 | 8.8 → 8.7 |
| php_hello W4 C32 (50k) | 53,693 | 54,018 | 1.01x | yes | 19.0 → 21.4 | 0.844 → 0.792 | 9.7 → 9.7 |
| php_hello browser W1 C1 (20k) | 10,024 | 9,776 | 0.98x | yes | 27.5 → 27.0 | 0.137 → 0.131 | 8.5 → 8.5 |
| php_hello browser W4 C32 (50k) | 39,198 | 39,103 | 1.00x | yes | 23.4 → 23.2 | 1.029 → 1.022 | 10.1 → 10.1 |
| php_page_headers browser W4 C32 (50k) | 36,164 | 36,394 | 1.01x | yes | 25.6 → 25.8 | 1.159 → 1.143 | 10.0 → 10.3 |
| fcgi_hello K4 C1 (5k) | 7,934 | 8,059 | 1.02x | yes | 30.0 → 38.0 | 0.163 → 0.167 | 8.0 → 8.0 |
| fcgi_hello K4 C4 (10k) | 21,608 | 21,573 | 1.00x | yes | 38.0 → 37.0 | 0.326 → 0.320 | 8.4 → 8.5 |
| fcgi_json K4 C16 (10k) | 29,192 | 29,553 | 1.01x | yes | 30.0 → 29.0 | 0.796 → 0.782 | 8.8 → 9.0 |

### Windows A/B (`windows-latest`, GitHub Actions run `51482306510`)

- Host: GitHub `windows-latest`, Intel Xeon 6973P-C, 4 logical processors,
  shared with the load client. Official PHP 8.5 NTS x64, `oha 1.17.0`.
- Driver: `.github/workflows/bench-windows.yml`, release builds
  (`x86_64-pc-windows-msvc`) of `19844b1` (base) and `ae10f44` (head).
  PHP worker cells (`windows_php_ab.ps1`, 4 workers, `/hello`): 3 interleaved
  rounds × 20 s after 2,000 warm-up requests. Static 22 B cells
  (`static_http.ps1`): 5 interleaved rounds, C1=40k, C8/C32=100k, warm-up 2,000.

| Cell | Base RPS (med) | Head RPS (med) | Ratio | Server µs/req (`b→h`) | p99 ms (`b→h`) |
|---|---:|---:|---:|---:|---:|
| PHP `/hello` W4 C1 | 8,200 (7,836–8,577) | 7,708 (7,627–8,525) | 0.94x | 54.4 → 56.0 (1.03x) | 0.194 → 0.195 |
| PHP `/hello` W4 C8 | 26,044 (25,704–26,088) | 26,209 (25,469–26,287) | 1.01x | 60.6 → 59.3 (0.98x) | 0.528 → 0.521 |
| PHP `/hello` W4 C32 | 25,436 (25,018–25,833) | 25,130 (21,138–25,467) | 0.99x | 61.1 → 61.8 (1.01x) | 1.625 → 1.645 |
| Static 22 B C1 | 9,657 | 9,715 | 1.01x | 49.61 → 48.05 (0.97x) | 0.144 → 0.144 |
| Static 22 B C8 | 44,345 | 44,531 | 1.00x | 47.50 → 48.12 (1.01x) | 0.358 → 0.357 |
| Static 22 B C32 | 46,327 | 47,234 | 1.02x | 46.88 → 46.09 (0.98x) | 1.228 → 1.212 |

- FACT: all 15 Linux cells and all 6 Windows cells overlap within runner noise;
  the header-heavy browser cells (`php_hello browser W4 C32` 1.00x,
  `php_page_headers browser W4 C32` 1.01x) and FastCGI cells (1.00x–1.02x) show
  no measurable regression. Windows PHP C1 p99 stays at 0.195 ms (blocking-pipe
  path intact).

## Laravel past 1.5x, and what the 1 MiB stream can reach (Linux, 2026-12-26)

Asked for: every cell at 1.5x FrankenPHP, weakest first. `dev` before this work
is 09a97ca. Raw rows: `benchmarks/results/perf_round_20261226.jsonl`, one `set`
per table.

- Host: 4-vCPU Xeon VM, client (oha 1.17.0) on the same host; its speed drifts by
  10-15% within an hour, so arms alternate and only ratios are compared.
- PHP 8.5.14 NTS in Hamster, FrankenPHP 1.14.1 with its own 8.5.13 ZTS. Four
  workers each, `respond_before_cleanup`, the same `php.ini` settings.

**Laravel 12 with Octane 2.28, tracing JIT on both sides** (six alternated runs,
median RPS, range in brackets):

| Cell | FrankenPHP | dev before | now | now / FrankenPHP |
|---|---:|---:|---:|---:|
| /login C1 | 875 [862-892] | 1,126 (1.29x) | 1,535 [1,404-1,588] | **1.75x** |
| /login C16 | 2,898 [2,767-2,919] | 3,996 (1.38x) | 5,006 [4,947-5,049] | **1.73x** |
| welcome C1 | 644 [565-681] | 718 (1.12x) | 937 [923-965] | **1.46x** |
| welcome C16 | 2,161 [2,083-2,331] | 2,899 (1.34x) | 3,549 [3,340-3,660] | **1.64x** |

- FACT: welcome C1 is at the line, not over it: 1.46x here, 1.56x in a later
  set of three runs, single pairs 1.38-1.70x.
- FACT: without the JIT on either side, and before the third change below:
  /login 1.50x and 1.67x, welcome 1.38x and 1.50x (C1, C16; three runs).

What changed, each measured against the version without it:

| Change | Gain in RPS |
|---|---|
| Octane's request cycle in one place (`laravel_cycle.php`) | PHP's time per request, in one process: /login 692 to 505-538 µs, welcome 881 to 705-725 µs |
| a request goes to the worker that has just answered | /login C1 +12%, C2 +6%, C3 +34%; nothing from C4 up |
| the next request's sandbox and resets while the worker waits | welcome C1 +8%, C4 +6%, /login C1 +8%; within the noise at C16 |
| room for more JIT traces with `opcache = "jit"` (not in the table above) | welcome C1 +9%, C16 +10%, /login 0-2%; FrankenPHP gains 8% from the same lines |

**The other cells against FrankenPHP** (`benchmarks/frankenphp_linux.py`, JIT on,
three runs; before the third change, which only touches Laravel):

| Cell | Hamster / FrankenPHP |
|---|---:|
| static 22 B C1, C32 | 1.99x, 2.90x |
| worker hello W1 C1, W4 C4, W4 C32 | 1.96x, 1.67x, 2.06x |
| worker json, echo W1 C1 | 2.01x, 1.76x |
| classic hello C1, json C16 | 1.93x, 1.74x |
| stream SSE 20 events C16, C64 | 2.07x, 1.90x |
| compressed page C1, C32 | 10.4x, 13.9x |
| **stream 1 MiB in 64 KiB pieces C16** | **1.16x** (1.13-1.27x over the day) |

**Reverse proxy, after the security fixes of 2026-12-24** (five alternated runs,
a small C upstream; `before` is 19844b1):

| Cell | FrankenPHP | before | dev | now | now / FrankenPHP |
|---|---:|---:|---:|---:|---:|
| GET 5 B C1 | 3,612 | 8,298 | 8,304 | 8,359 | 2.31x |
| GET 5 B C16 | 21,460 | 50,916 | 51,081 | 49,841 | 2.32x |
| GET 5 B C64 | 21,643 | 70,413 | 71,056 | 69,937 | 3.23x |
| GET 64 KiB C16 | 15,421 | 29,614 | 29,661 | 30,549 | 1.98x |
| POST 4 KiB C16 | 16,915 | 47,007 | 48,436 | 48,162 | 2.85x |

- FACT: the fixes cost nothing this can see; runs of one arm spread 5-15%.

**What the 1 MiB stream can reach.** Minimal servers in C on the same port, C16,
against FrankenPHP's 4,481 RPS with oha (5,086 with a client that only counts
bytes):

| Server | oha | light client |
|---|---:|---:|
| one process, `writev` from memory | 8,397-9,143 (1.9-2.0x) | 10,208-11,005 |
| one process, `sendfile` | 5,664 (1.26x) | |
| two processes: the worker copies into a shared 4 MiB ring, the server writes from it | 6,147-7,449 (1.37-1.66x) | 8,250-8,838 |
| Hamster, PHP 8.5 without FFI | 5,673 (1.27x) | 6,499 (1.28x) |

- FACT: the host is not the limit, as the entry of 2026-12-22 had it.
- FACT: a worker process and a server process around a shared ring, in C and with
  no HTTP library, PHP or framing cost, end between 1.37x and 1.66x. Hamster is at
  76-92% of that.
- FACT, tried without a gain: rings of 1, 2 and 8 MiB (0.56-0.99x of 4 MiB),
  starting the ring over at its warm beginning (0.98-1.05x), and announcing 4 or
  16 pieces at once instead of each (0.83-1.01x).
- INFERENCE: what stands between this cell and 1.5x is the second copy of the
  megabyte that a separate PHP process needs. FrankenPHP runs PHP inside the
  server and writes the piece straight to the socket. PHP writing to the client's
  socket itself was tried next, and is slower (next section).

Also dropped: a native extension for the adapter (its own code is about 30 of
705 µs, so 2-4% at best), `opcache.preload` (1-5%), 1 or 2 runtime threads and
CPU pinning (2% or less), 3 or 5 workers at C16 (no gain). `route:cache` made
requests slower in both ways of handling them.

## PHP writing a stream straight to the client: prototype (Linux, 2026-12-26, not kept)

Asked for: try it for the 1 MiB stream, the one cell under 1.5x FrankenPHP.
Same host and versions as the section above. A real worker in Hamster, not a
mock-up: the server writes the head, waits until all it holds is on the wire and
sends the worker a duplicate of the client's socket (`SCM_RIGHTS`) for the body of
that one response; the worker writes whole HTTP chunks and closes its copy; the
server writes the end and keeps the connection.

1 MiB in 64 KiB pieces, C16, five alternated runs, 1.5 s each:

| | RPS (median, range) | / FrankenPHP | CPU µs server / PHP |
|---|---:|---:|---:|
| FrankenPHP | 4,807 [4,660-4,983] | 1.00x | 505 |
| `dev`, PHP 8.5 without FFI | 5,769 [5,658-6,081] | 1.20x | 273 / 171 |
| `dev`, PHP 8.3 with FFI | 6,262 [5,459-6,424] | 1.30x | 270 / 136 |
| PHP writes to the client (needs FFI) | 3,046 [2,929-3,061] | **0.63x** | 124 / 655 |
| four PHP processes with sockets of their own, no server | 5,373 [5,258-5,575] | 1.12x | 410 |

- FACT: holding the pieces back until 256 KiB or the whole megabyte are together,
  which a stream must not do, still ends at 0.83-0.85x (three runs).
- FACT: with one 1 MiB piece it is 0.66x against `dev`'s 1.29x, with four of 256 KiB
  0.88x against 1.32x.
- FACT: `/hello` (0.99x) and SSE (1.06x) were not affected.
- INFERENCE: every write to a socket wakes its reader. A PHP process writes
  each piece as it comes, 16 writes and wake-ups per response. With the ring,
  pieces pile up while the server is busy and go out about 350 KiB at a time.
  The second process costs a copy and saves more than that.
- Correction: a first run of the four bare PHP processes, not alternated with the
  others, had given 7,254 RPS, and that was read as 1.62x. Alternated it is 1.12x.

Also found, for a decision that no longer has to be made: a worker that writes to
its client waits for it. A client that read nothing kept the worker until
`request_timeout`, after which the server killed it; with the ring, `dev` cuts off
that client and keeps the worker. The application runs in the same process as the
borrowed socket and could read or write it until the response ends. PHP needs FFI
for it, which the official Docker image lacks, and TLS, HTTP/2, compressed
responses and Windows cannot use it.

**The server writing next to the worker** gives nothing away and was tried first,
since a C mock-up with each worker and its server thread on one CPU reached
8,000-8,500 RPS:

| | / FrankenPHP |
|---|---:|
| the runtime thread moves to the worker's CPU for each write | 0.78x |
| a server thread that waits on the worker's pipe and writes the chunks | 0.87x (0.91x with FFI) |
| four one-worker Hamsters, each pinned to a CPU, four clients | 1.47x (1.55x with FFI) |
| one Hamster as it is, the same four clients | 1.43x (1.52x with FFI) |

- FACT: with four client processes instead of one, `dev` as it is reaches 1.43x
  without FFI and 1.52x with it (three runs).
- INFERENCE: at full load the server's threads never sleep; every design that hands
  a response to one more thread pays more for waking it than it saves in copying.

## Hamster 1.2.0 against RoadRunner and Apache, each one set up well (Linux, 2026-12-26)

Asked for: 1.2.0 compared with two servers besides FrankenPHP. Unlike the entry of
2026-12-20, which took Apache as a basic XAMPP install leaves it, every server here
runs the same PHP with OPcache and tracing JIT, and Apache also has a tuned form.
Script: `benchmarks/servers_linux.py`. Raw rows:
`benchmarks/results/servers_20261226.jsonl`.

- Host: 4-vCPU VM, 15 GiB, oha 1.17.0 on the same host. Five runs of 3 s per arm
  after a warm-up, a fresh server each run, the order turned round every run.
  Medians; brackets hold Hamster's ratio to each server, bold where Hamster loses.
- PHP 8.5.14 NTS from the official images for every arm, one `php.ini`: OPcache,
  `opcache.jit = tracing`, 64 MiB of JIT buffer, the trace limits of
  `opcache = "jit"`. No server writes an access log.
- Hamster: the v1.2.0 release archive. RoadRunner 3.5.1 with `ext-protobuf` 5.37.1
  and `spiral/roadrunner-http` 4.2.3. Four PHP workers each (one in the W1 cells).
- Apache 2.4.72, as in `php:8.5.14-apache`: *Debian's values* is prefork with
  mod_php, 5 to 10 spare processes, 100 requests per connection and `.htaccess` for
  Laravel; *tuned* starts 64 processes ahead, reads no `.htaccess` and has no
  limit per connection; *event* hands PHP to four static PHP-FPM workers.
- Laravel 12.78 with Octane 2.28. RoadRunner runs Octane's own RoadRunner worker;
  Apache's copy of the application had `artisan optimize`.
- Apache keeps no application in memory: its worker and stream cells run the same
  routes as one short script per request. Hamster's classic cells use the same
  PHP-FPM pool as Apache event. RoadRunner runs no classic scripts.

**Every process on all four vCPUs:**

| Cell | Hamster RPS (runs) | RoadRunner | Apache, Debian's values | Apache, tuned | Apache event + PHP-FPM | CPU µs H / R / tuned |
|---|---:|---:|---:|---:|---:|---:|
| static 22 B C1 | 22,671 (22,344-23,607) | 13,398 (1.69x) | 15,747 (1.44x) | 16,183 (1.40x) | 9,609 (2.36x) | 23 / 85 / 45 |
| static 22 B C32 | 130,001 (118,250-158,304) | 90,956 (1.43x) | 57,055 (2.28x) | 92,962 (1.40x) | 37,371 (3.48x) | 13 / 27 / 28 |
| worker hello W1 C1 | 13,734 (13,634-13,762) | 6,781 (2.03x) | 12,216 (1.12x) | 12,955 (1.06x) | 3,231 (4.25x) | 53 / 180 / 56 |
| worker json W1 C1 | 13,593 (12,847-13,664) | 6,823 (1.99x) | 12,719 (1.07x) | 13,106 (1.04x) | 4,731 (2.87x) | 54 / 179 / 56 |
| worker echo 12 B W1 C1 | 11,509 (11,399-11,615) | 6,349 (1.81x) | 11,775 (**0.98x**) | 12,215 (**0.94x**) | 4,503 (2.56x) | 83 / 189 / 60 |
| worker hello W4 C4 | 37,303 (37,144-37,444) | 19,491 (1.91x) | 73,896 (**0.50x**) | 99,576 (**0.37x**) | 13,418 (2.78x) | 49 / 119 / 30 |
| worker hello W4 C32 | 55,318 (54,373-56,783) | 28,524 (1.94x) | 45,861 (1.21x) | 65,407 (**0.85x**) | 18,052 (3.06x) | 43 / 91 / 44 |
| stream sse 20 events W4 C16 | 26,077 (25,642-26,234) | 6,058 (4.30x) | 18,729 (1.39x) | 21,983 (1.19x) | 9,753 (2.67x) | 95 / 390 / 106 |
| stream sse 20 events W4 C64 | 26,128 (26,105-26,719) | 6,183 (4.23x) | 19,311 (1.35x) | 18,144 (1.44x) | 8,984 (2.91x) | 95 / 349 / 121 |
| stream 1 MiB in 64 KiB pieces W4 C16 | 6,676 (6,395-6,931) | 1,280 (5.22x) | 5,957 (1.12x) | 6,282 (1.06x) | 2,595 (2.57x) | 380 / 1,999 / 362 |
| classic hello 4 C1 | 10,969 (10,707-11,242) | — | 15,086 (**0.73x**) | 15,306 (**0.72x**) | 5,692 (1.93x) | 76 / — / 45 |
| classic json 4 C16 | 38,251 (37,094-38,987) | — | 54,184 (**0.71x**) | 89,431 (**0.43x**) | 22,951 (1.67x) | 66 / — / 31 |
| compress html 32 KiB C1 | 21,227 (20,815-21,508) | 2,550 (8.32x) | 683 (31.1x) | 692 (30.7x) | 597 (35.6x) | 25 / 456 / 1,351 |
| compress html 32 KiB C32 | 121,943 (118,799-123,756) | 13,233 (9.22x) | 2,882 (42.3x) | 2,831 (43.1x) | 2,699 (45.2x) | 16 / 265 / 1,341 |
| laravel /login W4 C1 | 1,441 (1,355-1,533) | 790 (1.82x) | 326 (4.42x) | 332 (4.34x) | 325 (4.43x) | 713 / 1,434 / 2,926 |
| laravel /login W4 C16 | 4,765 (4,754-4,803) | 2,837 (1.68x) | 1,276 (3.73x) | 1,299 (3.67x) | 1,217 (3.92x) | 735 / 1,265 / 2,956 |
| laravel welcome W4 C1 | 983 (889-1,022) | 513 (1.92x) | 286 (3.44x) | 298 (3.30x) | 274 (3.59x) | 989 / 2,149 / 3,270 |
| laravel welcome W4 C16 | 3,546 (3,384-3,672) | 1,984 (1.79x) | 1,138 (3.12x) | 1,140 (3.11x) | 1,074 (3.30x) | 985 / 1,714 / 3,329 |

**Servers on vCPUs 0-1, oha on 2-3 (`--pin`):**

| Cell | Hamster RPS (runs) | RoadRunner | Apache, Debian's values | Apache, tuned | Apache event + PHP-FPM | CPU µs H / R / tuned |
|---|---:|---:|---:|---:|---:|---:|
| static 22 B C1 | 22,835 (22,512-23,473) | 14,723 (1.55x) | 16,212 (1.41x) | 16,292 (1.40x) | 13,041 (1.75x) | 22 / 69 / 44 |
| static 22 B C32 | 158,924 (150,774-160,435) | 57,676 (2.76x) | 43,844 (3.62x) | 42,362 (3.75x) | 35,214 (4.51x) | 12 / 31 / 45 |
| worker hello W1 C1 | 13,522 (13,186-13,559) | 7,038 (1.92x) | 12,633 (1.07x) | 12,822 (1.05x) | 5,792 (2.33x) | 54 / 161 / 57 |
| worker json W1 C1 | 13,543 (13,124-13,592) | 7,036 (1.92x) | 12,654 (1.07x) | 12,835 (1.06x) | 5,919 (2.29x) | 54 / 161 / 57 |
| worker echo 12 B W1 C1 | 11,178 (11,044-11,518) | 6,031 (1.85x) | 11,603 (**0.96x**) | 11,955 (**0.94x**) | 5,707 (1.96x) | 76 / 185 / 62 |
| worker hello W4 C4 | 35,729 (33,116-36,028) | 17,813 (2.01x) | 28,720 (1.24x) | 29,122 (1.23x) | 10,476 (3.41x) | 50 / 100 / 67 |
| worker hello W4 C32 | 42,820 (38,733-44,996) | 20,032 (2.14x) | 26,845 (1.60x) | 27,241 (1.57x) | 12,232 (3.50x) | 45 / 89 / 69 |
| stream sse 20 events W4 C16 | 19,321 (18,670-19,820) | 4,153 (4.65x) | 13,031 (1.48x) | 13,250 (1.46x) | 4,603 (4.20x) | 101 / 423 / 146 |
| stream sse 20 events W4 C64 | 19,286 (18,598-19,669) | 4,230 (4.56x) | 13,578 (1.42x) | 11,926 (1.62x) | 4,598 (4.19x) | 103 / 424 / 152 |
| stream 1 MiB in 64 KiB pieces W4 C16 | 4,882 (4,746-5,007) | 859 (5.68x) | 3,985 (1.23x) | 3,773 (1.29x) | 1,708 (2.86x) | 405 / 1,997 / 514 |
| classic hello 4 C1 | 10,041 (9,893-10,092) | — | 13,364 (**0.75x**) | 14,228 (**0.71x**) | 6,653 (1.51x) | 82 / — / 48 |
| classic json 4 C16 | 28,183 (27,372-30,901) | — | 38,208 (**0.74x**) | 36,276 (**0.78x**) | 16,129 (1.75x) | 68 / — / 53 |
| compress html 32 KiB C1 | 20,097 (18,961-20,359) | 2,477 (8.11x) | 665 (30.2x) | 675 (29.8x) | 602 (33.4x) | 27 / 412 / 1,373 |
| compress html 32 KiB C32 | 112,047 (98,567-118,724) | 7,347 (15.3x) | 1,445 (77.5x) | 1,423 (78.7x) | 1,381 (81.1x) | 18 / 269 / 1,338 |
| laravel /login W4 C1 | 1,207 (1,191-1,303) | 717 (1.68x) | 308 (3.92x) | 331 (3.65x) | 293 (4.12x) | 793 / 1,515 / 2,941 |
| laravel /login W4 C16 | 2,486 (2,448-2,719) | 1,479 (1.68x) | 611 (4.07x) | 607 (4.10x) | 622 (4.00x) | 801 / 1,349 / 3,188 |
| laravel welcome W4 C1 | 939 (921-974) | 565 (1.66x) | 289 (3.25x) | 301 (3.12x) | 273 (3.44x) | 1,024 / 1,915 / 3,237 |
| laravel welcome W4 C16 | 2,040 (2,001-2,057) | 1,170 (1.74x) | 539 (3.78x) | 556 (3.67x) | 558 (3.66x) | 978 / 1,654 / 3,499 |

No arm answered an unexpected status. Apache event closed connections early at
high concurrency (9,486 in the five shared SSE C64 runs, 753 pinned, a few
elsewhere); every other arm had no error.

**RoadRunner.** Hamster is ahead in every cell.
- FACT: Laravel 1.66-1.92x, worker cells 1.81-2.14x, streams 4.2-5.7x.
- FACT: one cell is under 1.5x: static 22 B C32 with shared CPUs, 1.43x (1.32x on
  2026-12-22). Hamster spends 13 µs of CPU a request there and RoadRunner 27; with
  the client on its own CPUs the cell is 2.76x.

**Apache.** Hamster is ahead of event + PHP-FPM everywhere (1.5x or more), and of
every form of Apache on Laravel (3.1-4.4x) and static files (1.40x or more). It
loses to mod_php where the whole PHP program is a few lines:
- classic hello C1 0.71-0.75x and classic json C16 0.43-0.78x, in both CPU modes;
- worker hello W4 C4 with shared CPUs: 0.50x, and 0.37x against the tuned form;
- worker hello W4 C32 with shared CPUs against the tuned form only: 0.85x;
- worker echo W1 C1: 0.94-0.98x. The hello, json and 1 MiB cells next to it are
  1.04-1.29x, SSE 1.19-1.62x.
- FACT: with the servers on two vCPUs of their own, hello W4 C4 is 1.23x and W4
  C32 1.57x for Hamster.

**Why.** mod_php runs PHP inside the process that owns the connection. Hamster
passes each request to a PHP process and takes the answer back.

| hello, W4, shared CPUs, four runs | Hamster | Apache tuned | Apache tuned, script loads Laravel's `vendor/autoload.php` |
|---|---:|---:|---:|
| C1, RPS | 12,734 | 12,366 | 5,740 |
| C4, RPS | 35,986 | 96,540 | 30,799 |
| C16, RPS | 54,963 | 81,600 | 25,034 |
| context switches per request, C1 / C4 / C16 | 8.0 / 4.4 / 2.8 | 4.0 / 2.0 / 2.0 | 4.0 / 2.0 / 2.0 |

- FACT: the host switches between processes about twice as often per request with
  Hamster at C1 and C4.
- FACT: loading Composer's autoloader on each request, before any application code,
  is enough to put Apache behind. A Hamster worker loads it once, when it starts;
  its column is the plain hello worker.
- INFERENCE: the lost cells measure the hand-over itself. That is about 20 µs of
  CPU at C4, against the 3 ms or more that Apache spends on a Laravel page. An
  application that boots anything per request is on Hamster's side of the line.
- The compressed page (30-80x Apache, 8-15x RoadRunner) is a kept result against
  compressing again for each request: Hamster stores the compressed form, the
  others do not in this setup. Hamster and RoadRunner send zstd, Apache gzip.

## A small static file answered from kept header fields (Linux, 2026-12-26)

A location that keeps small files in memory now keeps the header fields of a
plain `GET` with them, made by the code that answers every other request. A hit
used to build the entity tag, two dates and the media type each time.

Same host as above, 22-byte file, release build, three arms alternated, six runs
of 3 s (C32) and 2 s (C1), client and server sharing the four vCPUs.

| | 1.2.0 | dev before | kept fields |
|---|---:|---:|---:|
| user instructions per request (callgrind, 20,000 requests) | not measured | 23,250 | 18,940 |
| CPU per request, C32 | 12.7 µs | 12.8 µs | 12.1 µs |
| RPS, C32 | 154,261 | 151,479 | 154,908 |
| RPS, C1 | 22,894 | 22,367 | 23,022 |

- FACT: 18% fewer instructions in user space and about 5% less CPU per request;
  the rest is in the kernel. RPS stays within the runs' spread.
- FACT: against RoadRunner 3.5.1 in `benchmarks/servers_linux.py` (seven runs), the
  C32 cell stays at 1.43x with shared CPUs: 139,414 to 97,335.
- INFERENCE: the client is what bounds that cell. Hamster spends 12 µs a request to
  RoadRunner's 26, and the client's own CPU is the same for both.

## Bounded response memory and restored PHP state, against 1.2.1 and FrankenPHP 1.14.3 (Linux, 2026-12-27)

4 vCPU VM, client and server sharing the CPUs, PHP 8.5.14 NTS from the official
image, tracing JIT, four workers, small Laravel 12 application with
`respond_before_cleanup`. Release builds, arms alternated, a fresh server per
run, medians with the range of the runs.

**Against 1.2.1.** Nothing here was meant to be faster; the question is what the
changes cost.

| Cell | Runs | 1.2.1 RPS | New RPS | New / 1.2.1 |
|---|---:|---:|---:|---:|
| static 22 B, HTTP/1.1 C32 | 5 | 153,260 | 155,705 | 1.02 |
| worker `/hello` C16 | 5 | 50,923 | 50,702 | 1.00 |
| Laravel `/login` C16 | 5 | 4,936 | 4,895 | 0.99 |
| Laravel `/` C16 | 5 | 3,731 | 3,724 | 1.00 |
| Laravel `/` C1 | 7 | 1,139 (1,109-1,195) | 1,138 (1,123-1,203) | 1.00 |
| HTTP/2 22 B C32 | 4 | 88,028 | 87,054 | 0.99 |
| HTTP/2 100 KB C16 | 4 | 20,291 (18,676-20,558) | 19,620 (18,960-20,233) | 0.97 |
| HTTP/2 1 MiB C32 | 4 | 2,306 | 2,369 | 1.03 |
| HTTP/3 22 B C16 | 4 | 48,438 | 49,432 | 1.02 |
| HTTP/3 100 KB C16 | 4 | 9,721 | 9,657 | 0.99 |

- FACT: the ranges of every pair overlap.
- FACT: after 900 slow readers of a 20 MB file had left, 1.2.1 kept what they had
  used; the new build went from 138 MB to 11 MB of resident memory within 18 s.

**Against FrankenPHP 1.14.3** (its own PHP 8.5.14 ZTS, same `php.ini`, JIT on both
sides).

| Laravel | Runs | FrankenPHP RPS | Hamster RPS | H/F |
|---|---:|---:|---:|---:|
| `/` C1 | 8 | 726 (628-766) | 1,064 (1,009-1,173) | 1.46x |
| `/login` C1 | 3 | 833 (808-916) | 1,355 (1,319-1,361) | 1.63x |
| `/` C16 | 3 | 2,207 (2,179-2,286) | 3,462 (3,373-3,545) | 1.57x |
| `/login` C16 | 3 | 2,887 (2,674-2,976) | 4,759 (4,694-4,989) | 1.65x |

- FACT: `/` with one connection is the weakest cell and just under 1.5x here; the
  same cell gave 1.55x and 1.60x on 2026-12-26 with FrankenPHP 1.14.1. 1.2.1 and
  the new build are equal in it, so the change is in the runs or the other side.
- FACT: of a `/` C1 request's 975 µs of CPU, 830 are PHP's. In the server 70% is
  kernel time, nearly half of all of it waking the next process on an idle vCPU;
  its own code is 21% of 145 µs.
- INFERENCE: what is left to gain in that cell is in PHP and in Laravel, not in
  the server.
