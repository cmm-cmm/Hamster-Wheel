# Linux Packaging and systemd (12/12/2026)

How Hamster Wheel is packaged and run as a service on Linux, and what was
verified. Three local builds come out of `packaging/`; none is published.
Publishing a package or an image is a separate decision (*Before publishing*).

| Artifact | Built by | For |
|---|---|---|
| `hamster-wheel-VERSION-linux-ARCH.tar.gz` | `packaging/build-tarball.sh` | any glibc distribution with glibc at least the build host's; unpack and run |
| `hamster-wheel_VERSION-1_ARCH.deb` | `packaging/build-deb.sh` | Debian and Ubuntu with systemd |
| container image | `packaging/docker/Dockerfile` | Docker and other OCI runtimes |

Both scripts take `--binary PATH` to package an existing build and otherwise
run `cargo build --release --locked`. They write to `target/package/` with a
`.sha256` beside each file.

## What each package holds

The tarball is a relocatable directory. Relative paths in its `hamster.toml`
resolve beside that file, so it runs from wherever it is unpacked:

```text
hamster-wheel-0.9.0-linux-x86_64/
  bin/hamster-wheel
  hamster.toml            static site on :8080, admin on 127.0.0.1:9090
  public/index.html
  php-worker/             the PHP worker library and adapters
  systemd/hamster-wheel.service
  doc/                    this page, CONFIGURATION, PHP_WORKER, ... and BUILD
```

```sh
tar xzf hamster-wheel-0.9.0-linux-x86_64.tar.gz
cd hamster-wheel-0.9.0-linux-x86_64
bin/hamster-wheel --config hamster.toml
```

The `.deb` installs the same files in the usual places:

| Path | |
|---|---|
| `/usr/bin/hamster-wheel` | the binary |
| `/etc/hamster-wheel/hamster.toml` | conffile: an upgrade keeps local edits; `root:hamster-wheel` mode 0640, because a PHP pool's `env` holds passwords |
| `/usr/lib/systemd/system/hamster-wheel.service` | the unit (below) |
| `/usr/share/hamster-wheel/public/` | the default page |
| `/usr/share/hamster-wheel/php-worker/` | the PHP worker library and adapters |
| `/usr/share/doc/hamster-wheel/` | documentation and `BUILD` (the `git describe` stamp) |

Its maintainer scripts:

- `postinst` creates the system user and group `hamster-wheel` (no home, no
  shell), and gives that group read access to the configuration when it is
  exactly as dpkg installed it (`root:root` 0640), so an administrator's own
  ownership or mode is kept. On an upgrade it runs `systemctl try-restart`, which restarts a
  running server onto the new binary and leaves a stopped one stopped.
- It does **not** enable or start the service. `systemctl enable --now
  hamster-wheel` does.
- `prerm` on removal stops and disables the service.
- `postrm` on purge removes `/var/log/hamster-wheel` and
  `/var/lib/hamster-wheel`. The user stays, as Debian convention has it, so its
  id is never reused for other files.
- `Depends` carries `libc6 (>= N)`, where N is the newest `GLIBC_` symbol
  version the binary imports, read with `objdump` at build time. A build on
  Ubuntu 24.04 needs 2.39.

### The PHP worker library

`packaging/php-worker-files.txt` lists the files shipped from
`fixtures/php-worker`: the protocol, the adapters (`psr15_worker.php`,
`symfony_worker.php`, `laravel_worker.php`, `laravel_fresh_worker.php`) with
their support files, and the demonstration `worker.php` with its
`bootstrap.php`. Fixtures that only exist to test failure paths are left out.
The build refuses to package if a listed file has a `require __DIR__ .
'/x.php'` whose target is not listed, because the adapter would otherwise fail
at its first request on the installed system.

The adapters read their application from the environment
(`doc/PHP_APPLICATION_COMPATIBILITY.md`). A Laravel location in the packaged
layout:

```toml
[hosts.locations.php]
executable = "/usr/bin/php"
script = "/usr/share/hamster-wheel/php-worker/laravel_worker.php"
workers = 4

[hosts.locations.php.env]
HAMSTER_LARAVEL_PATH = "/var/www/my-app"
```

`executable` must be the PHP binary, not a wrapper script.

### Reproducible builds

Both archives take every timestamp from `SOURCE_DATE_EPOCH`, or the last
commit's time when it is unset, with owner `root:root` and a sorted file list.
Two builds of the same binary gave byte-identical files (the same SHA-256 for
the tarball and for the `.deb`).

Checked again on 2026-12-13 at dev `325a27e`, with rustc 1.97.0 (2d8144b78 2026-07-07) on Ubuntu 24.04
x86_64 (FACT):

