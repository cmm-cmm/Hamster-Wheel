# Packaging, Upgrade and Rollback

Status: this is the 0.9 scope item "cross-platform packaging, upgrade/rollback
instructions and compatibility matrices", written from what was measured on a
Windows host and from `doc/LINUX_VERIFICATION.md` for Linux. There is no
installer, no package and no signing, and this document does not pretend
otherwise: it describes deploying a build, replacing it, and going back.

Every fact below was checked on this tree unless it is marked otherwise.

## What a deployment is

A deployment is a directory. For a static-only server it is three files:

```text
hamster-wheel.exe
hamster.toml
public/index.html
```

That was run: the release binary validated and served from a directory
containing exactly those files. What a configuration adds to the set:

| Configuration | Also needs deploying |
|---|---|
| `handler = "php_worker"` | the PHP distribution and the worker script named by `executable` and `script` (`fixtures/php-worker/worker.php`, or an application's own adapter) |
| `handler = "fastcgi"` | nothing of Hamster's; the operator starts and supervises `php-cgi` separately (`doc/FASTCGI_V1.md`) |
| `handler = "proxy"` | nothing; the upstream is someone else's process |
| `[server.tls]` | the certificate and key files |
| `[server.access_log]` with `path` | a writable directory for the file and its archives |
| A Windows Service through WinSW | the wrapper executable, its XML, and the compiled companion extension (`doc/WINDOWS_SERVICE_LIFECYCLE_GAPS.md`) |

Relative paths in a configuration resolve beside that configuration file, so a
deployment directory moves as a unit.

## The runtime the binary needs

The release binary imports, as linked by this tree on
`x86_64-pc-windows-msvc`:

```text
ADVAPI32  BCRYPTPRIMITIVES  DBGHELP  KERNEL32  NTDLL  WS2_32
API-MS-WIN-CORE-SYNCH-L1-2-0
API-MS-WIN-CRT-*  (eleven of them)
VCRUNTIME140.DLL
```

Everything there ships with Windows **except `VCRUNTIME140.dll`**, which comes
from the Visual C++ redistributable. A deployment therefore needs that
redistributable installed, or the DLL staged beside the executable.

A static CRT removes the dependency. Built with
`RUSTFLAGS=-Ctarget-feature=+crt-static`, the same tree imports only
`ADVAPI32`, `API-MS-WIN-CORE-SYNCH-L1-2-0`, `BCRYPTPRIMITIVES`, `DBGHELP`,
`KERNEL32`, `NTDLL` and `WS2_32` — no `VCRUNTIME140`, no `api-ms-win-crt-*` —
costs 208 KB (7,171,584 against 6,963,200 bytes), and validates and runs. That
is a measured option, not a recommendation this document can make on its own:
every benchmark in `doc/BENCHMARKS.md` was taken with the dynamic CRT, so
switching the shipped build is a performance-relevant change that needs its own
A/B before it is used for comparisons.

On Linux, `doc/LINUX_VERIFICATION.md` records a release build against glibc on
Ubuntu 24.04 with PHP built from source. musl and aarch64 are **NOT VERIFIED**.

## Identifying what is deployed

The executable says what it is, and the same answer is available from a
running server. Windows file properties:

```text
FileVersion       0.8.0
ProductVersion    0.8.0 (v0.3.1-51-g3c438fe29cec-dirty)
ProductName       Hamster Wheel
OriginalFilename  hamster-wheel.exe
FileDescription   HTTP server with static files, routing, configuration, ...
```

`build.rs` generates the resource script from Cargo's version and `git
describe --tags --always --dirty --abbrev=12` at build time, so the version follows
the package and the stamp follows the tree — including a `-dirty` suffix when
the build came from uncommitted work, which is exactly what a deployed
artifact should admit. A source tree without git still builds and stamps
`unknown`.

The same pair is reported where an operator looks, and nowhere a client does:

```text
hamster-wheel.exe --config ... --validate   version=0.8.0 build=v0.3.1-51-g...
hamster-wheel.exe --config ... --control status   version=0.8.0 build=v0.3.1-51-g...
/metrics    hamster_build_info{version="0.8.0",build="v0.3.1-51-g..."} 1
the log     {"kind":"lifecycle","event":"started",...,"version":"0.8.0","build":"v0.3.1-51-g..."}
```

The `Server:` header deliberately carries the version only. A version number
is all a client needs; the commit identifies the build to whoever can already
see the machine.

`tests/build_identity.rs` reads the resource back out of the built binary and
requires `FILEVERSION` to match the package version, the strings to be
present, and `--validate` to report the same build the resource does. Losing
the resource again fails the suite rather than a deployment.

The version number was `0.8.0` when this was written: the 0.8 scope in
`doc/ROADMAP_0_5_TO_1_0.md` was met on Windows, and 0.9 was in progress. On
2026-12-12 the owner chose `0.9.0` for the version `main` receives; it is
one line in `Cargo.toml`.

## Upgrading

The sequence below was run end to end on Windows with two builds.

```powershell
# 1. Stage the new build beside the running one. The running image cannot be
#    overwritten - "Device or resource busy" - but it can be renamed.
Move-Item .\hamster-wheel.exe .\hamster-wheel.exe.old
Copy-Item <new>\hamster-wheel.exe .\hamster-wheel.exe

# 2. Check the live configuration with the NEW binary, before anything stops.
.\hamster-wheel.exe --config .\hamster.toml --validate

# 3. Stop the running server gracefully and start the new one.
.\hamster-wheel.exe --config .\hamster.toml --control stop
.\hamster-wheel.exe --config .\hamster.toml

# 4. Confirm what is serving.
.\hamster-wheel.exe --config .\hamster.toml --control status
Invoke-WebRequest http://127.0.0.1:9090/ready    # if [server.admin] is configured
```

Three facts make that order the right one:

- the running image is locked against overwriting but not against renaming, so
  the old process keeps serving from the renamed file while the new binary is
  already in place;
- `--validate` compiles the file exactly as a start would and starts nothing,
  so a configuration the new build would reject is found while the old build is
  still serving (`doc/CONFIG_RELOAD_0_8.md`);
- the only downtime is between the stop completing and the new process binding.

Under a Windows Service, steps 1 and 2 are the same and the stop and start are
the Service's (`doc/WINDOWS_OPERATIONS.md`). On Linux there is no control
endpoint: stop with SIGINT or SIGTERM, both of which drain.

Argument order matters: `--config PATH` comes first, so
`--validate --config hamster.toml` is a usage error rather than a validation.

## Rolling back

```powershell
.\hamster-wheel.exe --config .\hamster.toml --control stop
Move-Item -Force .\hamster-wheel.exe.old .\hamster-wheel.exe
.\hamster-wheel.exe --config .\hamster.toml --validate
.\hamster-wheel.exe --config .\hamster.toml
```

Keep the previous binary until the new one has served real traffic; that is the
whole rollback plan, and it is why step 1 of the upgrade renames rather than
deletes.

**Roll the configuration back with the same care as the binary.** A
configuration rollback that only touches routing, static roots or the
per-connection timeouts can be published into a running server with
`--control reload` (SIGUSR1 off Windows), and it becomes the **next**
generation: generation numbers only increase, so "rolled back to the previous
configuration" appears in `status`, `/metrics` and the access log as a new
generation, not a lower one. A rollback that touches a listener, TLS, the
control endpoint, the admin listener, the access log, a PHP pool, a proxy
upstream or a FastCGI endpoint is refused by name and needs a restart; the
refusal list is in `doc/CONFIG_RELOAD_0_8.md`.

Rolling back **across** a binary change is a restart either way, so validate
the old configuration with the old binary before starting it.

## Compatibility

From 1.0.0 (owner decision of 2026-12-21, gate 8 of
`doc/RELEASE_1_0_READINESS.md`) each surface below is in one of two classes:

- **Stable**: within 1.x, an existing valid use keeps working, with the same
  meaning. New optional keys, fields, metrics or commands may be added.
  Removing or changing something needs 2.0. A deprecation may only warn,
  through `--validate` and the log, for at least one minor release.
- **Unstable**: may change in any 1.x minor release. The release notes say
  what changed.

| Surface | Class | What exactly is covered | Why |
|---|---|---|---|
| Configuration file schema | **Stable** | Every key in `doc/hamster.reference.toml` and `doc/CONFIGURATION.md` (listed with its type in `doc/stable_1_0/config_keys.txt`): its name, type, default and meaning. Unknown keys stay an error. | Operators write it, and a 1.x upgrade must not need a config rewrite. `deny_unknown_fields` already turns any break into a startup or `--validate` error rather than a silent change. |
| Command line | **Stable** | `--config`, `--validate`, `--control <command>`, `--version` and `--help`, plus the exit codes `0` (ok) and `1` (error) | Service units and scripts call it. |
| Control commands | **Stable** names and outcomes: `ping`, `status`, `stop`, `reload`, `reload-certificates`, and `reload-workers` (added in 1.1.0). The text of `status` is **Unstable**. | Automation acts on success or failure, not on the wording. |
| Admin HTTP endpoints | **Stable**: `GET`/`HEAD` `/health`, `/ready` (200 or 503) and `/metrics` | Load balancers and Prometheus scrape them. |
| Metric names and labels | **Stable** for the names and label keys listed in `doc/stable_1_0/metrics.txt`; new metrics may be added | Dashboards and alerts break silently when a name changes. |
| Access-log and lifecycle-log records | **Stable** for `kind`, `event` and the fields present at 1.0. New fields and new events may be added; consumers must tolerate them, as this document says. | Log shippers parse them. |
| Response headers Hamster adds | **Stable** for the request-id header (default `x-request-id`) and its trust rule when configured. `Server:` carries the version only; its exact text is **Unstable**. | Applications and proxies read the request id. |
| Environment given to PHP workers (`HAMSTER_*`) | **Stable** for the variables an adapter reads, except the Linux descriptors `HAMSTER_BODY_FD`, `HAMSTER_BULK_FD`, `HAMSTER_RING_FD` and `HAMSTER_RING_BYTES`, which belong to the worker protocol below | Adapters outside this repository may read them. |
| `X-Sendfile` from a PHP worker | **Stable**: header name, the root rule, `404` for a missing or denied file and `500` for a value outside the root (`doc/PHP_WORKER.md`, "X-Sendfile") | Applications emit it. |
| PHP worker wire protocol (frames, `PROTOCOL_VERSION`, currently 3) | **Unstable**, with a strict version check | Only the PHP adapter code shipped in the same build speaks it, and the one-build rule covers it. Freezing it would block the performance work it keeps getting (two frame changes on 2026-12-14 alone). |
| PHP adapter API (`fixtures/php-worker/*.php`, the Laravel adapter) | **Stable** at the application boundary: what an application or `bootstrap.php` calls and returns. **Unstable** inside it. | Applications are written against it. |
| FastCGI parameters sent to PHP | **Stable** for the CGI/1.1 and FastCGI-defined parameters (`doc/FASTCGI_V1.md`) | They are a standard, and applications read them. |
| Benchmark and profiling scripts, `profiling` feature, `*_profile.rs` | **Unstable**, not part of the product | Measurement code. |
| Rust library API (`lib.rs`) | **Unstable**; the crate is a binary with a test-facing library | No external crate consumes it. |

Two tests hold the line: `config::tests::the_keys_kept_for_1_x_are_still_accepted_with_their_types`
checks every key of `doc/stable_1_0/config_keys.txt` against the reference
file the server accepts, and `metrics::tests::the_metrics_kept_for_1_x_are_still_rendered`
checks every name and label key of `doc/stable_1_0/metrics.txt`. The admin
paths are covered by the tests in `src/admin.rs`.

One rule still applies to every surface, stable or not:

> The server, the control client and the PHP worker script must come from one
> build. Deploy them together and upgrade them together.

That is not a style preference. Each of these was observed between this tree
and the oldest build that has a control endpoint:

| Surface | What a mismatch does |
|---|---|
| Control protocol | A newer client reading an older server's `status` fails with "control endpoint closed before a complete answer", because answers were not framed with a terminating blank line in the older build. `stop` happens to work, because its answer always carried the blank line |
| Control protocol | An older client against this server times out after about 5 s on **every** command — and the command still ran. A `stop` issued that way stops the server while the client reports failure, so a script that retries on failure would act on a false negative |
| Control commands | A command the server does not know is answered `ERR unknown_command` with the list it does know, so a newer client asking an older server to `reload` is refused cleanly rather than misunderstood |
| Configuration schema | Unknown keys are rejected (`deny_unknown_fields`), so a configuration written for a newer build fails to compile on an older one, and a key an older build required and a newer one removed fails the other way. Both fail at startup or at `--validate`, never silently |
| PHP worker protocol | Strict version check (v3) with no fallback: a worker script from a mismatched build fails startup before the listener binds (`doc/APPLICATION_REQUEST_METADATA.md`) |
| Access log and metrics | Record kinds, event names and metric names are stable from 1.0 (table above). A consumer should key on `kind` and `event` and tolerate new fields |

The upgrade sequence above is built around that rule: the new binary is used
for `--validate`, the **old** server is stopped with a client from its own
build where one is still available, and only the new client is used afterwards.

## Releasing

`.github/workflows/release.yml` releases a version when it reaches `main`; nobody
has to push a tag. `packaging/release.sh` holds the rules and
`packaging/test-release.sh`, which CI runs, checks them.

1. On `dev`: set the version in `Cargo.toml`, run `cargo metadata` (updates
   `Cargo.lock`) and `python3 packaging/third-party-licenses.py`, give
   `CHANGELOG.md` its section, and name the version in the install guides and
   `packaging/docker/README.md`.
2. Merge `dev` into `main`. **This publishes.** The run builds the Windows ZIP,
   the tarball, the `.deb` and the image, checks that the image reports the new
   version, and waits for CI to pass on the same commit. Only then does it make
   the tag `v<version>`, push the image to GHCR and Docker Hub (`latest` too,
   except for a pre-release such as `1.2.0-rc.1`) and create the GitHub Release.
3. When the release files exist, set `RELEASE` in `website/build.py`, run it and
   merge to `main`, which deploys the website. Its version is tagged by then, so
   that merge publishes no release. Docker Hub's overview page is pasted by hand
   from `packaging/docker/README.md`.

| Event | Result |
| --- | --- |
| Push to `main`, version without a tag | Released, as above |
| Push to `main`, version already tagged | Nothing |
| Push of a `v*` tag | Released, without a second tag or the wait for CI; the tag must be `Cargo.toml`'s version |
| Manual run (`workflow_dispatch`) | Every package and the image are built, nothing is published |

Until the step "Create the tag" nothing is public. When a later step fails, use
"Re-run failed jobs", which goes on with the tag it made; never move or delete a
published tag.

## Not covered

- No installer and no MSI on Windows, and no code signing on either platform.
  **NOT VERIFIED**: anything about signed binaries or SmartScreen. Windows now
  has a reproducible-layout ZIP packager (`packaging/build-windows-zip.ps1`,
  using `+crt-static` after the 2026-12-14 parity A/B in `doc/BENCHMARKS.md`),
  Linux has a tarball, a `.deb` and a container image (`doc/LINUX_PACKAGING.md`),
  and `.github/workflows/release.yml` builds and publishes all of them ("Releasing").
- No automated upgrade: the sequences here are manual and were run by hand.
- No side-by-side running of two versions against one listener, and no handoff
  of established connections between processes. An upgrade has a gap, except
  under systemd with the packaged unit: there new connections wait for the new
  process instead of being refused (`doc/LINUX_PACKAGING.md`, "Restarts without
  refused connections").
- Linux: the systemd unit, the service user and the `.deb` were verified on
  Ubuntu 24.04 under systemd in a container; other distributions, RPM and a
  real host are **NOT VERIFIED** (`doc/LINUX_PACKAGING.md`). The `.deb`'s own
  upgrade path is `dpkg -i` of the new package, which keeps an edited
  `/etc/hamster-wheel/hamster.toml` and restarts a running service; rolling
  back is `dpkg -i` of the previous package.
- aarch64 and musl, on either platform.
