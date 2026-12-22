#!/usr/bin/env python3
"""Hamster against FrankenPHP on the same Linux host, same cells, interleaved.

Each cell runs both servers three times in the order H F F H H F, a fresh
server per run, with the measurement method of linux_http.py (oha, CPU from
/proc for the whole process tree, RSS at the end of the run). The FrankenPHP
configuration and worker script are written to a temporary directory; the
worker answers /hello, /json, /echo, /sse and /stream exactly as
fixtures/php-worker/worker.php does.

  benchmarks/frankenphp_linux.py --frankenphp PATH [--oha PATH]
      [--roadrunner PATH] [--laravel APP] [--cleanup-before-response]
      [--compress] [--prefork] [--fpm PATH] [--pin]
      [--apache PATH [--apache-php-module PATH] [--apache-php-conf-d DIR]]
      [--skip-frankenphp] [--symfony APP] [GROUP ...]

GROUP is static, worker, stream, classic, compress, laravel, rows, app,
symfony or all (the default; laravel, rows and app only with --laravel,
symfony only with --symfony, and all leaves rows, app and symfony out because
each run takes several minutes). The stream group sends responses of unknown
length piece by piece: Hamster's worker with STREAM frames, FrankenPHP's with
echo and flush(). The compress group serves a 32 KiB HTML page
(the start of doc/CONFIGURATION.md) compressed at request time: Hamster with
`compress = ["zstd", "br", "gzip"]`, FrankenPHP with `encode zstd br gzip`,
both asked with Chrome's `Accept-Encoding: gzip, deflate, br, zstd`, so both
send zstd. --laravel names an Octane-enabled Laravel application such as
the one prepare_scratch_app.sh builds; the run copies Octane's FrankenPHP
worker stub into its public/ directory and removes it afterwards.
Hamster's Laravel pool runs with php.respond_before_cleanup, the order
FrankenPHP's Octane worker always uses (it sends the response, then runs
Octane's cleanup), so both servers do the same steps before the client has its
answer. --cleanup-before-response turns it off, Hamster's default for a pool,
to measure that order; Laravel rows record which. (--respond-before-cleanup,
the old switch, is still accepted and changes nothing.)
--prefork sets php.prefork on every Hamster PHP pool: the workers are forked
from one process that booted the application (Linux). Rows record it. Memory
is reported as RSS and as PSS summed over the process tree; with prefork the
workers share pages, so only PSS adds up to what the tree holds.
--fpm names a php-fpm binary: Hamster's classic cells then run through a
PHP-FPM pool of four static workers on a Unix domain socket instead of
`php-cgi` with PHP_FCGI_CHILDREN=4; classic rows record the backend.
--jit turns on PHP's tracing JIT for both servers in the Laravel cells.
--php names the PHP CLI Hamster's Laravel pool runs (default php/8.5/php);
FrankenPHP always runs the PHP it embeds. Laravel rows record both settings.
--compress turns on the same request-time compression for both servers in the
Laravel cells and sends the same Accept-Encoding; Laravel rows record it.
The rows group runs laravel_rows.py on the application first and measures
GET /rows: one million database rows rendered by Blade into one 140 MB page,
with no pagination. Use a FrankenPHP whose PHP matches php/8.5/php so both
servers run the same PHP. Build release first. Ports 8080 and 9101 must be free.

--roadrunner names a RoadRunner `rr` binary (the official release archive) and
adds it as a third arm wherever it can serve the same thing: the static,
worker and compress groups. Its workers run benchmarks/roadrunner/worker.php
with the PHP Hamster's workers use (--php), through spiral/roadrunner-http's
HttpWorker; run `composer install` in benchmarks/roadrunner first. RoadRunner
serves a directory request to PHP, so its static cells ask for /index.html,
the file the other two serve for /. Its compress cells use the `compression`
middleware of RoadRunner 3.5 or later in front of `static`. RoadRunner runs no
per-request CGI scripts (it accepts FastCGI but does not call it), so the
classic group has no RoadRunner arm; the laravel and rows groups have none
either, since they would need an Octane application built for RoadRunner.
With three arms each cell runs H F R R F H H F R.
--pin splits the CPUs this process may use in two halves and runs every
server process (Hamster, FrankenPHP, RoadRunner, php-cgi or PHP-FPM) on the
first half and oha on the second, through `taskset`. Without it the servers
and oha share every CPU, and on a small host oha's own work (receiving each
response, about half of four vCPUs for small files) decides much of the
rate. Each server sizes its threads from the CPUs it is given (Hamster and
Tokio, Go's GOMAXPROCS). Rows record the split as "pin".
--apache names an Apache httpd binary (`/usr/sbin/apache2` on Debian and
Ubuntu, `httpd` elsewhere) and adds the traditional PHP setup as another arm,
configured as a basic XAMPP install is: the prefork MPM with mod_php
(--apache-php-module, default the Debian path of libphp8.3.so), Apache's own
default process and keep-alive settings (StartServers 5, MinSpareServers 5,
MaxSpareServers 10, MaxRequestWorkers 250, MaxConnectionsPerChild 0;
KeepAlive On, MaxKeepAliveRequests 100, KeepAliveTimeout 5), .htaccess files
allowed with mod_rewrite loaded, and PHP with the extensions the
distribution enables for mod_php (--apache-php-conf-d, default
/etc/php/8.3/apache2/conf.d) but without OPcache. It serves the static,
worker, stream, classic and laravel groups: every request runs a PHP script
from the start, since mod_php has no persistent workers, so its worker and
stream cells run the routes of the FrankenPHP worker as a plain script, its
classic cells run fixtures/php-cgi/bench.php, and its Laravel cells run the
application's public/index.php through its own .htaccess. The Laravel cells
add a second Apache arm with OPcache ("apache_opcache"), as a production
site would run it, and give Apache without OPcache 500 requests a run. It has
no compress arm (Apache has no zstd, and a basic XAMPP install compresses
nothing). Like the other arms it writes no access log, and PHP runs with
output_buffering=0 so flush() sends each piece. Rows record "apache".
--skip-frankenphp leaves FrankenPHP out, for example from the Laravel cells
when its embedded PHP cannot boot the application.
The app group runs laravel_app.py on the application first and measures
pages that do what a real application does on each request: GET /bench/db
reads 20 rows by primary key from SQLite and returns JSON, GET /bench/session
reads and writes a file session per client connection, and POST /bench/upload
takes a 256 KiB multipart file and hashes it. --symfony names a Symfony Demo
application (`composer create-project symfony/symfony-demo`, prod
environment, cache warmed, assets compiled); the symfony group measures its
blog index (Doctrine query of the latest posts with tags, Twig) and one blog
post with its comments, through fixtures/php-worker/symfony_worker.php for
Hamster. Both groups run against Apache with and without OPcache; neither
has a FrankenPHP or RoadRunner arm (FrankenPHP's embedded PHP 8.6 cannot boot
the scratch Laravel application, and neither has a worker set up for these
applications here).
RoadRunner sends each request's context to PHP as protobuf. Without the C
extension, `google/protobuf` decodes it in PHP (about 40 µs a request on the
2026-12-19 host); --roadrunner-protobuf PATH loads a built `protobuf.so` into
RoadRunner's workers only, and its rows record it.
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
import laravel_app  # noqa: E402
import laravel_rows  # noqa: E402
import linux_http as lh  # noqa: E402

REPO = lh.REPO
HAMSTER = f"{REPO}/target/release/hamster-wheel"
SITE = "http://127.0.0.1:8080, http://localhost:8080"
ACCEPT = "Accept-Encoding: gzip, deflate, br, zstd"
TEXT_PAGE_BYTES = 32 * 1024

WORKER = r"""<?php

