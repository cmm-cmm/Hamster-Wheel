#!/usr/bin/env python3
"""Long mixed-load soak test of one Hamster Wheel process on Windows.

Runs one release `hamster-wheel.exe` with:
  - Cleartext HTTP/1.1 + HTTPS with HTTP/2 (default on TLS) + Admin + Control pipe
  - Rotating JSON server log, rotating JSONL access log, and X-Request-Id
  - Compressed static site (`zstd`, `br`, `gzip`) with security headers
  - 4 persistent PHP workers (`max_requests = 20000`) recycling continuously
  - Reverse proxy over two Hamster origin processes with active health check

Each cycle runs five concurrent `oha` clients:
  h1_static  HTTP/1.1 keep-alive (16 conns) to compressed `/page.html`
  h1_churn   HTTP/1.1 new TCP connection per request (4 conns) to `/`
  h2_static  HTTPS HTTP/2 (2 conns x 8 streams) to `/`
  worker     HTTP/1.1 (8 conns) to `/hello` (PHP worker pool)
  proxy      HTTP/1.1 (8 conns) to `/app/index.html` (two origins)

Every `--reload-every` cycles: `--control reload` and `--control reload-certificates`.
Every `--origin-kill-every` cycles: kills the second origin mid-cycle, waits 5 s,
and restarts it to exercise failover, health checks, and recovery.

Records per-cycle JSONL metrics (Working Set, Private Bytes, Handle count,
Thread count, PHP worker count & RAM, `/ready`, proxy `/metrics`, and per-client
counts/RPS/p99/non-200/errors), then stops cleanly via `--control stop`.
"""
import argparse
import ctypes
import ctypes.wintypes as wintypes
import json
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
psapi = ctypes.WinDLL("psapi", use_last_error=True)

PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_VM_READ = 0x0010
TH32CS_SNAPPROCESS = 0x00000002
TH32CS_SNAPTHREAD = 0x00000004
INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value


class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.POINTER(wintypes.ULONG)),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", wintypes.LONG),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


def snapshot_processes():
    """Return list of (pid, ppid, threads, exe_name) via Win32 Toolhelp."""
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == INVALID_HANDLE_VALUE:
        return []
    entries = []
    try:
        pe = PROCESSENTRY32W()
        pe.dwSize = ctypes.sizeof(pe)
        if kernel32.Process32FirstW(snap, ctypes.byref(pe)):
            while True:
                entries.append(
                    (pe.th32ProcessID, pe.th32ParentProcessID, pe.cntThreads, pe.szExeFile)
                )
                if not kernel32.Process32NextW(snap, ctypes.byref(pe)):
                    break
    finally:
        kernel32.CloseHandle(snap)
    return entries


def proc_mem_handles(pid):
    h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
    if not h:
        return {"ws_kib": 0, "private_kib": 0, "handles": 0}
    try:
        mem = PROCESS_MEMORY_COUNTERS_EX()
        mem.cb = ctypes.sizeof(mem)
        ws_kib = priv_kib = 0
        if psapi.GetProcessMemoryInfo(h, ctypes.byref(mem), mem.cb):
            ws_kib = mem.WorkingSetSize // 1024
            priv_kib = mem.PrivateUsage // 1024
        handles = wintypes.DWORD(0)
        kernel32.GetProcessHandleCount(h, ctypes.byref(handles))
        return {"ws_kib": ws_kib, "private_kib": priv_kib, "handles": handles.value}
    finally:
        kernel32.CloseHandle(h)


