#!/usr/bin/env python3
"""A long mixed-load run of one Hamster process, sampled once a cycle.

One server listens on cleartext 127.0.0.1:8080, on TLS 127.0.0.1:8443 with
HTTP/2, and serves its admin endpoint on 127.0.0.1:9090. Every cycle runs four
oha clients at once for the same duration:

  h1 static     cleartext HTTP/1.1, 16 keep-alive connections, `/`
  h1 churn      cleartext HTTP/1.1, 4 connections, a new connection per request
  h2 static     HTTPS HTTP/2, 2 connections x 8 streams, `/`
  worker hello  cleartext HTTP/1.1, 8 connections, `/hello` on 4 PHP workers
                that recycle after `max_requests`, so workers start and stop
                all through the run

Every `--reload-every` cycles the server is sent SIGUSR1 (configuration
reload) and SIGHUP (certificate reload). After each cycle, with the load
stopped, the script records the main process's RSS, open descriptors and
threads, the worker processes and their RSS, and the cycle's requests, status
codes and errors. The question it answers is whether anything grows without
bound or starts failing over time; it is not a throughput benchmark.

With `--full` the server also writes its log and access log to files that
rotate, assigns request identifiers, compresses and adds headers on the static
site, runs the worker pool with `prefork`, and serves `/fpm/` from a PHP-FPM
pool over a Unix socket, with a fifth client (4 connections) on it.

  benchmarks/soak_linux.py --minutes 60 [--cycle 60] [--php PATH] [--bin HAMSTER] [--full]

Build release first. Ports 8080, 8443 and 9090 must be free. Prints one JSON
line per cycle and a summary line.
"""
import argparse
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import frankenphp_linux as fl  # noqa: E402
import linux_http as lh  # noqa: E402
import tls_linux as tl  # noqa: E402

REPO = lh.REPO
STATIC_URL = "http://127.0.0.1:8080/page.html"