- `cargo build --release --locked` into `target/` and again into an empty
  `CARGO_TARGET_DIR` gave the same binary, SHA-256 `267e5024...08010b9`,
  13,621,248 bytes.
- `build-tarball.sh` and `build-deb.sh` run twice on that binary gave the same
  tarball (`ddc97997...a8981fb`) and the same `.deb` (`c524466f...a7535295`).

What that does and does not show (INFERENCE): the build is reproducible on one
machine, from one checkout path, with one toolchain. A build from another path
or another user's cargo registry embeds different source paths in panic
messages and debug sections; `--remap-path-prefix` would be needed for that,
and it was not tried.

## The systemd unit

`packaging/linux/hamster-wheel.service`. The settings that matter:

| Setting | Why |
|---|---|
| `Type=notify`, `NotifyAccess=main` | Hamster sends `READY=1` once every listener is bound and every PHP worker pool has started (`src/sd_notify.rs`), so `systemctl start` returns when the server serves and a pool that cannot boot fails the start. Only the main process may notify; workers never see `NOTIFY_SOCKET` |
| `#WatchdogSec=30` (commented) | when enabled, Hamster pings at half the interval and systemd restarts a server whose runtime stopped scheduling work |
| `User=hamster-wheel` | the server and its PHP workers run unprivileged |
| `ExecStartPre=... --validate` | a configuration that does not compile fails the start, with its error in the journal |
| `ExecReload=/bin/kill -USR1 $MAINPID` | `systemctl reload` publishes an edited configuration (`doc/CONFIG_RELOAD_0_8.md`) |
| `KillMode=mixed` | `systemctl stop` sends SIGTERM to Hamster only (measured below) |
| `TimeoutStopSec=90` | the drain's budget before SIGKILL |
| `Restart=on-failure` | a crash or SIGKILL restarts the server |
| `FileDescriptorStoreMax=8` | the listening sockets stay open across a restart or a crash ("Restarts without refused connections" below) |
| `AmbientCapabilities=CAP_NET_BIND_SERVICE` | ports 80 and 443 without root; the only capability kept |
| `LogsDirectory=`, `StateDirectory=` | `/var/log/hamster-wheel` and `/var/lib/hamster-wheel`, owned by the service user, for an access log or application state |
| `ProtectSystem=strict`, `ProtectHome=`, `PrivateTmp=`, `NoNewPrivileges=`, ... | the rest of the file system is read-only to the service |

SIGHUP is not wired to `systemctl reload`, so that one command does one
thing. To reload certificate files:

```sh
systemctl kill --signal=SIGHUP --kill-whom=main hamster-wheel
```

`MemoryDenyWriteExecute` is left off on purpose: PHP's OPcache JIT maps memory
that is both writable and executable, and the PHP workers run inside the unit.
`systemd-analyze security` rates the unit 3.2, "OK".

**Why `KillMode=mixed`.** With systemd's default, `control-group`, SIGTERM
reaches the PHP workers at the same moment as Hamster, and PHP's default
SIGTERM action ends the worker in the middle of the request the drain is
trying to finish. Measured in the environment below, with a 5 s request in
flight when `systemctl stop` ran:

| `KillMode` | The in-flight request |
|---|---|
| `control-group` (default) | **502** after 1.0 s |
| `mixed` (shipped) | **200** after 5.0 s; the unit then stopped, and no PHP process was left |

## Containers

```sh
docker build -f packaging/docker/Dockerfile -t hamster-wheel \
    --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" .
docker run --init -p 8080:8080 hamster-wheel
```

- **Build.** The binary is built in `rust:1-slim-bookworm` and runs in
  `debian:bookworm-slim`, so it runs with the glibc it was linked against.
  `.dockerignore` keeps `target/`, `php/`, `www/`, `ssl/` and `.git` out of
  the build context. The build stamp therefore comes from the
  `HAMSTER_BUILD_STAMP` build argument (`build.rs` reads it); without it, the
  binary reports `unknown`.
- **User.** It runs as `hamster-wheel`, uid 10001.
- **Signals.** `docker stop` sends SIGTERM, which drains. Docker's default
  grace is 10 s, so give `docker stop -t` more if requests can run longer.
  Hamster also handles SIGTERM correctly as PID 1. `--init` is still
  recommended, so that any grandchild a PHP application forks is reaped.
- **Admin port.** The baked configuration puts the admin listener on
  `0.0.0.0:9090` inside the container. It is not `EXPOSE`d. Publishing it
  makes `/metrics` reachable unauthenticated, and Hamster prints a warning
  saying so at startup.
