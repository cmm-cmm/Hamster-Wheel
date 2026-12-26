#!/usr/bin/env python3
"""A long run of a real Laravel + Octane application on Hamster's Laravel worker.

Linux and Windows. The application is the one
`fixtures/php-worker/pms/prepare_scratch_app.sh` (or `.ps1`) builds; this script
adds its own routes to it, starts one server and answers three questions:

* Does one request see anything of another? Checking clients keep a cookie jar
  each, log in as different users or stay anonymous, and ask `/__soak/state`.
  It reports what it finds at its start (user, session, configuration, locale,
  container bindings, queued cookies, open transactions, test
  clock, time zone, log context, ...) and then dirties all of it, with a value
  no other request uses. Every answer must be the client's own and otherwise
  clean, also after requests that failed. View::share() is dirtied and not
  checked: Octane keeps what a request shares with every view, on any server.
* Does anything fail or grow? oha clients load pages, a database read, a
  session and an upload; statuses and errors are counted, and the memory of the
  server and of each worker is sampled after every cycle.
* With `--events`, does it stay right while workers come and go? In turn: new
  application code and a worker reload half-way through a cycle, one worker
  killed, the configuration reloaded. Only the cycle that kills a worker may
  lose requests, and no more than that worker held.

Without `--events` or `--max-requests` the same workers live for the whole run,
which is what shows memory growth.

  benchmarks/soak_laravel.py --minutes 30 [--opcache on|jit|off] [--prefork]
      [--early] [--events] [--max-requests N] [--slow-cycle] [--oha PATH] [--php PATH] [--bin PATH]

Build release first. Prints one JSON line a cycle and a summary line; exits 1
when a check failed.
"""
import argparse
import http.client
import json
import os
import pathlib
import random
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import laravel_app  # noqa: E402

REPO = pathlib.Path(__file__).resolve().parent.parent
WINDOWS = os.name == "nt"
USERS = 64
FIRST_USER = 1000
BEGIN = "// hamster-soak: begin"
END = "// hamster-soak: end"
ROUTES = f"""{BEGIN}
Route::get('/__soak/login', [\\App\\Soak\\SoakController::class, 'login']);
Route::get('/__soak/state', [\\App\\Soak\\SoakController::class, 'state']);
Route::get('/__soak/fail', [\\App\\Soak\\SoakController::class, 'fail']);
{END}
"""
CONTROLLER = r"""<?php

namespace App\Soak;

use Illuminate\Http\Request;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\App;
use Illuminate\Support\Facades\Auth;
use Illuminate\Support\Facades\Context;
use Illuminate\Support\Facades\Cookie;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\URL;
use Illuminate\Support\Facades\View;

/** Added by benchmarks/soak_laravel.py; see there. */
final class SoakController
{
    private int $calls = 0;

    public function login(Request $request): array
    {
        $request->session()->regenerate();
        Auth::loginUsingId((int) $request->query('user'));
        session(['marker' => $request->query('marker')]);

        return ['user' => Auth::id()];
    }

    public function state(Request $request): array
    {
        // First, before anything here asks the database: Octane empties the log
        // of a connection between requests and leaves the logging on.
        $queries = count(DB::getQueryLog());
        $seen = [
            'user' => Auth::id(),
            'marker' => session('marker'),
            'header' => $request->headers->get('X-Soak'),
            'query' => $request->query('n'),
            'calls' => ++$this->calls,
            'config' => config('app.soak'),
            'name' => config('app.name'),
            'locale' => App::getLocale(),
            'bound' => App::bound('soak.tenant'),
            'singleton' => App::make(SoakScoped::class)->value,
            'url' => route('login', absolute: false),
            'root' => url('/'),
            'cookies' => count(Cookie::getQueuedCookies()),
            'transactions' => DB::transactionLevel(),
            'queries' => $queries,
            'clock' => Carbon::hasTestNow(),
            'timezone' => date_default_timezone_get(),
            'directory' => getcwd(),
            'log' => Log::sharedContext(),
            'context' => Context::all(),
            'old_input' => $request->old('soak'),
            'request' => app('request') === $request && request() === $request,
        ];
        $about = ['version' => SoakVersion::VALUE, 'pid' => getmypid(), 'php_memory' => memory_get_usage()];
        $this->dirty($request->headers->get('X-Soak') ?? 'none');

        return ['seen' => $seen, 'about' => $about];
    }

    public function fail(Request $request): never
    {
        $this->dirty($request->headers->get('X-Soak') ?? 'none');
        throw new \RuntimeException('a request the soak run makes fail');
    }

    private function dirty(string $value): void
    {
        $user = new \App\Models\Accesstokenlink();
        $user->forceFill(['id' => 999999]);
        Auth::setUser($user);
        config(['app.soak' => $value, 'app.name' => $value]);
        App::setLocale('vi');
        App::instance('soak.tenant', $value);
        App::make(SoakScoped::class)->value = $value;
        URL::forceRootUrl('https://' . substr(sha1($value), 0, 8) . '.example');
        View::share('soak', $value);
        Cookie::queue('soak-queued', $value, 1);
        DB::enableQueryLog();
        DB::beginTransaction();
        DB::select('select 1');
        // In the future: this request's own session is saved after it, and
        // would have expired already with a clock in the past.
        Carbon::setTestNow('2101-02-03 04:05:06');
        date_default_timezone_set('Pacific/Auckland');
        chdir(sys_get_temp_dir());
        Log::shareContext(['soak' => $value]);
        Context::add('soak', $value);
    }
}
"""
SCOPED = """<?php

namespace App\\Soak;

/** Bound as a scoped service by its attribute. */
#[\\Illuminate\\Container\\Attributes\\Scoped]
final class SoakScoped
{
    public ?string $value = null;
}
"""


