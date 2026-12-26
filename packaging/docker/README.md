![Hamster Wheel Logo](https://raw.githubusercontent.com/cmm-cmm/Hamster-Wheel/main/icon/png/hamster-wheel-c02-icon-128.png)

# Hamster Wheel

**Hamster Wheel** is a web and PHP application server in one binary, written in **Rust** by **[KonexForge](https://konexforge.com)**. It speaks **HTTP/1.1, HTTP/2 and HTTP/3**, serves static files, runs **persistent PHP workers** (Laravel Octane, Symfony, PSR-15), connects to **PHP-FPM**, and reverse-proxies HTTP and WebSocket traffic.

> **Fast. Simple. Adaptive. Observable. Measured.**

- **Website:** <https://hamsterwheel.konexforge.com> ([Tiếng Việt](https://hamsterwheel.konexforge.com/vi/))
- **Source and releases:** <https://github.com/cmm-cmm/Hamster-Wheel>
- **Changelog:** <https://github.com/cmm-cmm/Hamster-Wheel/blob/main/CHANGELOG.md>
- **License:** MIT

---

## Supported Tags

| Tag | Architecture | Base image | User |
| --- | --- | --- | --- |
| `1.2.1`, `latest` | `linux/amd64` | `debian:bookworm-slim` | `hamster-wheel` (uid and gid `10001`) |
| `1.1.0` | `linux/amd64` | `debian:bookworm-slim` | `hamster-wheel` (uid and gid `10001`) |
| `1.0.1` | `linux/amd64` | `debian:bookworm-slim` | `hamster-wheel` (uid and gid `10001`) |
| `1.0.0` | `linux/amd64` | `debian:bookworm-slim` | `hamster-wheel` (uid and gid `10001`) |
| `0.9.1` | `linux/amd64` | `debian:bookworm-slim` | `hamster-wheel` (uid and gid `10001`) |

The same images are on GitHub Container Registry: `ghcr.io/cmm-cmm/hamster-wheel:1.2.1`

**1.0.0 was the first stable release.** The configuration file, command line, control commands, admin endpoints, metric names and log records stay compatible throughout 1.x.

---

## Features

- **TLS and HTTP:** TLS 1.2 and 1.3, SNI, mutual TLS, OCSP stapling and certificate reload. HTTP/2 is on by default over TLS; HTTP/3 over QUIC is opt-in (`http3 = true`).
- **Persistent PHP workers:** the application stays booted between requests, with crash recovery, recycling by requests, age, memory or idle time, streamed responses (Server-Sent Events, `StreamedResponse`) and `X-Sendfile`.
- **FastCGI:** PHP-FPM or `php-cgi` over TCP or a Unix socket, with connection reuse.
- **Static files:** symlink and path-traversal containment, `ETag`, `304`, ranges, precompressed files, and zstd, Brotli or gzip compression.
- **Reverse proxy:** streamed bodies, several upstreams with failover and health checks, WebSocket tunnels.
- **Operations:** configuration check, reload without downtime, JSON logs, request IDs, and `/health`, `/ready` and `/metrics` on a separate listener.

---

## Quick Start

```sh
docker run -d --init \
  --name hamster-wheel \
  -p 8080:8080 \
  -p 127.0.0.1:9090:9090 \
  cmmcmm/hamster-wheel:1.2.1

curl -i http://127.0.0.1:8080/
curl -i http://127.0.0.1:9090/ready
```

Port `8080` serves the site and port `9090` the admin endpoints. The admin endpoints have no authentication, so publish them only to a trusted network.

Print the version, or check the built-in configuration without starting the server:

```sh
docker run --rm cmmcmm/hamster-wheel:1.2.1 --version
docker run --rm cmmcmm/hamster-wheel:1.2.1 --config /etc/hamster-wheel/hamster.toml --validate
```

Always pass `--init` (or `init: true` in Compose) so signals are forwarded and child processes are reaped.

---

## Image Layout

| Path | Content |
| --- | --- |
| `/usr/bin/hamster-wheel` | Server binary |
| `/etc/hamster-wheel/hamster.toml` | Default configuration; mount your own over it |
| `/usr/share/hamster-wheel/public` | Default static root |
| `/usr/share/hamster-wheel/php-worker/` | PHP worker scripts and the Laravel, Symfony and PSR-15 adapters |
| `/usr/share/doc/hamster-wheel/` | `LICENSE` and `THIRD_PARTY_LICENSES.md` |

This image does **not** contain PHP, so it runs no PHP worker by itself. Add PHP with [PHP-FPM](#php-fpm-with-docker-compose) or a [combined image](#laravel-with-persistent-workers), and then choose [workers and memory](#workers-and-memory).

Inside a container, listeners must bind to `0.0.0.0`, not `127.0.0.1`. Mounted configuration and certificate files must be readable by uid `10001`.

---

## HTTPS, HTTP/2 and HTTP/3

```sh
docker run -d --init \
  --name hamster-wheel \
  -p 80:80 \
  -p 443:443 \
  -p 443:443/udp \
  -v "$(pwd)/hamster.toml:/etc/hamster-wheel/hamster.toml:ro" \
  -v "$(pwd)/public:/srv/www/public:ro" \
  -v "$(pwd)/certs:/etc/hamster-wheel/certs:ro" \
  cmmcmm/hamster-wheel:1.2.1
```

`hamster.toml`:

```toml
[server]
listen = "0.0.0.0:80"

[server.tls]
listen = "0.0.0.0:443"
redirect_cleartext = true     # HTTP is answered 308 to HTTPS
http3 = true                  # HTTP/3 is off by default; HTTP/2 is on

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/certs/fullchain.pem"
key = "/etc/hamster-wheel/certs/privkey.pem"
names = ["example.com"]
default = true

[[hosts]]
name = "example.com"

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
precompressed = ["br", "zstd", "gzip"]
compress = ["zstd", "br", "gzip"]
```

Use the same port number inside and outside the container for the TLS listener. The HTTPS redirect and the HTTP/3 `Alt-Svc` header name the port the server listens on, so `-p 443:8443` would send browsers to port `8443`. Docker Engine 20.10 and later lets the non-root user bind ports 80 and 443. The UDP port is needed only for HTTP/3.

---

## PHP-FPM with Docker Compose

`compose.yaml`:

```yaml
services:
  hamster:
    image: cmmcmm/hamster-wheel:1.2.1
    init: true
    restart: unless-stopped
    stop_grace_period: 30s
    ports:
      - "8080:8080"
    volumes:
      - ./hamster.toml:/etc/hamster-wheel/hamster.toml:ro
      - ./app:/var/www/html:ro
    depends_on:
      - php-fpm
    networks:
      - backend

  php-fpm:
    image: php:8.5-fpm-bookworm
    restart: unless-stopped
    volumes:
      - ./app:/var/www/html
    networks:
      backend:
        ipv4_address: 172.28.0.10

networks:
  backend:
    ipam:
      config:
        - subnet: 172.28.0.0/24
```

`hamster.toml`:

```toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]
deny_names = [".env"]

[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "/var/www/html/public"

[hosts.locations.fastcgi]
servers = ["172.28.0.10:9000"]
index = "index.php"
```

`servers` takes a numeric address or a Unix socket (`unix:/run/php/fpm.sock`), not a service name, which is why the PHP container has a fixed address. Both containers must see the application at the same path.

---

## Laravel with Persistent Workers

The application needs Laravel Octane 2 (`composer require laravel/octane:^2`). Use PHP 8.5.14 or later (`docker build --pull` fetches the newest).

`Dockerfile`:

```dockerfile
FROM cmmcmm/hamster-wheel:1.2.1 AS hamster

FROM php:8.5-cli-bookworm
COPY --from=hamster /usr/bin/hamster-wheel /usr/bin/hamster-wheel
COPY --from=hamster /usr/share/hamster-wheel/php-worker /usr/share/hamster-wheel/php-worker
RUN docker-php-ext-install pdo_mysql \
 && useradd --system --uid 10001 --user-group --no-create-home hamster-wheel

WORKDIR /var/www/app
COPY --chown=hamster-wheel:hamster-wheel . /var/www/app
COPY hamster.toml /etc/hamster-wheel/hamster.toml

USER hamster-wheel
EXPOSE 8080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/hamster-wheel"]
CMD ["--config", "/etc/hamster-wheel/hamster.toml"]
```

`hamster.toml`:

```toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]
default = true                # any other name or IP too; remove it once name is your domain

[[hosts.locations]]
path = "/build"
handler = "static"
root = "/var/www/app/public"

[[hosts.locations]]
path = "/"
handler = "php_worker"

[hosts.locations.php]
executable = "/usr/local/bin/php"
script = "/usr/share/hamster-wheel/php-worker/laravel_worker.php"
workers = "auto"              # two per CPU, as far as memory allows
memory_limit = "256M"         # for each worker
request_timeout = 30
startup_timeout = 30
max_requests = 10000

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "/var/www/app"
```

`symfony_worker.php` and `psr15_worker.php` are in the same directory. Always copy the binary and the worker scripts from the same image version.

### Workers and Memory

One worker handles **one request at a time**, and `memory_limit` is what one request may use before PHP stops it. When nothing sets them, you get **1 worker with 128 MB**: 1 is Hamster Wheel's default, and 128 MB is PHP's own, because the official PHP image has no `php.ini`. That is enough for a first try and too little for real traffic.

Set them when you start the container, together with [OPcache and JIT](#opcache-and-jit). They win over `hamster.toml`:

```sh
docker build -t my-app .
docker run -d --init --name my-app -p 8080:8080 \
  --cpus 2 --memory 2g \
  -e HAMSTER_PHP_WORKERS=auto \
  -e HAMSTER_PHP_MEMORY_LIMIT=256M \
  -e HAMSTER_PHP_OPCACHE=jit \
  my-app
```

The same in `compose.yaml`:

```yaml
services:
  app:
    build: .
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
      HAMSTER_PHP_OPCACHE: jit
```

| Variable | In `hamster.toml` | Values |
| --- | --- | --- |
| `HAMSTER_PHP_WORKERS` | `workers` | `1` to `64`, or `auto`: two per CPU, as far as memory allows |
| `HAMSTER_PHP_MEMORY_LIMIT` | `memory_limit` | `16M` to `1024G`, or `-1` for no limit |
| `HAMSTER_PHP_OPCACHE` (since 1.2.0) | `opcache` | `on`, `jit` or `off`, see [OPcache and JIT](#opcache-and-jit) |

`auto` reads the container's `--cpus` and `--memory`; without them it counts the whole machine. Some starting points:

| Container | Memory limit | `auto` gives |
| --- | --- | ---: |
| 1 CPU, 512 MB | `128M` | 2 |
| 1 CPU, 1 GB | `256M` | 2 |
| 2 CPU, 2 GB | `256M` | 4 |
| 4 CPU, 4 GB | `256M` | 8 |
| 4 CPU, 8 GB | `512M` | 8 |

Set a higher number when pages mostly wait for a database. Keep workers × memory limit below the container's memory, or the kernel kills workers when it runs out; the server warns about this when it starts.

See what is running and why:

```sh
docker logs my-app 2>&1 | grep "worker pool"
# PHP worker pool localhost/: 4 workers (HAMSTER_PHP_WORKERS=auto, from 2 CPUs and a 2048 MiB memory limit, ...
docker stats --no-stream my-app
```

More on choosing values: [PHP_SIZING.md](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/PHP_SIZING.md).

### OPcache and JIT

PHP keeps both off for command-line programs, and a worker is one, so the official PHP image runs workers **without OPcache** unless you turn it on. **Both are recommended and optional:** everything runs without them. `HAMSTER_PHP_OPCACHE` turns them on, since version 1.2.0:

| Value | OPcache | JIT |
| --- | --- | --- |
| `on` | on | off |
| `jit` | on | tracing |
| `off` | off, and no message about it | off |
| not set | PHP's own settings, usually off | PHP's own settings, usually off |

- **Speed:** a small Laravel 12 application on PHP 8.5.14 answered 3 to 18% more requests per second with OPcache, and 14 to 31% more with the JIT as well. A database-heavy application was not measured.
- **Memory:** each worker has its own cache outside `memory_limit`; four workers went from 146 to 228 MiB with both on. `prefork = true` (needs PHP's `pcntl`) shares one: 100 MiB.
- **PHP version:** where workers share a cache, as with `prefork = true`, the JIT needs PHP 8.5.14, 8.4.29, 8.3.38, 8.2.37 or 8.6.1 or later (CVE-2026-150691). With an older one, `jit` runs OPcache without the JIT and the log says why.
- **Check it:** `docker logs my-app 2>&1 | grep OPcache`.
- **Changed templates** show only after the workers are replaced, as below.

With 1.1.1 or older, or to set it in the image, add this above the `USER` line of the `Dockerfile`:

```dockerfile
RUN printf 'opcache.enable_cli=1\nopcache.jit=tracing\n' \
  > "$PHP_INI_DIR/conf.d/hamster.ini"
```

### New Code

Workers keep the code they loaded. With the code inside the image, build it again and start a new container. With the code mounted from the host, replace the workers without dropping a request:

```sh
docker kill -s USR2 my-app
```

If the new code does not start, the old workers keep serving and `docker logs` says why. `USR1` reloads `hamster.toml` only, not PHP code. Version 1.0.1 and earlier do not know `USR2` and stop on it.

---

## Reload and Shutdown

```sh
# Check the edited configuration, then reload it without dropping connections
docker exec hamster-wheel hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
docker kill -s USR1 hamster-wheel

# Load new PHP code (mounted from the host)
docker kill -s USR2 hamster-wheel

# Reload TLS certificates only
docker kill -s HUP hamster-wheel

# Finish requests in progress, then stop
docker stop -t 30 hamster-wheel
```

Some changes, such as listener addresses and PHP worker settings, need a restart. A reload refuses them and keeps serving the current configuration.

---

## Performance

Throughput relative to FrankenPHP 1.14.1, both servers on one 4 vCPU Linux host, medians (2026-12-21; the last two rows 2026-12-26):

| Workload | Hamster Wheel / FrankenPHP |
| --- | ---: |
| Static file, 22 B, 32 connections | 1.95x |
| PHP worker, 4 workers, 32 connections | 1.89x |
| Server-Sent Events, 4 workers, 16 connections | 1.92x |
| Streamed 1 MiB response, 4 workers, 16 connections | 1.27x |
| Laravel 12 `/login`, OPcache and JIT on both, 4 workers, 16 connections | 1.73x |

These measure the servers without Docker, and your application will differ. Methods, PHP versions and raw data: [BENCHMARKS.md](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/BENCHMARKS.md).

---

## Documentation and Support

- **Every configuration key:** [hamster.reference.toml](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/hamster.reference.toml)
- **PHP workers and memory:** [PHP_SIZING.md](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/PHP_SIZING.md)
- **Production deployment:** [DEPLOYMENT.md](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/DEPLOYMENT.md)
- **Docker guide in Vietnamese:** [GUIDE_DOCKER.md](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/GUIDE_DOCKER.md)
- **Report a bug:** [GitHub Issues](https://github.com/cmm-cmm/Hamster-Wheel/issues)
- **Report a vulnerability privately:** [SECURITY.md](https://github.com/cmm-cmm/Hamster-Wheel/blob/main/SECURITY.md)
