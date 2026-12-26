#!/usr/bin/env python3
"""A released Hamster against RoadRunner and Apache, everything on one PHP build.

frankenphp_linux.py measures the servers as a basic install sets them up. This
script asks the other question: how do they compare when each one is set up
well? The same PHP version, OPcache and tracing JIT everywhere, one php.ini,
RoadRunner with ext-protobuf and Octane's own worker, and Apache in three
forms:

  apache           prefork + mod_php with Debian's process and keep-alive values
  apache_tuned     prefork + mod_php, 64 processes started ahead, no .htaccess,
                   no limit on requests per connection
  apache_event     event MPM + PHP-FPM (four static workers, Unix socket)

Hamster's workers and RoadRunner's keep the application in memory; Apache's
"worker" and "stream" cells run the same routes as a script per request, which
is all it can do. Hamster's classic cells go through the same PHP-FPM pool as
apache_event's. Every arm logs no requests.

  benchmarks/servers_linux.py CONFIG.json [--pin] [--runs 5] [--seconds 3]
      [--only TEXT] [--check] [GROUP ...]

CONFIG.json names what to run:
  hamster          directory of an unpacked release archive
  php              PHP CLI for Hamster and RoadRunner
  roadrunner       rr binary; roadrunner_vendor: a directory where
                   `composer require spiral/roadrunner-http` ran; protobuf: ext
  apache, fpm      commands (lists); apache_modules: directory of mod_*.so and
                   libphp.so
  laravel, laravel_roadrunner, laravel_apache
                   the same application three times: as Hamster runs it, with
                   Octane's RoadRunner packages, and with `artisan optimize`

GROUP is static, worker, stream, classic, compress or laravel. Arms alternate:
the order turns round with every run, and each run starts a fresh server.
--pin gives the servers the first half of the CPUs and oha the second.
--check only prints what each arm answers. Rows are JSON lines on stdout.
"""
import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import frankenphp_linux as fl  # noqa: E402
import linux_http as lh  # noqa: E402

REPO = lh.REPO

PHP_INI = """memory_limit = 512M
display_errors = stderr
log_errors = Off
error_reporting = E_ALL
output_buffering = 0
opcache.enable = 1
opcache.enable_cli = 1
opcache.jit = tracing
opcache.jit_buffer_size = 64M
opcache.jit_max_root_traces = 16384
opcache.jit_max_side_traces = 16384
opcache.jit_max_exit_counters = 65536
opcache.jit_max_polymorphic_calls = 8
"""

# benchmarks/roadrunner/worker.php plus the streamed routes, which
# spiral/roadrunner-http sends from a generator, one frame per piece.
ROADRUNNER_WORKER = r"""<?php
declare(strict_types=1);
require '%s/vendor/autoload.php';
use Spiral\RoadRunner\Http\HttpWorker;
use Spiral\RoadRunner\Worker;
$pieces = static function (bool $sse, int $chunks, int $bytes): Generator {
    if ($sse) {
        yield ": open\n\n";
    }
    $piece = $bytes > 0 ? substr(str_repeat('0123456789abcdef', intdiv($bytes, 16) + 1), 0, $bytes) : '';
    for ($index = 0; $index < $chunks; $index++) {
        yield $bytes > 0 ? $piece : ($sse ? "data: event {$index}\n\n" : "chunk {$index}\n");
    }
};
$worker = new HttpWorker(Worker::create());
while (($request = $worker->waitRequest()) !== null) {
    $path = parse_url($request->uri, PHP_URL_PATH);
    switch ($path) {
        case '/json':
            $worker->respond(200, json_encode(['message' => 'Hello from PHP'], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES),
                ['Content-Type' => ['application/json']]);
            break;
        case '/echo':
            $worker->respond(201, $request->body, [
                'Content-Type' => ['application/octet-stream'],
                'X-Php-Worker' => ['persistent'],
                'X-Repeat' => ['one', 'two'],
            ]);
            break;
        case '/sse':
        case '/stream':
            parse_str((string) parse_url($request->uri, PHP_URL_QUERY), $query);
            $worker->respond(200, $pieces($path === '/sse', (int) ($query['chunks'] ?? 3), (int) ($query['bytes'] ?? 0)), [
                'Content-Type' => [$path === '/sse' ? 'text/event-stream' : 'text/plain; charset=utf-8'],
                'Cache-Control' => ['no-cache'],
            ]);
            break;
        default:
            $worker->respond(200, 'Hello from PHP', ['Content-Type' => ['text/plain; charset=utf-8']]);
    }
}
"""

