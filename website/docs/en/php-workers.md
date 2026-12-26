title: PHP workers and memory
nav: PHP workers and memory
description: What you get when you set nothing, how to set the number of workers and the memory for each, how to turn on OPcache and JIT, and how to check them.
---
## What you get when you set nothing {#default}

**1 worker, with 128 MB.** This holds for every PHP application that runs through `php_worker`, in Docker or not.

| | Value | Set by |
| --- | --- | --- |
| Workers | 1 | Hamster Wheel. One worker handles **one request at a time** |
| Memory for each | 128 MB | PHP, when no `php.ini` says otherwise. The official PHP images come without one |

That is enough to try your application. With real visitors, everyone waits behind the same worker, and when 8 requests are already waiting, the next ones get `503`. So set both before you go live.

## Check your version first {#version}

```sh
docker run --rm my-app --version   # Docker, with your image's name
hamster-wheel --version            # Linux and Windows
```

> **Versions up to 1.0.1 do not have the settings below.** They ignore the two environment variables without a message, and refuse `workers = "auto"` and `memory_limit` in the file. Use the [settings for 1.0.1](#older), or upgrade.

## Docker {#docker}

Set two environment variables when you start the container. There is no need to edit `hamster.toml` or build the image again.

```sh
docker run -d --init --name my-app \
  -p 8080:8080 \
  --cpus 2 --memory 2g \
  -e HAMSTER_PHP_WORKERS=auto \
  -e HAMSTER_PHP_MEMORY_LIMIT=256M \
  my-app
```

In Docker Compose:

```yaml compose.yaml
services:
  app:
    image: my-app
    init: true
    restart: unless-stopped
    stop_grace_period: 30s
    ports:
      - "8080:8080"
    cpus: 2
    mem_limit: 2g
    environment:
      HAMSTER_PHP_WORKERS: auto
      HAMSTER_PHP_MEMORY_LIMIT: 256M
```

`my-app` is your own image, with PHP and your application in it. The Hamster Wheel image has no PHP; [Docker](docs:docker#laravel) shows how to build yours. After a change, start the container again.

## Without Docker {#file}

On Linux and Windows, write both in `hamster.toml`:

```toml hamster.toml
[hosts.locations.php]
workers = "auto"
memory_limit = "256M"
```

Then restart the server. A reload cannot change them.

## The two settings {#settings}

| In the environment | In `hamster.toml` | Values |
| --- | --- | --- |
| `HAMSTER_PHP_WORKERS` | `workers` | `1` to `64`, or `auto` |
| `HAMSTER_PHP_MEMORY_LIMIT` | `memory_limit` | `16M` to `1024G`, or `-1` for no limit |

- **The environment wins** over the file, and the file over the default. An empty variable counts as not set.
- **`auto`** gives two workers per processor core, as far as three quarters of the memory allows. It follows the container's `--cpus` and `--memory`. Without those limits it counts the whole machine, including the memory your database needs.
- **Write `256M`, not `256MB`.** The server refuses a value it cannot use, and says why.

## Which values fit your server {#sizes}

Memory is for each worker. The last column is what `auto` gives.

| Server | Memory | Workers |
| --- | --- | --- |
| 1 CPU, 512 MB | `128M` | 2 |
| 1 CPU, 1 GB | `256M` | 2 |
| 2 CPU, 2 GB | `256M` | 4 |
| 2 CPU, 4 GB | `256M` | 4 |
| 4 CPU, 4 GB | `256M` | 8 |
| 4 CPU, 8 GB | `512M` | 8 |
| 8 CPU, 16 GB | `512M` | 16 |

Start there, then adjust:

- **Pages mostly wait** for a database or another service: set a higher number instead of `auto`, for example twice as many.
- **A page needs much memory**, for an export or images: raise the memory, and lower the number of workers if both no longer fit.
- **Keep workers × memory below what the server has.** The memory setting is a ceiling, not a reservation: a resting worker uses far less. But when memory runs out, the system kills workers in the middle of a request.

## OPcache and JIT {#opcache}

OPcache keeps PHP's compiled and optimized code. The JIT turns the busiest parts of it into machine code. **PHP leaves both off for workers**, because a worker is a command-line program, and the official PHP images do not change that.

**Both are recommended, and optional.** Your application and Hamster Wheel run without them; with them, PHP is faster.

**In Docker,** set one more environment variable:

```sh
docker run -d --init --name my-app \
  -p 8080:8080 \
  -e HAMSTER_PHP_WORKERS=auto \
  -e HAMSTER_PHP_MEMORY_LIMIT=256M \
  -e HAMSTER_PHP_OPCACHE=jit \
  my-app
```

**Without Docker,** write it in `hamster.toml` and restart the server:

```toml hamster.toml
[hosts.locations.php]
opcache = "jit"
```

| Value | What you get |
| --- | --- |
| `on` | OPcache |
| `jit` | OPcache and JIT |
| `off` | Neither, and no message about it |
| Not set | What PHP's own settings say, usually neither |

> **This setting needs version 1.2.0 or later.** Version 1.1.1 and older ignore the variable and refuse `opcache` in the file. With those, use [PHP's own settings](#opcache-ini).

**The JIT needs a PHP with a security fix:** 8.5.14, 8.4.29, 8.3.38, 8.2.37 or 8.6.1, or later. With an older one, a worker that is stopped at the wrong moment can damage the others when they share a cache, as they do with `prefork`, and on Windows when `php.ini` turns OPcache on ([CVE-2026-150691](https://github.com/php/php-src/security/advisories/GHSA-72xx-jh52-448m)). There, `jit` gives you OPcache without the JIT, and the log says why.

### What you gain {#opcache-gain}

Requests per second compared with OPcache off, for a small Laravel 12 application on Linux with PHP 8.5.14, 4 workers and 16 connections:

| Page | OPcache | OPcache and JIT |
| --- | --- | --- |
| `/login` | +3% | +14% |
| Welcome page | +18% | +31% |

An application with a database, other PHP versions and Windows were not measured, so compare your own pages.

Each worker keeps its own cache, on top of `memory_limit`: the four workers together went from 146 MB to 228 MB with both on. On Linux, `prefork = true` lets them share one, and it was 100 MB. Windows sets 128 MB aside for each worker's cache, and 64 MB more for the JIT, and shows it as *Commit size*; much less is really in use.

### Check it {#opcache-check}

The server says in its log and in `--validate` what PHP really does, and recommends OPcache when it is off and you did not choose that. It starts either way.

```sh
docker logs my-app 2>&1 | grep OPcache
```

```text
PHP worker pool localhost/: PHP 8.5.14,
  OPcache on, JIT on (tracing);
  from HAMSTER_PHP_OPCACHE=jit
```

### When you change code {#opcache-code}

With OPcache on, a worker also keeps files that PHP reads again for every request, such as templates. [Replace the workers](docs:laravel-symfony#deploy) after every change. On your development machine, use `off`, or add `opcache.revalidate_freq=0` to `php.ini`, and changed templates show at once.

On Windows with OPcache turned on in `php.ini`, leave `opcache.validate_timestamps` at `1`. With `0`, `reload-workers` keeps the old code, and only a restart loads the new one.

### In PHP's own settings {#opcache-ini}

This works with every version of Hamster Wheel. In your `Dockerfile`, above the `USER` line, and then build the image again:

```dockerfile Dockerfile
RUN printf 'opcache.enable_cli=1\nopcache.jit=tracing\n' \
  > "$PHP_INI_DIR/conf.d/hamster.ini"
```

On Debian and Ubuntu, with your PHP's version in the path:

```sh
printf '%s\n' opcache.enable_cli=1 opcache.jit=tracing \
  opcache.jit_buffer_size=64M \
  | sudo tee /etc/php/8.5/cli/conf.d/hamster.ini
sudo systemctl restart hamster-wheel
```

On Windows, write `opcache.enable_cli=1` and `opcache.jit=tracing` in the `php.ini` next to `php.exe`, and restart the server. For OPcache alone, leave out the `opcache.jit` settings. Do not use `opcache.jit=function`: Laravel became slower with it.

With version 1.2.0 or later on Windows, use [the setting](#opcache) instead of `php.ini`: it gives each worker a cache of its own. With `php.ini` the workers share one, and PHP sometimes ends a worker with `0xc0000005` while it starts. The server then starts it again and says so in the log.

## Check what is running {#check}

The server writes the values in use to its log when it starts:

```sh
# Docker
docker logs my-app 2>&1 | grep "worker pool"

# Linux service
journalctl -u hamster-wheel -b | grep "worker pool"
```

```text
PHP worker pool localhost/: 4 workers
  (HAMSTER_PHP_WORKERS=auto, from 2 CPUs
  and a 2048 MiB memory limit);
  memory_limit per worker 256M
  (from HAMSTER_PHP_MEMORY_LIMIT)
```

This is one line in the log, broken here to fit. It tells you the number of workers, the memory for each, and where each value came from. If it says `the default; not set`, your setting did not arrive.

To see how much memory the container really uses:

```sh
docker stats --no-stream my-app
```

## What the usual signs mean {#signs}

| You see | Meaning | What to do |
| --- | --- | --- |
| Pages load one after the other | One worker | Set `workers` |
| `503` with `PHP Worker Queue Full`, and `is full` in the log | Every worker is busy and the queue is full | Look for slow pages, then add workers |
| `502` with `PHP Worker Unavailable`, or a `500` page, and `Allowed memory size of ... bytes exhausted` in the log | One request needed more than its memory | Raise the memory, or make the page use less |
| `runs without OPcache, which is recommended but optional` in the log | A recommendation, not a fault | [Turn it on](#opcache) for faster PHP, or set `off` to end the message |
| `out of memory` and `SIGKILL` in the log | The container or server ran out of memory | Fewer workers, less memory for each, or a larger container |
| `may need more memory than there is` at the start | Workers × memory is more than the limit | Lower one of the two before it happens |
| `504` with `PHP Worker Execution Timeout` | A page took longer than `request_timeout` | Not a memory problem. See [useful settings](docs:laravel-symfony#settings) |

## Settings for version 1.0.1 {#older}

Write a number of workers in `hamster.toml`:

```toml hamster.toml
[hosts.locations.php]
workers = 4
```

Set the memory in PHP. In your `Dockerfile`, before the `USER` line:

```dockerfile Dockerfile
RUN echo "memory_limit = 256M" > /usr/local/etc/php/conf.d/memory-limit.ini
```

Without Docker, change `memory_limit` in the `php.ini` that `php --ini` names. Then build the image again and start a new container, or restart the server.
