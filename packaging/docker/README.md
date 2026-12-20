![Hamster Wheel Logo](https://raw.githubusercontent.com/cmm-cmm/Hamster-Wheel/main/icon/png/hamster-wheel-c02-icon-128.png)

# Hamster Wheel

**Hamster Wheel** (`hamster-wheel`) is a high-performance, single-binary HTTP/1.1 & HTTP/2 web and application server built in **Rust** (`hyper` 1, `tokio`, `tokio-rustls` / `aws-lc-rs`) by **[KonexForge](https://konexforge.com)**.

> **Fast. Simple. Adaptive. Observable. Measured.**

It serves static files with opened-handle root containment, terminates TLS 1.2 / 1.3 with **HTTP/2 enabled by default**, reverse-proxies HTTP & WebSocket traffic, connects to **PHP-FPM / `php-cgi`** over FastCGI v1, and manages **persistent PHP worker pools** (Laravel Octane, Symfony, PSR-15) — all from one compiled binary.

- **Source & Releases:** <https://github.com/cmm-cmm/Hamster-Wheel>
- **Homepage:** <https://konexforge.com>
- **License:** MIT (`LICENSE` & `THIRD_PARTY_LICENSES.md` bundled inside `/usr/share/doc/hamster-wheel/`)

---

## Supported Tags

| Tag | Architecture | Base Image | Notes |
| --- | --- | --- | --- |
| `0.10.0`, `latest` | `linux/amd64` | `debian:bookworm-slim` | Non-root user `hamster-wheel` (`uid 10001`, `gid 10001`) |

Mirror on GitHub Container Registry: `ghcr.io/cmm-cmm/hamster-wheel:0.10.0`

---

## Quick Start

Validate the built-in configuration:

```sh
docker run --rm cmmcmm/hamster-wheel:latest --config /etc/hamster-wheel/hamster.toml --validate
```

Start serving static files on port `8080` and admin endpoints (`/health`, `/ready`, `/metrics`) on port `9090`:

```sh
docker run -d --init \
  --name hamster-wheel \
  -p 8080:8080 \
  -p 127.0.0.1:9090:9090 \
  cmmcmm/hamster-wheel:latest
```

Test it:

```sh
curl -i http://127.0.0.1:8080/
curl -i http://127.0.0.1:9090/ready
```

> **Tip:** Always pass `--init` (or `init: true` in Compose) so PID 1 handles signals (`SIGTERM`, `SIGUSR1`, `SIGHUP`) cleanly and reaps child processes.

---

## Image Layout & Runtime Defaults

- **Binary:** `/usr/bin/hamster-wheel`
- **Default config:** `/etc/hamster-wheel/hamster.toml` (binds `0.0.0.0:8080` and admin `0.0.0.0:9090`)
- **Default static root:** `/usr/share/hamster-wheel/public`
- **Bundled PHP worker scripts:** `/usr/share/hamster-wheel/php-worker/` (`worker.php`, `laravel_worker.php`, `symfony_worker.php`, `psr15_worker.php`, `protocol.php`)
- **Licenses:** `/usr/share/doc/hamster-wheel/LICENSE`, `/usr/share/doc/hamster-wheel/THIRD_PARTY_LICENSES.md`
- **User:** `hamster-wheel` (`uid=10001`, `gid=10001`) — runs non-root by default.
- **Stop signal:** `SIGTERM` (triggers graceful drain of in-flight requests).

---

## Mount Custom Configuration, Static Files & TLS Certificates

```sh
docker run -d --init \
  --name hamster-wheel \
  -p 80:8080 \
  -p 443:8443 \
  -p 127.0.0.1:9090:9090 \
  -v "$(pwd)/hamster.toml:/etc/hamster-wheel/hamster.toml:ro" \
  -v "$(pwd)/public:/srv/www/public:ro" \
  -v "$(pwd)/certs:/etc/hamster-wheel/certs:ro" \
  cmmcmm/hamster-wheel:0.10.0
```

Make sure mounted config and certificate files are readable by `uid 10001` (or `gid 10001`, mode `0640`). In `hamster.toml`, bind container listeners to `0.0.0.0:<port>` (and keep `admin` restricted to `127.0.0.1:9090` on the host port publish).

Example TLS listener (`http2` is enabled by default on TLS):

```toml
[server]
listen = "0.0.0.0:8080"

[server.tls]
listen = "0.0.0.0:8443"
redirect_cleartext = true
# http2 = true by default; set http2 = false to opt out

[[server.tls.certificates]]
cert = "/etc/hamster-wheel/certs/fullchain.pem"
key  = "/etc/hamster-wheel/certs/privkey.pem"
names = ["example.com"]
default = true

[[hosts]]
name = "example.com"

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
compress = ["zstd", "br", "gzip"]
```

---

## Docker Compose Examples

### 1. Hamster Wheel + PHP-FPM Sidecar (FastCGI)

```yaml
services:
  hamster:
    image: cmmcmm/hamster-wheel:0.10.0
    init: true
    restart: unless-stopped
    ports:
      - "8080:8080"
      - "127.0.0.1:9090:9090"
    volumes:
      - ./hamster.toml:/etc/hamster-wheel/hamster.toml:ro
      - ./app/public:/var/www/html/public:ro
    depends_on:
      - php-fpm
    stop_grace_period: 30s

  php-fpm:
    image: php:8.5-fpm-bookworm
    restart: unless-stopped
    volumes:
      - ./app:/var/www/html
```

In `hamster.toml`, route PHP requests to `php-fpm:9000` with `handler = "fastcgi"`.

### 2. Persistent PHP Worker Image (Multi-Stage with `prefork = true`)

Combine `hamster-wheel` with `php:8.5-cli-bookworm` (use PHP **8.5.12 or later**) to run Laravel Octane / Symfony / PSR-15 persistent workers in one container:

```dockerfile
FROM cmmcmm/hamster-wheel:0.10.0 AS hamster

FROM php:8.5-cli-bookworm
COPY --from=hamster /usr/bin/hamster-wheel /usr/bin/hamster-wheel
COPY --from=hamster /usr/share/hamster-wheel/php-worker /usr/share/hamster-wheel/php-worker

WORKDIR /var/www/app
COPY . /var/www/app
COPY hamster.toml /etc/hamster-wheel/hamster.toml

EXPOSE 8080 9090
ENTRYPOINT ["/usr/bin/hamster-wheel", "--config", "/etc/hamster-wheel/hamster.toml"]
```

---

## Zero-Downtime Reload & Graceful Shutdown

- **Transactional config reload (`SIGUSR1`):**
  ```sh
  docker exec hamster-wheel hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
  docker kill -s USR1 hamster-wheel
  ```
- **TLS certificate reload (`SIGHUP`):**
  ```sh
  docker kill -s HUP hamster-wheel
  ```
- **Graceful drain stop (`SIGTERM`):**
  ```sh
  docker stop -t 30 hamster-wheel
  ```

---

## Documentation & Support

- **Docker Deployment Guide (VI):** <https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/GUIDE_DOCKER.md>
- **Full Configuration Reference:** <https://github.com/cmm-cmm/Hamster-Wheel/blob/main/doc/hamster.reference.toml>
- **Security Policy:** <https://github.com/cmm-cmm/Hamster-Wheel/blob/main/SECURITY.md>
- **Issues & Bug Reports:** <https://github.com/cmm-cmm/Hamster-Wheel/issues>
