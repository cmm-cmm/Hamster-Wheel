title: Operations
nav: Operations
description: Reload, stop, logs, health checks and metrics for a server in use.
---
## Reload or restart {#reload}

A reload applies a changed `hamster.toml` without closing connections. Check the file first:

| System | Check, then reload |
| --- | --- |
| Linux service | `sudo hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate` then `sudo systemctl reload hamster-wheel` |
| Docker | `docker exec hamster-wheel hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate` then `docker kill -s USR1 hamster-wheel` |
| Windows | `.\hamster-wheel.exe --config hamster.toml --validate` then `.\hamster-wheel.exe --config hamster.toml --control reload` |

| A reload can change | A restart is needed for |
| --- | --- |
| Hosts, aliases, `deny_paths`, `deny_names` | Addresses and ports, most HTTPS settings |
| Static, redirect and `not_found` locations | PHP workers, FastCGI and proxy targets |
| Compression, response headers, the three `[server]` timeouts | Log files, admin and control settings |
| `redirect_cleartext`, log `level`, request IDs | `max_connections`, `max_body_memory` |

If the file has a mistake, or needs a restart, the reload is refused and the server continues with the old configuration. The message says what is in the way:

```text
cannot reload in place: server.listen changed, which owns a socket, a pipe, a file or a client that a reload must not replace; restart to apply it
```

On Linux and in Docker the message is in the log.

A reload does not load new PHP code. See [after you deploy new code](docs:laravel-symfony#deploy).

## Stop cleanly {#stop}

`Ctrl+C`, `systemctl stop`, `docker stop` and `--control stop` all do the same: stop accepting, let current requests finish, end the PHP workers. Docker waits only 10 seconds by default, so use `docker stop -t 30` or `stop_grace_period`.

## Health checks and metrics {#health}

```toml
[server.admin]
listen = "127.0.0.1:9090"
```

| Address | Answer |
| --- | --- |
| `/health` | `200` as long as the server runs |
| `/ready` | `200` when it can take traffic; `503` while it stops or when a PHP application has no working process |
| `/metrics` | Numbers for [Prometheus](https://prometheus.io) |

Use `/health` to decide on a restart, and `/ready` to decide whether to send traffic. This port has no password: keep it on `127.0.0.1` or a private network.

Metrics worth an alert:

| Metric | Look for |
| --- | --- |
| `hamster_requests_total{status="5xx"}` | A rise in errors |
| `hamster_php_pool_workers{state="live"}` | Fewer than `state="target"` |
| `hamster_php_pool_workers{state="idle_ready"}` | `0` most of the time: every worker is busy |
| `hamster_php_pool_execution_timeouts_total` | Any growth: requests are too slow |
| `hamster_proxy_upstream_down` | `1`: a service is not answering |
| `hamster_tls_certificate_expiry_days` | Under 14 days |
| `hamster_connections_active` | Close to `hamster_connections_limit` |

## Logs {#logs}

By default, server messages go to the screen, the systemd journal or `docker logs`, and requests are not logged. To write both to files:

```toml
[server.log]
level = "info"
path = "/var/log/hamster-wheel/server.log"
rotate_bytes = 10485760
keep = 4

[server.access_log]
path = "/var/log/hamster-wheel/access.jsonl"
rotate_bytes = 104857600
keep = 7

[server.request_id]
```

- **Server log:** starts, stops, reloads, PHP errors and failed services.
- **Access log:** one line of JSON per request, with address, status, size and time. Query strings are left out, because they can hold passwords or tokens.
- **Request ID:** every request gets a code, returned in the `X-Request-Id` header, written to the access log and passed to your application. With it you can follow one visitor's error through all three.
- **Rotation:** at `rotate_bytes`, the file becomes `server.log.1`, and `keep` old files stay. The folder must exist.

In Docker, leave out `path` and let Docker collect the output.

Find failed requests in the access log with [jq](https://jqlang.org):

```sh
jq -c 'select(.status >= 500) | {target, status, error, total_us}' /var/log/hamster-wheel/access.jsonl
```

## Behind a load balancer {#load-balancer}

- Point its health check at `/ready`. Bind the admin port to a private address it can reach.
- If it handles HTTPS, leave `redirect_cleartext` off.
- PHP sees the load balancer's address as the visitor's. Set your framework's trusted proxies, such as `trustProxies` in Laravel, to the load balancer's address.

## Before you go live {#checklist}

- `--validate` passes on the server itself.
- HTTP redirects to HTTPS, and certificate renewal has been tried once.
- Private folders answer `404` in a browser.
- With PHP workers, the server log shows the [number of workers and memory](docs:laravel-symfony#workers) you meant.
- The admin port cannot be reached from the internet.
- Logs are written and rotated.
- The server starts by itself after a reboot.
- You have a backup of `hamster.toml`, and of your application and its data.

## Versions and upgrades {#versions}

Version 1.0 promises that your configuration, commands, metrics and log format keep working through every 1.x release. The program and its `php-worker` folder must always come from the same version. How to upgrade: [Windows](docs:windows#upgrade), [Linux](docs:linux#upgrade). In Docker, change the image's version number and start the container again. What changed: [changelog](gh:CHANGELOG.md).
