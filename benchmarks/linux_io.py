#!/usr/bin/env python3
"""Linux I/O cells that the 22-byte benchmarks never reach: files above the
64 KiB inline-read limit, files evicted from the page cache, and PHP worker
bodies of 1 MiB in each direction.

  benchmarks/linux_io.py [--runs N] [--oha PATH] [--php PATH] [--bin PATH ...] [GROUP ...]

GROUP is large, cold, payload, tls or all (the default).

- large: one static file of 64 KiB (read whole in the step that opens it),
  65 KiB and 1 MiB (both streamed from the blocking pool), at C1 and C32.
- cold: 65,536 files of 16 KiB, every one evicted with
  posix_fadvise(DONTNEED) before each run and each requested once in a
  shuffled order, so every read leaves the page cache. Run under
  static_io = "inline" and "blocking_pool". The mixed cells add a second
  client asking for a cached 22-byte file at C4 during the cold load; its
  latency shows whether cold reads on the connection threads stall
  unrelated requests.
- payload: four PHP workers, C16: POST 1 MiB to /hello (request body only),
  GET /big?bytes=1048576 (response body only), POST 1 MiB to /large (both),
  and GET of the same 1 MiB file named by X-Sendfile (php.sendfile_root),
  which needs a binary that knows that key.
- tls: the 22-byte and 1 MiB static files over HTTPS with HTTP/1.1 and with
  HTTP/2 (one stream per connection), beside the same files in cleartext,
  C32. A throwaway self-signed P-256 certificate is made with `openssl` in
  the temporary directory; the client skips verification.

Fresh server per run, warm-up, one measured oha run; with several --bin
arguments the binaries alternate A B B A A B. CPU is user+system from
/proc/<pid>/stat over the measured run divided by requests; RSS is VmRSS at
the end of the run. One JSON line per cell and binary on stdout. Cold reads
are only as cold as the device under the filesystem: on a virtual disk with
a host cache they cost tens of microseconds, not a seek.
"""
import argparse
import json
import os
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from linux_http import REPO, TICK, cpu_ticks, rss_kib, wait_for_port  # noqa: E402

COLD_FILES = 65536
COLD_SIZE = 16 * 1024
MIB = 1024 * 1024


def prepare(directory, php):
    root = os.path.join(directory, "root")
    os.makedirs(os.path.join(root, "cold"))
    shutil.copy(os.path.join(REPO, "public", "index.html"), root)
    for name, size in (("64k.bin", 64 * 1024), ("65k.bin", 65 * 1024), ("1m.bin", MIB)):
        with open(os.path.join(root, name), "wb") as handle:
            handle.write(os.urandom(size))
    for index in range(COLD_FILES):
        with open(os.path.join(root, "cold", f"{index:05d}.bin"), "wb") as handle:
            handle.write(os.urandom(COLD_SIZE))
    os.sync()
    body = os.path.join(directory, "body.bin")
    with open(body, "wb") as handle:
        handle.write(b"x" * MIB)

    head = ('[server]\nlisten = "127.0.0.1:8080"\n[[hosts]]\nname = "localhost"\n'
            'aliases = ["127.0.0.1"]\n[[hosts.locations]]\npath = "/"\n')
    files = {f"static_{mode}": head + f'handler = "static"\nroot = "{root}"\nstatic_io = "{mode}"\n'
             for mode in ("auto", "inline", "blocking_pool")}
    files["php_w4"] = head + (
        'handler = "php_worker"\n[hosts.locations.php]\n'
        f'executable = "{php}"\nscript = "{REPO}/fixtures/php-worker/worker.php"\n'
        'workers = 4\nqueue_capacity = 64\nmax_request_body = 2097152\n')
    files["php_w4_sendfile"] = files["php_w4"] + f'sendfile_root = "{root}"\n'
    cert, key = os.path.join(directory, "cert.pem"), os.path.join(directory, "key.pem")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", key, "-out", cert,
                    "-days", "2", "-subj", "/CN=localhost", "-addext",
                    "subjectAltName=DNS:localhost"], check=True, capture_output=True)
    files["static_tls"] = files["static_auto"].replace(
        '[[hosts]]', f'[server.tls]\nlisten = "127.0.0.1:8443"\n[[server.tls.certificates]]\n'
                     f'cert = "{cert}"\nkey = "{key}"\nnames = ["localhost"]\n[[hosts]]', 1)
    configs = {}
    for name, text in files.items():
        configs[name] = os.path.join(directory, f"{name}.toml")
        with open(configs[name], "w") as handle:
            handle.write(text)
    return root, body, configs


