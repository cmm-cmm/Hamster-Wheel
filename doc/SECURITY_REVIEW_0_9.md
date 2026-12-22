# Security Review (0.9), Windows first

The 0.9 scope asks for a "security review of HTTP parsing policy, forwarding
trust, filesystem containment, configuration secrets, admin exposure and
backend isolation". This is that review for the Windows target, which is the
qualified platform (`doc/AI_HANDOFF.md`, *Verified Platform*). Where a surface
behaves differently off Windows it says so; Linux is reviewed only where the
code differs, because nothing here was run there.

Each section states the policy, cites what enforces it, names the test that
proves it, and ends with what is **not** covered. A review that only listed
strengths would be an advertisement.

## One finding, fixed in this pass

**Configuration parse errors echoed the configuration.** A TOML syntax error
printed the offending source line verbatim, and
`[hosts.locations.php] env` is where an application's database password and
app key are written. An invalid escape inside such a value printed:

```text
14 | env = { DB_PASSWORD = "s3cret-production-password\q", APP_KEY = "x" }
```

to stderr — which a supervisor captures and a log shipper can forward off the
host. The diagnostic now keeps the position and the parser's reason and drops
the snippet:

```text
failed to parse configuration <path>: TOML parse error at line 14, column 51:
missing escaped value, expected `b`, `e`, `f`, `n`, `r`, `\`, `"`, `x`, `u`, `U`
```

The filter keeps the first and last lines of the parser's own text rather than
matching the snippet's shape, because a future `toml` release could render the
snippet differently and a filter that stopped matching would start echoing the
file again. Regression test:
`a_parse_failure_names_where_it_happened_without_echoing_the_file`.

## HTTP parsing policy

Hyper parses; Hamster decides what is admissible and bounds what a connection
may consume. Rejections, each with a test: path traversal in its three forms
(403), an unknown host (404), a missing `Host`, `Content-Length` together with
`Transfer-Encoding`, and a garbage request line (400), and an oversized body
(413). Bounds, all configurable and all compiled once: `max_connections`,
`header_read_timeout`, `body_read_timeout`, `write_progress_timeout`,
`max_body_memory` (one process-wide budget, shared by every pool) and
`http1_max_buffer_size`.

Two policies worth stating because they are easy to get wrong:

- **A request target is canonicalized per request**, and containment is
  decided after that, never before.
- **Peer-controlled connection errors are not logged synchronously.**
  `should_report_connection_error` filters parse errors, timeouts, incomplete
  messages, closed and cancelled connections and peer TLS faults, because
  logging every one would turn malformed traffic into a stderr backpressure
  path. The counters still move, so the traffic is visible without being a
  lever.

Not covered when this section was written: HTTP/2 and fuzzing. Both were
done on 2026-12-12; see *Linux, HTTP/2 and fuzzing* below.

## Forwarding trust

Nothing a client sends decides identity or scheme. `TransportInfo` carries the
accepted socket's peer and local addresses and `Scheme` is set by the listener
that accepted the connection, so `https` means Hamster completed a TLS
handshake on it — an absolute-form `https://` target or an
`X-Forwarded-Proto` header cannot produce it. Forwarded headers reach an
application as ordinary untrusted input, and the PHP worker's server bag gets
`REMOTE_ADDR`/`PORT` and `SERVER_ADDR`/`PORT` from the socket.

Tests: `laravel_receives_owned_metadata_and_does_not_trust_forged_forwarding_headers`
and `laravel_sees_https_from_the_tls_listener_and_not_from_a_forged_header`,
plus the protocol-v2 regressions in `tests/php_worker.rs` that drive real
`.2`/`.3` loopback peers.

Not covered: there is **no trusted-proxy policy**. Behind a reverse proxy an
application sees the proxy's address, and Hamster offers nothing to translate
that. `doc/APPLICATION_REQUEST_METADATA.md` records this as separate work.

## Filesystem containment

On Windows the decision is made on an **open handle**: the candidate is
opened, `GetFinalPathNameByHandleW(FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)`
gives the final location, and that is compared against the canonical root. A
junction, a symlink or a rename between resolution and open therefore cannot
move the served file outside the root: whatever was opened is what is
validated. Index selection still uses a pathname lookup, which is selection
rather than containment.

Access rules on top of containment: dotfiles are denied except a root
`/.well-known`, PHP source is never served as static bytes, and host-wide
`deny_paths` and `deny_names` apply to static, FastCGI static and FastCGI
script resolution alike. `doc/STATIC_CONTAINMENT.md` is the full contract;
`tests/static_files.rs` and the FastCGI suites hold the tests, including
`rejects_path_traversal`.