def write_version(laravel, value):
    """Replaces the file in one step: a half-written file would be the
    deployment's fault, not the server's."""
    path = laravel / "app" / "Soak" / "SoakVersion.php"
    fresh = path.with_suffix(".new")
    fresh.write_text(f"<?php\n\nnamespace App\\Soak;\n\nfinal class SoakVersion\n{{\n"
                     f"    public const VALUE = {value};\n}}\n", encoding="utf-8", newline="\n")
    for _ in range(100):
        try:
            os.replace(fresh, path)
            return
        except PermissionError:  # Windows, while a worker reads it
            time.sleep(0.05)
    raise SystemExit("cannot replace SoakVersion.php")


def install(laravel):
    import sqlite3
    laravel_app.install(str(laravel))
    folder = laravel / "app" / "Soak"
    folder.mkdir(exist_ok=True)
    (folder / "SoakController.php").write_text(CONTROLLER, encoding="utf-8", newline="\n")
    (folder / "SoakScoped.php").write_text(SCOPED, encoding="utf-8", newline="\n")
    write_version(laravel, 1)
    web = laravel / "routes" / "web.php"
    text = web.read_text(encoding="utf-8")
    if BEGIN in text:
        text = text[:text.index(BEGIN)] + text[text.index(END) + len(END) + 1:]
    web.write_text(text.rstrip("\n") + "\n\n" + ROUTES, encoding="utf-8", newline="\n")
    connection = sqlite3.connect(laravel / "database" / "database.sqlite")
    with connection:
        account = connection.execute("SELECT id FROM taikhoan LIMIT 1").fetchone()[0]
        connection.executemany(
            "INSERT OR IGNORE INTO accesstokenlink (id, taikhoan_id) VALUES (?, ?)",
            ((FIRST_USER + index, account) for index in range(USERS)))
    connection.close()


# Processes: the server, its workers and their memory.