def full_stack(directory, fpm_socket):
    """The production sections the 2026-12-13 runs add (`--full`): the
    server log and access log in files that rotate, request identifiers,
    compression and response headers on the static site, and a FastCGI
    location on a PHP-FPM pool over a Unix socket."""
    logs = os.path.join(directory, "logs")
    os.makedirs(logs, exist_ok=True)
    root = os.path.join(directory, "fpmroot", "fpm")
    os.makedirs(root, exist_ok=True)
    with open(os.path.join(REPO, "fixtures/php-cgi/bench.php")) as source:
        fl.write(os.path.join(root, "index.php"), source.read())
    # public/index.html is 22 bytes, under compress_min_length, so it would
    # never be compressed. The static site gets a 16 KiB page as well.
    site = os.path.join(directory, "site")
    os.makedirs(site, exist_ok=True)
    with open(os.path.join(REPO, "public/index.html")) as source:
        fl.write(os.path.join(site, "index.html"), source.read())
    row = "<tr><td>Hamster Wheel</td><td>static</td><td>compressed</td></tr>\n"
    fl.write(os.path.join(site, "page.html"),
             "<!doctype html><table>\n" + row * (16384 // len(row)) + "</table>\n")
    server = f"""
[server.log]
level = "info"
format = "json"
path = "{logs}/server.log"
rotate_bytes = 1048576
keep = 3

[server.access_log]
path = "{logs}/access.jsonl"
rotate_bytes = 67108864
keep = 2

[server.request_id]
"""
    locations = f"""
[[hosts.locations]]
path = "/fpm"
handler = "fastcgi"
root = "{os.path.dirname(root)}"

[hosts.locations.fastcgi]
servers = ["unix:{fpm_socket}"]
concurrency = 8
"""
    static_extra = f"""root = "{site}"
compress = ["zstd", "br", "gzip"]
compress_min_length = 64

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000"
X-Content-Type-Options = "nosniff"
"""
    return server, locations, static_extra


def start_fpm(directory, binary):
    socket = os.path.join(directory, "fpm.sock")
    conf = fl.write(os.path.join(directory, "fpm.conf"), f"""[global]
pid = {directory}/fpm.pid
error_log = {directory}/fpm.log
daemonize = no

[soak]
listen = {socket}
listen.mode = 0600
pm = static
pm.max_children = 4
pm.max_requests = 20000
php_admin_value[display_errors] = 0
""")
    process = subprocess.Popen([binary, "-F", "-R", "-y", conf, "-p", directory],
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
    deadline = time.time() + 10
    while not os.path.exists(socket):
        if time.time() > deadline or process.poll() is not None:
            raise SystemExit("php-fpm did not start")
        time.sleep(0.1)
    return process, socket


def config(directory, cert, key, php, full=None):
    server_extra, locations_extra, static_extra = full or ("", "", "")
    prefork = "prefork = true\n" if full else ""
    text = f"""[server]
listen = "127.0.0.1:8080"

[server.admin]
listen = "127.0.0.1:9090"

[server.tls]
listen = "127.0.0.1:8443"
http2 = true

[[server.tls.certificates]]
cert = "{cert}"
key = "{key}"
names = ["localhost"]
default = true
{server_extra}
[[hosts]]
name = "localhost"

[[hosts.locations]]
path = "/hello"
handler = "php_worker"

[hosts.locations.php]
executable = "{php}"
script = "{REPO}/fixtures/php-worker/worker.php"
workers = 4
queue_capacity = 64
max_requests = 20000
{prefork}{locations_extra}
[[hosts.locations]]
path = "/"
handler = "static"
{static_extra or f'root = "{REPO}/public"'}"""
    return fl.write(os.path.join(directory, "soak.toml"), text)


def content_encodings():
    """The Content-Encoding the static site answers with for each coding the
    h1 static client may ask for, so the summary shows that compression ran."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    answers = {}
    for coding in ("zstd", "br", "gzip", "identity"):
        request = urllib.request.Request(STATIC_URL, headers={
            "Host": "localhost", "Accept-Encoding": coding})
        with opener.open(request, timeout=10) as response:
            body = response.read()
            answers[coding] = dict(encoding=response.headers.get("Content-Encoding", "none"),
                                   bytes=len(body))
    return answers


def oha(binary, url, seconds, connections, streams=0, keepalive=True, encoding=None):
    command = [binary, "--no-tui", "--output-format", "json", "-z", f"{seconds}s",
               "-c", str(connections)]
    if encoding:
        command += ["-H", f"Accept-Encoding: {encoding}"]
    if url.startswith("https"):
        command.append("--insecure")
    if streams:
        command += ["--http2", "-p", str(streams)]
    if not keepalive:
        command.append("--disable-keepalive")
    if url.startswith("http://"):
        command += ["-H", "Host: localhost"]
    command.append(url)
    return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)


def summarize(process):
    out, _ = process.communicate()
    result = json.loads(out)
    codes = result.get("statusCodeDistribution", {})
    errors = dict(result.get("errorDistribution", {}))
    return dict(requests=sum(codes.values()), rps=round(result["summary"]["requestsPerSec"]),
                p99_ms=round(result["latencyPercentiles"]["p99"] * 1e3, 2),
                non_200=sum(n for code, n in codes.items() if code != "200"),
                # oha abandons the requests still in flight when `-z` ends;
                # those are the client's, not failures.
                cut_at_deadline=errors.pop("aborted due to deadline", 0),
                errors=errors)


def descendants(root):
    table = lh.process_table()
    children = {}
    for pid, (parent, _) in table.items():
        children.setdefault(parent, []).append(pid)
    found, pending = [], list(children.get(root, []))
    while pending:
        pid = pending.pop()
        found.append(pid)
        pending.extend(children.get(pid, []))
    return found


def status_field(pid, name):
    with open(f"/proc/{pid}/status") as handle:
        for line in handle:
            if line.startswith(name + ":"):
                return int(line.split()[1])
    return 0


def ready():
    with urllib.request.urlopen("http://127.0.0.1:9090/ready", timeout=5) as response:
        return response.status


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--minutes", type=float, required=True)
    parser.add_argument("--cycle", type=int, default=60, help="seconds of load per cycle")
    parser.add_argument("--reload-every", type=int, default=5)
    parser.add_argument("--php", default=os.path.join(REPO, "php/8.5/php"))
    parser.add_argument("--oha", default="oha")
    parser.add_argument("--bin", default=os.path.join(REPO, "target/release/hamster-wheel"))
    parser.add_argument("--full", action="store_true",
                        help="add the production sections: file logs with rotation, request "
                             "ids, compression and headers, prefork, PHP-FPM over a Unix socket")
    parser.add_argument("--php-fpm", default="/usr/sbin/php-fpm8.3")
    args = parser.parse_args()

    with tempfile.TemporaryDirectory() as directory:
        cert, key = tl.certificate(directory)
        fpm = None
        full = None
        if args.full:
            fpm, fpm_socket = start_fpm(directory, args.php_fpm)
            full = full_stack(directory, fpm_socket)
        path = config(directory, cert, key, os.path.realpath(args.php), full)
        log = open(os.path.join(directory, "server.log"), "w")
        server = subprocess.Popen([args.bin, "--config", path], stdout=log, stderr=log)
        totals = dict(cycles=0, requests=0, non_200=0, errors=0, reloads=0)
        samples = []
        try:
            for port in (8080, 8443, 9090):
                lh.wait_for_port(port)
            if args.full:
                encodings = content_encodings()
                print(json.dumps(dict(content_encoding=encodings)), flush=True)
            deadline = time.time() + args.minutes * 60
            cycle = 0
            while time.time() < deadline:
                cycle += 1
                # With --full the h1 static client asks for compression and the
                # h2 one does not, so both paths stay under load.
                clients = {
                    "h1_static": oha(args.oha, STATIC_URL if args.full else "http://127.0.0.1:8080/",
                                     args.cycle, 16,
                                     encoding="gzip, br, zstd" if args.full else None),
                    "h1_churn": oha(args.oha, "http://127.0.0.1:8080/", args.cycle, 4,
                                    keepalive=False),
                    "h2_static": oha(args.oha, "https://localhost:8443/", args.cycle, 2, 8),
                    "worker": oha(args.oha, "http://127.0.0.1:8080/hello", args.cycle, 8),
                }
                if args.full:
                    clients["fpm"] = oha(args.oha, "http://127.0.0.1:8080/fpm/", args.cycle, 4)
                results = {name: summarize(process) for name, process in clients.items()}
                if server.poll() is not None:
                    raise SystemExit(f"server exited with {server.returncode} in cycle {cycle}")
                reloaded = cycle % args.reload_every == 0
                if reloaded:
                    server.send_signal(signal.SIGUSR1)
                    server.send_signal(signal.SIGHUP)
                    totals["reloads"] += 1
                time.sleep(1)
                workers = descendants(server.pid)
                sample = dict(
                    cycle=cycle, minute=round((time.time() - (deadline - args.minutes * 60)) / 60, 1),
                    main_rss_kib=lh.rss_kib(server.pid),
                    main_fds=len(os.listdir(f"/proc/{server.pid}/fd")),
                    main_threads=status_field(server.pid, "Threads"),
                    workers=len(workers),
                    worker_rss_kib=sum(lh.rss_kib(pid) for pid in workers),
                    ready=ready(), reloaded=reloaded, clients=results)
                samples.append(sample)
                print(json.dumps(sample), flush=True)
                totals["cycles"] = cycle
                for result in results.values():
                    totals["requests"] += result["requests"]
                    totals["non_200"] += result["non_200"]
                    totals["errors"] += sum(result["errors"].values())
        finally:
            server.send_signal(signal.SIGTERM)
            try:
                code = server.wait(60)
            except subprocess.TimeoutExpired:
                server.kill()
                code = "killed after 60 s"
            log.close()
            if fpm is not None:
                fpm.terminate()
                fpm.wait(30)
            log_files = [os.path.join(directory, "server.log")]
            if args.full:
                logs = os.path.join(directory, "logs")
                log_files += [os.path.join(logs, name) for name in sorted(os.listdir(logs))
                              if name.startswith("server.log")]
                archives = sorted(os.listdir(logs))
            log_lines = []
            for name in log_files:
                with open(name) as handle:
                    log_lines += handle.read().splitlines()
        rss = [s["main_rss_kib"] for s in samples]
        fds = [s["main_fds"] for s in samples]
        threads = [s["main_threads"] for s in samples]
        print(json.dumps(dict(
            summary=True, **totals, exit=code,
            main_rss_kib=dict(first=rss[0], min=min(rss), max=max(rss), last=rss[-1]),
            main_fds=dict(first=fds[0], min=min(fds), max=max(fds), last=fds[-1]),
            main_threads=dict(min=min(threads), max=max(threads)),
            workers=sorted({s["workers"] for s in samples}),
            server_log_lines=len(log_lines),
            server_log_kinds={kind: sum(kind in line for line in log_lines) for kind in (
                "failed to serve connection", "reload", "certificate", "worker")},
            server_log_tail=log_lines[-5:],
            log_files=archives if args.full else None)), flush=True)


if __name__ == "__main__":
    main()