declare(strict_types=1);

// FrankenPHP counterpart of the hello, json and echo routes of
// fixtures/php-worker/worker.php: same bodies, statuses and headers.
$requestCount = 0;
$handler = static function () use (&$requestCount): void {
    $requestCount++;
    $path = parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);
    parse_str($_SERVER['QUERY_STRING'] ?? '', $query);
    switch ($path) {
        case '/json':
            header('Content-Type: application/json');
            echo json_encode(['message' => 'Hello from PHP'], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            break;
        case '/echo':
            http_response_code(201);
            header('Content-Type: application/octet-stream');
            header('X-Php-Worker: persistent');
            header('X-Repeat: one');
            header('X-Repeat: two', false);
            echo file_get_contents('php://input');
            break;
        case '/sse':
        case '/stream':
            // The streamed routes: ?chunks=N pieces, each flushed as written;
            // /sse as events after an opening comment, /stream as ?bytes=N.
            $sse = $path === '/sse';
            header($sse ? 'Content-Type: text/event-stream' : 'Content-Type: text/plain; charset=utf-8');
            header('Cache-Control: no-cache');
            if ($sse) {
                echo ": open\n\n";
                flush();
            }
            $bytes = (int) ($query['bytes'] ?? 0);
            $piece = $bytes > 0 ? substr(str_repeat('0123456789abcdef', intdiv($bytes, 16) + 1), 0, $bytes) : '';
            for ($index = 0, $chunks = (int) ($query['chunks'] ?? 3); $index < $chunks; $index++) {
                echo $bytes > 0 ? $piece : ($sse ? "data: event {$index}\n\n" : "chunk {$index}\n");
                flush();
            }
            break;
        default:
            header('Content-Type: text/plain; charset=utf-8');
            echo 'Hello from PHP';
    }
};
while (frankenphp_handle_request($handler)) {
}
"""

LARAVEL_ENV = {
    "APP_ENV": "production",
    "APP_DEBUG": "false",
    "SESSION_DRIVER": "array",
    "CACHE_STORE": "array",
    "LOG_CHANNEL": "stderr",
    "LOG_LEVEL": "error",
    "HAMSTER_PMS_PROBE": "1",
    # Octane's frankenphp-worker.php restarts its worker every MAX_REQUESTS
    # (default 1000) regardless of FrankenPHP's own settings; Hamster's
    # laravel_worker.php never recycles on a count. Pin it out of the way so
    # both arms measure warm workers.
    "MAX_REQUESTS": "1000000",
}

PHP_INI = """memory_limit = 512M
display_errors = stderr
display_startup_errors = stderr
log_errors = Off
error_reporting = E_ALL
; Laravel cells only. OPcache on for both servers: the CLI worker needs enable_cli,
; FrankenPHP's embed SAPI uses opcache.enable.
opcache.enable = 1
opcache.enable_cli = 1
"""

# --jit: the same tracing JIT for both servers in the Laravel cells.
JIT_INI = """opcache.jit = tracing
opcache.jit_buffer_size = 128M
"""


def write(path, text):
    with open(path, "w") as handle:
        handle.write(text)
    return path


def caddyfile(global_block, site_block):
    return f"{{\n\tadmin off\n\tauto_https off\n{global_block}}}\n{SITE} {{\n{site_block}}}\n"


def text_root(directory):
    """A directory holding page.html, 32 KiB of real prose and markup."""
    root = os.path.join(directory, "text")
    os.makedirs(root)
    with open(os.path.join(REPO, "doc", "CONFIGURATION.md"), "rb") as source:
        page = b"<!doctype html><html><body><pre>\n" + source.read()
    with open(os.path.join(root, "page.html"), "wb") as handle:
        handle.write(page[:TEXT_PAGE_BYTES])
    return root


def frankenphp_configs(directory, laravel, compress):
    worker_root = os.path.join(directory, "worker")
    os.makedirs(worker_root)
    write(os.path.join(worker_root, "index.php"), WORKER)
    encode = "\tencode zstd br gzip\n"
    paths = {
        "static": caddyfile("", f"\troot * {REPO}/public\n\tfile_server\n"),
        "compress_static": caddyfile(
            "", f"\troot * {os.path.join(directory, 'text')}\n{encode}\tfile_server\n"),
        "classic": caddyfile("\tfrankenphp {\n\t\tnum_threads 4\n\t}\n",
                             f"\troot * {REPO}/fixtures/php-cgi\n\tphp_server {{\n\t\tindex bench.php\n\t}}\n"),
    }
    for workers in (1, 4):
        paths[f"worker_w{workers}"] = caddyfile(
            f"\tfrankenphp {{\n\t\tnum_threads {workers + 1}\n\t\tworker {{\n"
            f"\t\t\tfile {worker_root}/index.php\n\t\t\tnum {workers}\n\t\t}}\n\t}}\n",
            f"\troot * {worker_root}\n\tphp_server\n")
    if laravel:
        env = "".join(f"\t\t\tenv {k} {v}\n" for k, v in LARAVEL_ENV.items())
        paths["laravel"] = caddyfile(
            "\tfrankenphp {\n\t\tnum_threads 5\n\t\tworker {\n"
            f"\t\t\tfile \"{laravel}/public/frankenphp-worker.php\"\n\t\t\tnum 4\n"
            f"\t\t\tenv APP_BASE_PATH \"{laravel}\"\n\t\t\tenv APP_PUBLIC_PATH \"{laravel}/public\"\n"
            f"\t\t\tenv LARAVEL_OCTANE 1\n{env}\t\t}}\n\t}}\n",
            (encode if compress else "")
            + f"\troute {{\n\t\troot * \"{laravel}/public\"\n\t\tphp_server {{\n"
            "\t\t\tindex frankenphp-worker.php\n\t\t\ttry_files {path} frankenphp-worker.php\n"
            "\t\t\tresolve_root_symlink\n\t\t}\n\t}\n")
    return {name: write(os.path.join(directory, f"{name}.Caddyfile"), text)
            for name, text in paths.items()}


# The FrankenPHP worker's routes as a script that answers one request, for
# servers that start PHP afresh for every request (Apache with mod_php).
PER_REQUEST_SCRIPT = WORKER.replace("while (frankenphp_handle_request($handler)) {\n}\n",
                                    "$handler();\n")
assert PER_REQUEST_SCRIPT != WORKER

APACHE_PHP_MODULE = "/usr/lib/apache2/modules/libphp8.3.so"
# The extensions the distribution enables for mod_php (Debian and Ubuntu).
APACHE_PHP_CONF_D = "/etc/php/8.3/apache2/conf.d"
APACHE_MODULES = "/usr/lib/apache2/modules"

# A basic XAMPP install: Apache's stock httpd.conf, extra/httpd-mpm.conf and
# extra/httpd-default.conf values with the prefork MPM and mod_php; like
# XAMPP's htdocs, every document root allows .htaccess files (AllowOverride
# All) and mod_rewrite is loaded.
APACHE_CONF = """ServerRoot "{directory}"
Listen 127.0.0.1:8080
ServerName localhost
PidFile "{directory}/apache.pid"
ErrorLog "{directory}/apache_error.log"
LogLevel warn
LoadModule mpm_prefork_module {modules}/mod_mpm_prefork.so
LoadModule authz_core_module {modules}/mod_authz_core.so
LoadModule mime_module {modules}/mod_mime.so
LoadModule dir_module {modules}/mod_dir.so
LoadModule env_module {modules}/mod_env.so
LoadModule rewrite_module {modules}/mod_rewrite.so
LoadModule headers_module {modules}/mod_headers.so
LoadModule php_module {php_module}
{user}
StartServers 5
MinSpareServers 5
MaxSpareServers 10
MaxRequestWorkers 250
MaxConnectionsPerChild 0
Timeout 60
KeepAlive On
MaxKeepAliveRequests 100
KeepAliveTimeout 5
TypesConfig /etc/mime.types
PHPIniDir "{ini_dir}"
{env}DocumentRoot "{root}"
<Directory "{root}">
    Require all granted
    AllowOverride All
    DirectoryIndex index.php index.html
    {fallback}