**Linux now uses the opened-descriptor model too (12/12/2026).** The candidate
is opened once (non-blocking, so a FIFO cannot hold a thread), its final
location is read back from `/proc/self/fd/N`, and that is compared against the
canonical root; the same descriptor supplies the metadata and the body. A
rename or link swap after the open therefore cannot substitute a different
object, and `static_files::linux_containment` swaps the name for an escaping
link after validation to show the validated bytes are what is served. If
`/proc` is unavailable the request fails closed with 500. Other Unix targets
(macOS, BSD) still canonicalize the opened name, the pathname model, which
remains this review's standing item for those targets only.

Not covered (until 2026-12-14, see "Containment race harness" below): no
test ran a concurrent namespace change against either path. The Windows
property is still argued from the API contract, not from a race harness.

## Configuration secrets

What the configuration can hold: TLS certificate and key **paths**, a PHP
worker's `env` table, and whatever an application's own files hold. What
Hamster does with them:

- **Keys and certificates are read, never printed.** Reload reports a field
  name, the names it covers, `not_after` and days left — never key material.
- **`env` values are never printed.** `--validate` reports a pool's label,
  worker count, queue capacity and timeout; `status` reports counts and PIDs;
  the exposition labels series by configured names. No surface prints `env`.
- **The access log never writes a header value other than the validated
  authority**, no cookies, no `Authorization`, no bodies, and no query string
  unless an operator asks — in which case credential-shaped keys are replaced
  (`doc/ACCESS_LOG_0_8.md`).
- **Parse diagnostics no longer echo the file**, as above.

Not covered: Hamster does not check the permissions of the files it reads. A
world-readable private key or configuration is the operator's to fix, and
nothing warns about it. There is no secret store integration and no way to
keep a worker's `env` out of the configuration file other than putting it in
the application's own environment.

## Admin exposure

Two administrative surfaces, both **off unless configured**:

- **The control endpoint** is a Windows named pipe whose DACL is set at
  creation and protected: `D:P(A;;GA;;;SY)(A;;GA;;;OW)`, LocalSystem and the
  pipe's owner only. Remote clients are rejected and the first instance claims
  the name. A thread impersonating a token restricted to `Everyone` is refused
  `ERROR_ACCESS_DENIED` while the owner keeps access
  (`the_endpoint_denies_a_token_restricted_to_everyone`). Anyone who can open
  it can stop the server, and the runbook says so.
- **The administrative listener** is a separate socket serving exactly
  `/health`, `/ready` and `/metrics`, never the application router — a test
  asks the application listener for all three and requires the application's
  own 404. It has **no TLS and no authentication**, and a non-loopback bind
  logs a warning naming what became reachable.

What a scrape reveals to whoever can reach that socket: pool labels, upstream
labels, FastCGI endpoint labels and certificate field names, all of which are
host and path names from the configuration, plus expiry days and traffic
counters. No request paths, no peers, no header values.

Not covered: no authentication, no IP allow-list and no TLS on the admin
listener; the boundary is the network's. Cross-account denial on the control
pipe has been tested with a restricted token, **not** with a second real user
account, and nothing has been run under a Windows Service account beyond the
scoped WinSW qualification (`doc/WINDOWS_SERVICE_LIFECYCLE_GAPS.md`).

## Backend isolation

A PHP worker is a separate process, spawned directly with a trusted
executable and script path — never through a shell, never resolved from
`PATH`. One worker serves one transaction at a time, state is reset between
requests, and a crash answers 502 for that request and replaces the slot
without touching other workers. Execution past `request_timeout` kills and
replaces the worker, and a transaction is **never retried**: at-most-once is
the contract (`doc/EXECUTION_TIMEOUT_POLICY.md`,
`doc/WORKER_LIFECYCLE_0_3.md`).

On Windows a kill-on-close Job Object is established **before** any worker is
spawned, and startup fails closed if it cannot be: no uncontained fallback.
Ordinary descendants of a worker are reclaimed with it.

FastCGI endpoints are operator-owned: Hamster connects to them and never
starts or supervises them, so they are outside the Job Object and need their
own containment and restart policy. With `keep_connections` a connection is
reused only after a clean END_REQUEST with nothing buffered after it and the
whole request body sent, checked with a non-blocking peek before reuse, so
reuse cannot splice two exchanges.

Not covered: no privilege separation: Hamster and its workers run as the
same account, and nothing drops privileges. On Linux each worker now dies with
the server (`PR_SET_PDEATHSIG`, below); a worker's own children do not,
outside systemd.

## Dependency advisories (audited 2026-10-31)

