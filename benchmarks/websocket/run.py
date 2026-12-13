"""WebSocket tunnel: Hamster's proxy against FrankenPHP's (Caddy) reverse_proxy.

Usage, from the repository root, with both servers and the origin running
(see doc/BENCHMARKS.md for the pinning used):

    python3 benchmarks/websocket/run.py OUT.jsonl REPS HAMSTER_PID_FILE FRANKENPHP_PID_FILE

Each cell opens CONNS upgraded tunnels; each tunnel sends SIZE bytes and
waits for the echo, ROUNDS times. The server's CPU is read from /proc before
and after, so `cpu_us_per_roundtrip` is the proxy's own cost per round trip.
The order of the two servers alternates every repetition.
"""
import json, subprocess, sys, os
PROXIES = {"hamster": (3910, int(open(sys.argv[3]).read())), "frankenphp": (3912, int(open(sys.argv[4]).read()))}
CELLS = [("c1_64B", 1, 20000, 64), ("c32_64B", 32, 5000, 64), ("c32_16KiB", 32, 2000, 16384), ("c512_64B", 512, 300, 64)]
TICK = os.sysconf("SC_CLK_TCK")
def cpu(pid):
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / TICK
def rss(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("VmRSS"): return int(line.split()[1]) // 1024
out = open(sys.argv[1], "a")
for rep in range(int(sys.argv[2])):
    for cell, conns, rounds, size in CELLS:
        order = ["hamster", "frankenphp"] if rep % 2 == 0 else ["frankenphp", "hamster"]
        for name in order:
            port, pid = PROXIES[name]
            before = cpu(pid)
            r = json.loads(subprocess.check_output(["taskset", "-c", "3", "benchmarks/websocket/target/release/load", f"127.0.0.1:{port}", str(conns), str(rounds), str(size)]))
            used = cpu(pid) - before
            r.update(server=name, cell=cell, rep=rep, size=size, proxy_cpu_s=round(used, 3), cpu_us_per_roundtrip=round(used * 1e6 / r["roundtrips"], 2), rss_mib=rss(pid))
            out.write(json.dumps(r) + "\n"); out.flush()
            print(name, cell, r["per_second"], r["cpu_us_per_roundtrip"], r["rss_mib"], flush=True)
