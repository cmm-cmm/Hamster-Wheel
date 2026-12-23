# Server Log and Request Identifiers

Status: implemented on dev, default off. Linux process tests cover both
features (`tests/server_log.rs`); the Windows MSVC build is clippy-checked but
these tests are Unix-only because they drive reload with SIGUSR1.

Hamster writes two logs. The access log (`[server.access_log]`,
`doc/ACCESS_LOG_0_8.md`) is one JSON record per request plus lifecycle
records. The server log, described here, is everything else the process has to
say: listeners bound, pools ready, workers replaced, backend errors, reloads
published or refused, connections that failed.

## Without configuration

Nothing changes from earlier releases. Info lines go to stdout and warnings,
errors and debug lines to stderr, with no prefix. That is the shape systemd's
journal and container runtimes already handle: the journal stamps each line,
and `journalctl -p` cannot filter it, so use a section when levels matter.

## `[server.log]`

```toml
[server.log]
level = "info"               # "error" | "warn" | "info" (default) | "debug"
format = "text"              # "text" (default) | "json"
path = "logs/server.log"     # omit for stderr; relative resolves beside the config
rotate_bytes = 10485760      # absent or 0: never rotate; otherwise >= 4096; needs path
keep = 4                     # archives kept, 0-64 (default 4); needs rotate_bytes
```

A line at or above `level` is written; `debug` writes everything. Each format
writes exactly one line per event, with a UTC timestamp in milliseconds:

```text
2026-12-13T04:40:01.123Z INFO  Listening on http://0.0.0.0:8080
2026-12-13T04:40:09.512Z WARN  PHP worker 3 exceeded its execution timeout ...
```

```json
{"ts":"2026-12-13T04:40:09.512Z","level":"warn","msg":"PHP worker 3 exceeded ..."}
```

A newline inside a message (a PHP stderr line that contains one, for example)
is written as `\n` in text and escaped in JSON, so one event can never forge a
second line. Other control characters are written as `\xNN` in text (a tab is
kept), and as `\u00NN` in JSON, so a terminal escape sequence that reached a
worker's stderr from a request cannot act on the terminal of whoever reads the
log. Without `[server.log]` the plain output still keeps line breaks, as it
always has, and escapes the other control characters the same way. A log file
Hamster creates is mode 0640 before the umask on Unix; an existing file keeps
the mode it has. With a `path`, the section owns the destination: every level goes
to the file, none to stdout or stderr. Rotation works like the access log's:
when the next line would pass `rotate_bytes`, `server.log` becomes
`server.log.1`, older archives shift up and the oldest beyond `keep` is
removed. A rotation that fails (a full disk, a permissions change) is reported
once on stderr and writing continues in the current file.

### What each level carries

| Level | Examples |
| --- | --- |
| error | invalid worker response, no live worker, a static file error, a refused reload, a failed certificate reload, a failed access-log write |
| warn | execution timeout, a slow PHP request (`slow_request_ms`), worker stopped unexpectedly, worker stderr, a FastCGI backend that is rate-limited, a failed TLS handshake summary, a non-loopback admin listener |
| info | startup and shutdown, listeners, pools ready, reload published, pool recovered |
| debug | per-connection detail normal on a public listener, such as a client that closed during a graceful close |

### Reload

A reload (SIGUSR1, or the control channel on Windows) may change `level`, and
the new level applies from the moment the new generation is published. A
change to `format`, `path`, `rotate_bytes` or `keep`, or adding or removing the
section, is refused with "server.log (other than level) changed" and the
running configuration stays in force: the file is open, and the format is what
a log shipper parses, so neither may change under it.

## `[server.request_id]`

```toml
[server.request_id]
header = "X-Request-Id"      # default
trust_incoming = false       # default
response_header = true       # default
```

With the section present, every request gets an identifier before routing:

- It is set as the request header `header`, so a PHP worker or FastCGI script
  reads it as `$_SERVER['HTTP_X_REQUEST_ID']` and a proxied upstream receives
  it.
- The access record gains a `request_id` field.
- With `response_header`, the response carries the same header and value.

A fresh identifier is 32 hex digits: a per-process random prefix and a counter,
so two processes or two restarts do not repeat each other. A client's own
value is replaced, every copy of it, unless `trust_incoming` is true. Set that
only behind a proxy or load balancer that sets the header itself. Even then a
value is kept only if it is a single header, 1 to 128 bytes, and visible
ASCII; anything else is replaced.

`header` must be a valid header name and must not be one the server manages
itself (`Host`, `Content-Length`, `Content-Type`, `Transfer-Encoding`,
`Connection` and similar); either is a configuration error. The whole section
may be added, changed or removed by a reload.

## `--validate`

`hamster-wheel --config hamster.toml --validate` reports both sections:

```text
log=/srv/app/logs/server.log level=info format=text rotate_bytes=10485760 keep=4
request_id=x-request-id trust_incoming=false response_header=true
```

A section that is absent prints no line, as with `access_log`. Without a
`path` the log line reads `log=stderr`.

## Known limits

- No syslog or journald protocol output; the journal reads stdout and stderr.
- Size-based rotation only, no compression of archives, no reopen on signal.
  An external rotator must use `copytruncate`, never a rename.
- The level is global; there is no per-module or per-location level.
- Lines are written synchronously under one lock. They are rare at `info`;
  `debug` on a busy public listener costs a write per failed connection.
- A worker's stderr is logged line by line at `warn` and is not parsed for its
  own level.