APACHE_COMMON = """ServerRoot "{work}"
Listen 127.0.0.1:8080
ServerName localhost
PidFile "{work}/apache.pid"
ErrorLog "{work}/apache_error.log"
LogLevel warn
LoadModule mpm_{mpm}_module {modules}/mod_mpm_{mpm}.so
LoadModule authz_core_module {modules}/mod_authz_core.so
LoadModule mime_module {modules}/mod_mime.so
LoadModule dir_module {modules}/mod_dir.so
LoadModule env_module {modules}/mod_env.so
LoadModule rewrite_module {modules}/mod_rewrite.so
LoadModule headers_module {modules}/mod_headers.so
LoadModule filter_module {modules}/mod_filter.so
LoadModule deflate_module {modules}/mod_deflate.so
User www-data
Group www-data
Timeout 300
KeepAlive On
KeepAliveTimeout 5
TypesConfig /etc/mime.types
{setup}
DocumentRoot "{root}"
<Directory "{root}">
    Require all granted
    Options FollowSymLinks
    DirectoryIndex index.php index.html
    {directory}
</Directory>
{compress}
"""

APACHE_SETUPS = {
    # Debian's mods-available/mpm_prefork.conf and apache2.conf.
    "apache": ("prefork", """StartServers 5
MinSpareServers 5
MaxSpareServers 10
MaxRequestWorkers 150
MaxConnectionsPerChild 0
MaxKeepAliveRequests 100
"""),
    "apache_tuned": ("prefork", """StartServers 64
MinSpareServers 64
MaxSpareServers 128
ServerLimit 128
MaxRequestWorkers 128
MaxConnectionsPerChild 0
MaxKeepAliveRequests 0
"""),
    "apache_event": ("event", """StartServers 2
MinSpareThreads 25
MaxSpareThreads 75
ThreadLimit 64
ThreadsPerChild 25
MaxRequestWorkers 150
MaxConnectionsPerChild 0
MaxKeepAliveRequests 0
"""),
}

FRONT_CONTROLLER = """RewriteEngine On
    RewriteCond %{REQUEST_FILENAME} !-d
    RewriteCond %{REQUEST_FILENAME} !-f
    RewriteRule ^ index.php [L]"""

FPM_POOL = """[global]
pid = {work}/fpm.pid
error_log = {work}/fpm.log
daemonize = no
[bench]
user = www-data
group = www-data
listen = {work}/fpm.sock
listen.mode = 0666
listen.backlog = 511
clear_env = no
pm = static
pm.max_children = 4
"""

HAMSTER_HEAD = """[server]
listen = "127.0.0.1:8080"
[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]
[[hosts.locations]]
path = "/"
"""


