# Deploying Hamster Wheel

A walk-through from an empty machine to a server that logs, reports its
health, reloads without dropping requests and stops cleanly. Each step links
to the document that holds the detail. Packaging itself (what the `.deb`,
tarball and image contain, and what was verified) is in
`doc/LINUX_PACKAGING.md`; Windows services are in `doc/WINDOWS_OPERATIONS.md`.
Building any of these from source, on Windows, Linux or Docker, is in
`doc/BUILDING.md`. For a Vietnamese installation and operations guide covering
the packaged Windows ZIP, Linux `.deb`/`.tar.gz`, and Docker image, see
`doc/INSTALL_WINDOWS_LINUX_DOCKER.md`.

## 1. Install

| Target | How |
| --- | --- |
| Debian, Ubuntu | the `.deb`: binary, systemd unit, `/etc/hamster-wheel/hamster.toml`, PHP worker library |
| Other Linux | the tarball, then install the unit from `packaging/linux/hamster-wheel.service` |
| Containers | `packaging/docker/Dockerfile`; for PHP, copy the binary into an official PHP image (`doc/LINUX_PACKAGING.md`, *Containers*) |
| Windows | a release build copied with its PHP worker library (`doc/BUILDING.md`, *A folder to copy to a server*), then WinSW (`doc/WINDOWS_OPERATIONS.md`) |

## 2. Write the configuration

Start from the installed `hamster.toml` and copy what you need from
`doc/hamster.reference.toml`, which lists every key with its default and
range. A test keeps that file complete, so a key that is not in it does not
exist. For a production server, the sections worth having are:

```toml
[server]
listen = "0.0.0.0:80"

[server.tls]                          # doc/TLS_V1.md
listen = "0.0.0.0:443"
http2 = true
redirect_cleartext = true             # port 80 answers 308 to https://
# min_version, session_cache, session_tickets, client_auth, ocsp:
# doc/TLS_OPTIONS.md
[[server.tls.certificates]]
cert = "/etc/hamster-wheel/tls/site.pem"
key = "/etc/hamster-wheel/tls/site.key"
names = ["example.com", "www.example.com"]

[server.admin]                        # health, readiness, metrics
listen = "127.0.0.1:9090"

[server.access_log]                   # one JSON line per request
path = "/var/log/hamster-wheel/access.jsonl"
rotate_bytes = 104857600
keep = 7

[server.log]                          # the server's own lines
level = "info"
format = "json"                       # or "text" for people
path = "/var/log/hamster-wheel/server.log"
rotate_bytes = 10485760
keep = 4

[server.request_id]                   # ties the two logs and the app together
```

Then check it. `--validate` compiles everything (certificates, roots, PHP
paths, upstream names) without binding a port or starting a worker, so it is
safe on the machine that is serving:

```sh
hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
```

The last line names what it did not check:
`not_checked=listener_bind,log_write,worker_startup,backend_reachability`.

## 3. Run it

**systemd.** The shipped unit validates before every start, runs as the
`hamster-wheel` user with only `CAP_NET_BIND_SERVICE`, gives that user
`/var/log/hamster-wheel` and `/var/lib/hamster-wheel`, and makes the rest of
the file system read-only. Log files must therefore live under
`/var/log/hamster-wheel` (or another path the unit makes writable).

```sh
systemctl enable --now hamster-wheel
journalctl -u hamster-wheel -f       # server lines when [server.log] has no path
```

**Docker.**

```sh
docker run --init -d --name hamster \
  -p 80:8080 \
  -v /srv/site/hamster.toml:/etc/hamster-wheel/hamster.toml:ro \
  -v /srv/site/logs:/var/log/hamster-wheel \
  hamster-wheel
```

Leave `[server.log]` and `[server.access_log]` without a `path` in a container
and the runtime collects them from stdout and stderr; with a path, mount a
volume writable by uid 10001.

With a PHP application, size its workers there too: `-e HAMSTER_PHP_WORKERS=auto
-e HAMSTER_PHP_MEMORY_LIMIT=256M`, or the same keys in the file. Without either,
one worker with PHP's 128M answers one request at a time (`doc/PHP_SIZING.md`).

## 4. Logs

| Log | Holds | Without a path | Rotation |
| --- | --- | --- | --- |
| access log (`doc/ACCESS_LOG_0_8.md`) | one JSON record per request, plus lifecycle records | stdout | `rotate_bytes`, `keep` |
| server log (`doc/SERVER_LOG.md`) | startup, workers, backend errors, reloads, with a level | info on stdout, the rest on stderr (text, no level) | `rotate_bytes`, `keep` |

Prefer the built-in rotation. If logrotate must own the files, use
`copytruncate`: both writers append, so after a truncate they continue at the
new end, while a rename would leave them writing to the renamed file.

