#!/usr/bin/env python3
"""Drives one Hamster process past each of its limits and checks how it fails.

  benchmarks/overload_linux.py [--oha PATH] [--bin PATH] [--seconds N]

Each phase starts a fresh server, sends more than it is configured to take
for --seconds (default 15), then checks three things:

* the only answers are the success status and the limit's own 503, with no
  connection errors, resets or other statuses;
* right after the overload, ordinary traffic is served at once (2,000
  requests, all successes);
* the server's RSS, descriptors and threads after the recovery traffic, next
  to before the overload.

Phases:

  php_queue    a PHP pool of 2 workers with queue_capacity = 8, every request
               taking 50 ms in PHP, at 64 connections: most requests find the
               queue full and get 503 at once.
  body_budget  max_body_memory = 4 MiB, 32 connections each posting 1 MiB to
               a PHP worker that echoes it: bodies past the budget get 503.
  connections  max_connections = 64, 512 clients each opening a new
               connection per request for a static file: connections past
               the limit wait in the kernel's backlog until a slot frees, so
               every request still gets 200, later. (With keep-alive, the 64
               admitted connections would keep their slots for the whole run
               and the rest would wait it out: the limit's purpose.)
  slow_php     request_timeout = 1 s on a pool of 2 workers, every request
               taking 3 s in PHP, at 8 connections: a request gets 504 when
               its time is up and its worker is killed and replaced; while
               no worker is live, requests get 503 at once rather than wait.
               At least one 504 is required.

One JSON line per phase. Exit status 1 if any phase failed a check. Build
release first; port 8080 must be free.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import linux_http as lh  # noqa: E402

REPO = lh.REPO
HEAD = ('[server]\nlisten = "127.0.0.1:8080"\n{server}[[hosts]]\nname = "localhost"\n'
        'aliases = ["127.0.0.1"]\n[[hosts.locations]]\npath = "/"\n')
PHP = ('handler = "php_worker"\n[hosts.locations.php]\nexecutable = "{php}"\n'
       f'script = "{REPO}/fixtures/php-worker/worker.php"\n')
MIB = 1024 * 1024

# name, server settings, location, overload (path, connections, method, body),
# statuses the overload may get, recovery (path, expected status), statuses
# it must get, extra oha options
PHASES = {
    "php_queue": ("", PHP + "workers = 2\nqueue_capacity = 8\n",
                  ("/delay?ms=50", 64, "GET", None), {200, 503}, ("/hello", 200), {503}, ()),
    "body_budget": ("max_body_memory = 4194304\n", PHP + "workers = 4\nqueue_capacity = 64\n",
                    ("/echo", 32, "POST", ("file", MIB)), {201, 503}, ("/hello", 200), {503},
                    ()),
    "connections": ("max_connections = 64\n",
                    f'handler = "static"\nroot = "{REPO}/public"\n',
                    ("/", 512, "GET", None), {200}, ("/", 200), {200}, ("--disable-keepalive",)),
    "slow_php": ("", PHP + "workers = 2\nqueue_capacity = 64\nrequest_timeout = 1\n",
                 ("/delay?ms=3000", 8, "GET", None), {503, 504}, ("/hello", 200), {504}, ()),
}


def oha(binary, path, connections, seconds=None, requests=None, method="GET", body=None,
        options=()):
    command = [binary, "--no-tui", "--output-format", "json", "-c", str(connections),
               "-m", method, "-t", "30s", *options]
    command += ["-z", f"{seconds}s"] if seconds else ["-n", str(requests)]
    if isinstance(body, tuple):
        command += ["-D", body[1]]
    command.append(f"http://127.0.0.1:8080{path}")
    return json.loads(subprocess.run(command, check=True, capture_output=True, text=True).stdout)


def sample(pid):
    """The server process's own RSS, descriptors and threads, and how many
    processes it has (PHP workers)."""
    with open(f"/proc/{pid}/status") as handle:
        threads = next(int(line.split()[1]) for line in handle if line.startswith("Threads:"))
    children = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True,
                              text=True).stdout.split()
    return {"rss_kib": lh.rss_kib(pid), "fds": len(os.listdir(f"/proc/{pid}/fd")),
            "threads": threads, "workers": len(children)}


def run_phase(args, directory, name):
    (server, location, (path, connections, method, body), allowed, (recovery, ok), required,
     options) = PHASES[name]
    config = os.path.join(directory, f"{name}.toml")
    with open(config, "w") as handle:
        handle.write(HEAD.format(server=server) + location.format(php=args.php))
    if isinstance(body, tuple):
        body_path = os.path.join(directory, "body.bin")
        with open(body_path, "wb") as handle:
            handle.write(b"x" * body[1])
        body = ("file", body_path)
    process = subprocess.Popen([args.bin, "--config", config], stdout=subprocess.DEVNULL,
                               stderr=subprocess.PIPE, text=True)
    try:
        lh.wait_for_port(8080)
        oha(args.oha, recovery, 4, requests=200)  # warm up
        before = sample(process.pid)
        started = time.time()
        loaded = oha(args.oha, path, connections, seconds=args.seconds, method=method, body=body,
                     options=options)
        statuses = {int(k): v for k, v in loaded["statusCodeDistribution"].items()}
        errors = loaded.get("errorDistribution", {})
        recovered_at = time.time()
        recovery_run = oha(args.oha, recovery, 4, requests=2000)
        recovery_seconds = time.time() - recovered_at
        after = sample(process.pid)
        recovery_ok = recovery_run["statusCodeDistribution"].get(str(ok), 0)
        alive = process.poll() is None
        failures = []
        if set(statuses) - allowed:
            failures.append(f"statuses {sorted(set(statuses) - allowed)} outside {sorted(allowed)}")
        if not required <= set(statuses):
            failures.append(f"no {sorted(required - set(statuses))} at all")
        # oha counts requests still open when -z ends as aborted; nothing else
        # is acceptable.
        other_errors = {k: v for k, v in errors.items() if "aborted due to deadline" not in k}
        if other_errors:
            failures.append(f"client errors {other_errors}")
        if recovery_ok != 2000:
            failures.append(f"recovery got {recovery_ok} of 2000 {ok}")
        if not alive:
            failures.append("server exited")
        percentiles = loaded["latencyPercentiles"]
        return {"phase": name, "connections": connections, "seconds": round(
                    time.time() - started, 1), "statuses": statuses,
                "client_errors": errors, "rps": round(loaded["summary"]["requestsPerSec"]),
                "p50_ms": round(percentiles["p50"] * 1e3, 1),
                "p99_ms": round(percentiles["p99"] * 1e3, 1),
                "recovery_seconds": round(recovery_seconds, 2),
                "before": before, "after": after, "ok": not failures, "failures": failures}
    finally:
        process.terminate()
        try:
            process.wait(15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("phases", nargs="*", default=list(PHASES))
    parser.add_argument("--oha", default="oha")
    parser.add_argument("--bin", default=f"{REPO}/target/release/hamster-wheel")
    parser.add_argument("--php", default=f"{REPO}/php/8.5/php")
    parser.add_argument("--seconds", type=int, default=15)
    args = parser.parse_args()
    failed = False
    with tempfile.TemporaryDirectory(prefix="hamster-overload-") as directory:
        for name in args.phases:
            result = run_phase(args, directory, name)
            failed |= not result["ok"]
            print(json.dumps(result), flush=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
