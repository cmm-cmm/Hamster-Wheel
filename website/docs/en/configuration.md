title: Configuration
nav: Configuration
description: How hamster.toml is organized, how a request finds its handler, and the settings most sites need.
---
Everything is in one file, usually `hamster.toml`, in the [TOML](https://toml.io) format. Every setting has a default, so you write only what you need. This page explains the structure; [hamster.reference.toml](gh:doc/hamster.reference.toml) lists every setting with its default and limits.

## The three parts {#structure}

```toml hamster.toml
# 1. The server: where it listens
[server]
listen = "0.0.0.0:8080"

# 2. A host: which domain this is for
[[hosts]]
name = "example.com"
aliases = ["www.example.com"]

# 3. Locations: what to do with each path of that domain
[[hosts.locations]]
path = "/api"
handler = "proxy"

[hosts.locations.proxy]
upstream = "http://127.0.0.1:3000"

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
```

- Double brackets, `[[hosts]]`, add an item to a list. Repeat them for more domains.
- A `[[hosts.locations]]` belongs to the `[[hosts]]` above it, and `[hosts.locations.proxy]` to the location above it. The order matters.
- Relative paths are looked up next to the configuration file.
- An unknown or misspelled setting is an error, not ignored.

## Which host answers {#hosts}

The domain in the browser's address bar must equal a `name` or an `alias`. Upper and lower case and the port do not matter. A request for any other name gets `404 Not Found`.

There are no wildcards: write out each subdomain. To test by IP address, add that address to `aliases`, or let one host answer every other name with `default = true` under its `[[hosts]]`.

## Which location answers {#locations}

The longest matching `path` wins, whatever the order in the file. Matching goes by whole path parts: `/api` matches `/api` and `/api/users`, but not `/apix`. Regular expressions are not supported.

| `handler` | What it does |
| --- | --- |
| `static` | Serves files. See [static files](docs:static-files) |
| `php_worker` | Keeps a PHP application running. See [Laravel and Symfony](docs:laravel-symfony) |
| `fastcgi` | Runs PHP through PHP-FPM or `php-cgi`. See [classic PHP](docs:php-fpm) |
| `proxy` | Passes requests to another HTTP service. See [reverse proxy](docs:reverse-proxy) |
| `redirect` | Sends the browser to another address |
| `not_found` | Always answers `404`, to close off a path |

## Several sites on one server {#several-sites}

```toml
[[hosts]]
name = "shop.example.com"

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/shop/public"

[[hosts]]
name = "blog.example.com"

[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/blog/public"
```

## Redirect an old address {#redirects}

```toml
[[hosts]]
name = "old-example.com"

[[hosts.locations]]
path = "/"
handler = "redirect"

[hosts.locations.redirect]
to = "https://example.com"
status = 301
```

The rest of the address is kept: `old-example.com/about?x=1` goes to `https://example.com/about?x=1`. Set `keep_path = false` to send everyone to the same page. To move visitors from HTTP to HTTPS, use [`redirect_cleartext`](docs:https#redirect) instead.

## Keep private files private {#deny}

```toml
[[hosts]]
name = "example.com"
deny_paths = ["/vendor", "/storage"]
deny_names = ["composer.json", "composer.lock"]
```

`deny_paths` closes a path and everything below it, and `deny_names` closes a file name in any folder. Both answer `404` and apply before any location.

Files and folders that start with a dot, such as `.env` and `.git`, are never served, except `/.well-known`. The source of a `.php` file is never sent.

The best protection is to point `root` at a `public` folder that holds only public files.

## Add response headers {#headers}

```toml
[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"

[hosts.locations.headers]
Strict-Transport-Security = "max-age=31536000"
X-Content-Type-Options = "nosniff"
Cache-Control = "public, max-age=3600"
```

They are set on every response from that location and replace the application's own value of the same header. Add `Strict-Transport-Security` only when HTTPS works for good: browsers remember it.

## Limits worth knowing {#limits}

| Setting in `[server]` | Default | Meaning |
| --- | --- | --- |
| `max_connections` | 1024 | Connections open at the same time. Each one is an open file; when the system allows fewer, the log says so at start, and `--ulimit nofile=65536:65536` (Docker) or `LimitNOFILE=` (systemd) raises it. When all are in use, the one idle the longest is closed for a new visitor |
| `header_read_timeout` | 30 seconds | Time to receive the start of a request |
| `body_read_timeout` | 30 seconds | Longest silence during an upload |
| `write_progress_timeout` | 30 seconds | Longest time a client may accept no data |
| `max_body_memory` | 64 MiB | Memory for request bodies on their way to PHP workers |

## Check and apply {#validate}

```sh
hamster-wheel --config hamster.toml --validate
```

This checks paths, certificates and every setting, and starts nothing. It cannot check that a port is free, that PHP starts, or that other services answer. Then [reload or restart](docs:operations#reload) the server.