```text
/var/log/hamster-wheel/*.jsonl /var/log/hamster-wheel/*.log {
    daily
    rotate 14
    compress
    delaycompress
    missingok
    notifempty
    copytruncate
}
```

With `[server.request_id]`, the access record's `request_id`, the response's
`X-Request-Id` header and `$_SERVER['HTTP_X_REQUEST_ID']` in PHP are the same
value, so a user's error report can be traced to one request.

## 5. Health checks

The admin listener answers `GET` or `HEAD` on three paths:

| Path | Answer | Use it for |
| --- | --- | --- |
| `/health` | always `200 ok` while the process accepts | liveness: restart when it fails |
| `/ready` | `200 ready`, or `503` with the reason: `draining`, or a PHP pool with no live worker | readiness: stop sending traffic on 503 |
| `/metrics` | Prometheus text (`doc/OBSERVABILITY_0_8.md`) | scraping |

It has no TLS and no authentication on purpose, so keep it on loopback or a
management network. Kubernetes:

```yaml
livenessProbe:
  httpGet: { path: /health, port: 9090 }
readinessProbe:
  httpGet: { path: /ready, port: 9090 }
  periodSeconds: 2
```

With the admin listener on `127.0.0.1` inside a pod, a kubelet `httpGet` cannot
reach it; bind it to `0.0.0.0` and keep port 9090 out of any Service.

## 6. Change the configuration

Edit the file, validate it, then reload:

```sh
hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate && systemctl reload hamster-wheel
```

A reload (SIGUSR1; `--control reload` on Windows) compiles the file inside the
running server and publishes it as the next generation only if it compiles and
changes nothing a reload may not change. Requests already running finish on
the old generation. Routes, roots, host names, denials, timeouts, compression,
the server log's level and request identifiers can change this way. Listeners,
TLS listener settings, the admin listener, both log files and formats, memory
limits, and any PHP pool, proxy upstream or FastCGI backend need a restart;
the reload is refused by name and the running configuration stays
(`doc/CONFIG_RELOAD_0_8.md`). A refused reload is an `error` line in the
server log.

New certificate files are read by SIGHUP, without touching anything else:

```sh
systemctl kill --signal=SIGHUP --kill-whom=main hamster-wheel
```

PHP code changes: a worker loads the application once, at its start, and a
configuration reload keeps the workers. SIGUSR2 (`--control reload-workers` on
Windows) replaces them without refusing a request:

```sh
systemctl kill --signal=SIGUSR2 --kill-whom=main hamster-wheel   # or: docker kill -s USR2 hamster
```

One worker boots the new code first; if it fails, the old workers stay and the
server log says why (`doc/PHP_SIZING.md`, *Load new PHP code*). Without it, a
worker recycled by `max_requests` or `max_worker_age` boots whatever code is
there then, so old and new code answer side by side for as long as that takes.

## 7. Stop and upgrade

SIGTERM (`systemctl stop`, `docker stop`) stops accepting, lets requests in
flight finish, turns `/ready` to 503 for the load balancer, and then stops the
PHP workers. The unit allows 90 seconds; give `docker stop -t` as long as your
slowest request. An upgrade is install, then `systemctl restart`;
`ExecStartPre` refuses to start a binary that cannot compile the existing
configuration, and the journal says why.

## Behind a load balancer

Hamster does not trust `X-Forwarded-For` or `X-Forwarded-Proto` from clients.
PHP sees the load balancer's address as `REMOTE_ADDR` and receives the
forwarded headers as ordinary request headers, so configure the application's
own trusted-proxy setting (Laravel's `TrustProxies`, for example) for the
balancer's addresses. When the balancer terminates TLS and forwards
cleartext, leave `redirect_cleartext` off and let the balancer redirect: Hamster
cannot tell a forwarded HTTPS request from a plain one, so it would redirect
every request. Set `trust_incoming = true` in `[server.request_id]` only
when the balancer sets the header itself.

## Checklist

- [ ] `--validate` passes on the target machine.
- [ ] The admin listener is on loopback or a management network.
- [ ] Log paths are writable by the service user, and rotation is set.
- [ ] `/ready` is wired to the load balancer or orchestrator.
- [ ] Cleartext goes to HTTPS: `redirect_cleartext = true`, or the balancer
      redirects (see above).
- [ ] `docker stop -t` or `TimeoutStopSec` covers the slowest request.
- [ ] PHP `workers` is set (it is 1 otherwise) and `workers` x `memory_limit`
      fits the machine's memory; the server warns at start when it does not
      (`doc/PHP_SIZING.md`).
- [ ] `max_body_memory` and `max_connections` fit it too.
