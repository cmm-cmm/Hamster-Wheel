#!/usr/bin/env python3
"""Hamster against FrankenPHP over HTTPS, HTTP/1.1 and HTTP/2, on one Linux host.

Same method as frankenphp_linux.py: each cell runs both servers three times in
the order H F F H H F, a fresh server per run, a warm-up, then one oha run
whose CPU (whole process tree, from /proc) and RSS are recorded. Both servers
use one self-signed P-256 certificate written to a temporary directory, and
oha keeps its connections open, so the cells measure request handling over
TLS, not handshakes. FrankenPHP also offers HTTP/3 over UDP; oha does not use
it here.

  benchmarks/tls_linux.py --frankenphp PATH [--oha PATH] [--bin HAMSTER]

Build release first. Port 8443 must be free. Prints one JSON line per server
per cell.
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import frankenphp_linux as fl  # noqa: E402
import linux_http as lh  # noqa: E402

REPO = lh.REPO
PORT = 8443
URL = f"https://localhost:{PORT}"

# cell, Hamster config, FrankenPHP config, path, requests, connections,
# streams per connection (0 = HTTP/1.1)
PLAN = [
    ("static 22 B h1 C1", "static", "static", "/", 50000, 1, 0),
    ("static 22 B h1 C32", "static", "static", "/", 200000, 32, 0),
    ("static 22 B h2 1x1", "static", "static", "/", 50000, 1, 1),
    ("static 22 B h2 4x8", "static", "static", "/", 200000, 4, 8),
    ("static 22 B h2 1x32", "static", "static", "/", 200000, 1, 32),
    ("worker hello W4 h2 4x8", "worker", "worker", "/hello", 50000, 4, 8),
]


def certificate(directory):
    cert = os.path.join(directory, "cert.pem")
    key = os.path.join(directory, "key.pem")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", key, "-out", cert,
                    "-days", "2", "-subj", "/CN=localhost", "-addext",
                    "subjectAltName=DNS:localhost"], check=True, capture_output=True)
    return cert, key


def hamster_configs(directory, cert, key):
    tls = (f'[server]\n[server.tls]\nlisten = "127.0.0.1:{PORT}"\nhttp2 = true\n'
           f'[[server.tls.certificates]]\ncert = "{cert}"\nkey = "{key}"\n'
           'names = ["localhost"]\ndefault = true\n'
           '[[hosts]]\nname = "localhost"\n[[hosts.locations]]\npath = "/"\n')
    files = {
        "static": tls + f'handler = "static"\nroot = "{REPO}/public"\n',
        "worker": tls + 'handler = "php_worker"\n[hosts.locations.php]\n'
        f'executable = "{REPO}/php/8.5/php"\n'
        f'script = "{REPO}/fixtures/php-worker/worker.php"\nworkers = 4\nqueue_capacity = 64\n',
    }
    return {name: fl.write(os.path.join(directory, f"{name}.toml"), text)
            for name, text in files.items()}


def frankenphp_configs(directory, cert, key):
    worker_root = os.path.join(directory, "worker")
    os.makedirs(worker_root)
    fl.write(os.path.join(worker_root, "index.php"), fl.WORKER)
    site = f"https://localhost:{PORT}"
    tls = f"\ttls {cert} {key}\n"

    def caddyfile(global_block, site_block):
        return f"{{\n\tadmin off\n\tauto_https off\n{global_block}}}\n{site} {{\n{tls}{site_block}}}\n"

    files = {
        "static": caddyfile("", f"\troot * {REPO}/public\n\tfile_server\n"),
        "worker": caddyfile(
            "\tfrankenphp {\n\t\tnum_threads 5\n\t\tworker {\n"
            f"\t\t\tfile {worker_root}/index.php\n\t\t\tnum 4\n\t\t}}\n\t}}\n",
            f"\troot * {worker_root}\n\tphp_server\n"),
    }
    return {name: fl.write(os.path.join(directory, f"{name}.Caddyfile"), text)
            for name, text in files.items()}


def load(oha, path, requests, connections, streams):
    command = [oha, "--no-tui", "--output-format", "json", "--insecure", "-n", str(requests),
               "-c", str(connections)]
    if streams:
        command += ["--http2", "-p", str(streams)]
    command.append(f"{URL}{path}")
    return json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)


def measure(oha, command, path, requests, connections, streams):
    server = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        lh.wait_for_port(PORT)
        time.sleep(0.5)
        load(oha, path, 1000, min(connections, 8), streams)
        time.sleep(0.3)
        before = lh.cpu_ticks(server.pid)
        result = load(oha, path, requests, connections, streams)
        after = lh.cpu_ticks(server.pid)
        cpu = sum(v - before.get(p, 0) for p, v in after.items()) / lh.TICK
        rss = sum(lh.rss_kib(p) for p in after)
        percentiles = result["latencyPercentiles"]
        return dict(rps=result["summary"]["requestsPerSec"], p50=percentiles["p50"] * 1e3,
                    p99=percentiles["p99"] * 1e3, cpu_us=cpu * 1e6 / requests,
                    rss_mib=rss / 1024,
                    unexpected=requests - result["statusCodeDistribution"].get("200", 0),
                    errors=sum(result.get("errorDistribution", {}).values()))
    finally:
        server.terminate()
        server.wait(15)
        time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--frankenphp", required=True)
    parser.add_argument("--oha", default="oha")
    parser.add_argument("--bin", default=f"{REPO}/target/release/hamster-wheel")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="hamster-tls-") as directory:
        cert, key = certificate(directory)
        hamster = hamster_configs(directory, cert, key)
        caddy = frankenphp_configs(directory, cert, key)
        for cell, ham, fr, path, requests, connections, streams in PLAN:
            arms = {"hamster": [args.bin, "--config", hamster[ham]],
                    "frankenphp": [os.path.abspath(args.frankenphp), "run", "--config", caddy[fr]]}
            rows = {arm: [] for arm in arms}
            for arm in ("hamster", "frankenphp", "frankenphp", "hamster", "hamster", "frankenphp"):
                rows[arm].append(measure(args.oha, arms[arm], path, requests, connections,
                                         streams))
            for arm, runs in rows.items():
                runs.sort(key=lambda r: r["rps"])
                median = runs[len(runs) // 2]
                print(json.dumps(dict(
                    cell=cell, server=arm, requests=requests, connections=connections,
                    streams=streams, rps=[round(r["rps"]) for r in runs],
                    **{k: median[k] for k in ("p50", "p99", "cpu_us", "rss_mib")},
                    unexpected=sum(r["unexpected"] for r in runs),
                    errors=sum(r["errors"] for r in runs))), flush=True)


if __name__ == "__main__":
    main()