class Arms:
    """The command, environment and PHP-FPM need of every arm, by group."""

    def __init__(self, config, work):
        self.config, self.work = config, work
        os.chmod(work, 0o755)
        self.ini = fl.write(f"{work}/php.ini", PHP_INI)
        self.text = fl.text_root(work)
        os.makedirs(f"{work}/script")
        fl.write(f"{work}/script/index.php", fl.PER_REQUEST_SCRIPT)
        fl.write(f"{work}/worker.php", ROADRUNNER_WORKER % config["roadrunner_vendor"])
        fl.write(f"{work}/fpm.conf", FPM_POOL.format(work=work))
        self.environment = dict(os.environ, PHPRC=self.ini)

    def hamster(self, name, body):
        path = fl.write(f"{self.work}/hamster_{name}.toml", HAMSTER_HEAD + body)
        return [f"{self.config['hamster']}/bin/hamster-wheel", "--config", path]

    def hamster_worker(self, workers):
        return self.hamster(f"w{workers}", f"""handler = "php_worker"
[hosts.locations.php]
executable = "{self.config['php']}"
script = "{self.config['hamster']}/php-worker/worker.php"
workers = {workers}
queue_capacity = 64
[hosts.locations.php.env]
PHPRC = "{self.ini}"
""")

    def hamster_laravel(self):
        env = "".join(f'{k} = "{v}"\n' for k, v in fl.LARAVEL_ENV.items())
        return self.hamster("laravel", f"""handler = "php_worker"
[hosts.locations.php]
executable = "{self.config['php']}"
script = "{self.config['hamster']}/php-worker/laravel_worker.php"
workers = 4
queue_capacity = 64
request_timeout = 120
respond_before_cleanup = true
[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "{self.config['laravel']}"
PHPRC = "{self.ini}"
{env}""")

    def roadrunner(self, name, workers, http="", command=None):
        command = command or f"{self.config['php']} -d extension={self.config['protobuf']} {self.work}/worker.php"
        path = fl.write(f"{self.work}/rr_{name}.yaml",
                        f'version: "3"\nserver:\n  command: "{command}"\n'
                        f'http:\n  address: 127.0.0.1:8080\n{http}  pool:\n    num_workers: {workers}\n'
                        '    max_jobs: 0\nlogs:\n  mode: production\n  level: error\n')
        return [self.config["roadrunner"], "serve", "-c", path, "-w",
                self.config["laravel_roadrunner"] if name == "laravel" else self.work]

    def apache(self, arm, name, root, front="", compress=False, htaccess=False):
        mpm, setup = APACHE_SETUPS[arm]
        modules = self.config["apache_modules"]
        if mpm == "prefork":
            setup += (f'LoadModule php_module {modules}/libphp.so\nPHPIniDir "{self.work}"\n'
                      '<FilesMatch "\\.php$">\n    SetHandler application/x-httpd-php\n</FilesMatch>\n')
        else:
            setup += (f"LoadModule proxy_module {modules}/mod_proxy.so\n"
                      f"LoadModule proxy_fcgi_module {modules}/mod_proxy_fcgi.so\n"
                      '<Proxy "fcgi://localhost">\n    ProxySet flushpackets=on\n</Proxy>\n'
                      f'<FilesMatch "\\.php$">\n    SetHandler "proxy:unix:{self.work}/fpm.sock|fcgi://localhost"\n'
                      "</FilesMatch>\n")
        directory = "AllowOverride All" if htaccess else f"AllowOverride None\n    {front}"
        text = APACHE_COMMON.format(
            work=self.work, mpm=mpm, modules=modules, setup=setup, root=root, directory=directory,
            compress="AddOutputFilterByType DEFLATE text/html" if compress else "")
        return [*self.config["apache"], "-f", fl.write(f"{self.work}/{arm}_{name}.conf", text),
                "-DFOREGROUND"]

    def apaches(self, name, root, front="", **options):
        # Debian's setup leaves the front controller to the application's own
        # .htaccess where it has one (Laravel); the others have it in the config.
        return {arm: (self.apache(arm, name, root, front, htaccess=arm == "apache" and name == "laravel",
                                  **options), arm == "apache_event") for arm in APACHE_SETUPS}

    def group(self, group, workers=4):
        """{arm: (command, needs PHP-FPM)}"""
        c, static = self.config, '  middleware: ["{}static"]\n  static:\n    dir: "{}"\n    forbid: [".php"]\n'
        script = "FallbackResource /index.php"
        if group == "static":
            return {"hamster": (self.hamster("static", f'handler = "static"\nroot = "{REPO}/public"\n'), False),
                    "roadrunner": (self.roadrunner("static", 1, static.format("", f"{REPO}/public")), False),
                    **self.apaches("static", f"{REPO}/public")}
        if group in ("worker", "stream"):
            return {"hamster": (self.hamster_worker(workers), False),
                    "roadrunner": (self.roadrunner(f"w{workers}", workers), False),
                    **self.apaches("script", f"{self.work}/script", script)}
        if group == "classic":
            return {"hamster": (self.hamster("classic", f"""handler = "fastcgi"
root = "{REPO}/fixtures/php-cgi"
[hosts.locations.fastcgi]
servers = ["unix:{self.work}/fpm.sock"]
concurrency = 4
index = "bench.php"
"""), True), **self.apaches("classic", f"{REPO}/fixtures/php-cgi")}
        if group == "compress":
            return {"hamster": (self.hamster("compress", f'handler = "static"\nroot = "{self.text}"\n'
                                             'compress = ["zstd", "br", "gzip"]\n'), False),
                    "roadrunner": (self.roadrunner("compress", 1, static.format('compression", "', self.text)),
                                   False),
                    **self.apaches("compress", self.text, compress=True)}
        octane = (f"{c['php']} -d extension={c['protobuf']} "
                  f"{c['laravel_roadrunner']}/vendor/bin/roadrunner-worker")
        return {"hamster": (self.hamster_laravel(), False),
                "roadrunner": (self.roadrunner("laravel", 4, static.format(
                    "", f"{c['laravel_roadrunner']}/public"), octane), False),
                **self.apaches("laravel", f"{c['laravel_apache']}/public", FRONT_CONTROLLER)}

    def environment_for(self, group, arm):
        if group != "laravel":
            return self.environment
        environment = dict(self.environment, **fl.LARAVEL_ENV)
        if arm == "roadrunner":
            environment.update(APP_BASE_PATH=self.config["laravel_roadrunner"], LARAVEL_OCTANE="1")
        return environment