- **Size.** The image is 128 MB on disk.

The image carries no PHP. To run PHP workers, copy Hamster into an official
PHP image. This recipe was built and run (below):

```dockerfile
FROM hamster-wheel AS hamster
FROM php:8.4-cli-bookworm
COPY --from=hamster /usr/bin/hamster-wheel /usr/bin/hamster-wheel
COPY --from=hamster /usr/share/hamster-wheel /usr/share/hamster-wheel
COPY hamster.toml /etc/hamster-wheel/hamster.toml   # executable = "/usr/local/bin/php"
USER www-data
EXPOSE 8080
ENTRYPOINT ["/usr/bin/hamster-wheel"]
CMD ["--config", "/etc/hamster-wheel/hamster.toml"]
```

Workers on an official PHP image run without OPcache until
`HAMSTER_PHP_OPCACHE`, `opcache` or a `php.ini` turns it on (`doc/PHP_SIZING.md`,
*OPcache and JIT*).

A binary built on bookworm runs on newer Debian too. A binary built on Ubuntu
24.04, like the tarball from this host, does not run on bookworm: its glibc
2.36 lacks the `GLIBC_2.38` and `GLIBC_2.39` symbols, and that was checked.

## Process supervision fixes made for this

- **PHP workers die with the server.** Before this change, a `kill -9` of
  Hamster left its PHP workers running. An idle worker exited at its next
  read of stdin, but a busy one finished its request first. On Linux each
  worker is now started with `PR_SET_PDEATHSIG` = SIGKILL, armed in the child
  before `exec`. If Hamster has already exited by then, the worker exits
  instead of running orphaned. This is the Linux counterpart of the Windows
  Job Object.
  - The regression test, `sigkill_takes_a_busy_php_worker_with_the_server`
    (ignored: needs PHP), holds one worker in a 20 s request and `kill -9`s
    the server.
  - Without the change it fails: "workers [27921, 27922] outlived the killed
    server". With the change, both workers are gone within 5 s.
  - Under systemd the control group would clean up anyway. The change matters
    for `docker run` without `--init`, a terminal, and any other supervisor.
  - Caveat: the kernel ties the signal to the thread that spawned the worker,
    not the process. Workers are spawned from async code on Tokio's worker
    threads, which live as long as the runtime. Spawning one from a
    `spawn_blocking` thread, which can retire while the server lives, would
    kill that worker early. `src/php_worker.rs` says so where the signal is
    armed.
  - Setting a pre-exec hook makes the standard library start workers with
    `fork` and `exec` instead of `posix_spawn`. Workers start only at pool
    start and on respawn, and the measured readiness (about 11 ms per worker
    in the systemd run below) includes PHP's own start. The spawn cost alone
    was not measured.
- **SIGHUP no longer stops a server without TLS.** SIGHUP's handler was
  installed only when a TLS listener had certificates to reload. Without TLS,
  the signal's default action ended the process at once, with no drain. Under
  systemd that counts as a clean exit, which `Restart=on-failure` does not
  restart.
  - Operators and log rotation scripts send SIGHUP expecting a reload. Off
    Windows it is now always handled. Without TLS it logs `SIGHUP ignored: no
    TLS listener has certificates to reload (SIGUSR1 reloads the
    configuration)`.
  - The regression test is `sighup_without_tls_leaves_the_server_running`.
    It fails on the previous code.
  - Windows is unchanged: Ctrl+Break is still handled only where TLS is
    configured. That was not tested at runtime on Windows.

## Verified

Environment: an `ubuntu:24.04` container (Ubuntu 24.04.5, systemd 255) running
systemd as PID 1, with `--privileged` on the 4-vCPU host in
`doc/LINUX_VERIFICATION.md`. PHP was Ubuntu's `php-cli` 8.3. Everything below
used the `.deb` built from this tree.

- **Install.** `dpkg -i` created the user (uid 997) and left the service
  disabled and inactive. `systemd-analyze verify` on the installed unit was
  clean.
- **Running.** `enable --now`: the main process and both PHP workers ran as
  `hamster-wheel`. The default page answered 200 and `/ready` answered
  `ready`. A `php_worker` location with `/usr/bin/php` served requests under
  the hardening settings.
- **Reload.** `systemctl reload` published generation 2.
- **SIGHUP.** Without TLS, the service stayed active and logged the "ignored"
  line.
- **Stop.** With a 5 s request in flight, the request got 200 and the unit
  stopped. `control-group` gave 502 (table above).
- **Kill.** `systemctl kill --signal=SIGKILL --kill-whom=main`: the workers
  were gone within 0.3 s. systemd restarted the unit (`NRestarts=1`) with two
  new workers, and they served.
