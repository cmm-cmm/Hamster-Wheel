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

With `--proxy` the server also proxies `/app/` to two upstream groups members,
each a separate Hamster static server on 127.0.0.1:8091 and 8092, with an
active health check on `/health`; a sixth client (8 connections) runs on it.
Every `--origin-restart-every` cycles the second origin is killed (SIGKILL)
half-way through the cycle and started again, so failover, the health check
taking it out and bringing it back, and pooled connections to a dead origin
are all exercised. Requests in flight on the killed origin may fail; the
proxy client's non-200 responses and errors are counted apart, per cycle,
together with whether that cycle killed the origin.

With `--http3` the TLS listener also serves HTTP/3 (`server.tls.http3`) and a
client (4 connections) runs on it over QUIC; `--oha` must then name an oha
built with `--features http3`.

With `--stream` two more PHP pools take the paths the worker protocol's
shared memory serves: `/stream` (2 workers, 4 connections) sends 1 MiB in 16
pieces of 64 KiB through the stream ring, and `/echo` (2 workers, 4
connections) takes a 256 KiB POST and sends it back, a body over the inline
limit each way.

  benchmarks/soak_linux.py --minutes 60 [--cycle 60] [--php PATH] [--bin HAMSTER] [--full] [--proxy] [--http3] [--stream]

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


ORIGIN_PORTS = (8091, 8092)


def origin_site(directory):
    """The two origins' document root: `/app/index.html` for the proxy client
    and `/health` for the health check."""
    root = os.path.join(directory, "origin")
    os.makedirs(os.path.join(root, "app"), exist_ok=True)
    fl.write(os.path.join(root, "app", "index.html"), "<!doctype html><p>origin</p>\n")
    fl.write(os.path.join(root, "health"), "ok\n")
    return root