# group, cell, path, concurrency, workers, status, method, body, header
PLAN = [
    ("static", "static 22 B C1", "/", 1, 1, 200, "GET", None),
    ("static", "static 22 B C32", "/", 32, 1, 200, "GET", None),
    ("worker", "worker hello W1 C1", "/hello", 1, 1, 200, "GET", None),
    ("worker", "worker json W1 C1", "/json", 1, 1, 200, "GET", None),
    ("worker", "worker echo 12 B W1 C1", "/echo", 1, 1, 201, "POST", "hello world!"),
    ("worker", "worker hello W4 C4", "/hello", 4, 4, 200, "GET", None),
    ("worker", "worker hello W4 C32", "/hello", 32, 4, 200, "GET", None),
    ("stream", "stream sse 20 events W4 C16", "/sse?chunks=20", 16, 4, 200, "GET", None),
    ("stream", "stream sse 20 events W4 C64", "/sse?chunks=20", 64, 4, 200, "GET", None),
    ("stream", "stream 1 MiB in 64 KiB pieces W4 C16", "/stream?chunks=16&bytes=65536", 16, 4, 200,
     "GET", None),
    ("classic", "classic hello 4 C1", "/bench.php", 1, 4, 200, "GET", None),
    ("classic", "classic json 4 C16", "/bench.php?workload=json", 16, 4, 200, "GET", None),
    ("compress", "compress html 32 KiB C1", "/page.html", 1, 1, 200, "GET", None),
    ("compress", "compress html 32 KiB C32", "/page.html", 32, 1, 200, "GET", None),
    ("laravel", "laravel /login W4 C1", "/login", 1, 4, 200, "GET", None),
    ("laravel", "laravel /login W4 C16", "/login", 16, 4, 200, "GET", None),
    ("laravel", "laravel welcome W4 C1", "/", 1, 4, 200, "GET", None),
    ("laravel", "laravel welcome W4 C16", "/", 16, 4, 200, "GET", None),
]


def oha(client, path, seconds, concurrency, method, body, headers):
    command = [*client, "oha", "--no-tui", "--output-format", "json", "-z", f"{seconds}s",
               "-c", str(concurrency), "-m", method]
    command += ["-d", body] if body is not None else []
    command += [part for header in headers for part in ("-H", header)]
    done = subprocess.run([*command, f"http://127.0.0.1:8080{path}"], check=True, capture_output=True,
                          text=True)
    return json.loads(done.stdout)


