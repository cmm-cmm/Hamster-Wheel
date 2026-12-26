"""Temporary: how often does PHP on Windows die while several processes start with the JIT on?"""
import collections, itertools, json, os, pathlib, subprocess, sys, time, socket, tempfile
REPO = pathlib.Path(__file__).resolve().parent.parent
PHP = str(REPO / "php/8.5/php.exe"); INI = str(REPO / "www/pms-scratch")
JIT = ["opcache.jit=tracing", "opcache.jit_buffer_size=64M", "opcache.jit_max_root_traces=16384", "opcache.jit_max_side_traces=16384",
       "opcache.jit_max_exit_counters=65536", "opcache.jit_max_polymorphic_calls=8"]
BASE = ["opcache.enable=1", "opcache.enable_cli=1"]
script = pathlib.Path(tempfile.mkdtemp(), "work.php")
script.write_text("""<?php
function f($n) { $s = 0; for ($i = 0; $i < $n; $i++) { $s += $i % 7; if ($i % 3 == 0) { $s ^= $i; } } return $s; }
$t = 0; for ($k = 0; $k < 200; $k++) { $t += f(500); } echo "ok"; fgets(STDIN);
""")
env = dict(os.environ, PHPRC=INI)
def spawn(settings):
    return subprocess.Popen([PHP] + [x for s in settings for x in ("-d", s)] + [str(script)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
def ready(p):
    return p.stdout.read(2)
def finish(p):
    try: p.stdin.write(b"\n"); p.stdin.close()
    except OSError: pass
    err = p.stderr.read().decode(errors="replace").strip()[:120]
    return p.wait(), err
def direct(name, settings, mode, rounds):
    counts = collections.Counter(); t = time.time(); bad = 0
    for r in range(rounds):
        def s(i): return settings + ([f"opcache.cache_id=p{r}w{i}"] if mode == "unique" else [])
        procs = [spawn(s(0))]
        if mode == "first": ready(procs[0])
        procs += [spawn(s(i)) for i in range(1, 4)]
        outs = [finish(p) for p in procs]
        bad += any(code for code, _ in outs)
        for code, err in outs: counts[(hex(code & 0xffffffff), err)] += 1
        if time.time() - t > 200: break
    print(json.dumps(dict(test="php", name=name, mode=mode, rounds=r + 1, bad_rounds=bad, exits=[[*k, v] for k, v in counts.items()], s=round(time.time() - t))), flush=True)
def port():
    with socket.socket() as s: s.bind(("127.0.0.1", 0)); return s.getsockname()[1]
INI2 = tempfile.mkdtemp()
pathlib.Path(INI2, "php.ini").write_text(pathlib.Path(INI, "php.ini").read_text() + "\nopcache.enable_cli=1\nopcache.jit=tracing\nopcache.jit_buffer_size=64M\n")
def memory(pid):
    out = subprocess.run(["pwsh", "-c", f"Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid} and Name=\"php.exe\"' | ForEach-Object {{ $p = Get-Process -Id $_.ProcessId; '{{0}} {{1}} {{2}}' -f [int]($p.WorkingSet64/1MB), [int]($p.PrivateMemorySize64/1MB), [int]($p.VirtualMemorySize64/1MB) }}"], capture_output=True, text=True).stdout.split("\n")
    c = subprocess.run(["pwsh", "-c", "(Get-Counter '\\Memory\\Committed Bytes').CounterSamples.CookedValue/1MB"], capture_output=True, text=True).stdout.strip()
    return [x.strip() for x in out if x.strip()], c
def hamster(name, opcache, laravel, rounds):
    script_ = "laravel_worker.php" if laravel else "worker.php"; fails = collections.Counter(); t = time.time()
    for r in range(rounds):
        p = port(); d = tempfile.mkdtemp(); f = pathlib.Path(d, "c.toml")
        f.write_text(f'''[server]
listen = "127.0.0.1:{p}"
[server.control]
name = "probe-{os.getpid()}-{r}"
[[hosts]]
name = "localhost"
[[hosts.locations]]
path = "/"
handler = "php_worker"
[hosts.locations.php]
executable = "{PHP.replace(chr(92), "/")}"
script = "{str(REPO).replace(chr(92), "/")}/fixtures/php-worker/{script_}"
workers = 4
{"" if opcache == "ini" else f"opcache = {chr(34)}{opcache}{chr(34)}"}
[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "{INI.replace(chr(92), "/")}"
HAMSTER_PMS_PROBE = "1"
PHPRC = "{(INI2 if opcache == "ini" else INI).replace(chr(92), "/")}"
''')
        log = open(d + "/log", "w+"); s = subprocess.Popen([str(REPO / "target/release/hamster-wheel.exe"), "--config", str(f)], stdout=log, stderr=log)
        up = False
        while s.poll() is None:
            try: socket.create_connection(("127.0.0.1", p), 0.5).close(); up = True; break
            except OSError: time.sleep(0.05)
        if up and r == 0: time.sleep(1); print(json.dumps(dict(memory=name, opcache=opcache, ws_private_virtual_mb_and_commit=memory(s.pid))), flush=True)
        if up: subprocess.run([str(REPO / "target/release/hamster-wheel.exe"), "--config", str(f), "--control", "stop"], capture_output=True); s.wait()
        else: log.seek(0); fails[log.read().strip().splitlines()[-1][-230:]] += 1
        if time.time() - t > 200: break
    print(json.dumps(dict(test="hamster", name=name, opcache=opcache, rounds=r + 1, failed=sum(fails.values()), why=fails, s=round(time.time() - t))), flush=True)
hamster("simple", "jit", False, 250)
hamster("simple", "on", False, 250)
hamster("simple", "ini", False, 250)
hamster("laravel", "jit", True, 60)
hamster("laravel", "ini", True, 60)
direct("jit", BASE + JIT, "unique", 900)
direct("jit", BASE + JIT, "first", 900)
direct("on", BASE + ["opcache.jit=disable"], "first", 900)
subprocess.run(["pwsh", "-c", "Get-WinEvent -FilterHashtable @{LogName='Application'; Id=1000} -MaxEvents 6 -ErrorAction SilentlyContinue | ForEach-Object { $_.Message }"])