if WINDOWS:
    import soak_windows

    def server_sample(pid):
        sample = soak_windows.proc_mem_handles(pid)
        return dict(memory_kib=sample["private_kib"], handles=sample["handles"])

    def workers_of(pid):
        return {child: soak_windows.proc_mem_handles(child)["private_kib"]
                for child, parent, _, name in soak_windows.snapshot_processes()
                if parent == pid and name.lower() == "php.exe"}

    def kill(pid):
        subprocess.run(["taskkill", "/F", "/PID", str(pid)], check=False,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
else:
    import linux_http as lh

    def server_sample(pid):
        return dict(memory_kib=lh.rss_kib(pid), handles=len(os.listdir(f"/proc/{pid}/fd")))

    def workers_of(pid):
        table = lh.process_table()
        found, pending = {}, [pid]
        while pending:
            parent = pending.pop()
            for child, (its_parent, _) in table.items():
                if its_parent == parent and child not in found:
                    found[child] = lh.rss_kib(child)
                    pending.append(child)
        return found

    def kill(pid):
        os.kill(pid, signal.SIGKILL)


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def slashes(path):
    return str(path).replace("\\", "/")


def config(args, directory, port, admin):
    php = [f'executable = "{slashes(args.php)}"',
           f'script = "{slashes(REPO)}/fixtures/php-worker/laravel_worker.php"',
           "workers = 4", "queue_capacity = 128"]
    if args.opcache:
        php.append(f'opcache = "{args.opcache}"')
    if args.prefork:
        php.append("prefork = true")
    if args.early:
        php.append("respond_before_cleanup = true")
    if args.max_requests:
        php.append(f"max_requests = {args.max_requests}")
    control = f'\n[server.control]\nname = "soak-laravel-{os.getpid()}"\n' if WINDOWS else ""
    cycle = 'HAMSTER_LARAVEL_FAST_CYCLE = "0"' if args.slow_cycle else 'HAMSTER_LARAVEL_FAST_CYCLE = "1"'
    newline = "\n"
    path = pathlib.Path(directory, "soak.toml")
    path.write_text(f"""[server]
listen = "127.0.0.1:{port}"
{control}
[server.admin]
listen = "127.0.0.1:{admin}"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "php_worker"

[hosts.locations.php]
{newline.join(php)}

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "{slashes(args.laravel)}"
HAMSTER_PMS_PROBE = "1"
PHPRC = "{slashes(args.laravel)}"
APP_ENV = "production"
APP_DEBUG = "false"
SESSION_DRIVER = "cookie"
CACHE_STORE = "file"
LOG_CHANNEL = "null"
{cycle}
""", encoding="utf-8")
    return path


class Checker(threading.Thread):
    """One client: a new visitor every few hundred requests, half of them
    logged in, each answer compared with what only this visitor may see."""

    def __init__(self, port, number, stop):
        super().__init__(daemon=True)
        self.port, self.number, self.stop = port, number, stop
        self.random = random.Random(number)
        self.lock = threading.Lock()
        self.reset()
        self.wrong = []
        self.versions = {}
        self.connection = None
        self.sequence = 0

    def reset(self):
        self.checked = self.expected_500 = 0
        self.statuses = {}
        self.lost = {}

    def take(self):
        with self.lock:
            taken = dict(checked=self.checked, expected_500=self.expected_500,
                         statuses=self.statuses, lost=self.lost, wrong=self.wrong[:5],
                         wrong_count=len(self.wrong))
            self.reset()
            return taken

    def get(self, path, value):
        if self.connection is None:
            self.connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        headers = {"Host": "localhost", "X-Soak": value}
        if self.cookies:
            headers["Cookie"] = "; ".join(f"{name}={text}" for name, text in self.cookies.items())
        self.connection.request("GET", path, headers=headers)
        response = self.connection.getresponse()
        body = response.read()
        for name, text in response.getheaders():
            if name.lower() == "set-cookie":
                cookie, _, rest = text.partition(";")
                key, _, content = cookie.partition("=")
                self.cookies[key] = content
        if response.will_close:
            self.connection.close()
            self.connection = None
        return response.status, body

    def request(self, path, value):
        """Status and body, or None when the exchange broke."""
        try:
            return self.get(path, value)
        except (OSError, http.client.HTTPException) as error:
            with self.lock:
                name = type(error).__name__
                self.lost[name] = self.lost.get(name, 0) + 1
            if self.connection is not None:
                self.connection.close()
                self.connection = None
            return None

    def run(self):
        while not self.stop.is_set():
            self.cookies = {}
            user = marker = None
            if self.random.random() < 0.6:
                user = FIRST_USER + self.random.randrange(USERS)
                marker = f"visitor-{self.number}-{self.sequence}"
                answer = self.request(f"/__soak/login?user={user}&marker={marker}", marker)
                if answer is None or answer[0] != 200:
                    self.unexpected("login", answer)
                    continue
            for _ in range(self.random.randrange(20, 300)):
                if self.stop.is_set():
                    return
                self.sequence += 1
                value = f"value-{self.number}-{self.sequence}"
                if self.random.random() < 0.02:
                    answer = self.request("/__soak/fail", value)
                    if answer is not None and answer[0] == 500:
                        with self.lock:
                            self.expected_500 += 1
                    else:
                        self.unexpected("fail", answer)
                    continue
                answer = self.request(f"/__soak/state?n={self.sequence}", value)
                if answer is None or answer[0] != 200:
                    self.unexpected("state", answer)
                    if answer is None:
                        continue
                    continue
                self.check(json.loads(answer[1]), user, marker, value)

    def unexpected(self, what, answer):
        if answer is not None:
            with self.lock:
                key = f"{what} {answer[0]}"
                self.statuses[key] = self.statuses.get(key, 0) + 1
        time.sleep(0.01)

    def check(self, answer, user, marker, value):
        expected = dict(
            user=user, marker=marker, header=value, query=str(self.sequence), calls=1, config=None,
            name="Laravel", locale="en", bound=False, singleton=None, url="/login",
            root="http://localhost", cookies=0, transactions=0, queries=0, clock=False,
            timezone="UTC", log=[], context=[], old_input=None, request=True)
        seen = dict(answer["seen"])
        directory = seen.pop("directory")
        differ = {key: [seen.get(key, "missing"), wanted] for key, wanted in expected.items()
                  if seen.get(key, "missing") != wanted}
        if directory != self.directory:
            differ["directory"] = [directory, self.directory]
        with self.lock:
            self.checked += 1
            about = answer["about"]
            self.versions[self.number] = about["version"]
            self.php_memory[about["pid"]] = about["php_memory"]
            if differ:
                self.wrong.append(dict(value=value, pid=about["pid"], differ=differ))


def oha(args, port, path, seconds, connections, extra=()):
    command = [args.oha, "--no-tui", "--output-format", "json", "-z", f"{seconds}s",
               "-c", str(connections), "-H", "Host: localhost", *extra,
               f"http://127.0.0.1:{port}{path}"]
    return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)


