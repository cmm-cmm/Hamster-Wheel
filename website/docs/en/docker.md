title: Run with Docker
nav: Docker
description: Use the official image for static sites and proxies, with PHP-FPM in Docker Compose, or build one image for a Laravel application and choose its workers and memory.
---
The image is `cmmcmm/hamster-wheel` on [Docker Hub](https://hub.docker.com/r/cmmcmm/hamster-wheel), with a copy at `ghcr.io/cmm-cmm/hamster-wheel`. It is for `linux/amd64` and runs as a normal user (uid 10001), not root.

## First run {#run}

```sh
docker run -d --init --name hamster-wheel -p 8080:8080 cmmcmm/hamster-wheel:{{VERSION}}
curl -i http://127.0.0.1:8080/
```

Always pass `--init`, or `init: true` in Compose, so stop and reload signals arrive and finished processes are cleaned up.

## Your own site {#site}

```yaml compose.yaml
services:
  hamster:
    image: cmmcmm/hamster-wheel:{{VERSION}}
    init: true
    restart: unless-stopped
    stop_grace_period: 30s
    ports:
      - "8080:8080"
    volumes:
      - ./hamster.toml:/etc/hamster-wheel/hamster.toml:ro
      - ./public:/srv/www/public:ro
```

```toml hamster.toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
```

Two things differ from running without Docker:

- Listen on `0.0.0.0`. With `127.0.0.1`, the server is reachable only from inside its own container.
- The files you mount must be readable by uid 10001.

## HTTPS {#https}

Use the **same port number inside and outside** the container. The redirect to HTTPS and the HTTP/3 announcement name the port the server listens on, so `443:8443` would send browsers to port 8443, which is closed.

```yaml
    ports:
      - "80:80"
      - "443:443"
      - "443:443/udp"
    volumes:
      - ./hamster.toml:/etc/hamster-wheel/hamster.toml:ro
      - ./public:/srv/www/public:ro
      - ./certs:/etc/hamster-wheel/certs:ro
```

Then set `listen = "0.0.0.0:80"` and add the `[server.tls]` part from [HTTPS](docs:https). Docker Engine 20.10 and later lets a normal user listen on ports 80 and 443 inside a container. The `udp` line is needed only for HTTP/3.

## Classic PHP with PHP-FPM {#php-fpm}

For WordPress and other traditional applications, run PHP-FPM in a second container:

```yaml compose.yaml
services:
  hamster:
    image: cmmcmm/hamster-wheel:{{VERSION}}
    init: true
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

```toml hamster.toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "fastcgi"
root = "/var/www/html"

[hosts.locations.fastcgi]
servers = ["172.28.0.10:9000"]
concurrency = 5
```

- `servers` takes a numeric address, not a service name such as `php-fpm`. That is why the PHP container has a fixed address.
- Both containers must see the application at the same path, here `/var/www/html`.
- `concurrency` is how many requests PHP-FPM works on at once. The official PHP image allows 5 unless you change `pm.max_children`.

## Laravel in one image {#laravel}

The Hamster Wheel image has no PHP, so copy the server into the official PHP image. The application needs [Laravel Octane](docs:laravel-symfony#laravel).

```dockerfile Dockerfile
FROM cmmcmm/hamster-wheel:{{VERSION}} AS hamster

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
ENTRYPOINT ["/usr/bin/hamster-wheel"]
CMD ["--config", "/etc/hamster-wheel/hamster.toml"]
```

Use the `hamster.toml` from [Laravel and Symfony](docs:laravel-symfony#laravel), with `executable = "/usr/local/bin/php"`. Copy the program and the `php-worker` folder from the same image version.

## Workers and memory {#workers}

One worker handles one request at a time, and `memory_limit` is what one request may use before PHP stops it. When nothing sets them, you get **1 worker with 128 MB**: 1 is the server's default, and 128 MB is PHP's own, because the official PHP image has no `php.ini`. That is fine for a first try and too little for real visitors.

Set both when you start the container:

```sh
docker build -t my-app .
docker run -d --init --name my-app -p 8080:8080 \
  --cpus 2 --memory 2g \
  -e HAMSTER_PHP_WORKERS=auto \
  -e HAMSTER_PHP_MEMORY_LIMIT=256M \
  my-app
```

Or in Compose:

```yaml compose.yaml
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
```

| Variable | In `hamster.toml` | Values |
| --- | --- | --- |
| `HAMSTER_PHP_WORKERS` | `workers` | `1` to `64`, or `auto` |
| `HAMSTER_PHP_MEMORY_LIMIT` | `memory_limit` | `16M` to `1024G`, or `-1` for no limit |

A variable wins over the file. `auto` means two workers per processor core, as far as memory allows. It follows the container's `--cpus` and `--memory`; without them it counts the whole machine, so set them when a database runs there too.

| Container | Memory limit | `auto` gives |
| --- | --- | --- |
| 1 CPU, 512 MB | `128M` | 2 workers |
| 1 CPU, 1 GB | `256M` | 2 workers |
| 2 CPU, 2 GB | `256M` | 4 workers |
| 4 CPU, 4 GB | `256M` | 8 workers |
| 4 CPU, 8 GB | `512M` | 8 workers |

Use a higher number when pages mostly wait for a database. Keep workers × memory limit below the container's memory: when it runs out, the system kills workers in the middle of a request.

See what is running, and where each value came from:

```sh
docker logs my-app 2>&1 | grep "worker pool"
docker stats --no-stream my-app
```

[How to choose the values](docs:laravel-symfony#workers) has more.

## New code {#deploy}

Workers keep the code they loaded.

- **Code inside the image:** build the image again and start a new container.
- **Code mounted from the host:** replace the workers. No request is dropped, and if the new code does not start, the old workers stay and the log says why.

```sh
docker kill -s USR2 my-app
```

## Logs, reload and stop {#operate}

```sh
docker logs -f hamster-wheel

# Check the edited configuration, then apply it
docker exec hamster-wheel hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
docker kill -s USR1 hamster-wheel

# Load new PHP code that is mounted from the host
docker kill -s USR2 hamster-wheel

# Load renewed certificates
docker kill -s HUP hamster-wheel

# Let requests finish, then stop
docker stop -t 30 hamster-wheel
```

> **If a reload does not pick up your edit:** some editors save by replacing the file, and a container keeps the old copy of a single mounted file. Restart the container, or mount the folder that holds `hamster.toml` instead of the file.