def evict(root):
    cold = os.path.join(root, "cold")
    for name in os.listdir(cold):
        descriptor = os.open(os.path.join(cold, name), os.O_RDONLY)
        try:
            os.posix_fadvise(descriptor, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(descriptor)


def oha(args, target, requests, concurrency, method="GET", body=None, urls=None, extra=()):
    command = [args.oha, "--no-tui", "--output-format", "json", "-n", str(requests),
               "-c", str(concurrency), "-m", method, *extra]
    if body:
        command += ["-D", body]
    if urls:
        command += ["--urls-from-file", urls]
    elif target.startswith("https://"):
        command.append(target)
    else:
        command.append(f"http://127.0.0.1:8080{target}")
    return json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)


def summary(result, requests, expected):
    percentiles = result["latencyPercentiles"]
    return dict(rps=result["summary"]["requestsPerSec"], p50=percentiles["p50"] * 1e3,
                p99=percentiles["p99"] * 1e3,
                unexpected=requests - result["statusCodeDistribution"].get(str(expected), 0),
                errors=sum(result.get("errorDistribution", {}).values()))


TLS_H1 = ("--insecure", "--http-version", "1.1")
TLS_H2 = ("--insecure", "--http2")

# name, config, target ("cold", "hot", "mixed" or a path), requests, concurrency[, method, body?]
PLAN = {
    "large": [("static 64 KiB C1", "static_auto", "/64k.bin", 20000, 1),
              ("static 64 KiB C32", "static_auto", "/64k.bin", 50000, 32),
              ("static 65 KiB C1", "static_auto", "/65k.bin", 20000, 1),
              ("static 65 KiB C32", "static_auto", "/65k.bin", 50000, 32),
              ("static 1 MiB C1", "static_auto", "/1m.bin", 5000, 1),
              ("static 1 MiB C32", "static_auto", "/1m.bin", 10000, 32)],
    "cold": [("cold 16 KiB C16 inline", "static_inline", "cold", COLD_FILES, 16),
             ("cold 16 KiB C16 blocking_pool", "static_blocking_pool", "cold", COLD_FILES, 16),
             ("hot 16 KiB C16 inline", "static_inline", "hot", COLD_FILES, 16),
             ("hot 16 KiB C16 blocking_pool", "static_blocking_pool", "hot", COLD_FILES, 16),
             ("hot 22 B C4 alone", "static_inline", "/index.html", 100000, 4),
             ("mixed cold C16 + hot 22 B C4, inline", "static_inline", "mixed", COLD_FILES, 16),
             ("mixed cold C16 + hot 22 B C4, blocking_pool", "static_blocking_pool", "mixed",
              COLD_FILES, 16)],
    "payload": [("POST 1 MiB /hello W4 C16", "php_w4", "/hello", 3000, 16, "POST", True),
                ("GET 1 MiB /big W4 C16", "php_w4", "/big?bytes=1048576", 3000, 16, "GET", False),
                ("POST 1 MiB /large W4 C16", "php_w4", "/large", 3000, 16, "POST", True),
                ("GET 1 MiB X-Sendfile W4 C16", "php_w4_sendfile", "/sendfile?path=1m.bin", 3000,
                 16, "GET", False)],
    "tls": [("22 B http/1.1 cleartext C32", "static_tls", "/index.html", 200000, 32),
            ("22 B http/1.1 TLS C32", "static_tls", "https://localhost:8443/index.html", 200000,
             32, "GET", False, TLS_H1),
            ("22 B h2 TLS C32", "static_tls", "https://localhost:8443/index.html", 200000, 32,
             "GET", False, TLS_H2),
            ("1 MiB http/1.1 cleartext C32", "static_tls", "/1m.bin", 10000, 32),
            ("1 MiB http/1.1 TLS C32", "static_tls", "https://localhost:8443/1m.bin", 10000, 32,
             "GET", False, TLS_H1),
            ("1 MiB h2 TLS C32", "static_tls", "https://localhost:8443/1m.bin", 10000, 32, "GET",
             False, TLS_H2)],
}