def start_origin(directory, binary, root, port):
    path = fl.write(os.path.join(directory, f"origin_{port}.toml"), f"""[server]
listen = "127.0.0.1:{port}"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "{root}"
""")
    process = subprocess.Popen([binary, "--config", path], stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
    lh.wait_for_port(port)
    return process


def proxy_location():
    upstreams = ", ".join(f'"http://127.0.0.1:{port}"' for port in ORIGIN_PORTS)
    return f"""
[[hosts.locations]]
path = "/app"
handler = "proxy"

[hosts.locations.proxy]
upstreams = [{upstreams}]
fail_timeout = 2

[hosts.locations.proxy.health_check]
path = "/health"
interval = 1
timeout = 1
fails = 2
passes = 2
"""


def proxy_counters():
    """The proxy's failover, connect-failure, health-check-failure and down
    counters from the admin metrics, summed over both members."""
    with urllib.request.urlopen("http://127.0.0.1:9090/metrics", timeout=5) as response:
        text = response.read().decode()
    wanted = ("hamster_proxy_failovers_total", "hamster_proxy_connect_failures_total",
              "hamster_proxy_upstream_failures_total", "hamster_proxy_safe_retries_total",
              "hamster_proxy_health_check_failures_total", "hamster_proxy_upstream_down",
              "hamster_proxy_upstream_unhealthy", "hamster_proxy_idle_connections")
    counters = dict.fromkeys(wanted, 0)
    for line in text.splitlines():
        name = line.split("{", 1)[0].split(" ", 1)[0]
        if name in counters and not line.startswith("#"):
            counters[name] += int(float(line.rsplit(" ", 1)[1]))
    return counters


def stream_locations(php):
    """The `--stream` pools: the stream ring and large bodies both ways."""
    return "".join(f"""
[[hosts.locations]]
path = "{path}"
handler = "php_worker"

[hosts.locations.php]
executable = "{php}"
script = "{REPO}/fixtures/php-worker/worker.php"
workers = 2
queue_capacity = 64
""" for path in ("/stream", "/echo"))


def config(directory, cert, key, php, full=None, proxy=False, http3=False, stream=False):
    server_extra, locations_extra, static_extra = full or ("", "", "")
    if proxy:
        locations_extra += proxy_location()
    if stream:
        locations_extra += stream_locations(php)
    prefork = "prefork = true\n" if full else ""
    text = f"""[server]
listen = "127.0.0.1:8080"

[server.admin]
listen = "127.0.0.1:9090"

[server.tls]
listen = "127.0.0.1:8443"
http2 = true
http3 = {"true" if http3 else "false"}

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


def oha(binary, url, seconds, connections, streams=0, keepalive=True, encoding=None,
        http3=False, body_file=None):
    command = [binary, "--no-tui", "--output-format", "json", "-z", f"{seconds}s",
               "-c", str(connections)]
    if body_file:
        command += ["-m", "POST", "-D", body_file]
    if encoding:
        command += ["-H", f"Accept-Encoding: {encoding}"]
    if url.startswith("https"):
        command.append("--insecure")
    if streams:
        command += ["--http2", "-p", str(streams)]
    if http3:
        command += ["--http-version", "3"]
    if not keepalive:
        command.append("--disable-keepalive")
    if url.startswith("http://"):
        command += ["-H", "Host: localhost"]
    command.append(url)
    return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)


def summarize(process, success="200"):
    """One client's cycle; `non_200` counts answers other than `success`
    (201 for `/echo`, which answers a POST with 201 Created)."""
    out, _ = process.communicate()
    result = json.loads(out)
    codes = result.get("statusCodeDistribution", {})
    errors = dict(result.get("errorDistribution", {}))
    return dict(requests=sum(codes.values()), rps=round(result["summary"]["requestsPerSec"]),
                p99_ms=round(result["latencyPercentiles"]["p99"] * 1e3, 2),
                non_200=sum(n for code, n in codes.items() if code != success),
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
    parser.add_argument("--proxy", action="store_true",
                        help="add a proxy location over two Hamster origins with a health "
                             "check, and kill and restart one origin now and then")
    parser.add_argument("--origin-restart-every", type=int, default=3)
    parser.add_argument("--stream", action="store_true",
                        help="add the stream ring and 256 KiB echo pools and clients")
    parser.add_argument("--http3", action="store_true",
                        help="serve HTTP/3 on the TLS listener and add an HTTP/3 client")
    args = parser.parse_args()

    with tempfile.TemporaryDirectory() as directory:
        cert, key = tl.certificate(directory)
        fpm = None
        full = None
        if args.full:
            fpm, fpm_socket = start_fpm(directory, args.php_fpm)
            full = full_stack(directory, fpm_socket)
        origins = {}
        if args.proxy:
            origin_root = origin_site(directory)
            for port in ORIGIN_PORTS:
                origins[port] = start_origin(directory, args.bin, origin_root, port)
        path = config(directory, cert, key, os.path.realpath(args.php), full, args.proxy,
                      args.http3, args.stream)
        echo_body = os.path.join(directory, "echo.body")
        with open(echo_body, "wb") as handle:
            handle.write(b"0123456789abcdef" * (256 * 1024 // 16))
        log = open(os.path.join(directory, "server.log"), "w")
        server = subprocess.Popen([args.bin, "--config", path], stdout=log, stderr=log)
        totals = dict(cycles=0, requests=0, non_200=0, errors=0, reloads=0)
        if args.proxy:
            totals.update(proxy_requests=0, proxy_non_200=0, proxy_errors=0,
                          proxy_non_200_in_kill_cycles=0, origin_kills=0)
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
                if args.http3:
                    clients["h3_static"] = oha(args.oha, "https://localhost:8443/", args.cycle,
                                               4, http3=True)
                if args.full:
                    clients["fpm"] = oha(args.oha, "http://127.0.0.1:8080/fpm/", args.cycle, 4)
                if args.stream:
                    clients["stream"] = oha(
                        args.oha, "http://127.0.0.1:8080/stream?chunks=16&bytes=65536",
                        args.cycle, 4)
                    clients["echo"] = oha(args.oha, "http://127.0.0.1:8080/echo", args.cycle, 4,
                                          body_file=echo_body)
                kill_origin = args.proxy and cycle % args.origin_restart_every == 0
                if args.proxy:
                    clients["proxy"] = oha(args.oha, "http://127.0.0.1:8080/app/index.html",
                                           args.cycle, 8)
                if kill_origin:
                    # Half-way through the cycle, so load is on both members.
                    time.sleep(args.cycle / 2)
                    victim = origins[ORIGIN_PORTS[1]]
                    victim.kill()
                    victim.wait(10)
                    totals["origin_kills"] += 1
                    time.sleep(min(5, args.cycle / 4))
                    origins[ORIGIN_PORTS[1]] = start_origin(directory, args.bin, origin_root,
                                                            ORIGIN_PORTS[1])
                results = {name: summarize(process, "201" if name == "echo" else "200")
                           for name, process in clients.items()}
                proxy_result = results.pop("proxy", None)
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
                if proxy_result is not None:
                    proxy_result["origin_killed"] = kill_origin
                    sample["proxy"] = proxy_result
                    sample["proxy_counters"] = proxy_counters()
                    totals["proxy_requests"] += proxy_result["requests"]
                    totals["proxy_non_200"] += proxy_result["non_200"]
                    totals["proxy_errors"] += sum(proxy_result["errors"].values())
                    if kill_origin:
                        totals["proxy_non_200_in_kill_cycles"] += proxy_result["non_200"]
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
            for origin in origins.values():
                origin.terminate()
                origin.wait(30)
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
