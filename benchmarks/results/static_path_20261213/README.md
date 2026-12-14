# Static path checks without component walks (Linux, 2026-12-13)

Method, instructions: `valgrind --tool=callgrind` around each release binary
with `/tmp/sp/s.toml`-style config (one static host, root `public/`), then
`oha -n 3000 -c 4 http://127.0.0.1:18090/index.html`; 3000 responses, all 200,
for each binary. Totals include start-up and shutdown, the same for both.
See `callgrind_totals.txt`.

Method, throughput: `benchmarks/linux_http.py --bin OLD --bin NEW static`,
interleaved, 6 runs (`ab_batch1.txt`) and 12 runs (`ab_batch2.txt`). Then
`benchmarks/frankenphp_linux.py --frankenphp frankenphp-1.14.1 static`, twice
(`vs_frankenphp_run1.txt`, `vs_frankenphp_run2.txt`).

Host: 4 vCPU cloud VM shared with nothing else we started; client and server on
the same host.