def sample_server(main_pid):
    procs = snapshot_processes()
    threads = 0
    worker_pids = []
    for pid, ppid, cnt_threads, exe in procs:
        if pid == main_pid:
            threads = cnt_threads
        elif ppid == main_pid and exe.lower() == "php.exe":
            worker_pids.append(pid)
    main = proc_mem_handles(main_pid)
    worker_priv = sum(proc_mem_handles(p)["private_kib"] for p in worker_pids)
    worker_ws = sum(proc_mem_handles(p)["ws_kib"] for p in worker_pids)
    return {
        "ws_kib": main["ws_kib"],
        "private_kib": main["private_kib"],
        "handles": main["handles"],
        "threads": threads,
        "php_workers": len(worker_pids),
        "php_private_kib": worker_priv,
        "php_ws_kib": worker_ws,
    }


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_cert(cert_path: Path, key_path: Path):
    subprocess.run(
        [
            "openssl", "req", "-x509", "-newkey", "ec",
            "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-keyout", str(key_path), "-out", str(cert_path),
            "-days", "1", "-nodes",
            "-subj", "/CN=localhost",
            "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def wait_http_200(url, proc=None, timeout_s=20.0):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            raise RuntimeError(f"process exited early with {proc.returncode}")
        try:
            with urllib.request.urlopen(url, timeout=1.0) as resp:
                if resp.status == 200:
                    return resp.read().decode("utf-8", errors="replace")
        except Exception:
            time.sleep(0.05)
    raise RuntimeError(f"timed out waiting for 200 from {url}")


def start_origin(binary: Path, site_dir: Path, port: int, cfg_path: Path):
    root_s = str(site_dir).replace("\\", "/")
    cfg_path.write_text(
        f"""
[server]
listen = "127.0.0.1:{port}"
max_connections = 512

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "{root_s}"
""",
        encoding="utf-8",
    )
    proc = subprocess.Popen(
        [str(binary), "--config", str(cfg_path)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    wait_http_200(f"http://127.0.0.1:{port}/health", proc)
    return proc


def run_oha_client(oha: str, url: str, concurrency: int, duration_s: int, extra: list[str], out_dict: dict, name: str):
    cmd = [
        oha,
        "-z", f"{duration_s}s",
        "-c", str(concurrency),
        "--no-tui",
        "--output-format", "json",
        "-w",
    ] + extra + [url]
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        out_dict[name] = {"requests": 0, "rps": 0.0, "p99_ms": 0.0, "not_200": 0, "errors": 1, "cut_at_deadline": 0, "stderr": res.stderr[:200]}
        return
    data = json.loads(res.stdout)
    status = data.get("statusCodeDistribution", {})
    err_dist = data.get("errorDistribution", {})
    ok_200 = status.get("200", 0)
    not_200 = sum(v for k, v in status.items() if str(k) != "200")
    cut = sum(v for k, v in err_dist.items() if "aborted due to deadline" in k.lower())
    real_err = sum(v for k, v in err_dist.items() if "aborted due to deadline" not in k.lower())
    rec = {
        "requests": ok_200 + not_200,
        "rps": round(data["summary"]["requestsPerSec"], 1),
        "p99_ms": round(data["latencyPercentiles"].get("p99", 0.0) * 1000.0, 2),
        "not_200": not_200,
        "errors": real_err,
        "cut_at_deadline": cut,
    }
    if real_err > 0:
        rec["error_dist"] = {k: v for k, v in err_dist.items() if "aborted due to deadline" not in k.lower()}
    out_dict[name] = rec


def parse_proxy_metrics(text: str):
    out = {}
    for line in text.splitlines():
        if line.startswith("#") or not line.strip():
            continue
        for metric in (
            "hamster_proxy_failovers_total",
            "hamster_proxy_connect_failures_total",
            "hamster_proxy_upstream_failures_total",
            "hamster_proxy_safe_retries_total",
            "hamster_proxy_health_check_failures_total",
            "hamster_proxy_upstream_down",
            "hamster_proxy_upstream_unhealthy",
        ):
            if line.startswith(metric + "{") or line.startswith(metric + " "):
                val = int(float(line.split()[-1]))
                out[metric] = out.get(metric, 0) + val
    return out


def control_cmd(binary: Path, cfg_path: Path, cmd_name: str):
    res = subprocess.run(
        [str(binary), "--config", str(cfg_path), "--control", cmd_name],
        capture_output=True,
        text=True,
        timeout=30,
    )
    return res.returncode, res.stdout.strip(), res.stderr.strip()


def stop_proc(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--minutes", type=int, default=60)
    ap.add_argument("--cycle", type=int, default=60)
    ap.add_argument("--reload-every", type=int, default=5)
    ap.add_argument("--origin-kill-every", type=int, default=3)
    ap.add_argument("--oha", default="oha")
    ap.add_argument("--bin", default=str(REPO / "target" / "x86_64-pc-windows-msvc" / "release" / "hamster-wheel.exe"))
    ap.add_argument("--php", default=str(REPO / "php" / "8.5" / "php.exe"))
    ap.add_argument("--output", help="Optional path to write JSONL results")
    args = ap.parse_args()

    binary = Path(args.bin).resolve()
    php_exe = Path(args.php).resolve()
    if not binary.exists():
        raise SystemExit(f"binary not found: {binary}")
    if not php_exe.exists():
        raise SystemExit(f"php not found: {php_exe}")

    out_file = open(args.output, "w", encoding="utf-8") if args.output else None

    def emit(obj):
        line = json.dumps(obj)
        print(line, flush=True)
        if out_file:
            out_file.write(line + "\n")
            out_file.flush()

    http_port = free_port()
    tls_port = free_port()
    admin_port = free_port()
    origin1_port = free_port()
    origin2_port = free_port()
    ctrl_name = f"soak-win-{os.getpid()}"

    with tempfile.TemporaryDirectory(prefix="hamster-soak-win-") as td:
        root = Path(td)
        site = root / "site"
        logs = root / "logs"
        origin_site = root / "origin_site"
        (origin_site / "app").mkdir(parents=True)
        site.mkdir()
        logs.mkdir()

        (site / "index.html").write_text((REPO / "public" / "index.html").read_text(encoding="utf-8"), encoding="utf-8")
        row = "<tr><td>Hamster Wheel</td><td>static</td><td>compressed</td></tr>\n"
        (site / "page.html").write_text("<!doctype html><table>\n" + row * (16384 // len(row)) + "</table>\n", encoding="utf-8")
        (origin_site / "health").write_text("ok", encoding="utf-8")
        (origin_site / "app" / "index.html").write_text("origin-ok", encoding="utf-8")

        cert = root / "cert.pem"
        key = root / "key.pem"
        make_cert(cert, key)

        origin1 = start_origin(binary, origin_site, origin1_port, root / "origin1.toml")
        origin2 = start_origin(binary, origin_site, origin2_port, root / "origin2.toml")

        worker_script = str((REPO / "fixtures" / "php-worker" / "worker.php").resolve()).replace("\\", "/")
        cfg_path = root / "hamster.toml"
        cfg_path.write_text(
            f"""
[server]
listen = "127.0.0.1:{http_port}"
max_connections = 1024

[server.control]
name = "{ctrl_name}"

[server.admin]
listen = "127.0.0.1:{admin_port}"

[server.log]
level = "info"
format = "json"
path = "{str(logs / 'server.log').replace(chr(92), '/')}"
rotate_bytes = 1048576
keep = 3

[server.access_log]
path = "{str(logs / 'access.jsonl').replace(chr(92), '/')}"
rotate_bytes = 67108864
keep = 2

[server.request_id]

[server.tls]
listen = "127.0.0.1:{tls_port}"
[[server.tls.certificates]]
cert = "{str(cert).replace(chr(92), '/')}"
key = "{str(key).replace(chr(92), '/')}"
names = ["localhost", "127.0.0.1"]
default = true

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/hello"
handler = "php_worker"

[hosts.locations.php]
executable = "{str(php_exe).replace(chr(92), '/')}"
script = "{worker_script}"
workers = 4
queue_capacity = 64
max_requests = 20000
request_timeout = 10

[[hosts.locations]]
path = "/app"
handler = "proxy"

[hosts.locations.proxy]
upstreams = ["http://127.0.0.1:{origin1_port}", "http://127.0.0.1:{origin2_port}"]
fail_timeout = 2

[hosts.locations.proxy.health_check]
path = "/health"
interval = 1
timeout = 1
fails = 2
passes = 2

[[hosts.locations]]
path = "/"
handler = "static"
root = "{str(site).replace(chr(92), '/')}"
compress = ["zstd", "br", "gzip"]
compress_min_length = 64

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000"
X-Content-Type-Options = "nosniff"
""",
            encoding="utf-8",
        )

        # Verify `--validate` before start
        val = subprocess.run([str(binary), "--config", str(cfg_path), "--validate"], capture_output=True, text=True)
        if val.returncode != 0:
            raise RuntimeError(f"validate failed: {val.stderr}")

        server = subprocess.Popen(
            [str(binary), "--config", str(cfg_path)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_http_200(f"http://127.0.0.1:{admin_port}/ready", server)
            # Pre-check compression codings
            codings = {}
            for coding in ("zstd", "br", "gzip", "identity"):
                req = urllib.request.Request(
                    f"http://127.0.0.1:{http_port}/page.html",
                    headers={"Accept-Encoding": coding},
                )
                with urllib.request.urlopen(req, timeout=5) as resp:
                    codings[coding] = {
                        "ce": resp.headers.get("Content-Encoding"),
                        "bytes": len(resp.read()),
                    }

            start_wall = time.monotonic()
            end_wall = start_wall + args.minutes * 60
            cycle = 0
            reloads = 0
            cert_reloads = 0
            origin_kills = 0
            cycle_records = []

            while time.monotonic() < end_wall:
                cycle += 1
                remaining = max(5, int(end_wall - time.monotonic()))
                dur = min(args.cycle, remaining)
                kill_this = args.origin_kill_every > 0 and (cycle % args.origin_kill_every == 0)

                results = {}
                threads = [
                    threading.Thread(
                        target=run_oha_client,
                        args=(args.oha, f"http://127.0.0.1:{http_port}/page.html", 16, dur, ["-H", "Accept-Encoding: gzip, br, zstd"], results, "h1_static"),
                    ),
                    threading.Thread(
                        target=run_oha_client,
                        # Windows keeps closed loopback sockets in TIME_WAIT for 120 s
                        # across 16,384 ephemeral ports (~136/s OS ceiling), so cap
                        # connection churn at 80 new TCP connections/s (~288k/hour).
                        args=(args.oha, f"http://127.0.0.1:{http_port}/", 4, dur, ["--disable-keepalive", "-q", "80"], results, "h1_churn"),
                    ),
                    threading.Thread(
                        target=run_oha_client,
                        args=(args.oha, f"https://127.0.0.1:{tls_port}/", 16, dur, ["--insecure", "--http2"], results, "h2_static"),
                    ),
                    threading.Thread(
                        target=run_oha_client,
                        args=(args.oha, f"http://127.0.0.1:{http_port}/hello", 8, dur, [], results, "worker"),
                    ),
                    threading.Thread(
                        target=run_oha_client,
                        args=(args.oha, f"http://127.0.0.1:{http_port}/app/index.html", 8, dur, [], results, "proxy"),
                    ),
                ]
                for t in threads:
                    t.start()

                if kill_this:
                    time.sleep(dur / 2.0)
                    origin2.kill()
                    origin2.wait(timeout=5)
                    origin_kills += 1
                    time.sleep(min(5.0, max(1.0, dur / 4.0)))
                    origin2 = start_origin(binary, origin_site, origin2_port, root / "origin2.toml")

                for t in threads:
                    t.join()

                reloaded = False
                if args.reload_every > 0 and (cycle % args.reload_every == 0):
                    rc1, out1, _ = control_cmd(binary, cfg_path, "reload")
                    make_cert(cert, key)
                    rc2, out2, _ = control_cmd(binary, cfg_path, "reload-certificates")
                    if rc1 != 0 or not out1.startswith("OK"):
                        raise RuntimeError(f"config reload failed: rc={rc1} out={out1}")
                    if rc2 != 0 or not out2.startswith("OK"):
                        raise RuntimeError(f"cert reload failed: rc={rc2} out={out2}")
                    reloads += 1
                    cert_reloads += 1
                    reloaded = True

                ready_status = 0
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{admin_port}/ready", timeout=5) as r:
                        ready_status = r.status
                except Exception:
                    ready_status = 0

                metrics_text = ""
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{admin_port}/metrics", timeout=5) as r:
                        metrics_text = r.read().decode("utf-8", errors="replace")
                except Exception:
                    pass

                sample = sample_server(server.pid)
                rec = {
                    "kind": "cycle",
                    "cycle": cycle,
                    "elapsed_s": round(time.monotonic() - start_wall, 1),
                    "ready": ready_status,
                    "reloaded": reloaded,
                    "origin_killed": kill_this,
                    "server": sample,
                    "clients": results,
                    "proxy_metrics": parse_proxy_metrics(metrics_text),
                }
                cycle_records.append(rec)
                emit(rec)

            # Wait briefly for health checks to mark restarted origin healthy again
            time.sleep(2.5)
            final_metrics = parse_proxy_metrics(
                urllib.request.urlopen(f"http://127.0.0.1:{admin_port}/metrics", timeout=5).read().decode("utf-8", errors="replace")
            )

            rc_stop, out_stop, _ = control_cmd(binary, cfg_path, "stop")
            exit_code = server.wait(timeout=30)

            log_lines = (logs / "server.log").read_text(encoding="utf-8", errors="replace").splitlines()
            access_archives = sorted(p.name for p in logs.glob("access.jsonl*"))
            total_reqs = sum(
                sum(c["requests"] for c in r["clients"].values())
                for r in cycle_records
            )
            non_proxy_bad = sum(
                c["not_200"] + c["errors"]
                for r in cycle_records
                for name, c in r["clients"].items()
                if name != "proxy"
            )
            proxy_not_200 = sum(r["clients"]["proxy"]["not_200"] for r in cycle_records)
            proxy_errors = sum(r["clients"]["proxy"]["errors"] for r in cycle_records)
            summary = {
                "kind": "summary",
                "cycles": len(cycle_records),
                "elapsed_min": round((time.monotonic() - start_wall) / 60.0, 2),
                "total_requests": total_reqs,
                "non_proxy_errors_or_non_200": non_proxy_bad,
                "proxy_not_200": proxy_not_200,
                "proxy_errors": proxy_errors,
                "reloads": reloads,
                "cert_reloads": cert_reloads,
                "origin_kills": origin_kills,
                "codings": codings,
                "final_proxy_metrics": final_metrics,
                "access_archives": access_archives,
                "server_log_lines": len(log_lines),
                "stop_control_rc": rc_stop,
                "server_exit_code": exit_code,
                "priv_kib_min": min(r["server"]["private_kib"] for r in cycle_records),
                "priv_kib_med": int(statistics.median(r["server"]["private_kib"] for r in cycle_records)),
                "priv_kib_max": max(r["server"]["private_kib"] for r in cycle_records),
                "priv_kib_last": cycle_records[-1]["server"]["private_kib"],
                "handles_min": min(r["server"]["handles"] for r in cycle_records),
                "handles_med": int(statistics.median(r["server"]["handles"] for r in cycle_records)),
                "handles_max": max(r["server"]["handles"] for r in cycle_records),
                "handles_last": cycle_records[-1]["server"]["handles"],
            }
            emit(summary)
            if exit_code != 0 or non_proxy_bad != 0 or proxy_errors != 0:
                sys.exit(1)
        finally:
            stop_proc(server)
            stop_proc(origin1)
            stop_proc(origin2)
            if out_file:
                out_file.close()


if __name__ == "__main__":
    main()