</Directory>
<FilesMatch "\\.php$">
    SetHandler application/x-httpd-php
</FilesMatch>
"""

# php.ini for mod_php: PHP's defaults, OPcache not loaded, unbuffered output.
APACHE_PHP_INI = """output_buffering = 0
display_errors = Off
log_errors = Off
"""

# The Laravel cells also run Apache with OPcache, as a production site would;
# memory_limit as the other servers' Laravel cells have it.
APACHE_LARAVEL_INI = "memory_limit = 512M\n"
APACHE_OPCACHE_INI = "zend_extension = opcache.so\nopcache.enable = 1\n"


def apache_scan_dir(directory, conf_d):
    """A copy of the distribution's mod_php conf.d without OPcache: the
    extensions a PHP install enables, as XAMPP's PHP has them built in."""
    scan = os.path.join(directory, "apache_conf_d")
    os.makedirs(scan)
    if conf_d and os.path.isdir(conf_d):
        for name in sorted(os.listdir(conf_d)):
            if name.endswith(".ini") and "opcache" not in name:
                shutil.copy(os.path.join(conf_d, name), scan)
    return scan


def apache_configs(directory, php_module, laravel=None, symfony=None):
    """Apache configs by name, readable by the user its children run as."""
    os.chmod(directory, 0o755)
    inis = {"apache_php": APACHE_PHP_INI,
            "apache_php_laravel": APACHE_PHP_INI + APACHE_LARAVEL_INI,
            "apache_php_laravel_opcache": APACHE_PHP_INI + APACHE_LARAVEL_INI + APACHE_OPCACHE_INI}
    for name, text in inis.items():
        os.makedirs(os.path.join(directory, name))
        write(os.path.join(directory, name, "php.ini"), text)
    script_root = os.path.join(directory, "apache_worker")
    os.makedirs(script_root)
    write(os.path.join(script_root, "index.php"), PER_REQUEST_SCRIPT)
    # As root Apache starts its children as an unprivileged user.
    user = "User www-data\nGroup www-data" if os.geteuid() == 0 else ""
    # name: (document root, directory extra, php.ini directory, environment)
    roots = {
        "static": (f"{REPO}/public", "", "apache_php", {}),
        "script": (script_root, "FallbackResource /index.php", "apache_php", {}),
        "classic": (f"{REPO}/fixtures/php-cgi", "", "apache_php", {}),
    }
    if laravel:
        # Laravel's own public/.htaccess routes every path that is not a file
        # to index.php, as on XAMPP (AllowOverride All, mod_rewrite).
        front = ""
        roots["laravel"] = (f"{laravel}/public", front, "apache_php_laravel", LARAVEL_ENV)
        roots["laravel_opcache"] = (f"{laravel}/public", front, "apache_php_laravel_opcache",
                                    LARAVEL_ENV)
    if symfony:
        # Symfony Demo ships no .htaccess; its front controller takes every
        # path that is not a file, as symfony/apache-pack's rules would.
        front = "FallbackResource /index.php"
        roots["symfony"] = (f"{symfony}/public", front, "apache_php_laravel", SYMFONY_ENV)
        roots["symfony_opcache"] = (f"{symfony}/public", front, "apache_php_laravel_opcache",
                                    SYMFONY_ENV)
    return {name: write(os.path.join(directory, f"apache_{name}.conf"),
                        APACHE_CONF.format(directory=directory, modules=APACHE_MODULES,
                                           php_module=php_module, user=user, root=root,
                                           fallback=fallback,
                                           ini_dir=os.path.join(directory, ini),
                                           env="".join(f"SetEnv {k} {v}\n"
                                                       for k, v in env.items())))
            for name, (root, fallback, ini, env) in roots.items()}


