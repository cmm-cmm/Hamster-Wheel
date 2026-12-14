# TLS options: minimum version, resumption, client certificates, OCSP

`doc/TLS_V1.md` describes the HTTPS listener and the defaults it shipped
with. These keys change how the handshake behaves. Every one is optional, and
a configuration without them behaves exactly as before.

```toml
[server.tls]
listen = "0.0.0.0:443"
min_version = "1.2"           # "1.2" (default) or "1.3"
session_cache = 256           # sessions kept for resumption, 0-1048576; 0: none
session_tickets = false       # stateless tickets instead of / beside the cache

[server.tls.client_auth]      # present: every client must show a certificate
ca = "certs/clients-ca.pem"   # PEM, one or more CA certificates
allow_cleartext = false       # see "Plain HTTP beside client certificates"

[[server.tls.certificates]]
cert = "certs/site-chain.pem"
key = "certs/site-key.pem"
names = ["example.com"]
ocsp = "certs/site.ocsp"      # DER OCSP response to staple; optional
```

`hamster-wheel --validate` prints the effective settings on one line, and the
startup log repeats it:

```text
tls min_version=1.2 session_cache=256 session_tickets=false client_auth=off
```

## `min_version`

`"1.2"` (the default) accepts TLS 1.2 and 1.3. `"1.3"` accepts only TLS 1.3,
and a TLS 1.2-only client fails the handshake with a `protocol_version` alert,
counted as a rejected handshake. Every browser released since 2018 speaks
TLS 1.3; old Android, Java 8 and some embedded clients do not. The startup log
line names the versions the listener accepts (`TLS 1.2/1.3` or `TLS 1.3`).

## Resumption: `session_cache` and `session_tickets`

A client that has already talked to the server can resume its session: a
shorter handshake with no certificate and no signature. Two mechanisms exist:

- **Session cache** (`session_cache`, default 256): the server keeps each
  session in memory, keyed by an id the client presents. It costs about one
  small allocation per cached session and works for TLS 1.2 and 1.3. When the
  cache is full the oldest sessions are evicted. `0` turns it off.
- **Session tickets** (`session_tickets = true`): the server encrypts the
  session into a ticket the client keeps, so it holds no per-client state, and
  any number of clients can resume. The ticket key is random, generated at
  start-up, rotated every 6 hours, and never written to disk; a ticket stays
  usable for up to 12 hours, and tickets issued by an earlier process cannot
  be read after a restart. With tickets on, they
  are used for TLS 1.2 and 1.3; the cache, if not 0, still serves clients that
  resume by session id.

With `session_cache = 0` and tickets off, the server does not send TLS 1.3
tickets at all and every handshake is full. Both the cache and the ticket key
are created once per process and kept across a certificate reload, so a
reload does not force returning clients into full handshakes. They are lost on
restart. The one exception is a listener with `[server.tls.client_auth]`: a
resumed session skips the client certificate check, so there each certificate
reload starts with an empty cache and a new ticket key, and a client whose CA
was just taken out of the bundle cannot resume past the change.

0-RTT (early data) is not offered and cannot be turned on: early data can be
replayed, and the server has no way to tell the application which requests
are safe to replay.

## `[server.tls.client_auth]`: client certificates (mTLS)

When the table is present, every TLS client must present a certificate that
chains to one of the CA certificates in `ca` and is valid for client
authentication (the `clientAuth` extended key usage, when the certificate has
that extension), or the handshake fails. Use it for a listener that only
machines talk to, such as an internal API or a service behind a load
balancer that presents its own certificate.

Deliberate limits:

- There is no optional mode. A listener either requires a client certificate
  from every client or asks for none. Run a second Hamster with its own
  listener if one site needs both.
- The application is not told which certificate the client presented: no
  header, no FastCGI or PHP variable carries it. Authorization by client
  identity has to happen elsewhere.
- No certificate revocation list is checked.

### Plain HTTP beside client certificates

Every host is served on every listener, so with `server.listen` configured
the same sites answer on plain HTTP, where no certificate can be asked for.
A configuration with `[server.tls.client_auth]`, `server.listen` and
`redirect_cleartext = false` is therefore refused at start-up, by
`--validate` and on a reload:

```text
server.tls.client_auth requires a client certificate over HTTPS, but server.listen serves the same sites over plain HTTP without one; ...
```

