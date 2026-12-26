# PHP workers and memory

How many requests PHP handles at once, how much memory each may use, whether PHP
runs with OPcache and JIT, and how to load new code. For anyone running a `php_worker` location, in Docker or not.

`"auto"`, `memory_limit`, `HAMSTER_PHP_WORKERS`, `HAMSTER_PHP_MEMORY_LIMIT` and
`reload-workers` came in 1.1.0, `opcache` and `HAMSTER_PHP_OPCACHE` in 1.2.0.
Version 1.0.1 accepts only a number for `workers`, ignores the
variables, and **stops on SIGUSR2**: restart it to load new code.

## The short answer

```toml
[hosts.locations.php]
workers = "auto"          # two per CPU, as far as memory allows
memory_limit = "256M"     # what one request may use before PHP stops it
```

The same without touching the file, for every PHP location at once:

```sh
docker run -e HAMSTER_PHP_WORKERS=auto -e HAMSTER_PHP_MEMORY_LIMIT=256M ...
```

Then read the line the server prints when it starts:

```text
PHP worker pool localhost/: 8 workers (workers = "auto", from 4 CPUs and a 4096 MiB memory limit); memory_limit per worker 256M (from the configuration file)
```

## What happens when nothing is set

| | Value | Where it comes from |
|---|---|---|
| `workers` | 1 | Hamster's default. One worker handles **one request at a time**; the next ones wait, and past `queue_capacity` (8 per worker) they get `503 PHP Worker Queue Full` |
| `memory_limit` | 128M | PHP's own default, when no `php.ini` sets it. The official `php` images ship without a `php.ini` |

That is enough to try an application and too little to serve one, so the server
warns at start when `workers` is not set. The default itself stays 1 throughout
1.x (`doc/PACKAGING_UPGRADE_ROLLBACK.md`, *Compatibility*).

## The two settings

| | Configuration key | Environment variable | Accepts |
|---|---|---|---|
| Workers | `workers` | `HAMSTER_PHP_WORKERS` | 1 to 64, or `auto` |
| Memory per worker | `memory_limit` | `HAMSTER_PHP_MEMORY_LIMIT` | 16M to 1024G, or `-1` for no limit |

**The environment wins over the file, and the file over the default.** A
variable that is set but empty counts as not set. A variable applies to every
`php_worker` location; to size two applications differently, use the file.
A value that makes no sense stops the start with a message. That includes
`256MB`, which PHP would read as 256 bytes: write `256M`.

`memory_limit` is handed to PHP as `-d memory_limit=...`, so it also wins over
`php.ini`. An `ini_set('memory_limit', ...)` in the application still wins over
both. Leave the key out to keep what `php.ini` says.

### What `"auto"` gives

The smaller of:

- two workers per CPU, and at least two. A worker that waits for a database
  leaves its CPU idle, so one per CPU is usually too few;
- three quarters of the memory, divided by `memory_limit` (128M when unset,
  256M when it is `-1`), and by the number of PHP locations.

CPUs and memory are what the process may use: `docker run --cpus --memory`,
Compose `cpus` and `mem_limit`, Kubernetes limits and systemd's `CPUQuota` and
`MemoryMax` count. Without a limit it is the whole machine, including the
memory your database on the same machine needs; give the container a limit, or
set a number. The count is decided once, at start.

## Which values to choose

| Server or container | `workers = "auto"` gives with 128M | with 256M | Start with |
|---|---:|---:|---|
| 1 CPU, 512 MiB | 2 | 1 | `auto`, `128M` |
| 1 CPU, 1 GiB | 2 | 2 | `auto`, `256M` |
| 2 CPU, 2 GiB | 4 | 4 | `auto`, `256M` |
| 2 CPU, 4 GiB | 4 | 4 | `auto`, `256M`, or 8 workers if pages wait for a database |
| 4 CPU, 4 GiB | 8 | 8 | `auto`, `256M` |
| 4 CPU, 8 GiB | 8 | 8 | `auto`, `512M`, or 16 workers if pages wait for a database |
| 8 CPU, 16 GiB | 16 | 16 | `auto`, `512M` |

Then adjust to what you see:

- **Pages mostly wait** (database, another API): more workers help until memory
  runs out. **Pages mostly compute:** more than two per CPU gains little.