def measure(args, binary, cell, root, body, configs, directory):
    _, config, target, requests, concurrency, *rest = cell
    method, with_body = (rest[0], rest[1]) if rest else ("GET", False)
    extra = rest[2] if len(rest) > 2 else ()
    payload = body if with_body else None
    urls = None
    if target in ("cold", "hot", "mixed"):
        names = [f"http://127.0.0.1:8080/cold/{i:05d}.bin" for i in range(COLD_FILES)]
        random.shuffle(names)
        urls = os.path.join(directory, "urls.txt")
        with open(urls, "w") as handle:
            handle.write("\n".join(names) + "\n")
    server = subprocess.Popen([binary, "--config", configs[config]], stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL)
    side = None
    try:
        wait_for_port(8080)
        if urls:
            oha(args, None, 2000, 8, urls=urls)
            if target != "hot":
                evict(root)
        else:
            oha(args, target, 200, min(concurrency, 8), method, payload, extra=extra)
        time.sleep(0.3)
        if target == "mixed":
            # A cached 22-byte file on four other connections for as long as
            # the cold load lasts; SIGINT makes oha print what it saw.
            side = subprocess.Popen(
                [args.oha, "--no-tui", "--output-format", "json", "-n", "100000000", "-c", "4",
                 "http://127.0.0.1:8080/index.html"], stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, text=True)
            time.sleep(0.5)
        before = cpu_ticks(server.pid)
        result = oha(args, target, requests, concurrency, method, payload, urls, extra)
        after = cpu_ticks(server.pid)
        row = summary(result, requests, 200)
        if side:
            side.send_signal(signal.SIGINT)
            hot = json.loads(side.communicate(timeout=30)[0])
            served = sum(hot["statusCodeDistribution"].values())
            row.update(hot_rps=hot["summary"]["requestsPerSec"],
                       hot_p50=hot["latencyPercentiles"]["p50"] * 1e3,
                       hot_p99=hot["latencyPercentiles"]["p99"] * 1e3,
                       hot_max=hot["summary"]["slowest"] * 1e3,
                       hot_unexpected=served - hot["statusCodeDistribution"].get("200", 0))
            side = None
        hamster = (after.get(server.pid, 0) - before.get(server.pid, 0)) / TICK
        php = sum(v - before.get(p, 0) for p, v in after.items() if p != server.pid) / TICK
        row.update(hamster_us=hamster * 1e6 / requests, php_us=php * 1e6 / requests,
                   hamster_mib=rss_kib(server.pid) / 1024)
        return row
    finally:
        if side:
            side.kill()
            side.wait(10)
        server.terminate()
        server.wait(10)
        time.sleep(0.3)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("groups", nargs="*", default=["all"])
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--bin", action="append", dest="bins")
    parser.add_argument("--oha", default="oha")
    parser.add_argument("--php", default=f"{REPO}/php/8.5/php")
    # A binary that predates a cell's feature cannot start its configuration
    # (unknown keys are refused), so an A/B against it skips that cell.
    parser.add_argument("--skip", action="append", default=[],
                        help="skip cells whose name contains this text")
    args = parser.parse_args()
    bins = [os.path.abspath(b) for b in (args.bins or [f"{REPO}/target/release/hamster-wheel"])]
    groups = list(PLAN) if "all" in args.groups else args.groups

    with tempfile.TemporaryDirectory(prefix="hamster-linux-io-") as directory:
        root, body, configs = prepare(directory, os.path.abspath(args.php))
        for group in groups:
            for cell in PLAN[group]:
                if any(text in cell[0] for text in args.skip):
                    continue
                rows = {b: [] for b in bins}
                for index in range(args.runs * len(bins)):
                    binary = bins[(index + index // len(bins)) % len(bins)]
                    rows[binary].append(measure(args, binary, cell, root, body, configs, directory))
                for binary in bins:
                    runs = rows[binary]
                    median = sorted(runs, key=lambda r: r["rps"])[len(runs) // 2]
                    print(json.dumps(dict(
                        cell=cell[0], binary=binary, requests=cell[3], concurrency=cell[4],
                        rps_min=min(r["rps"] for r in runs), rps_median=median["rps"],
                        rps_max=max(r["rps"] for r in runs),
                        **{k: median[k] for k in median if k not in ("rps", "unexpected",
                                                                      "errors")},
                        unexpected=sum(r["unexpected"] for r in runs),
                        errors=sum(r["errors"] for r in runs))), flush=True)


if __name__ == "__main__":
    main()