def summarize(process):
    out, _ = process.communicate()
    result = json.loads(out)
    codes = result.get("statusCodeDistribution", {})
    errors = dict(result.get("errorDistribution", {}))
    errors.pop("aborted due to deadline", None)
    return dict(requests=sum(codes.values()), rps=round(result["summary"]["requestsPerSec"]),
                p99_ms=round((result["latencyPercentiles"]["p99"] or 0) * 1e3, 2),
                non_200={code: count for code, count in codes.items() if code != "200"},
                errors=errors)


def metrics(admin):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(f"http://127.0.0.1:{admin}/metrics", timeout=10) as response:
        text = response.read().decode()
    found = {}
    for line in text.splitlines():
        match = re.match(r"(hamster_php_pool_(?:respawns|execution_timeouts)_total)\{[^}]*\} (\S+)", line)
        if match:
            found[match[1]] = found.get(match[1], 0) + int(float(match[2]))
    return found


def signal_server(args, server, path, name):
    if WINDOWS:
        done = subprocess.run([args.bin, "--config", str(path), "--control", name],
                              capture_output=True, text=True, timeout=60)
        if done.returncode != 0:
            raise SystemExit(f"--control {name} failed: {done.stdout} {done.stderr}")
    else:
        server.send_signal(signal.SIGUSR2 if name == "reload-workers" else signal.SIGUSR1)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--minutes", type=float, required=True)
    parser.add_argument("--cycle", type=int, default=60)
    parser.add_argument("--laravel", default=str(REPO / "www" / "pms-scratch"))
    suffix = ".exe" if WINDOWS else ""
    parser.add_argument("--php", default=str(REPO / "php" / "8.5" / f"php{suffix}"))
    parser.add_argument("--bin", default=str(REPO / "target" / "release" / f"hamster-wheel{suffix}"))
    parser.add_argument("--oha", default="oha")
    parser.add_argument("--opcache", choices=["on", "jit", "off"])
    parser.add_argument("--prefork", action="store_true")
    parser.add_argument("--early", action="store_true", help="respond_before_cleanup = true")
    parser.add_argument("--events", action="store_true", help="reload code, kill a worker, reload the configuration")
    parser.add_argument("--max-requests", type=int, default=0)
    parser.add_argument("--slow-cycle", action="store_true", help="Octane's own request cycle, for comparison")
    args = parser.parse_args()
    args.laravel = pathlib.Path(args.laravel).resolve()
    for name in ("php", "bin"):
        setattr(args, name, os.path.abspath(getattr(args, name)))

    install(args.laravel)
    totals = dict(cycles=0, load_requests=0, checked=0, expected_500=0, bad=0, wrong=0,
                  code_reloads=0, kills=0, lost_in_kill_cycles=0)
    samples = []
    first_workers = None
    with tempfile.TemporaryDirectory() as directory:
        body, content_type = laravel_app.upload_body(directory)
        port, admin = free_port(), free_port()
        path = config(args, directory, port, admin)
        log_path = pathlib.Path(directory, "server.log")
        environment = {name: value for name, value in os.environ.items() if name != "HAMSTER_PHP_OPCACHE"}
        with open(log_path, "w") as log:
            server = subprocess.Popen([args.bin, "--config", str(path)], stdout=log, stderr=log,
                                      env=environment)
        stop = threading.Event()
        checkers = [Checker(port, number, stop) for number in range(4)]
        version = 1
        code = None
        try:
            for _ in range(600):
                if server.poll() is not None:
                    raise SystemExit("server did not start:\n" + log_path.read_text(errors="replace"))
                try:
                    socket.create_connection(("127.0.0.1", port), 1).close()
                    break
                except OSError:
                    time.sleep(0.1)
            php_memory = {}
            probe = checkers[0]
            probe.cookies, probe.php_memory = {}, php_memory
            answer = probe.request("/__soak/state?n=0", "probe")
            if answer is None or answer[0] != 200:
                raise SystemExit(f"/__soak/state answered {answer}\n" + log_path.read_text(errors="replace"))
            Checker.directory = json.loads(answer[1])["seen"]["directory"]
            Checker.php_memory = php_memory
            for checker in checkers:
                checker.start()
            deadline = time.time() + args.minutes * 60
            cycle = 0
            while time.time() < deadline:
                cycle += 1
                event = None
                if args.events:
                    event = {1: "code", 2: "kill", 3: "config"}.get(cycle % 4)
                php_memory.clear()
                clients = {
                    "login": oha(args, port, "/login", args.cycle, 4),
                    "welcome": oha(args, port, "/", args.cycle, 4),
                    "db": oha(args, port, "/bench/db", args.cycle, 2),
                    "session": oha(args, port, "/bench/session", args.cycle, 2),
                    "upload": oha(args, port, "/bench/upload", args.cycle, 1,
                                  ("-m", "POST", "-D", body, "-T", content_type)),
                }
                took = None
                if event:
                    time.sleep(args.cycle / 3)
                    if event == "code":
                        version += 1
                        write_version(args.laravel, version)
                        started = time.time()
                        signal_server(args, server, path, "reload-workers")
                        totals["code_reloads"] += 1
                        while time.time() - started < args.cycle / 2:
                            if len(checkers) == sum(v == version for c in checkers for v in c.versions.values()):
                                took = round(time.time() - started, 1)
                                break
                            time.sleep(0.1)
                    elif event == "kill":
                        victims = workers_of(server.pid)
                        # With prefork the first process is the parent of the others.
                        kill(max(victims))
                        totals["kills"] += 1
                    else:
                        signal_server(args, server, path, "reload")
                results = {name: summarize(process) for name, process in clients.items()}
                checks = [checker.take() for checker in checkers]
                if server.poll() is not None:
                    raise SystemExit(f"server exited with {server.returncode} in cycle {cycle}:\n"
                                     + log_path.read_text(errors="replace")[-4000:])
                workers = workers_of(server.pid)
                bad = sum(sum(r["non_200"].values()) + sum(r["errors"].values()) for r in results.values())
                bad += sum(sum(c["statuses"].values()) + sum(c["lost"].values()) for c in checks)
                sample = dict(
                    cycle=cycle, event=event, new_code_after_s=took, server=server_sample(server.pid),
                    worker_kib=sorted(workers.values()), php_memory_kib=sorted(m // 1024 for m in php_memory.values()),
                    bad=bad, checked=sum(c["checked"] for c in checks),
                    wrong=sum(c["wrong_count"] for c in checks),
                    unexpected=[c["statuses"] | c["lost"] for c in checks if c["statuses"] or c["lost"]],
                    clients=results, **metrics(admin))
                samples.append(sample)
                print(json.dumps(sample), flush=True)
                totals["cycles"] = cycle
                totals["load_requests"] += sum(r["requests"] for r in results.values())
                totals["checked"] += sample["checked"]
                totals["expected_500"] += sum(c["expected_500"] for c in checks)
                totals["wrong"] = sum(c["wrong_count"] for c in checks)
                if event == "kill":
                    totals["lost_in_kill_cycles"] += bad
                else:
                    totals["bad"] += bad
                if event == "code" and took is None:
                    totals.setdefault("code_not_seen", []).append(cycle)
                if first_workers is None:
                    first_workers = set(workers)
            survivors = first_workers is not None and first_workers == set(workers_of(server.pid))
        finally:
            stop.set()
            for checker in checkers:
                if checker.is_alive():
                    checker.join(70)
            if server.poll() is None:
                if WINDOWS:
                    signal_server(args, server, path, "stop")
                else:
                    server.send_signal(signal.SIGTERM)
                try:
                    code = server.wait(60)
                except subprocess.TimeoutExpired:
                    server.kill()
                    code = "killed after 60 s"
            lines = log_path.read_text(errors="replace").splitlines()
        wrong = [entry for checker in checkers for entry in checker.wrong]
        totals["wrong"] = len(wrong)
        half = len(samples) // 2
        series = [sum(s["worker_kib"]) for s in samples]
        php = [max(s["php_memory_kib"], default=0) for s in samples]
        summary = dict(
            summary=True, opcache=args.opcache, prefork=args.prefork, early=args.early, events=args.events,
            max_requests=args.max_requests, slow_cycle=args.slow_cycle, **totals, exit=code,
            same_workers_throughout=survivors, wrong_examples=wrong[:5],
            server_kib=dict(first=samples[0]["server"]["memory_kib"], half=samples[half]["server"]["memory_kib"],
                            last=samples[-1]["server"]["memory_kib"]),
            server_handles=[s["server"]["handles"] for s in (samples[0], samples[half], samples[-1])],
            workers_kib=dict(first=series[0], half=series[half], last=series[-1], max=max(series)),
            php_memory_kib=dict(first=php[0], half=php[half], last=php[-1], max=max(php)),
            log_lines=len(lines),
            log=[line for line in lines if "laravel worker" in line or "error" in line.lower()][:10])
        summary["passed"] = (totals["bad"] == 0 and not wrong and code == 0 and not totals.get("code_not_seen")
                             and totals["lost_in_kill_cycles"] <= 2 * totals["kills"])
        print(json.dumps(summary), flush=True)
    sys.exit(0 if summary["passed"] else 1)


if __name__ == "__main__":
    main()