`cargo audit` 0.22.2 against 1,395 advisories from the RustSec database, over
all 118 crates in `Cargo.lock`. Three pins were inside an advisory range and
were moved. After the updates the tree is clean, including informational
advisories:

```text
cargo audit                  118 crate dependencies, no findings
cargo audit --deny warnings  118 crate dependencies, no findings
```

The same tool on the lockfile as it stood before the updates (`c89f102`)
reports exactly the set below and nothing else — five vulnerabilities and one
informational warning:

| Crate | Was | Now | Advisory | Severity |
|---|---|---|---|---|
| `rustls` | 0.23.45 | **0.23.46** | RUSTSEC-2026-0346 `Debug` impls expose TLS secrets | 4.0 medium |
| `rustls` | | | RUSTSEC-2026-0347 buffered application data after ECH rejection | 2.3 low |
| `rustls` | | | RUSTSEC-2026-0348 Brotli certificate decompression allocates up to 1 GiB pre-authentication | 3.7 low |
| `rustls` | | | RUSTSEC-2026-0349 unauthenticated ServerHello downgrades later connections | 3.7 low |
| `rustls-webpki` | 0.103.15 | **0.103.16** | RUSTSEC-2026-0382 verification may accept distrusted intermediates | none given |
| `tokio` | 1.53.1 | **1.53.3** | RUSTSEC-2026-0386 `AsyncFd::new` violates I/O safety | informational |

What each one means for **this** server, because a version range is not an
exposure:

- **RUSTSEC-2026-0346** (CVSS 4.0, `Debug` on TLS 1.2/1.3 client session
  values printed the master secret or resumption PSK) and **-0349** (CVSS 3.7,
  a client recorded the server's key-exchange group before authentication and
  could be steered to a classical-only share) are **client-side**. Hamster is
  a TLS *server*: `rustls` client types appear only in
  `src/server/tls_tests.rs`, and the reverse proxy speaks cleartext upstream.
  Neither is reachable from the shipped binary.
- **RUSTSEC-2026-0347** (ECH) and **-0348** (Brotli certificate
  decompression, a 1 GiB pre-authentication allocation) need features this
  build does not enable: the enabled set is `aws-lc-rs`, `aws_lc_rs`, `std`
  and `tls12`, with no `brotli` and no ECH.
- **RUSTSEC-2026-0386** (tokio) is an unsoundness report, not a CVE: the safe
  `AsyncFd` constructors accept a raw descriptor, which can reach a
  use-after-free through descriptor reuse. `AsyncFd` is Unix-only and appears
  nowhere in this crate.
- **RUSTSEC-2026-0382** sits in certificate-path validation, which a server
  only performs when it verifies client certificates. Hamster does not offer
  client authentication. (The related RUSTSEC-2026-0383 and CVE-2026-111943,
  about distrusted roots after the eMudhra intermediate CA compromise, are
  against `webpki-roots`, which this tree does not depend on: the audit does
  not flag it, and the tests use their own CA.)

So none of the three was exploitable here as the code stands. They were
updated anyway: "not reachable today" is a property of today's code, the
versions are a one-line lockfile change, and a server whose TLS stack is
knowingly behind its advisories is not one to hand to an operator.

Examined and already clear at the pinned version:

- `aws-lc-sys` 0.45.0 — above the 0.39.0 fix for RUSTSEC-2026-0044, -0046,
  -0047 (CVE-2026-3338, `PKCS7_verify` signature bypass) and -0048
  (CVE-2026-4428, CRL scope check). These are the ones that would have
  mattered most, being the crypto provider.
- `bytes` 1.12.1 — above the 1.11.1 fix for RUSTSEC-2026-0007, an unchecked
  addition in `BytesMut::reserve` that wraps in release builds.
- `hyper` 1.11.1 — every hyper advisory on record (request smuggling,
  `Transfer-Encoding` overflow, header splitting) is against the 0.x line.
- `rustls-pki-types` 1.15.1, `http` 1.5.0, `http-body` 1.1.0, `hyper-util`
  0.1.20, `toml` 1.1.6, `winnow` 1.0.4, `serde` 1.0.229, `socket2` 0.6.5,
  `mio` 1.2.3, `libc` 0.2.189, `windows-sys` 0.61.2 — no advisory found
  against the pinned versions.

Toolchain at the time of the check: rustc and cargo 1.98.1.

**How this was checked.** First by hand against rustsec.org and OSV, by name
and pinned version, which found the three crates above; then by `cargo audit`
over the whole lockfile, which found the same three and nothing more. The
by-hand pass had admitted not examining the build-only and test-only tail
(`embed-resource`, `rcgen`, `ring`, `subtle`, `untrusted`) one by one; the
tool covers it, and that tail is clean.