# Requests per run for Apache without OPcache in the Laravel cells.
APACHE_LARAVEL_REQUESTS = 500


def arm_is_slow(arm):
    return arm == "apache"


# Apache's config for each group it serves.
APACHE_CELLS = {"static": ("static",), "worker": ("script",), "stream": ("script",),
                "classic": ("classic",), "laravel": ("laravel", "laravel_opcache"),
                "app": ("laravel", "laravel_opcache"), "symfony": ("symfony", "symfony_opcache")}

# The groups that run a whole application; they share the Laravel cells' php.ini,
# request cap for Apache without OPcache, and recorded settings.
APP_GROUPS = ("laravel", "rows", "app", "symfony")
# Groups with no FrankenPHP arm.
NO_FRANKENPHP = ("app", "symfony")
SYMFONY_ENV = {"APP_ENV": "prod", "APP_DEBUG": "0"}
# A Symfony Demo post with comments; the fixtures give every post the same slugs.
SYMFONY_POST = "/en/blog/posts/lorem-ipsum-dolor-sit-amet-consectetur-adipiscing-elit"


def open_to_everyone(directory):
    """Lets Apache's www-data children write where the application writes."""
    for root, directories, files in os.walk(directory):
        for name in directories:
            os.chmod(os.path.join(root, name), 0o777)
        for name in files:
            os.chmod(os.path.join(root, name), 0o666)
    os.chmod(directory, 0o777)


ROADRUNNER_DIR = f"{REPO}/benchmarks/roadrunner"


