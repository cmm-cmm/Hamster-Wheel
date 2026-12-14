#!/usr/bin/env python3
"""TLS handshakes per second, full and resumed: Hamster against FrankenPHP.

oha keeps its connections open (tls_linux.py) or, with --disable-keepalive,
never resumes a session, so neither shows what a handshake costs. Here every
request is a new TCP and TLS connection: `GET /` on the 22-byte static page
with `Connection: close`. The client is Python's `ssl` (OpenSSL), the same for
both servers, in CLIENTS processes for SECONDS each run.

  full     every connection does a full handshake
  resumed  each client process offers the session of its previous connection

Arms: Hamster with the default session cache, Hamster with
`session_cache = 0` (resumption off), Hamster with `session_tickets = true`,
and FrankenPHP (Caddy, whose defaults include session tickets). Each cell runs
the arms three times in the order of tls_linux.py, a fresh server per run, and
records connections per second, the share the server resumed, and the
server's CPU per connection (whole process tree, from /proc), which does not
depend on how fast the Python client is.

  benchmarks/tls_handshake_linux.py --frankenphp PATH [--bin HAMSTER]
      [--seconds 10] [--clients 4] [--version 1.3|1.2]

Build release first. Port 8443 must be free. Prints one JSON line per arm per
cell.
"""
import argparse
import json
import multiprocessing
import os
import socket
import ssl
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import frankenphp_linux as fl  # noqa: E402
import linux_http as lh  # noqa: E402
import tls_linux as tl  # noqa: E402

REPO = lh.REPO
PORT = 8443
REQUEST = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"


def hamster_config(directory, name, cert, key, extra):
    return fl.write(os.path.join(directory, f"{name}.toml"), (
        f'[server]\n[server.tls]\nlisten = "127.0.0.1:{PORT}"\n{extra}\n'
        f'[[server.tls.certificates]]\ncert = "{cert}"\nkey = "{key}"\n'
        'names = ["localhost"]\ndefault = true\n'
        '[[hosts]]\nname = "localhost"\n[[hosts.locations]]\npath = "/"\n'
        f'handler = "static"\nroot = "{REPO}/public"\n'))


def caddy_config(directory, cert, key):
    return fl.write(os.path.join(directory, "static.Caddyfile"), (
        "{\n\tadmin off\n\tauto_https off\n}\n"
        f"https://localhost:{PORT} {{\n\ttls {cert} {key}\n"
        f"\troot * {REPO}/public\n\tfile_server\n}}\n"))


def client(args):
    """One client process: connections until the deadline. Returns
    (connections, resumed, failures)."""
    deadline, resume, version = args
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    context.minimum_version = context.maximum_version = version
    session = None
    done = resumed = failed = 0
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", PORT)) as raw:
                raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                with context.wrap_socket(raw, server_hostname="localhost",
                                         session=session if resume else None) as tls:
                    tls.sendall(REQUEST)
                    reply = b""
                    while True:
                        chunk = tls.recv(4096)
                        if not chunk:
                            break
                        reply += chunk
                    if not reply.startswith(b"HTTP/1.1 200"):
                        failed += 1
                        continue
                    done += 1
                    resumed += tls.session_reused
                    # A TLS 1.3 ticket arrives after the handshake; by now the
                    # whole response has been read, so the session holds it.
                    session = tls.session
        except (OSError, ssl.SSLError):
            failed += 1
    return done, resumed, failed


def measure(command, seconds, clients, resume, version):
    server = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        lh.wait_for_port(PORT)
        time.sleep(0.5)
        with multiprocessing.Pool(clients) as pool:
            pool.map(client, [(time.time() + 1, resume, version)] * clients)  # warm-up
            before = lh.cpu_ticks(server.pid)
            start = time.time()
            results = pool.map(client, [(start + seconds, resume, version)] * clients)
            elapsed = time.time() - start
            after = lh.cpu_ticks(server.pid)
        cpu = sum(v - before.get(p, 0) for p, v in after.items()) / lh.TICK
        done = sum(r[0] for r in results)
        return dict(cps=done / elapsed, resumed=sum(r[1] for r in results) / max(done, 1),
                    cpu_us=cpu * 1e6 / max(done, 1), failed=sum(r[2] for r in results),
                    rss_mib=sum(lh.rss_kib(p) for p in after) / 1024)
    finally:
        server.terminate()
        server.wait(15)
        time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--frankenphp", required=True)
    parser.add_argument("--bin", default=f"{REPO}/target/release/hamster-wheel")
    parser.add_argument("--seconds", type=float, default=10)
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--version", choices=["1.3", "1.2"], default="1.3")
    args = parser.parse_args()
    version = ssl.TLSVersion.TLSv1_3 if args.version == "1.3" else ssl.TLSVersion.TLSv1_2
    with tempfile.TemporaryDirectory(prefix="hamster-handshake-") as directory:
        cert, key = tl.certificate(directory)
        arms = {
            "hamster": [args.bin, "--config", hamster_config(directory, "hamster", cert, key, "")],
            "hamster_no_resumption": [args.bin, "--config",
                                      hamster_config(directory, "no-resumption", cert, key,
                                                     "session_cache = 0")],
            "hamster_tickets": [args.bin, "--config", hamster_config(
                directory, "tickets", cert, key, "session_cache = 0\nsession_tickets = true")],
            "frankenphp": [os.path.abspath(args.frankenphp), "run", "--config",
                           caddy_config(directory, cert, key)],
        }
        for mode in ("full", "resumed"):
            rows = {arm: [] for arm in arms}
            order = list(arms) + list(reversed(arms)) + list(arms)
            for arm in order:
                rows[arm].append(measure(arms[arm], args.seconds, args.clients,
                                         mode == "resumed", version))
            for arm, runs in rows.items():
                runs.sort(key=lambda r: r["cps"])
                median = runs[len(runs) // 2]
                print(json.dumps(dict(
                    cell=f"handshake {mode} TLS {args.version} C{args.clients}", server=arm,
                    cps=[round(r["cps"]) for r in runs],
                    resumed=round(median["resumed"], 3), cpu_us=round(median["cpu_us"], 1),
                    rss_mib=round(median["rss_mib"], 1),
                    failed=sum(r["failed"] for r in runs))), flush=True)


if __name__ == "__main__":
    main()