def run(arms, command, needs_fpm, environment, pin, action):
    servers = pin[0] if pin else None
    processes = []
    socket = f"{arms.work}/fpm.sock"
    try:
        if needs_fpm:
            if os.path.exists(socket):
                os.remove(socket)
            processes.append(subprocess.Popen(
                fl.pinned(servers, [*arms.config["fpm"], "-F", "-R", "-y", f"{arms.work}/fpm.conf",
                                    "-c", arms.ini]),
                env=environment, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
            deadline = time.time() + 10
            while not os.path.exists(socket):
                if time.time() > deadline:
                    raise RuntimeError("php-fpm never created its socket")
                time.sleep(0.05)
        # A session of its own: prefork signals its whole process group on stop.
        processes.append(subprocess.Popen(fl.pinned(servers, command), env=environment,
                                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                          start_new_session=True))
        lh.wait_for_port(8080)
        time.sleep(0.4)
        return action([process.pid for process in processes])
    finally:
        for process in reversed(processes):
            process.terminate()
            process.wait(20)
        time.sleep(0.3)


def measure(pids, client, path, seconds, warm, concurrency, status, method, body, headers):
    oha(client, path, warm, max(4, min(concurrency, 16)), method, body, headers)
    time.sleep(0.2)

    def ticks():
        return {k: v for pid in pids for k, v in lh.cpu_ticks(pid).items()}
    before = ticks()
    result = oha(client, path, seconds, concurrency, method, body, headers)
    after = ticks()
    codes = result["statusCodeDistribution"]
    answered = sum(codes.values())
    errors = {k: v for k, v in result.get("errorDistribution", {}).items() if "deadline" not in k}
    cpu = sum(v - before.get(p, 0) for p, v in after.items()) / lh.TICK * 1e6 / answered
    return dict(rps=answered / result["summary"]["total"], cpu_us=cpu,
                p50=result["latencyPercentiles"]["p50"] * 1e3, p99=result["latencyPercentiles"]["p99"] * 1e3,
                pss_mib=sum(lh.pss_kib(p) for p in after) / 1024, processes=len(after),
                unexpected=answered - codes.get(str(status), 0), errors=sum(errors.values()))


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("config")
    parser.add_argument("groups", nargs="*")
    parser.add_argument("--pin", action="store_true")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--seconds", type=float, default=3)
    parser.add_argument("--only", default="")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    with open(args.config) as handle:
        config = json.load(handle)
    pin = fl.cpu_halves() if args.pin else None
    client = fl.pinned(pin[1] if pin else None, ())
    with tempfile.TemporaryDirectory(prefix="servers-") as work:
        arms = Arms(config, work)
        for group, cell, path, concurrency, workers, status, method, body in PLAN:
            if (args.groups and group not in args.groups) or args.only not in cell:
                continue
            table = arms.group(group, workers)
            headers = (fl.ACCEPT,) if group == "compress" else ()
            rows = {arm: [] for arm in table}
            for index in range(1 if args.check else args.runs):
                for arm in (list(table) if index % 2 == 0 else list(table)[::-1]):
                    command, needs_fpm = table[arm]
                    # RoadRunner hands a directory request to PHP.
                    arm_path = "/index.html" if (group, arm) == ("static", "roadrunner") else path
                    if args.check:
                        def action(pids):
                            return subprocess.run(
                                ["curl", "-s", "-i", "-X", method, *(["-d", body] if body else []),
                                 *(x for h in headers for x in ("-H", h)), f"http://127.0.0.1:8080{arm_path}"],
                                capture_output=True).stdout
                        head, _, page = run(arms, command, needs_fpm, arms.environment_for(group, arm), pin,
                                            action).partition(b"\r\n\r\n")
                        print(f"{cell} | {arm} | {len(page)} B | " + " | ".join(head.decode().split("\r\n")),
                              flush=True)
                        continue
                    warm = 4 if group == "laravel" else 1.5
                    rows[arm].append(run(
                        arms, command, needs_fpm, arms.environment_for(group, arm), pin,
                        lambda pids: measure(pids, client, arm_path, args.seconds, warm, concurrency, status,
                                             method, body, headers)))
            if args.check:
                continue
            for arm, runs in rows.items():
                print(json.dumps(dict(
                    cell=cell, server=arm, pin=f"servers {pin[0]}, oha {pin[1]}" if pin else None,
                    concurrency=concurrency, seconds=args.seconds, rps=[round(r["rps"]) for r in runs],
                    **{k: round(statistics.median(r[k] for r in runs), 3)
                       for k in ("p50", "p99", "cpu_us", "pss_mib", "processes")},
                    unexpected=sum(r["unexpected"] for r in runs), errors=sum(r["errors"] for r in runs))),
                    flush=True)


if __name__ == "__main__":
    main()
