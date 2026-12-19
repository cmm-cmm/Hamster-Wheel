#!/usr/bin/env python3
"""HTTPS on Linux by protocol: Hamster against FrankenPHP over HTTP/1.1, HTTP/2
and HTTP/3, same files, same certificate, interleaved.

Both servers serve static files over TLS from one throwaway certificate:
Hamster with `server.tls.http3 = true`, FrankenPHP (Caddy) with
`protocols h1 h2 h3`. Each cell runs H F F H H F, a fresh server per run, and
records requests per second, latency, server CPU per request and RSS at the
end of the run, measured as linux_http.py measures them. oha must be built
with HTTP/3 (`cargo install oha --features http3`).

  benchmarks/http3_linux.py --frankenphp PATH --oha PATH [--seconds N]
      [--protocols 1.1,2,3] [--concurrency 16,64] [--out FILE]

Build release first. Port 8443 (TCP and UDP) must be free.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import linux_http as lh  # noqa: E402

REPO = lh.REPO
HAMSTER = f"{REPO}/target/release/hamster-wheel"
PORT = 8443
TICK = os.sysconf("SC_CLK_TCK")
FILES = {"/small.txt": 22, "/page.bin": 100 * 1024}


def write_site(directory):
    www = os.path.join(directory, "www")
    os.makedirs(www)
    with open(os.path.join(www, "small.txt"), "wb") as handle:
        handle.write(b"Hello from Hamster h3\n" + b"!")
    with open(os.path.join(www, "page.bin"), "wb") as handle:
        handle.write(os.urandom(FILES["/page.bin"]))
    cert, key = os.path.join(directory, "cert.pem"), os.path.join(directory, "key.pem")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", key, "-out", cert,
                    "-days", "2", "-subj", "/CN=localhost",
                    "-addext", "subjectAltName=DNS:localhost"],
                   check=True, capture_output=True)
    hamster = os.path.join(directory, "hamster.toml")
    with open(hamster, "w") as handle:
        handle.write(f"""[server]
max_connections = 4096

[server.tls]
listen = "127.0.0.1:{PORT}"
http3 = true

[[server.tls.certificates]]
cert = "{cert}"
key = "{key}"
names = ["localhost"]
default = true

[[hosts]]
name = "localhost"

[[hosts.locations]]
path = "/"
handler = "static"
root = "{www}"
""")
    caddy = os.path.join(directory, "Caddyfile")
    with open(caddy, "w") as handle:
        handle.write(f"""{{
	admin off
	auto_https disable_redirects
	skip_install_trust
	servers {{
		protocols h1 h2 h3
	}}
}}

https://localhost:{PORT} {{
	tls {cert} {key}
	root * {www}
	file_server
}}
""")
    return hamster, caddy


def oha(binary, protocol, path, seconds, concurrency):
    command = [binary, "--no-tui", "--output-format", "json", "--insecure",
               "-z", f"{seconds}s", "-c", str(concurrency), "--http-version", protocol,
               f"https://localhost:{PORT}{path}"]
    return json.loads(subprocess.run(command, check=True, capture_output=True,
                                     text=True).stdout)


def wait_ready(binary, protocol):
    deadline = time.time() + 15
    while time.time() < deadline:
        try:
            result = oha(binary, protocol, "/small.txt", 1, 1)
            if result["statusCodeDistribution"].get("200"):
                return
        except (subprocess.CalledProcessError, json.JSONDecodeError):
            pass
        time.sleep(0.2)
    raise SystemExit("server never answered")


def run(args, server, command, protocol, path, concurrency):
    process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_ready(args.oha, protocol)
        time.sleep(0.3)
        before = lh.cpu_ticks(process.pid)
        result = oha(args.oha, protocol, path, args.seconds, concurrency)
        after = lh.cpu_ticks(process.pid)
        cpu = sum(v - before.get(p, 0) for p, v in after.items()) / TICK
        total = sum(result["statusCodeDistribution"].values())
        percentiles = result["latencyPercentiles"]
        return dict(server=server, protocol=protocol, path=path, concurrency=concurrency,
                    rps=result["summary"]["requestsPerSec"],
                    p50=percentiles["p50"] * 1e3, p99=percentiles["p99"] * 1e3,
                    cpu_us=cpu * 1e6 / max(total, 1),
                    rss_mib=lh.rss_kib(process.pid) / 1024,
                    unexpected=total - result["statusCodeDistribution"].get("200", 0),
                    errors=sum(result.get("errorDistribution", {}).values()))
    finally:
        process.terminate()
        process.wait(10)
        time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--frankenphp", required=True)
    parser.add_argument("--oha", required=True)
    parser.add_argument("--seconds", type=int, default=8)
    parser.add_argument("--protocols", default="1.1,2,3")
    parser.add_argument("--concurrency", default="16,64")
    parser.add_argument("--paths", default=",".join(FILES))
    parser.add_argument("--out")
    args = parser.parse_args()
    directory = tempfile.mkdtemp(prefix="hamster-h3-bench-")
    out = open(args.out, "a") if args.out else None
    try:
        hamster, caddy = write_site(directory)
        commands = {"hamster": [HAMSTER, "--config", hamster],
                    "frankenphp": [args.frankenphp, "run", "--config", caddy]}
        for path in args.paths.split(","):
            for protocol in args.protocols.split(","):
                for concurrency in [int(c) for c in args.concurrency.split(",")]:
                    rows = []
                    for server in ["hamster", "frankenphp", "frankenphp", "hamster",
                                   "hamster", "frankenphp"]:
                        row = run(args, server, commands[server], protocol, path, concurrency)
                        rows.append(row)
                        if out:
                            out.write(json.dumps(row) + "\n")
                            out.flush()
                    median = {}
                    for server in ["hamster", "frankenphp"]:
                        values = sorted(r["rps"] for r in rows if r["server"] == server)
                        median[server] = values[1]
                    cpu = {s: sorted(r["cpu_us"] for r in rows if r["server"] == s)[1]
                           for s in median}
                    print(f"{path:12} HTTP/{protocol:3} c{concurrency:<3} "
                          f"H {median['hamster']:9.0f} F {median['frankenphp']:9.0f} "
                          f"H/F {median['hamster'] / median['frankenphp']:5.2f}x  "
                          f"cpu/req H {cpu['hamster']:6.1f} us F {cpu['frankenphp']:6.1f} us",
                          flush=True)
    finally:
        shutil.rmtree(directory, ignore_errors=True)
        if out:
            out.close()


if __name__ == "__main__":
    main()