- **`memory_limit` is a ceiling, not a reservation.** A worker at rest used
  about 28 MiB with an empty Laravel application, and a real one takes more.
  The worst case is `workers x memory_limit`, every worker at its ceiling at
  once; the server warns at start when that does not fit.
- **One page needs much memory** (an export, image processing): raise
  `memory_limit`, and lower `workers` if the worst case no longer fits. Better,
  move that work to a queue.
- **Memory grows slowly over days:** `max_requests = 10000` or
  `max_worker_memory` replaces workers between requests. `max_worker_memory` is
  the size of the whole process in bytes, not PHP's limit.
- **`prefork = true`** (Linux, needs PHP's `pcntl`) shares the booted
  application between workers, so more of them fit.

Measured with Laravel 12, `/up`, 32 connections, client and server on the same
4 CPUs; the second row is a page that waits 20 ms for something else:

| Workers | 2 | 4 | 8 | 16 |
|---|---:|---:|---:|---:|
| Requests per second, computing | 1,855 | 3,107 | 3,603 | 3,715 |
| Requests per second, waiting 20 ms | 100 | 190 | 374 | 734 |
| Container memory | 61 MiB | 117 MiB | 230 MiB | 456 MiB |

One run each on a development container, so read the shape, not the numbers.

## OPcache and JIT

OPcache keeps PHP's compiled and optimized code; the JIT turns the busiest parts
of it into machine code. **PHP leaves both off for command-line programs, and a
worker is one**, also when `php --version` names Zend OPcache and the same PHP
uses it behind Apache or PHP-FPM. The official `php` images set nothing either.

**Both are recommended and optional.** Hamster runs without them, and any
application does too.

### Turn them on

Since 1.2.0, one setting does it, with no `php.ini` and no new image:

```sh
docker run -e HAMSTER_PHP_OPCACHE=jit ...
```

```toml
[hosts.locations.php]
opcache = "jit"
```

| Value | OPcache | JIT |
|---|---|---|
| `on` | on | off |
| `jit` | on | tracing |
| `off` | off, and no message about it | off |
| not set | what PHP's own settings say, as before | the same |

The variable wins over the file for every `php_worker` location, and either wins
over `php.ini`. A change needs a restart. Version 1.1.1 and older ignore the
variable and refuse the key.

**With any version, through PHP's own settings:**

```ini
opcache.enable_cli=1
opcache.jit=tracing
opcache.jit_buffer_size=64M
```

The last line is needed up to PHP 8.3, where the buffer is 0 and so there is no
JIT; 64M is the default since 8.4. For OPcache alone, use only the first line.

| Where | Put them in |
|---|---|
| Docker, official `php` image | `RUN printf 'opcache.enable_cli=1\nopcache.jit=tracing\n' > "$PHP_INI_DIR/conf.d/hamster.ini"`, above the `USER` line |
| Debian, Ubuntu | `/etc/php/8.5/cli/conf.d/hamster.ini`, with your PHP's version. The directory under `fpm` or `apache2` does not count for workers |
| Other Linux | a new `hamster.ini` in the directory `php --ini` names under *Scan for additional .ini files in* |
| Windows | the `php.ini` beside `php.exe` |

Then restart, or [replace the workers](#load-new-php-code): a new worker reads
PHP's settings again.

When PHP lacks the extension: it is part of PHP from 8.5 on. For an older one
install the distribution's package (`php8.4-opcache` on Debian and Ubuntu), or
add `zend_extension=opcache` to `php.ini` on Windows.

### See what PHP really does

Since 1.2.0 the server asks each pool's PHP at start, and `--validate` does the
same (`php_opcache=` and `warning=` lines):

```text
PHP worker pool localhost/: PHP 8.5.14, OPcache on, JIT on (tracing); from HAMSTER_PHP_OPCACHE=jit
```

When OPcache is off and nobody chose that, it recommends it once, and starts as
always:

```text
PHP worker pool localhost/ runs without OPcache, which is recommended but optional: opcache.enable_cli is 0, PHP's default for the command line. For faster PHP set HAMSTER_PHP_OPCACHE=jit (OPcache and JIT) or on (OPcache alone), or opcache = "jit" in the file; off ends this message (doc/PHP_SIZING.md, OPcache and JIT)
```

JIT off is how PHP ships, so it is only reported, unless `opcache = "jit"` asked
for it.

### What to expect

Measured on 2026-12-23 with PHP 8.5.14 NTS, a small Laravel 12 application, 4
workers and 16 connections, on 4 vCPUs shared with the client; medians of three
runs, requests per second against the same PHP without OPcache:

| | OPcache | OPcache and tracing JIT | OPcache and function JIT |
|---|---:|---:|---:|
| Laravel `/login` | +3% | +14% | -11% |
| Laravel welcome page | +18% | +31% | +5% |
| Plain worker page | no change | +10% | +8 to 9% |

| Memory of the pool on `/login` | Off | OPcache | and tracing JIT |
|---|---:|---:|---:|
| 4 separate workers | 146 MiB | 176 MiB | 228 MiB |
| 4 workers with `prefork = true` | 81 MiB | 85 MiB | 100 MiB |

- Every worker has a cache of its own, which `memory_limit` does not count.
  **`prefork = true` shares one** (Linux) and wins the memory back at the same
  speed.
- A worker takes longer to start, since it now also optimizes the code it
  loads: 155 ms without, 305 ms with OPcache, 355 ms with the tracing JIT.
- **PHP stops compiling after 1,024 traces**, which one page of a framework can
  use up. `opcache = "jit"` raises that: the welcome page answers 9-10% more
  requests than with the JIT alone, `/login` 0-2%, for 3 MiB a pool
  (doc/BENCHMARKS.md, 2026-12-26). In a `php.ini` of your own the lines are:

  ```ini
  opcache.jit_max_root_traces=16384
  opcache.jit_max_side_traces=16384
  opcache.jit_max_exit_counters=65536
  opcache.jit_max_polymorphic_calls=8
  ```
- **Leave `opcache.jit=function` alone:** it was slower for Laravel, and a worker
  took about three seconds to start, near the default `startup_timeout` of 5.

Not measured: other PHP versions, Windows, an application with a database, and
days of running. Measure your own pages before and after.

### JIT needs a PHP with a security fix

[CVE-2026-150691](https://github.com/php/php-src/security/advisories/GHSA-72xx-jh52-448m)
is fixed in PHP **8.5.14, 8.4.29, 8.3.38, 8.2.37 and 8.6.1**. Before it, a process
that is killed while the JIT compiles leaves stale pointers in the shared cache,
and the other processes on that cache can crash or run into corrupted memory.
Hamster kills a worker that passes `request_timeout`, so this matters where
workers share a cache:

- with `prefork = true`, and on Windows when a `php.ini` turns OPcache on;
- not for separate workers on Linux, or on Windows with `opcache` or
  `HAMSTER_PHP_OPCACHE`: their cache ends with them.

There, on an older PHP, `opcache = "jit"` runs OPcache without the JIT and the
log says why. A JIT that your own `php.ini` turns on stays on, with a warning. A
distribution may have the fix in a package with an older number; its security
notice says so, and the `php.ini` settings are the way to use the JIT with it,
since the server can only compare versions.

**To turn the JIT off**, set `HAMSTER_PHP_OPCACHE=on`, or `opcache.jit=disable`
in `php.ini`. The JIT has had crash bugs of its own, so try that first when
workers die with `SIGSEGV`.

### On Windows

PHP on Windows puts OPcache in memory that all PHP processes of one user share,
and is not safe at it: a process that joins while another still sets the memory
up ends with `0xc0000005`. When several workers start at once that happens. Of
320 starts of a server with four workers on PHP 8.5.14, 23 failed that way, with
the JIT and without (2026-12-26, GitHub's Windows runner).

So with `opcache = "on"` or `"jit"`, or `HAMSTER_PHP_OPCACHE`, Hamster gives
each worker a cache of its own there, as workers have on Linux: 560 such starts,
none failed. Windows sets the
size of the cache aside for each: 128 MB (`opcache.memory_consumption`), and 64
MB more with the JIT. It shows in Task Manager's *Commit size*; the memory in use
is what the application fills. With many workers and a small page file, lower
`opcache.memory_consumption` in `php.ini`.

When a `php.ini` turns OPcache on instead, the workers share it as before, and
the first one starts alone so that the others find it ready. That avoids most of
those crashes and not all, so a worker that ends that way at the start is
started again, up to three times, and the log says so. The setting is the better
way.

### What it changes for new code

- **A file that PHP loads again on every request**, such as a template or a file
  read with `include`, used to show a change at once. With OPcache a worker
  keeps the first version for as long as it lives, because PHP looks at the file
  again only when a request starts, and to PHP a worker is one long request.
  Replace the workers after a change, as for all other code. On a development
  machine set `opcache.revalidate_freq=0`, which makes PHP look every time.
- **`opcache.validate_timestamps=0` on Windows, with OPcache turned on in
  `php.ini`:** new workers join the cache of the running ones and get the old
  code, so `reload-workers` is not enough; restart the server. With the default,
  1, they get the new code, from two seconds after PHP last looked at the file.
  With `opcache` or `HAMSTER_PHP_OPCACHE`, and on Linux, a new worker or prefork
  parent starts with an empty cache.
- **`opcache.file_cache`** keeps compiled code on disk between starts. With
  `opcache.validate_timestamps=0` it returns old code even after a restart:
  empty that directory when you deploy.

## Check what is running

```sh
# The values in use and where each came from, and OPcache
docker logs hamster-wheel 2>&1 | grep 'worker pool'       # Docker
journalctl -u hamster-wheel -b | grep 'worker pool'       # Linux service

# What a file (and the environment) would give, without starting anything
hamster-wheel --config hamster.toml --validate | grep -E 'php_sizing|php_opcache|warning'

# Memory in use against the container's limit
docker stats --no-stream hamster-wheel
```

With `[server.admin]` on, `/metrics` has `hamster_php_pool_workers` with the
states `target`, `live` and `idle_ready`. `idle_ready` at 0 most of the time means
every worker is busy: requests are waiting, and more workers would help if there
is CPU and memory left.

## Load new PHP code

A worker keeps the code it loaded when it started. **A configuration reload
(`systemctl reload`, SIGUSR1) does not load new PHP code.** Replace the workers
instead:

| Where | Command |
|---|---|
| Linux service | `systemctl kill --signal=SIGUSR2 --kill-whom=main hamster-wheel` |
| Docker, code mounted from the host | `docker kill -s USR2 hamster-wheel` |
| Docker, code in the image | start a container from the new image |
| Windows | `hamster-wheel.exe --config hamster.toml --control reload-workers` |

Hamster first starts one worker on the new code. Only when that one is ready
does it replace the others, one at a time, each after its current request; with
`prefork` it starts a new parent first. Requests keep being answered throughout.
If the new code does not start, the old workers stay and the log says why.

What it does not cover:

- An error in a class that is loaded only when a request needs it shows up at
  that request, not at the replacement.
- For a moment old and new code answer side by side, so run database
  migrations that both can live with.
- It reads neither `hamster.toml` nor the environment again. Changing
  `workers` or `memory_limit` needs a restart.
- With OPcache on, see [what it changes for new code](#what-it-changes-for-new-code).
  On Linux nothing extra is needed, also with `opcache.validate_timestamps=0`.

## Messages and what to do

| Message | Meaning | Do |
|---|---|---|
| `runs 1 worker because workers is not set` | One request at a time | Set `workers` |
| `may need more memory than there is` | `workers x memory_limit` is above the limit | Lower one of them, or allow more memory |
| `runs without OPcache, which is recommended but optional` | A recommendation, not a fault | Set `HAMSTER_PHP_OPCACHE=jit` or `on` for faster PHP; `off` ends the message |
| `PHP failed on the OPcache memory it shares` | Windows, with OPcache turned on in `php.ini` | Use `opcache = "on"` or `"jit"` instead ([on Windows](#on-windows)) |
| `CVE-2026-150691` | The JIT is unsafe with this PHP where workers share a cache | Update PHP; without the JIT nothing is at risk |
| `Allowed memory size of ... bytes exhausted`, page answers `502` or `500` | One request reached `memory_limit` | Raise `memory_limit`, or make the page use less |
| `out of memory` with `SIGKILL` | The container or machine ran out, and the kernel killed a worker | Fewer workers, a lower `memory_limit`, or more memory |
| `PHP worker pool ... is full`, page answers `503 PHP Worker Queue Full` | Every worker is busy and the queue is full | Find the slow pages, then add workers |
| `php.prefork needs Linux and the pcntl extension` | PHP lacks `pcntl` | `docker-php-ext-install pcntl`, or `prefork = false` |

See also `doc/PHP_WORKER.md` for how workers are run, `doc/CONFIGURATION.md` for
every key, and `doc/GUIDE_DOCKER.md` for Docker in Vietnamese.