def roadrunner_configs(directory, php, protobuf=None):
    """RoadRunner .rr.yaml files for the cells it can serve, by config name."""
    extension = f"-d extension={protobuf} " if protobuf else ""

    def rr(workers, http=""):
        return (f'version: "3"\nserver:\n  command: "{php} {extension}{ROADRUNNER_DIR}/worker.php"\n'
                f'http:\n  address: 127.0.0.1:8080\n{http}'
                f'  pool:\n    num_workers: {workers}\n'
                'logs:\n  mode: production\n  level: error\n')
    static = '  static:\n    dir: "{}"\n    forbid: [".php"]\n'
    texts = {
        "static": rr(1, '  middleware: ["static"]\n' + static.format(f"{REPO}/public")),
        "compress_static": rr(1, '  middleware: ["compression", "static"]\n'
                              + static.format(os.path.join(directory, "text"))),
        "worker_w1": rr(1),
        "worker_w4": rr(4),
    }
    return {name: write(os.path.join(directory, f"rr_{name}.yaml"), text)
            for name, text in texts.items()}


# RoadRunner's config and request path for each cell it serves.
ROADRUNNER_CELLS = {
    "static": ("static", {"/": "/index.html"}),
    "worker": (None, {}),
    "compress": ("compress_static", {}),
}


def hamster_compress_config(directory):
    return write(os.path.join(directory, "compress_static.toml"),
                 '[server]\nlisten = "127.0.0.1:8080"\n[[hosts]]\nname = "localhost"\n'
                 'aliases = ["127.0.0.1"]\n[[hosts.locations]]\npath = "/"\nhandler = "static"\n'
                 f'root = "{os.path.join(directory, "text")}"\n'
                 'compress = ["zstd", "br", "gzip"]\n')


def hamster_laravel_config(directory, laravel, php_ini, respond_before_cleanup, compress,
                           prefork=False, php=f"{REPO}/php/8.5/php"):
    env = "".join(f'{k} = "{v}"\n' for k, v in LARAVEL_ENV.items())
    early = "true" if respond_before_cleanup else "false"
    encodings = 'compress = ["zstd", "br", "gzip"]\n' if compress else ""
    return write(os.path.join(directory, "laravel.toml"),
                 '[server]\nlisten = "127.0.0.1:8080"\n[[hosts]]\nname = "localhost"\n'
                 'aliases = ["127.0.0.1"]\n[[hosts.locations]]\npath = "/"\nhandler = "php_worker"\n'
                 f'{encodings}[hosts.locations.php]\nexecutable = "{php}"\n'
                 f'script = "{REPO}/fixtures/php-worker/laravel_worker.php"\nworkers = 4\n'
                 f'queue_capacity = 64\nrequest_timeout = 120\n'
                 f'respond_before_cleanup = {early}\n'
                 + ('prefork = true\n' if prefork else '') +
                 f'[hosts.locations.php.env]\nHAMSTER_LARAVEL_PATH = "{laravel}"\n'
                 f'PHPRC = "{php_ini}"\n{env}')


def hamster_symfony_config(directory, symfony, php_ini, prefork=False,
                           php=f"{REPO}/php/8.5/php"):
    env = "".join(f'{k} = "{v}"\n' for k, v in SYMFONY_ENV.items())
    return write(os.path.join(directory, "symfony.toml"),
                 '[server]\nlisten = "127.0.0.1:8080"\n[[hosts]]\nname = "localhost"\n'
                 'aliases = ["127.0.0.1"]\n[[hosts.locations]]\npath = "/"\nhandler = "php_worker"\n'
                 f'[hosts.locations.php]\nexecutable = "{php}"\n'
                 f'script = "{REPO}/fixtures/php-worker/symfony_worker.php"\nworkers = 4\n'
                 'queue_capacity = 64\nrequest_timeout = 120\n'
                 + ('prefork = true\n' if prefork else '') +
                 f'[hosts.locations.php.env]\nHAMSTER_SYMFONY_PATH = "{symfony}"\n'
                 f'PHPRC = "{php_ini}"\n{env}')


FPM_POOL = """[global]
pid = {directory}/fpm.pid
error_log = {directory}/fpm.log
daemonize = no
[bench]
listen = {socket}
listen.backlog = 511
pm = static
pm.max_children = 4
php_admin_value[output_buffering] = 0
"""


def fpm_socket(directory):
    return os.path.join(directory, "fpm.sock")


