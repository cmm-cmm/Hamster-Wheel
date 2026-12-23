# PHP workers and memory

How many requests PHP handles at once, how much memory each may use, and how to
load new code. For anyone running a `php_worker` location, in Docker or not.

`"auto"`, `memory_limit`, the two environment variables and `reload-workers`
came after 1.0.1. That version accepts only a number for `workers`, ignores the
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

## Check what is running

```sh
# The values in use and where each came from
docker logs hamster-wheel 2>&1 | grep 'worker pool'       # Docker
journalctl -u hamster-wheel -b | grep 'worker pool'       # Linux service

# What a file (and the environment) would give, without starting anything
hamster-wheel --config hamster.toml --validate | grep -E 'php_sizing|warning'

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
- With `opcache.validate_timestamps=0` nothing extra is needed: each worker is
  a new process, and a new prefork parent starts with an empty cache.

## Messages and what to do

| Message | Meaning | Do |
|---|---|---|
| `runs 1 worker because workers is not set` | One request at a time | Set `workers` |
| `may need more memory than there is` | `workers x memory_limit` is above the limit | Lower one of them, or allow more memory |
| `Allowed memory size of ... bytes exhausted`, page answers `502` or `500` | One request reached `memory_limit` | Raise `memory_limit`, or make the page use less |
| `out of memory` with `SIGKILL` | The container or machine ran out, and the kernel killed a worker | Fewer workers, a lower `memory_limit`, or more memory |
| `PHP worker pool ... is full`, page answers `503 PHP Worker Queue Full` | Every worker is busy and the queue is full | Find the slow pages, then add workers |
| `php.prefork needs Linux and the pcntl extension` | PHP lacks `pcntl` | `docker-php-ext-install pcntl`, or `prefork = false` |

See also `doc/PHP_WORKER.md` for how workers are run, `doc/CONFIGURATION.md` for
every key, and `doc/GUIDE_DOCKER.md` for Docker in Vietnamese.
