title: PHP workers and memory
nav: PHP workers and memory
description: What you get when you set nothing, how to set the number of workers and the memory for each, which values fit your server, and how to check them.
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