def start_fpm(fpm, directory, cpus=None):
    config = write(os.path.join(directory, "fpm.conf"),
                   FPM_POOL.format(directory=directory, socket=fpm_socket(directory)))
    process = subprocess.Popen(pinned(cpus, [fpm, "-F", "-R", "-y", config, "-p", directory]),
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 10
    while not os.path.exists(fpm_socket(directory)):
        if time.time() > deadline:
            raise RuntimeError("php-fpm never created its socket")
        time.sleep(0.05)
    return process


def cpu_halves():
    """The CPUs this process may use, split for --pin: servers, then oha."""
    cpus = sorted(os.sched_getaffinity(0))
    if len(cpus) < 2:
        raise SystemExit("--pin needs at least two CPUs")
    half = len(cpus) // 2
    return ",".join(map(str, cpus[:half])), ",".join(map(str, cpus[half:]))


def pinned(cpus, command):
    """`command` run on `cpus` through taskset, or as it is without a split."""
    return ["taskset", "-c", cpus, *command] if cpus else list(command)


def measure(oha, command, environment, path, requests, concurrency, expected, method, body,
            fastcgi, warmup, headers=(), fpm=None, pin=None):
    server_cpus, client_cpus = pin or (None, None)
    command = pinned(server_cpus, command)
    client = pinned(client_cpus, ())
    cgi = None
    if fastcgi and fpm:
        cgi = start_fpm(*fpm, server_cpus)
    elif fastcgi:
        cgi_environment = dict(os.environ, PHP_FCGI_CHILDREN="4", PHP_FCGI_MAX_REQUESTS="0")
        cgi = subprocess.Popen(pinned(server_cpus, [f"{REPO}/php/8.5/php-cgi", "-d",
                                                    "output_buffering=0", "-b",
                                                    f"127.0.0.1:{lh.FASTCGI_PORT}"]),
                               env=cgi_environment,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        lh.wait_for_port(lh.FASTCGI_PORT)
    # A session of its own: Apache's prefork MPM signals its whole process
    # group when it stops, which would otherwise include this script.
    server = subprocess.Popen(command, env=environment, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, start_new_session=True)
    try:
        lh.wait_for_port(8080)
        time.sleep(0.5)
        lh.load(oha, path, warmup, min(concurrency, 8), method, body, headers, client)
        time.sleep(0.3)
        before = lh.cpu_ticks(server.pid)
        cgi_before = lh.cpu_ticks(cgi.pid) if cgi else {}
        result = lh.load(oha, path, requests, concurrency, method, body, headers, client)
        after = lh.cpu_ticks(server.pid)
        cgi_after = lh.cpu_ticks(cgi.pid) if cgi else {}
        cpu = sum(v - before.get(p, 0) for p, v in after.items()) / lh.TICK
        cpu += sum(v - cgi_before.get(p, 0) for p, v in cgi_after.items()) / lh.TICK
        rss = sum(lh.rss_kib(p) for p in after) + sum(lh.rss_kib(p) for p in cgi_after)
        pss = sum(lh.pss_kib(p) for p in after) + sum(lh.pss_kib(p) for p in cgi_after)
        percentiles = result["latencyPercentiles"]
        return dict(rps=result["summary"]["requestsPerSec"], p50=percentiles["p50"] * 1e3,
                    p95=percentiles["p95"] * 1e3, p99=percentiles["p99"] * 1e3,
                    cpu_us=cpu * 1e6 / requests, rss_mib=rss / 1024, pss_mib=pss / 1024,
                    unexpected=requests - result["statusCodeDistribution"].get(str(expected), 0),
                    errors=sum(result.get("errorDistribution", {}).values()))
    finally:
        server.terminate()
        server.wait(15)
        if cgi:
            cgi.terminate()
            cgi.wait(10)
        time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("groups", nargs="*", default=["all"])
    parser.add_argument("--frankenphp", required=True)
    parser.add_argument("--roadrunner")
    parser.add_argument("--roadrunner-protobuf")
    parser.add_argument("--oha", default="oha")
    parser.add_argument("--pin", action="store_true")
    parser.add_argument("--laravel")
    parser.add_argument("--cleanup-before-response", dest="respond_before_cleanup",
                        action="store_false")
    parser.add_argument("--respond-before-cleanup", dest="respond_before_cleanup",
                        action="store_true")
    parser.add_argument("--compress", action="store_true")
    parser.add_argument("--prefork", action="store_true")
    parser.add_argument("--fpm")
    parser.add_argument("--jit", action="store_true")
    parser.add_argument("--php", default=f"{REPO}/php/8.5/php")
    parser.add_argument("--apache")
    parser.add_argument("--apache-php-module", default=APACHE_PHP_MODULE)
    parser.add_argument("--apache-php-conf-d", default=APACHE_PHP_CONF_D)
    parser.add_argument("--skip-frankenphp", action="store_true")
    parser.add_argument("--symfony")
    args = parser.parse_args()
    frankenphp = os.path.abspath(args.frankenphp)
    roadrunner = os.path.abspath(args.roadrunner) if args.roadrunner else None
    if roadrunner and not os.path.isdir(os.path.join(ROADRUNNER_DIR, "vendor")):
        parser.error(f"run `composer install` in {ROADRUNNER_DIR} first")
    laravel = os.path.abspath(args.laravel) if args.laravel else None
    symfony = os.path.abspath(args.symfony) if args.symfony else None
    pin = cpu_halves() if args.pin else None
    groups = args.groups
    if "all" in groups:
        groups = ["static", "worker", "stream", "classic", "compress"] + (["laravel"] if laravel else [])
    if ("laravel" in groups or "rows" in groups or "app" in groups) and not laravel:
        parser.error("the laravel, rows and app groups need --laravel")
    if "symfony" in groups and not symfony:
        parser.error("the symfony group needs --symfony")
    if "app" in groups:
        laravel_app.install(laravel)
    if "symfony" in groups and args.apache:
        open_to_everyone(os.path.join(symfony, "var"))
    if "rows" in groups:
        laravel_rows.install(laravel, laravel_rows.DEFAULT_ROWS)

    with tempfile.TemporaryDirectory(prefix="hamster-vs-frankenphp-") as directory:
        hamster_configs = lh.configs(directory, args.prefork)
        hamster_configs["compress_static"] = hamster_compress_config(directory)
        fpm = (os.path.abspath(args.fpm), directory) if args.fpm else None
        if fpm:
            with open(hamster_configs["fcgi"]) as file:
                text = file.read().replace(f'"127.0.0.1:{lh.FASTCGI_PORT}"',
                                           f'"unix:{fpm_socket(directory)}"')
            hamster_configs["fcgi"] = write(os.path.join(directory, "fcgi_fpm.toml"), text)
        text_root(directory)
        caddy = frankenphp_configs(directory, laravel, args.compress)
        rr_protobuf = (os.path.abspath(args.roadrunner_protobuf)
                       if args.roadrunner_protobuf else None)
        rr_configs = (roadrunner_configs(directory, os.path.abspath(args.php), rr_protobuf)
                      if roadrunner else {})
        apache = os.path.abspath(args.apache) if args.apache else None
        apache_confs = (apache_configs(directory, args.apache_php_module, laravel, symfony)
                        if apache else {})
        # The distribution's extensions without OPcache; the opcache arm loads
        # it from its own php.ini.
        apache_environment = (dict(os.environ, PHP_INI_SCAN_DIR=apache_scan_dir(
            directory, args.apache_php_conf_d)) if apache else None)
        php_ini = write(os.path.join(directory, "php.ini"), PHP_INI + (JIT_INI if args.jit else ""))
        stub = None
        upload = laravel_app.upload_body(directory)
        if symfony:
            hamster_configs["symfony"] = hamster_symfony_config(directory, symfony, php_ini,
                                                               args.prefork,
                                                               os.path.abspath(args.php))
        if laravel:
            hamster_configs["laravel"] = hamster_laravel_config(directory, laravel, php_ini,
                                                               args.respond_before_cleanup,
                                                               args.compress, args.prefork,
                                                               os.path.abspath(args.php))
            stub = os.path.join(laravel, "public", "frankenphp-worker.php")
            if os.path.exists(stub):
                stub = None  # the application ships its own; leave it alone
            else:
                shutil.copy(os.path.join(laravel, "vendor/laravel/octane/src/Commands/stubs/"
                                                  "frankenphp-worker.php"), stub)
        # Only the Laravel cells load php.ini; the Hamster worker gets it through
        # php.env, FrankenPHP through its own environment.
        # FrankenPHP releases before 1.14 put worker `env` values in $_SERVER but
        # not in getenv(), which the scratch probe provider reads; the process
        # environment carries them for every release.
        laravel_environment = dict(os.environ, PHPRC=php_ini, **LARAVEL_ENV)

        def hamster(name):
            return [HAMSTER, "--config", hamster_configs[name]]

        def franken(name):
            return [frankenphp, "run", "--config", caddy[name]]

        def road(name):
            return [roadrunner, "serve", "-c", rr_configs[name], "-w", directory]

        def httpd(name):
            return [apache, "-f", apache_confs[name], "-DFOREGROUND"]

        # group, cell, Hamster config, FrankenPHP config, path, requests, concurrency,
        # status, method, body
        plan = [
            ("static", "static 22 B C1", "static", "static", "/", 50000, 1, 200),
            ("static", "static 22 B C32", "static", "static", "/", 200000, 32, 200),
            ("worker", "worker hello W1 C1", "php_w1", "worker_w1", "/hello", 20000, 1, 200),
            ("worker", "worker json W1 C1", "php_w1", "worker_w1", "/json", 20000, 1, 200),
            ("worker", "worker echo 12 B W1 C1", "php_w1", "worker_w1", "/echo", 20000, 1, 201,
             "POST", "hello world!"),
            ("worker", "worker hello W4 C4", "php_w4", "worker_w4", "/hello", 50000, 4, 200),
            ("worker", "worker hello W4 C32", "php_w4", "worker_w4", "/hello", 50000, 32, 200),
            ("stream", "stream sse 20 events W4 C16", "php_w4", "worker_w4", "/sse?chunks=20",
             20000, 16, 200),
            ("stream", "stream sse 20 events W4 C64", "php_w4", "worker_w4", "/sse?chunks=20",
             20000, 64, 200),
            ("stream", "stream 1 MiB in 64 KiB pieces W4 C16", "php_w4", "worker_w4",
             "/stream?chunks=16&bytes=65536", 3000, 16, 200),
            ("classic", "classic hello 4 C1", "fcgi", "classic", "/bench.php", 5000, 1, 200),
            ("classic", "classic json 4 C16", "fcgi", "classic", "/bench.php?workload=json",
             10000, 16, 200),
            ("compress", "compress html 32 KiB zstd C1", "compress_static", "compress_static",
             "/page.html", 20000, 1, 200),
            ("compress", "compress html 32 KiB zstd C32", "compress_static", "compress_static",
             "/page.html", 50000, 32, 200),
            ("laravel", "laravel /login W4 C1", "laravel", "laravel", "/login", 3000, 1, 200),
            ("laravel", "laravel /login W4 C16", "laravel", "laravel", "/login", 10000, 16, 200),
            ("laravel", "laravel welcome W4 C1", "laravel", "laravel", "/", 2000, 1, 200),
            ("laravel", "laravel welcome W4 C16", "laravel", "laravel", "/", 5000, 16, 200),
            ("rows", "laravel 1M rows W4 C1", "laravel", "laravel", "/rows", 5, 1, 200),
            ("rows", "laravel 1M rows W4 C4", "laravel", "laravel", "/rows", 8, 4, 200),
            ("app", "laravel db 20 rows W4 C1", "laravel", None, "/bench/db", 3000, 1, 200),
            ("app", "laravel db 20 rows W4 C16", "laravel", None, "/bench/db", 10000, 16, 200),
            ("app", "laravel file session W4 C16", "laravel", None, "/bench/session", 10000,
             16, 200),
            ("app", "laravel upload 256 KiB W4 C4", "laravel", None, "/bench/upload", 3000, 4,
             200, "POST", ("file", upload[0]), f"Content-Type: {upload[1]}"),
            ("symfony", "symfony blog index W4 C1", "symfony", None, "/en/blog/", 2000, 1, 200),
            ("symfony", "symfony blog index W4 C16", "symfony", None, "/en/blog/", 5000, 16,
             200),
            ("symfony", "symfony blog post W4 C16", "symfony", None, SYMFONY_POST, 5000, 16,
             200),
        ]
        try:
            for group, cell, ham, fr, path, requests, concurrency, expected, *rest in plan:
                if group not in groups:
                    continue
                method, body = (rest[0], rest[1]) if rest else ("GET", None)
                extra_headers = tuple(rest[2:])
                warmup = {"classic": 200, "rows": concurrency}.get(group, 1000)
                laravel_like = group in APP_GROUPS
                frankenphp_environment = laravel_environment if laravel_like else None
                headers = ((ACCEPT,) if group == "compress"
                           or (laravel_like and args.compress) else ()) + extra_headers
                arms = {"hamster": (hamster(ham), None, path)}
                if group not in NO_FRANKENPHP and not args.skip_frankenphp:
                    arms["frankenphp"] = (franken(fr), frankenphp_environment, path)
                order = ("hamster", "frankenphp", "frankenphp", "hamster", "hamster", "frankenphp")
                if roadrunner and group in ROADRUNNER_CELLS:
                    rr_name, rr_paths = ROADRUNNER_CELLS[group]
                    arms["roadrunner"] = (road(rr_name or fr), None, rr_paths.get(path, path))
                    order = ("hamster", "frankenphp", "roadrunner", "roadrunner", "frankenphp",
                             "hamster", "hamster", "frankenphp", "roadrunner")
                added = []
                if apache and group in APACHE_CELLS:
                    for conf in APACHE_CELLS[group]:
                        arm = "apache_opcache" if conf.endswith("opcache") else "apache"
                        arms[arm] = (httpd(conf), apache_environment, path)
                        added.append(arm)
                if added or "frankenphp" not in arms:
                    # Each arm three times, alternating: forward, back, forward.
                    names = [arm for arm in dict.fromkeys(order) if arm in arms] + added
                    order = tuple(names + names[::-1] + names)
                rows = {arm: [] for arm in arms}
                # Apache without OPcache serves Laravel at a few dozen requests
                # a second; it gets fewer requests so a run stays near a minute.
                for arm in order:
                    command, environment, arm_path = arms[arm]
                    arm_requests, arm_warmup = (
                        (min(requests, APACHE_LARAVEL_REQUESTS), min(warmup, concurrency * 4))
                        if laravel_like and arm_is_slow(arm) else (requests, warmup))
                    rows[arm].append(measure(args.oha, command, environment, arm_path,
                                             arm_requests, concurrency,
                                             expected, method, body,
                                             group == "classic" and arm == "hamster", arm_warmup,
                                             headers, fpm, pin))
                for arm, runs in rows.items():
                    runs.sort(key=lambda r: r["rps"])
                    median = runs[len(runs) // 2]
                    extra = ({"respond_before_cleanup": args.respond_before_cleanup}
                             if laravel_like and arm == "hamster" else {})
                    if arm == "hamster" and group in ("worker",) + APP_GROUPS:
                        extra["prefork"] = args.prefork
                    if laravel_like:
                        extra["compress"] = args.compress
                        extra["jit"] = args.jit
                        if arm == "hamster":
                            extra["php"] = os.path.realpath(args.php)
                    if arm == "hamster" and group == "classic":
                        extra["backend"] = "php-fpm unix" if fpm else "php-cgi tcp"
                    if arm == "roadrunner":
                        extra["path"] = arms[arm][2]
                        if group == "worker":
                            extra["php"] = os.path.realpath(args.php)
                            extra["ext_protobuf"] = rr_protobuf is not None
                    if arm in ("apache", "apache_opcache"):
                        extra["setup"] = ("prefork, mod_php, OPcache" if arm == "apache_opcache"
                                          else "prefork, mod_php, no OPcache")
                        extra["php_module"] = os.path.realpath(args.apache_php_module)
                    if pin:
                        extra["pin"] = f"servers {pin[0]}, oha {pin[1]}"
                    arm_requests = (min(requests, APACHE_LARAVEL_REQUESTS)
                                    if laravel_like and arm_is_slow(arm) else requests)
                    print(json.dumps(dict(
                        cell=cell, server=arm, **extra, requests=arm_requests,
                        concurrency=concurrency,
                        rps=[round(r["rps"]) if r["rps"] >= 10 else round(r["rps"], 3)
                             for r in runs],
                        **{k: median[k] for k in ("p50", "p95", "p99", "cpu_us", "rss_mib",
                                                          "pss_mib")},
                        unexpected=sum(r["unexpected"] for r in runs),
                        errors=sum(r["errors"] for r in runs))), flush=True)
        finally:
            if stub:
                os.remove(stub)


if __name__ == "__main__":
    main()