The audit reads `Cargo.lock`, so it reports what a build of this tree would
use. It does not read the PHP distribution, the WinSW wrapper or anything
else an operator deploys beside the binary; those carry their own advisories
and their own update duty.

After the three updates: fmt, strict MSVC Clippy `--all-targets
--all-features -D warnings`, the default suite (313 passed), the TLS process
suite `tls_reload_process` 3/3 and `windows_control` 16/16 ignored, the MSVC
release build, and the profiling bench link gate all pass.

## The deployment set outside the Rust tree (checked 2026-10-31)

`cargo audit` reads `Cargo.lock`, so it says nothing about the two other
binaries a deployment runs. Both were checked by version against their
vendors.

### PHP: both recorded environments are behind a known-exploited RCE

| Where | Version in use | Status |
|---|---|---|
| This Windows host, `php/8.5/php.exe` and `php-cgi.exe` | **8.5.10** (NTS, VS17 x64, built 2026-08-25) | **vulnerable** |
| `doc/LINUX_VERIFICATION.md`, built from the `php-8.5.11` tag | **8.5.11** | **vulnerable** |
| `doc/FRANKENPHP_LINUX_COMPARISON.md`, both servers | 8.5.11 | same |

**PHP 8.5.12** (released 22 October 2026) is a security release fixing two
Core advisories, GHSA-w8hw-w9fx-j79w and GHSA-6wmf-4rv5-p3rp, both described
as "avoid state corruption via bailout". Secondary reporting ties them to
CVE-2026-109618 and CVE-2026-109619, describes them as unauthenticated remote
code execution, and says CISA added both to its Known Exploited
Vulnerabilities catalogue on 26 October 2026. PHP's own guidance is that no
configuration change fully mitigates them; the fix is to update.

Every version before 8.5.12 is affected, so **8.5.10 and 8.5.11 both are**.
Nothing in Hamster changes that: the PHP distribution is operator-supplied
and git-ignored, so this is an operator action, not a code change.

On **Windows the target is 8.5.12-1**, not 8.5.12. The official Windows builds
were re-rolled on 26 October 2026 for a Brotli security fix, and this
repository's `php/8.5/` ships `brotlicommon.dll` and `brotlidec.dll`, so the
bundled Brotli is present in what runs here. Verify the download against the
SHA-256 the download page lists.

One claim is left unresolved on purpose: CVE-2026-115560, remote code
execution through session upload progress, was reported after 8.5.12 and the
sources seen disagree about whether it is patched. Treat it as open until
php.net says otherwise.

What this means for the records in this repository: the Linux verification and
both FrankenPHP comparisons were measured on 8.5.11. Their **functional and
performance** results stand — they describe what Hamster did with that
runtime — but neither should be read as a statement that the environment is
patched, and the Linux re-run that `doc/AI_HANDOFF.md` already owes should use
8.5.12 or later.

### WinSW 2.11.0: no advisory against the wrapper, and an upgrade is not free

