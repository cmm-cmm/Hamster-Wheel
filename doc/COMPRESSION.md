# Response compression

Hamster can compress responses in two ways. Both are off unless a location
asks for them.

- **Precompressed sidecars** (`precompressed`, static locations only): serve
  `app.js.br` in place of `app.js`. Nothing is compressed at request time.
  See `doc/CONFIGURATION.md`.
- **Runtime compression** (`compress`, any handler but `not_found`): compress
  the response while it is sent. This document describes it.

## Configuration

```toml
[[hosts.locations]]
path = "/"
handler = "php_worker"
# Encodings in the server's order of preference: "zstd", "br", "gzip".
compress = ["zstd", "br", "gzip"]
# Optional. A body whose length is known and smaller than this is sent as is.
compress_min_length = 512
```

Unknown or repeated encodings, an empty list, `compress_min_length` without
`compress`, and `compress` on a `not_found` location are configuration errors.
Without `compress`, responses are sent exactly as before.

## Which responses are compressed

The encoding is chosen from the request's `Accept-Encoding` with the same
rules as precompressed sidecars: the client's highest quality value wins, the
location's order breaks ties, and `q=0` excludes an encoding. A response is
compressed only when all of these hold:

- the status has content: not 1xx, 204, 206 or 304;
- it has no `Content-Encoding` already (a precompressed sidecar, or an
  application that compressed its own output) and no `Content-Range`;
- its media type is textual: `text/*`, JSON, JavaScript, XML, WebAssembly,
  NDJSON, or any `+json` / `+xml` type such as `image/svg+xml`;
- `Cache-Control` does not say `no-transform`;
- its length, when known, is at least `compress_min_length` (default 512
  bytes).

Every response of a textual type from such a location carries
`Vary: Accept-Encoding`, compressed or not, so a shared cache keys on it. An
existing `Vary` is kept and `Accept-Encoding` is added once.

## What changes in a compressed response

- `Content-Encoding` names the encoding.
- `Content-Length`: a buffered body (PHP worker responses, small static files
  read in one piece, and any static file served from or into the cache below)
  is compressed in one pass and keeps an exact length. A
  streamed body (larger static files, FastCGI, the reverse proxy) is
  compressed frame by frame and sent without a length: chunked on HTTP/1.1,
  DATA frames on HTTP/2. Each frame is flushed, so a client receives what the
  backend has produced so far (server-sent events keep working).
- `ETag`: a strong tag becomes weak (`"abc"` becomes `W/"abc"`), because the
  compressed bytes differ from the identity bytes the tag was computed for.
  `If-None-Match` compares weakly, so revalidation still answers 304.
- `Accept-Ranges` is removed: ranges are served from the identity bytes, and
  a `Range` request gets an uncompressed 206.
- `HEAD` gets `Content-Encoding` and no `Content-Length`, as a `GET` that is
  streamed would.
- Trailers from the backend are sent after the compressed body.

## Levels

Fixed for now: zstd level 3 (the library default), Brotli quality 4 with a
4 MiB window, gzip level 5. These are the usual choices for content that is
compressed on every request; content that never changes compresses better
once, ahead of time, with `precompressed`.

## Cost and placement

Compression runs on the connection's I/O thread, and a large static file is
compressed in 128 KiB frames there. A static file up to 1 MiB is compressed
once per version and then served from the cache (below). For static assets
that do not change, `precompressed` sidecars still cost nothing, not even the
first compression, and allow the highest levels; runtime compression is for
dynamic output and for assets nobody precompressed. Measured costs and the comparison
with FrankenPHP's `encode` are in `doc/BENCHMARKS.md` (2026-12-13 entry).

## Cache

A `static` location that compresses keeps what it compressed:

```toml
compress = ["zstd", "br", "gzip"]
compress_cache = 8388608   # bytes of compressed copies; absent: 8 MiB, 0: none
```

- **What is kept**: the compressed copy of a file served whole by `GET`, per
  encoding, for files up to 1 MiB. A range, a `HEAD`, a 304, a precompressed
  sidecar and a larger file are handled as without a cache.
- **How a change is noticed**: a copy belongs to one version of the file,
  named by the opened handle's device, inode, status change time and length.
  The next request opens the file as it would anyway; if any of those differ,
  the file is compressed again. Writing the file, truncating it, or renaming
  another file over its name changes them. The modification time is not
  used: archives, `touch` and reproducible builds set it back, but nothing can
  set the change time back. A test rewrites a file with the same length and
  restores its modification time, and the new content is served.
- **Bounds**: at most `compress_cache` bytes of compressed output per location.
  A copy larger than a quarter of that is not kept. When a new copy does not
  fit, the least recently used copies leave first. Copies of files that
  changed or disappeared are never found again and leave the same way.
- **Unix only**: Windows has no change time in Rust's standard library, and
  its last-write time can be set back, so on Windows nothing is cached and
  each response is compressed as before.
- **Where it applies**: static locations only. Other handlers have no file
  version to key on; `compress_cache` on them is a configuration error.

Measured effect: `doc/BENCHMARKS.md`, 2026-12-19, "Compressed copies of static
files".

## Security

Compressing a response that contains both a secret (a CSRF token, a session
identifier) and text an attacker can influence (a reflected query parameter)
can leak the secret through the compressed length over TLS (BREACH). The
mitigations are the application's: do not reflect request input next to
secrets, or mask tokens per response (Laravel's CSRF tokens in forms are not
masked). Leave `compress` off for locations where that cannot be ruled out,
or put `Cache-Control: no-transform` on those responses.

## Dependencies

`flate2` (gzip, pure Rust backend), `brotli` (pure Rust) and `zstd` (bindings
to the C library, compiled by `cc`; the Windows build needs the MSVC C
compiler that `aws-lc-rs` already needs).