- **Upgrade.** Reinstalling over a running service restarted it onto the new
  binary (new main PID) and kept an edited `/etc/hamster-wheel/hamster.toml`.
- **Configuration permissions (12/12/2026, phase 5).** After `dpkg -i` the
  file was `root:hamster-wheel` 0640: `nobody` was refused reading it, the
  service user read it, and the service started, served 200 and reloaded to
  generation 2. After an administrator changed it to `root:root` 0600, a
  reinstall left it at 0600. The upgrade path that replaces an unmodified
  copy was not run separately; postinst treats it like a first install.
- **Remove and purge.** `dpkg -r` stopped and disabled the service, left no
  PHP process and kept the configuration. `dpkg -P` removed `/etc`, the log
  directory and the state directory, and kept the user.
- **Tarball.** It unpacked and served 200 on `ubuntu:24.04`. On
  `debian:bookworm-slim` it failed on the glibc symbols, as described under
  Containers.
- **Docker.**
  - The image built. Its configuration validated, it served 200 as uid 10001,
    and `docker stop` exited 0 after a drain, both with and without `--init`.
  - The PHP recipe above, on `php:8.4-cli-bookworm` (PHP 8.4.28): with a 4 s
    request in flight, `docker stop -t 30` let it answer 200 before exiting 0.
  - Two notes on how the image was built here. Docker Hub was rate-limited, so
    the same `rust:1-slim-bookworm` and `php:8.4-cli-bookworm` images came
    from the `mirror.gcr.io` mirror. This host's network goes through an
    intercepting proxy, so the build stage ran from a copy of the context with
    the proxy's CA added; that copy is not in the repository.

## systemd notifications (14/12/2026)

Hamster speaks `sd_notify` on Linux; the idea came from RoadRunner's
`internal/sdnotify` (`doc/research/ROADRUNNER_COMPARISON_20261214.md`).

| Message | When |
|---|---|
| `READY=1`, `MAINPID`, `STATUS=Serving configuration generation N` | every listener bound, every worker pool started, the admin listener answering |
| `RELOADING=1`, `MONOTONIC_USEC` | a SIGUSR1 configuration reload starts |
| `READY=1`, `STATUS` | the reload is over, published or refused; `STATUS` says which generation serves |
| `STOPPING=1` | the graceful drain starts |
| `WATCHDOG=1` | every `WATCHDOG_USEC / 2` when systemd sets `WATCHDOG_USEC` for this process |

`NOTIFY_SOCKET` may be a path or an abstract name (`@name`). Without it,
and on every other platform, nothing is sent. A failed send is logged once
and never stops the server. `NOTIFY_SOCKET`, `WATCHDOG_USEC` and
`WATCHDOG_PID` are removed from every PHP worker's environment, even when
a pool's `env` names them.

The unit keeps `ExecReload=/bin/kill -USR1 $MAINPID` and `Type=notify`
rather than `Type=notify-reload`, which needs systemd 253 and Debian 12 has
252. On systemd 253 or later, a drop-in with `Type=notify-reload` and
`ReloadSignal=SIGUSR1` (and no `ExecReload`) makes `systemctl reload` wait
until the reload is over; Hamster already sends what that mode needs. That
combination was not run.

Verified in the same kind of container as below (`ubuntu:24.04`, systemd
255, PHP 8.3.6 CLI), with the `.deb` built from this tree and a two-worker
pool whose script sleeps 3 s before READY. The `Type=exec` rows used the
previous unit through a drop-in:

| Check | `Type=exec` (before) | `Type=notify` (now) |
|---|---|---|
| `systemctl start` with the 3 s pool | returned 0 after 0.06 s; `/php/hello` right after: no answer | returned 0 after 3.07 s; `/php/hello` right after: 200 |
| `systemctl start` with a pool whose script exits 3 at boot | returned 0 | returned 1, `Result=exit-code`, the worker's stderr in the journal |
| `StatusText` after start, after `systemctl reload` | empty | `Serving configuration generation 1`, then `2` |
| `NOTIFY_SOCKET` in the workers' `/proc/PID/environ` | | absent from both |
| `WatchdogSec=2` drop-in, 5 s running | | active, `NRestarts=0` |
| main process frozen with SIGSTOP | | `Watchdog timeout (limit 2s)!`, restarted (`NRestarts=1`), new workers served 200 |

`tests/sd_notify.rs` plays systemd's part in `cargo test`: it binds the
socket (a path and an abstract name), starts the binary and checks
`READY=1` with `MAINPID`, a watchdog ping, `RELOADING=1` with
`MONOTONIC_USEC` and `READY=1` for generation 2 on SIGUSR1, `STOPPING=1` on
SIGTERM and a clean exit. With the `READY=1` call removed, it fails.