No security advisory was found against WinSW itself. One GitHub issue
(winsw/winsw#1117, September 2025) reports that 2.11.0 bundles zlib 1.2.11.1
and links it to CVE-2022-37434, a heap buffer over-read in zlib's
`inflateGetHeader`.

**That path is not reachable in this project's pinned configuration.** WinSW
uses zlib to compress rotated logs, and
`examples/winsw/HamsterWheelService.xml` uses `roll-by-size` with
`keepFiles`, with no compression setting, so nothing asks the wrapper to
deflate anything.

Two facts belong beside that, because they point in opposite directions:

- 2.11.0 was published in March 2021 and a 2.12.0 exists, so the pin is years
  behind.
- The qualified integration depends on the pin. `HamsterLifecycleExtension.cs`
  validates the exact vendor SHA-256 and assembly layout at startup and fails
  closed on a mismatch, and the whole Service qualification in
  `doc/WINDOWS_SERVICE_LIFECYCLE_GAPS.md` was run against 2.11.0 NET461. A
  WinSW bump therefore invalidates that qualification until the hash, the
  layout and the two full Service runs are redone.

So moving WinSW is a decision with a cost rather than a patch to apply, and
nothing found so far forces it. What would force it is an advisory against a
path this configuration uses, or a decision to enable log compression.

The NET461 target is not the same as an unpatched runtime: a NET461 assembly
runs on the installed .NET Framework 4.x, and 4.8 is in support and patched
through Windows Update.

### The standing duty

Neither of these is checked by any gate in this repository, because neither
binary is in it. Before a release, and on the vendors' own schedules, check:
PHP against php.net's release archive, and WinSW against its releases page and
issue tracker. `doc/PACKAGING_UPGRADE_ROLLBACK.md` lists what a deployment
contains; this is the part of that list that updates on someone else's clock.

## Linux, HTTP/2 and fuzzing (2026-12-12)

The sections above were written for Windows. This one reviews what differs on
Linux, the HTTP/2 support that became opt-in on 2026-12-12, and the first
fuzzing pass (`doc/FUZZING.md`). Measured on Ubuntu 24.04 (systemd 255 in a
privileged container for the service checks).

### Three findings, fixed

1. **An HTTP/2 client could hold a connection slot forever by granting no
   flow-control window.** Found by fuzzing. Response headers go out, no body
   byte can, nothing is written, so the socket write deadline never arms and
   the stream keeps the connection busy. A response that waits on the client
   with no progress for `write_progress_timeout` now drops the connection, as
   HTTP/1.1's write deadline does. Test:
   `an_http2_client_that_grants_no_window_is_dropped_and_frees_its_slot`.
2. **Every malformed HTTP/2 connection was logged to stderr**, the
   backpressure path *HTTP parsing policy* says the filter exists to close.
   Found by fuzzing (about 28,000 lines in one run). Peer-caused `h2` errors
   are now counted, not logged. Test:
   `a_peers_http2_protocol_error_is_not_logged`.
3. **The `.deb` installed the configuration world-readable** (0644), and the
   configuration is where a PHP pool's `env` holds database passwords and app
   keys. It is now `root:hamster-wheel` 0640; `postinst` sets the group only
   when the file is exactly as dpkg installed it. Checked by installing the
   package (`doc/LINUX_PACKAGING.md`).

A fourth fuzzing result is an upstream `debug_assert!` in `h2` 0.4.21 that a
release build does not compile; `doc/FUZZING.md` has the input and the
reasoning.

### Process supervision

Linux has no Job Object. What replaces it, and what it does not cover:

- Each PHP worker is started with `PR_SET_PDEATHSIG` = SIGKILL, armed in the
  child before `exec`, with a check that the parent did not exit in between.
  SIGKILL of the server takes a busy worker with it (test
  `sigkill_takes_a_busy_php_worker_with_the_server`; in the systemd container
  the workers were gone within 0.3 s).
- A process a worker forks is not covered by that signal. Under the packaged
  unit, `KillMode=mixed` stops the whole cgroup after the main process exits,
  so such a grandchild is reaped there; run by hand, it can outlive the
  server.
- SIGHUP without a TLS listener used to end the server (the default action);
  it is now ignored with a message, and SIGUSR1 reloads the configuration
  (`sighup_without_tls_leaves_the_server_running`).

### Privilege and the service unit

The server never asks for or drops privileges itself: it runs as whoever
starts it, root included, and nothing warns about root. The packaged unit
runs it as the system user `hamster-wheel` with only
`CAP_NET_BIND_SERVICE` (ambient and bounding), `NoNewPrivileges`,
`ProtectSystem=strict`, private `/tmp` and devices, and address families
limited to IPv4, IPv6 and Unix sockets. `systemd-analyze security` scores it
3.2 ("OK"). `MemoryDenyWriteExecute` is left off because PHP's JIT needs
writable executable memory. The container image runs as uid 10001.

### Filesystem containment

Unchanged from the section above: Linux decides on the opened descriptor via
`/proc/self/fd`, fails closed without `/proc`, and opens non-blocking so a
FIFO cannot hold a thread. The two connection fuzz targets also check that no
response ever contains a marker file placed outside the root (reachable only
by `..` or a symlink) or the source of a `.php` file in the root; 4.6 million
connections produced neither.

### Admin exposure on Linux

There is no control pipe on Linux; control is by signal, so whoever can
signal the process (its user, or root) controls it. The admin listener is
the same as on Windows: loopback in the packaged configuration. The container
image binds it to `0.0.0.0:9090` inside the container's network namespace,
which is reachable from the host only if the operator publishes the port; the
image's configuration says so, and the startup warning for a non-loopback
bind still fires.

### HTTP/2

What was reviewed: the limits in `doc/HTTP2.md` (128 streams, header list
bound, idle close, GOAWAY on shutdown, hyper's reset-flood bounds), the new
zero-progress rule, and the authority rules (`:authority` against `Host`,
certificate scope). The fuzz target reached 8,155 code edges in HTTP/2 and
the server code above it.

Not covered: a slow but moving client is not bounded, on either protocol
(`doc/RESPONSE_LIVENESS_0_6_2.md` explains why); HPACK and frame parsing are
`h2`'s, fuzzed here only through Hamster; no test runs many abusive HTTP/2
clients at once.

### Dependency audit, again

`cargo audit --deny warnings` on 2026-12-12: 1,641 advisories, 125 crates in
`Cargo.lock`, no findings. The one addition since the October audit's crate
count is the HTTP/2 stack, and `h2` now named directly (same version).

## Features added on 2026-12-13

This pass reviews what dev gained after the section above: the leveled server
log and request identifiers (PR #23), the redirect handler, per-location
headers and `redirect_cleartext` (PR #25), and, again, the prefork PHP pool,
response compression and FastCGI over a Unix socket.

### Three findings, fixed

1. **A relative redirect could send a browser to another host.** With
   `to = "/"` and `keep_path`, a request for `//evil.example/x` answered
   `Location: //evil.example/x`, which a browser follows to that host; `/\`
   behaves the same in browsers. Found by review and reproduced against a
   release build. The leading run of slashes and backslashes in a relative
   Location now collapses to one. The handler was never on `main` or in a
   release. Test: `a_relative_target_never_becomes_a_redirect_to_another_host`.
2. **A text log passed terminal escape sequences through.** Only line breaks
   were escaped, and a FastCGI or PHP worker's stderr can carry a client's
   input, so `cat server.log` could run an escape sequence in the reader's
   terminal. Control characters other than tab are now `\xNN` in text,
   including the plain output used without `[server.log]` (which keeps its line
   breaks), and DEL and C1 controls are `\u00NN` in JSON as C0 already were.
   Tests: `text_lines_cannot_carry_terminal_escapes`,
   `a_request_target_cannot_forge_a_second_record`.
3. **Log files were created world-readable.** The access log and server log
   were opened with the process umask, usually 0644, and both can hold request
   queries with tokens or a stack trace. A file Hamster creates is now 0640
   before the umask on Unix; an existing file keeps its mode, so an operator's
   choice and logrotate's `copytruncate` are unaffected. Test:
   `a_new_log_file_is_not_readable_by_other_users`.

### Checked, no finding

- Redirect targets: only `https://`, `http://` or a single `/`; `{host}` is the
  routed host name, so a request for an unconfigured host is a 404 and never a
  redirect to it. `redirect_cleartext` runs after routing on cleartext
  connections only, keeps 400, 403 and 404 answers as they were, and a
  configuration that would loop on the shared HTTPS router is refused.
- Location headers are operator configuration; framing and managed names
  (`content-length`, `transfer-encoding`, `content-encoding`, `location`,
  `vary` and others) are refused, so a header cannot break the response's
  framing or compression.
- Request identifiers: a client's value is replaced unless `trust_incoming`,
  and a trusted one must be a single visible-ASCII value of bounded length,
  so it cannot split a header or a log line. Generated ones are a per-process
  random prefix and a counter, not a secret and not documented as one.
- Prefork: each pool's socket directory is created atomically with mode 0700
  and locked; abandoned directories are removed only when owned by this user,
  unlocked and old, and are inspected without following symlinks.
- Compression: the BREACH caveat for responses that mix secrets and reflected
  input is in `doc/COMPRESSION.md`, and compression is opt-in per location.
- FastCGI over a Unix socket: the path is configuration; the script-path limit
  is unchanged and documented in `doc/FASTCGI_V1.md`.

## TLS options, the PHP body limit and WebSocket (2026-12-13, later)

This pass reviews what dev gained after the section above: the TLS options
(`min_version`, session cache and tickets, client certificates, OCSP
stapling; PR #29), `php.max_request_body` (PR #30) and WebSocket upgrades
through the proxy (PR #31). None of them was on `main` or in a release.

### One finding, fixed

1. **Plain HTTP served what client certificates were meant to guard.**
   Every host is served on every listener. With `[server.tls.client_auth]`,
   `server.listen` and `redirect_cleartext = false`, the HTTPS listener
   refused clients without a certificate while the cleartext listener
   answered the same requests with no certificate at all. Reproduced against
   a release build of `ae0e13b`: `curl https://...` failed with
   `certificate required`, `curl http://...` returned the page with 200. That
   configuration is now refused at start-up, by `--validate` and on a
   reload, naming the three ways out: `redirect_cleartext = true`, no
   `server.listen`, or `client_auth.allow_cleartext = true` when a plain
   listener is meant to stay open. Test:
   `client_certificates_beside_plain_http_need_a_redirect_or_an_explicit_opt_in`.
   The reference configuration showed exactly this combination; it now lists
   `allow_cleartext = false` with the reason.

### Checked, no finding

- Client certificates: verified by rustls' WebPKI verifier against the
  configured CAs only (not the system store), with the `clientAuth` usage
  required when a certificate states its usages. There is no optional mode,
  so no route can be reached by a client that skipped the certificate on
  the HTTPS listener. A resumed session skips verification, so with
  `client_auth` a certificate reload starts an empty cache and a new ticket
  key; a client whose CA was removed cannot resume past the change
  (`a_client_auth_reload_drops_sessions_so_a_removed_ca_cannot_resume`).
  Revocation is not checked, which `doc/TLS_OPTIONS.md` states.
- Resumption: the session cache is bounded (at most 1,048,576 entries,
  oldest evicted). The ticket key is random per process, rotated every 6
  hours, kept only in memory; 0-RTT cannot be turned on. rustls refuses to
  resume a session under a different SNI name.
- `min_version`: both values use rustls' default suites only, all AEAD with
  ephemeral key exchange; there is no CBC, RSA key transport or TLS 1.1 to
  turn on.
- OCSP: the file is operator configuration, capped at 32 KiB and checked to
  be DER; it is not parsed, so a stale or wrong response is a client-side
  failure, not a server one. The risk of a stale staple is in the docs.
- `php.max_request_body`: a declared length over the limit is a 413 before
  any byte is read; the declared length is charged to `max_body_memory`
  before reading, so a slow sender pays up front; chunked bodies are counted
  as they arrive and stop at the limit; growth is reserved before it is
  allocated; the body read has its own timeout; the limit cannot exceed
  `server.max_body_memory`.
- WebSocket: opt-in per location. A tunnel opens only after the upstream
  answers 101 naming `websocket`; the request alone never opens one, so a
  refused handshake (400, 403, 426) cannot leave a raw tunnel behind it, and
  the client's next bytes are parsed as ordinary HTTP requests that go
  through routing again. A request with a body, an HTTP/2 request or an
  `Upgrade` naming another protocol takes the ordinary path, where `Upgrade`
  is stripped and an unrequested 101 from the upstream is a 502. The opening
  request is rewritten like any other, so client-sent `X-Forwarded-*` and
  `Forwarded` are replaced. The upgrade connection is never pooled or
  retried.
- WebSocket and connection slots: a tunnel keeps its client connection, so
  it counts toward `server.max_connections` (default 1,024) until it closes.
  A client that sends one byte per `websocket_idle_timeout` (default 3,600 s)
  holds its slot that long, as any long-lived WebSocket does behind any
  proxy. Accepted and documented in `doc/REVERSE_PROXY_V1.md`; an operator
  who exposes WebSocket to untrusted clients should lower the idle timeout
  or raise `max_connections`. Shutdown closes tunnels at once.

## Hardening pass (2026-12-14)

Three standing items from the sections above were closed:

1. **WebSocket tunnel cap below `server.max_connections`.** Each proxy location
   with `websocket = true` now accepts `websocket_max_connections`
   (`1..=server.max_connections`), enforced by a per-location semaphore acquired
   before dialing the upstream and held for the tunnel's lifetime; excess
   upgrades answer `503 Service Unavailable` without starving ordinary HTTP
   connections. Test:
   `proxy::tests::websocket_max_connections_refuses_excess_tunnels_and_releases_on_close`.
2. **Advisory startup checks on Unix for root and world-readable secrets.** At
   startup on Unix, `server::run` logs a warning if `geteuid() == 0`, if any
   configured TLS private key has the world-readable bit (`o+r`), or if the
   configuration file carries `php.env` and is world-readable. Startup is not
   refused and secret values are never printed. Test:
   `server::http2_error_tests::world_readable_mode_bit_matches_unix_other_read`.
3. **Expanded fuzz fixture invariants.** `src/fuzz.rs` now includes a relative
   `redirect` location (`/old` -> `/`, `keep_path = true`) and per-location
   response headers beside `[server.request_id]` (`trust_incoming = true`), and
   asserts that no response ever emits an off-host relative `Location: //` or
   `Location: /\`. Test: `fuzz::tests::harness_exercises_redirects_headers_and_request_ids`.
4. **Windows 0.9.0 verification and PHP runtime.** Verified on Windows MSVC
   (`rustc 1.98.1`) with official **PHP 8.5.13 NTS x64** (above the 8.5.12-1
   security floor), `cargo audit --deny warnings` clean (138 crates, 1,641
   advisories), HTTP/2 enabled by default with TLS, and the tracked third-party
   binary `ssl/legacy.dll` removed from the repository.

## Containment race harness (Linux 2026-12-14, Windows 2026-12-15)

The standing item "no race harness against the containment property" is
closed for both Linux and Windows.

- **Linux (2026-12-14):** `tests/containment_race.rs` races three kinds of
  name swap (an atomically replaced symlink, a directory replaced by a
  symlink, a file replaced by a symlink) between inside and outside the root
  against eight concurrent clients, under `static_io = "inline"` and
  `"blocking_pool"`, and fails on any response carrying a byte of the outside
  file or any status other than 200 (inside bytes), 403 or 404. It also
  requires both outcomes to occur, so a run where the swaps never met a
  request does not pass. A 60-second release run per mode served 3.4 million
  requests with no escape. A mutant that validates the opened name instead of
  the opened descriptor fails it in under two seconds, as does the same
  mutant in `lookup_within` against
  `sendfile::tests::a_name_swapped_under_it_never_serves_outside_the_root`.
- **Windows (2026-12-15):** the same `tests/containment_race.rs` races three
  NTFS shapes against eight concurrent clients under both `static_io` modes:
  a directory junction retargeted atomically in place via
  `FSCTL_SET_REPARSE_POINT`, an intermediate directory junction retargeted
  atomically in place, and a real directory renamed back and forth against an
  outside junction. A 60-second release run per mode served 942,547 requests
  across 44,057 swap rounds (436,986 inline, 505,561 blocking pool) with no
  escape. The same pathname-model mutant (`canonicalize(&candidate)` instead
  of `GetFinalPathNameByHandleW`) fails `tests/containment_race.rs` in 0.10 s
  and `sendfile::tests::a_name_swapped_under_it_never_serves_outside_the_root`
  in 0.01 s by serving bytes from outside the root.

Details: `doc/STATIC_CONTAINMENT.md`.

Still not covered: other Unix targets (pathname model, not qualified) and
hard links, which no path-based containment can see.

## What this review did not do

- No penetration test and no third-party review (both Linux and Windows now
  have containment race harnesses). Fuzzing is one first pass of twenty
  minutes per target (`doc/FUZZING.md`).
- The dependency audit covers the Rust tree only, and only as pinned in
  `Cargo.lock`. Nothing checks PHP, the WinSW wrapper or the operator's own
  application dependencies.
- On Linux: no SELinux or AppArmor profile, no seccomp filter beyond what
  the unit sets, and no review of distributions other than Ubuntu 24.04.
- No check of client certificate revocation (no CRL, no OCSP for client
  certificates).

## After 1.0 (Linux, 2026-12-22)

A pass over what was added after the 2026-12-15 entries (the stream ring, the
shared body file, the bulk socket, `X-Sendfile`, prefork) and over request
parsing again, on `dev` at 881a0d7 (1.0.1).

### Checked, no finding

- **Dependency audit:** `cargo audit` and `cargo audit --deny warnings`
  clean, 161 crates in `Cargo.lock` and 133 in `fuzz/Cargo.lock`, 1,673
  advisories.
- **Request parsing**, 31 hand-made requests against a static root and one
  PHP worker: every traversal form (`..`, `%2e%2e`, `%2f`, `%5c`, `.%2e`,
  overlong UTF-8 `%c0%ae`, NUL) answered 400, 403 or 404; a symlink out of
  the root 403; two `Content-Length`s, `Transfer-Encoding: xchunked`, a
  negative length, a chunk size past 64 bits, no `Host` or two `Host`s,
  a space in a header name and HTTP/0.9 all 400; a request with both
  `Content-Length` and `Transfer-Encoding` answered once and the connection
  closed, so the request smuggled after it was never served; a 200 KB header
  and 500 headers 431, a 100 KB URI 414, a 50 MB body to PHP 413; a CRLF in
  the query reached no response header. The server answered normally after
  all of them.
- **Stream ring:** `take` refuses a chunk that is empty, larger than the
  ring, not where the ring continues, or over data still being sent, and the
  file is sealed against resizing (#88). A worker can still write into a
  chunk after announcing it; that changes only bytes of its own responses,
  which its application produced anyway.
- **Shared body file:** read with `pread` into a new buffer, capped at
  2 MiB, a short file is a protocol error.
- **`X-Sendfile`:** resolved through `lookup_within` on the opened
  descriptor, with its own swap and link tests; `tests/containment_race.rs`
  passed again in both `static_io` modes.
- **Stability:** a 45-minute soak with the proxy and `overload_linux.py`
  (`doc/SOAK.md`, 2026-12-22).

### Low, not changed

- **A file is served for its name with a trailing slash**:
  `GET /index.html/` answers the file, because empty path segments are
  dropped (`static_files::decode_segments`), as `//` is. nginx and Apache
  answer 404. It reveals nothing a request without the slash does not, but a
  cache in front that keys on the full path could store one file under many
  names. Answering 404 would change behaviour within 1.x, so it is left for
  the owner to decide.
