title: Reverse proxy
nav: Reverse proxy
description: Put Hamster Wheel in front of a Node, Go, Python or other HTTP service, with WebSocket and several servers.
---
## Pass requests to a service {#basic}

```toml hamster.toml
[server]
listen = "0.0.0.0:8080"

[[hosts]]
name = "app.example.com"

[[hosts.locations]]
path = "/"
handler = "proxy"

[hosts.locations.proxy]
upstream = "http://127.0.0.1:3000"
```

The path is passed on unchanged. A location with `path = "/api"` sends `/api/users` to the service as `/api/users`, not `/users`.

The service must speak plain HTTP. An `https://` address is not accepted. A host name is looked up once, when the server starts, so restart after its address changes.

## Files from disk, the rest from the service {#mixed}

```toml
[[hosts.locations]]
path = "/assets"
handler = "static"
root = "/srv/app/public"

[[hosts.locations]]
path = "/"
handler = "proxy"

[hosts.locations.proxy]
upstream = "http://127.0.0.1:3000"
```

## WebSocket {#websocket}

WebSocket is off until you allow it:

```toml
[hosts.locations.proxy]
upstream = "http://127.0.0.1:3000"
websocket = true
websocket_idle_timeout = 3600
websocket_max_connections = 256
```

You need it for Socket.IO, Laravel Reverb and the live reload of development servers. `websocket_max_connections` keeps long-lived connections from using up every place on the server. WebSocket works over HTTP/1.1, which browsers use for it by themselves.

## Several copies of a service {#several}

```toml
[hosts.locations.proxy]
upstreams = ["http://10.0.0.11:8000", "http://10.0.0.12:8000"]
fail_timeout = 10

[hosts.locations.proxy.health_check]
path = "/health"
interval = 5
timeout = 2
```

Requests take turns. If a copy refuses the connection, the request moves to the next one, and the failed copy is skipped for `fail_timeout` seconds. A request that may already have reached a copy is never sent twice, so an order cannot be placed two times.

With `health_check`, each copy is asked for `path` every few seconds. Two failures in a row take it out of turn, and two successes bring it back.

## What the service sees {#headers}

| Header | Value |
| --- | --- |
| `Host` | The name the visitor used. Set `preserve_host = false` to send the service's own |
| `X-Forwarded-For` | The visitor's address |
| `X-Forwarded-Proto` | `https` or `http` |
| `X-Forwarded-Host` | The name the visitor used |

Values that a visitor sends in these headers are removed, so your service can trust them. If another proxy stands in front of Hamster Wheel, `X-Forwarded-For` holds that proxy's address.

## Timeouts {#timeouts}

| Setting | Default | Meaning |
| --- | --- | --- |
| `connect_timeout` | 5 seconds | Time to open a connection |
| `response_header_timeout` | 30 seconds | Time until the service starts to answer |
| `progress_timeout` | 30 seconds | Longest silence in the middle of a request or answer |

For slow reports, raise `response_header_timeout`. For live event streams, raise `progress_timeout` or have the service send something regularly.