## Restarts without refused connections (23/12/2026)

A restart used to close the listening sockets with the old process. Until the
new one had booted its PHP workers and bound them again, a second or more for
a Laravel pool, every new connection was refused. Now the sockets outlive the
process:

1. After binding, Hamster sends systemd a duplicate of each TCP listener
   (`FDSTORE=1`, `FDNAME=hamster-listener`, `src/listen_fds.rs`).
2. While no process accepts, the kernel completes new connections and queues
   them on that socket, 1,024 of them.
3. systemd passes the socket to the next process (`LISTEN_FDS`), which takes
   it over by its address instead of binding, and answers what waited.

It works for `systemctl restart`, a package upgrade (`try-restart`) and a
crash or SIGKILL that `Restart=on-failure` recovers from. It needs only
`FileDescriptorStoreMax=` in the unit, which the package sets. An installation
with its own copy of the unit adds that line and runs `systemctl daemon-reload`,
then restarts twice: the first restart starts the process that stores.

What to know:

- `systemctl stop` empties the store, so a stopped service refuses connections
  as before. So does one that systemd gave up on.
- A restart first drains the old process. A download or an event stream that
  is still running holds the restart up, for `TimeoutStopSec` at most, and new
  clients wait as long. Before, they were refused for that time.
- When `server.listen` or `server.tls.listen` changed, the old socket is closed
  and the new address bound.
- HTTP/3 (UDP) and the admin listener are not kept. Browsers fall back to
  HTTP/2 while HTTP/3 does not answer.
- Sockets from a systemd `.socket` unit are adopted the same way when their
  address is the configured one.
- Docker has no such store. There, start the new container beside the old one
  behind a proxy, as with any other server.

Verified in a privileged `ubuntu:24.04` container (systemd 255) with the `.deb`
built from this tree and a two-worker pool that takes 1 s to boot. A client
opened 100 new connections a second for 6 s, each with one request, and the
event came after 2 s; three runs of each, the unit differing only in
`FileDescriptorStoreMax`:

| Event | `FileDescriptorStoreMax=0`, as before | `FileDescriptorStoreMax=8` |
|---|---|---|
| `systemctl restart` | 102-104 of 580 refused | none refused, longest answer 1.1 s |
| SIGKILL of the main process, `RestartSec=1` | 213-221 of 580 refused | none refused, longest answer 2.1-2.2 s |

Also checked there: moving `server.listen` from `0.0.0.0:8080` to
`127.0.0.1:8080` closed the old socket and served the new one; after
`systemctl stop` the store was empty and a client was refused. The `LISTEN_*`
variables are removed from every PHP worker's environment (unit test).

`tests/sd_notify.rs` plays systemd's part in `cargo test`: it receives the
socket, kills the server, connects a client while none runs, passes the socket
to a second server and checks that the client is answered.

## Not verified

- Distributions other than Ubuntu 24.04 and Debian bookworm, including
  RPM-based ones (there is no RPM), aarch64 and musl.
- systemd on a real host or VM. Above, it ran in a privileged container.
- A `.deb` built on an older distribution for older glibc. Building inside
  `debian:bookworm` would give `libc6 (>= 2.36)`; it was not done.
- `apt` dependency resolution for the `.deb`. It was installed with `dpkg -i`
  where every dependency was already present.
- Lintian. The `copyright` file covers Hamster Wheel's own code and
  `THIRD_PARTY_LICENSES.md` ships beside it for the statically linked Rust
  crates.

## Before publishing

None of these packages has been published, and these decisions come first:

- **A license.** Decided: MIT (`LICENSE`). The `.deb` installs
  `/usr/share/doc/hamster-wheel/copyright` and `LICENSE`, the tarball
  `doc/LICENSE`, and the image labels itself MIT. The licenses of the
  statically linked Rust crates are in `THIRD_PARTY_LICENSES.md`, which all
  three carry next to `LICENSE`. It is generated by
  `python3 packaging/third-party-licenses.py`; run that after any change to
  `Cargo.lock`, because the packaging scripts and the Dockerfile refuse a
  stale list.
- **A maintainer.** Decided on 2026-12-14: `KonexForge <contact@konexforge.com>`
  (overridable with `DEB_MAINTAINER`), `Homepage: https://konexforge.com`, and
  matching OCI labels on the container image.
- **Where to publish, and signing.** An apt repository, GitHub release assets
  and a container registry each need a key or a credential.
- **Which glibc to build against.** That decides the oldest distribution the
  binary supports.