Either set `redirect_cleartext = true` (plain HTTP then only answers 308 to
HTTPS, where the certificate is required), remove `server.listen`, or, when a
plain listener is really meant to stay open (for example on a loopback
address for local scripts), set `allow_cleartext = true` in the
`client_auth` table. The key changes nothing else.

The `ca` file is reread on a certificate reload (SIGHUP, Ctrl+Break or
`--control reload-certificates`, `doc/TLS_CERTIFICATE_RELOAD.md`): replacing it and reloading switches the accepted CAs without a
restart. A `ca` file that cannot be read, is not PEM or contains no
certificate stops start-up, or keeps the previous certificates on a reload,
with the reason in the log.

## `ocsp`: OCSP stapling

`ocsp` on a certificate names a file holding a DER-encoded OCSP response for
that certificate. The server sends it in every handshake that uses the
certificate, so clients do not have to ask the CA whether the certificate was
revoked. The server checks only that the file looks like DER (it starts with a
SEQUENCE) and is at most 32 KiB; it does not parse the response, check its signature, or know when it
expires. Fetching a fresh response before the old one expires is the
operator's job, for example from a daily timer:

```text
openssl ocsp -issuer chain.pem -cert site.pem -url "$(openssl x509 -noout -ocsp_uri -in site.pem)" \
    -respout site.ocsp -noverify
kill -HUP "$(pidof hamster-wheel)"     # certificate reload, doc/TLS_CERTIFICATE_RELOAD.md
```

The file is reread on a certificate reload, together with the certificate and
key. A PEM file or an empty file stops start-up with
`... is not a DER OCSP response`. `--validate` shows `ocsp=stapled` or
`ocsp=none` on each certificate line. A stale response is worse than none for
clients that check it, so remove the key if responses cannot be kept fresh.

## Restart or reload

| Key | Takes effect |
| --- | --- |
| `min_version`, `session_cache`, `session_tickets` | restart |
| `[server.tls.client_auth]` added, removed, or its `ca` path changed | restart |
| contents of the `ca` file | certificate reload |
| contents of an `ocsp` file | certificate reload |
| `ocsp` added, removed, or its path changed | restart |
| `client_auth.allow_cleartext` | configuration reload (checked like any other key) |

A configuration reload that changes any of the restart-only keys is refused
with `server.tls changed ... restart to apply it`, as for the rest of the
listener, and the running configuration stays in place.

## Measured cost

Measured on 2026-12-13 with `benchmarks/tls_handshake_linux.py` (Linux,
4 vCPU, release build, FrankenPHP 1.14.1 for comparison, ECDSA P-256
certificate, 22-byte static page). Every request is a new TCP and TLS
connection; four Python `ssl` client processes run on the same machine for
10 s, three runs per arm, median shown. Results:
`benchmarks/results/tls_handshake_linux_20261213.jsonl`.

FACT, server CPU per connection (whole process tree, from /proc):

| Cell | Hamster default | Hamster `session_cache = 0` | Hamster tickets | FrankenPHP | FrankenPHP / Hamster |
| --- | --- | --- | --- | --- | --- |
| TLS 1.3, full | 418 µs | 382 µs | 415 µs | 662 µs | 1.58x |
| TLS 1.3, resumed | 355 µs | 390 µs (not resumed) | 365 µs | 550 µs | 1.55x |
| TLS 1.2, full | 386 µs | 371 µs | 403 µs | 648 µs | 1.68x |
| TLS 1.2, resumed | 212 µs | 385 µs (not resumed) | 231 µs | 396 µs | 1.86x |

Connections per second (median): TLS 1.3 full 2,323 against 2,050, resumed
3,547 against 2,859; TLS 1.2 full 2,375 against 2,049, resumed 6,402 against
4,195. Resident memory 11 MiB against 74 MiB. Every resumed arm resumed 100%
of connections and no run had a failed connection.

INFERENCE: the Python client uses most of the CPU, so connections per second
understate the server difference and CPU per connection is the fair measure.
Sending tickets costs a full handshake about 35 µs (`session_cache = 0` sends
none), which a single resumption more than repays. The cache and tickets cost
the same within noise, so the default stays the cache; tickets matter when
clients spread over several processes or machines behind one name.
