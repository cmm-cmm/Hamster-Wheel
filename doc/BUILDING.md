# Building Hamster Wheel

How to build Hamster Wheel from source on Windows, on Linux and as a Docker
image, run the result, and check that it works. Each section ends with what
was run to check these steps and when.

For running a build in production (configuration, logs, health checks,
reloads, upgrades) see [DEPLOYMENT.md](DEPLOYMENT.md); for packages and
systemd see [LINUX_PACKAGING.md](LINUX_PACKAGING.md); for Windows services see
[WINDOWS_OPERATIONS.md](WINDOWS_OPERATIONS.md).

## What every build needs

- **Rust**, stable, from <https://rustup.rs>. The crate uses edition 2024.
  These steps were checked with Rust 1.97.0 and 1.100.1 on Linux; the last
  Windows builds used 1.98.1. No minimum version is pinned.
- **A C compiler.** TLS comes from `aws-lc-rs`, whose `aws-lc-sys` crate
  compiles C. On Linux that is `gcc` or `clang`; on Windows it is MSVC. CMake
  is not needed, and on Windows x86-64 NASM is not needed either: the build
  uses the prebuilt assembly objects `aws-lc-sys` ships.
- **Git**, optional. `build.rs` stamps the binary with
  `git describe --always --dirty --abbrev=12`, which `--validate` prints as
  `build=`. Without `.git`, set `HAMSTER_BUILD_STAMP` or the binary reports
  `unknown`.
- **PHP**, only to run PHP. Hamster builds and serves static files, proxies
  and FastCGI without it. The worker library it runs is
  `fixtures/php-worker/` (the files in `packaging/php-worker-files.txt`).

Always build with `--locked`, so the build uses `Cargo.lock` as committed.

## Windows

### Requirements

1. **Visual Studio 2022 Build Tools** (or Visual Studio 2022) with the
   *Desktop development with C++* workload. It brings the MSVC compiler and
   the **Windows SDK**. The SDK's resource compiler is required: `build.rs`
   embeds the icon and version information into `hamster-wheel.exe`, and the
   build fails rather than ship an executable without them.
2. **Rust** with the default `x86_64-pc-windows-msvc` toolchain:

   ```powershell
   winget install Rustlang.Rustup
   rustup default stable-x86_64-pc-windows-msvc
   ```

3. **Git for Windows**, for the clone and the build stamp.

Open a new terminal after installing, so `cargo` and the MSVC tools are on
`PATH`. The *Developer PowerShell for VS 2022* has the SDK tools on `PATH`
already; a plain PowerShell also works, because the build looks them up.

### Build

```powershell
git clone https://github.com/cmm-cmm/Hamster-Wheel.git
cd Hamster-Wheel
git checkout dev
cargo build --release --locked
```

The executable is `target\release\hamster-wheel.exe`.

### Run and check

The checked-in `hamster.toml` expects PHP at `php\8.5\php.exe`. For a first
run without PHP, save this as `C:\hamster\hamster.toml` and put an
`index.html` in `C:\hamster\public\` (relative paths resolve beside the
configuration file):

```toml
[server]
listen = "127.0.0.1:8080"

[server.admin]
listen = "127.0.0.1:9090"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "public"
```

```powershell
.\target\release\hamster-wheel.exe --config C:\hamster\hamster.toml --validate
.\target\release\hamster-wheel.exe --config C:\hamster\hamster.toml
```

`--validate` prints `configuration=ok`, the version and the build stamp, and
exits 0 without binding anything. In a second terminal:

```powershell
curl.exe -i http://127.0.0.1:8080/
curl.exe http://127.0.0.1:9090/ready
```

The page answers `200` and `/ready` answers `ready`. Ctrl+C drains and stops
the server. A server with no console (a service, a scheduled task) is stopped
through the control endpoint; see *The control endpoint* in
[WINDOWS_OPERATIONS.md](WINDOWS_OPERATIONS.md).

### PHP on Windows

Use a PHP **NTS** x64 build from windows.php.net. Point a `php_worker`
location at it and at the worker library in the source tree:

```toml
[[hosts.locations]]
path = "/php"
handler = "php_worker"

[hosts.locations.php]
executable = "C:/php/php.exe"
script = "C:/src/Hamster-Wheel/fixtures/php-worker/worker.php"
workers = 4
```

Laravel, Symfony and PSR-15 applications use the adapters in the same
folder; see [PHP_WORKER.md](PHP_WORKER.md) and
[LARAVEL_WORKER_0_4.md](LARAVEL_WORKER_0_4.md).

### A folder to copy to a server

There is no Windows installer or zip script. To move a build to another
machine, copy:

```powershell
$out = "C:\hamster"
New-Item -ItemType Directory -Force "$out\php-worker" | Out-Null
Copy-Item target\release\hamster-wheel.exe $out
Get-Content packaging\php-worker-files.txt |
    Where-Object { $_ -and -not $_.StartsWith('#') } |
    ForEach-Object { Copy-Item "fixtures\php-worker\$_" "$out\php-worker\" }
Copy-Item LICENSE, THIRD_PARTY_LICENSES.md $out
```

then write `C:\hamster\hamster.toml` as above, with `script` pointing at
`C:/hamster/php-worker/worker.php` (or the adapter you use). The executable
needs no Rust or Visual Studio on the target. Rust links the Visual C++
runtime dynamically by default, so install the *Microsoft Visual C++
Redistributable (x64)* on a machine that has no Visual Studio.

### Checked (2026-12-14, Windows MSVC)

- Windows `x86_64-pc-windows-msvc`, Rust 1.98.1, PHP 8.5.13 NTS x64:
  `cargo build --release --target x86_64-pc-windows-msvc --locked` succeeded,
  `--config hamster.toml --validate` exited 0 with `configuration=ok` and
  `version=0.9.0`, and the full Windows gate passed (`fmt`, both Clippy runs,
  all 9 profiling benches linked, `cargo audit --deny warnings`, 437 default
  tests, and the Windows/PHP ignored suites recorded in
  [RELEASE_CRITERIA.md](RELEASE_CRITERIA.md)).
- The same `cargo build --release` on Windows produced the measured builds in
  [BENCHMARKS.md](BENCHMARKS.md) up to November 2026, and the service runs in
  [WINDOWS_OPERATIONS.md](WINDOWS_OPERATIONS.md) were made with such builds.
- `prebuilt-nasm` is on for `aws-lc-sys` in this tree's dependency graph
  (`cargo tree -e features -i aws-lc-sys --target x86_64-pc-windows-msvc`),
  which is why NASM is not listed.

## Linux

### Requirements

Debian or Ubuntu:

```sh
sudo apt-get install -y build-essential git curl pkg-config
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
```

Fedora, RHEL and similar: `sudo dnf install -y gcc gcc-c++ make git` and the
same `rustup` line. Packaging the `.deb` also needs `dpkg-deb` and `objdump`
(`binutils`), which Debian and Ubuntu have.

### Build

```sh
git clone https://github.com/cmm-cmm/Hamster-Wheel.git
cd Hamster-Wheel
git checkout dev
cargo build --release --locked
```

The binary is `target/release/hamster-wheel`. It links only glibc (`libc`,
`libm`) and `libgcc_s` dynamically, so it runs on distributions whose glibc is at least
the build host's. A binary built on Ubuntu 24.04 (glibc 2.39) does not run on
Debian 12 (glibc 2.36); build on the oldest distribution you deploy to, or
use the container recipe below.

### Packages

```sh
packaging/build-tarball.sh   # target/package/hamster-wheel-VERSION-linux-ARCH.tar.gz
packaging/build-deb.sh       # target/package/hamster-wheel_VERSION-1_ARCH.deb
```

Both build the release binary unless given `--binary PATH`, and write a
`.sha256` beside each file. The tarball runs from wherever it is unpacked:

```sh
tar xzf target/package/hamster-wheel-0.9.0-linux-x86_64.tar.gz
cd hamster-wheel-0.9.0-linux-x86_64
./bin/hamster-wheel --config hamster.toml --validate
./bin/hamster-wheel --config hamster.toml
```

The `.deb` installs `/usr/bin/hamster-wheel`, `/etc/hamster-wheel/hamster.toml`
and a systemd unit that is installed but not enabled:

```sh
sudo dpkg -i target/package/hamster-wheel_0.9.0-1_amd64.deb
sudo systemctl enable --now hamster-wheel
```

Its `Depends: libc6 (>= ...)` is read from the binary, so it follows the build
host's glibc too.

### A `.deb` for Debian 12 from any Linux host with Docker

Build the binary in a Debian 12 container and package it on the host:

```sh
docker run --rm -v "$PWD":/src -w /src \
    -e CARGO_TARGET_DIR=/src/target/bookworm \
    -e HAMSTER_BUILD_STAMP="$(git describe --always --dirty --abbrev=12)" \
    rust:1-slim-bookworm cargo build --release --locked
packaging/build-deb.sh --binary target/bookworm/release/hamster-wheel
```

The package then depends on `libc6 (>= 2.34)`, the newest glibc symbol the
bookworm build imports, so it installs on Debian 12 and Ubuntu 22.04 and
later. The container runs as root, so
`target/bookworm` is owned by root afterwards.

### Run and check

`packaging/linux/hamster.toml` uses the installed paths under
`/usr/share/hamster-wheel`, so from a source tree use the tarball above, or
the minimal configuration from the Windows section saved as
`~/hamster/hamster.toml` with an `index.html` in `~/hamster/public/`:

```sh
./target/release/hamster-wheel --config ~/hamster/hamster.toml --validate
./target/release/hamster-wheel --config ~/hamster/hamster.toml
curl -i http://127.0.0.1:8080/
curl http://127.0.0.1:9090/ready
curl -s http://127.0.0.1:9090/metrics | head
```

`SIGTERM` (or Ctrl+C) drains and stops; `SIGUSR1` reloads the configuration,
`SIGHUP` reloads certificates ([DEPLOYMENT.md](DEPLOYMENT.md)).

For PHP, install `php-cli` and point `executable` at `/usr/bin/php`.

### Tests

```sh
cargo test --locked
```

The signal and server-log tests run `kill`, so a minimal image needs
`procps`. The PHP suites are ignored by default and need PHP: see
[AGENTS.md](../AGENTS.md) for the full gate list.

### Checked (2026-12-13, `dev` at `7e22066` plus this branch)

- Ubuntu 24.04 host, Rust 1.97.0: `cargo build --release --locked`,
  `build-tarball.sh` and `build-deb.sh` succeeded, and the minimal
  configuration validated and served 200 with `ready` on `/ready`. The unpacked tarball
  validated, answered 200 on `/`, `ready` on `/ready`, served `/metrics` and
  stopped cleanly on `SIGTERM`. The `.deb` installed with `dpkg -i` in an
  `ubuntu:24.04` container, created the `hamster-wheel` user, left the
  configuration `root:hamster-wheel` 0640, and its configuration validated.
- `rust:1-slim-bookworm` (Rust 1.100.1): the release build above
  succeeded, `cargo fmt --check` and both Clippy runs with `-D warnings`
  passed after the two fixes in this branch, and `cargo test` passed except
  the six tests that run `kill`, which that image does not have. The binary
  from that build packaged with `build-deb.sh --binary` into a `.deb` that
  depends on `libc6 (>= 2.34)`.

## Docker

### Build

From the repository root:

```sh
docker build -f packaging/docker/Dockerfile -t hamster-wheel \
    --build-arg HAMSTER_BUILD_STAMP="$(git describe --always --dirty --abbrev=12)" .
```

On Windows, in PowerShell:

```powershell
docker build -f packaging/docker/Dockerfile -t hamster-wheel `
    --build-arg HAMSTER_BUILD_STAMP="$(git describe --always --dirty --abbrev=12)" .
```

The build stage is `rust:1-slim-bookworm`, the runtime stage
`debian:bookworm-slim`. `.dockerignore` keeps `target/`, `php/`, `www/`,
`ssl/` and `.git` out of the context, which is why the stamp is a build
argument.

### Run and check

```sh
docker run --rm hamster-wheel --config /etc/hamster-wheel/hamster.toml --validate
docker run -d --init --name hamster -p 8080:8080 hamster-wheel
curl -i http://127.0.0.1:8080/
docker stop -t 30 hamster && docker rm hamster
```

It runs as `hamster-wheel` (uid 10001). The admin listener is on port 9090
inside the container and is not published; publish it with `-p` only on a
trusted network, since `/metrics` has no authentication. To use your own
configuration and site:

```sh
docker run -d --init -p 8080:8080 \
    -v "$PWD/hamster.toml":/etc/hamster-wheel/hamster.toml:ro \
    -v "$PWD/public":/srv/public:ro \
    hamster-wheel
```

with `root = "/srv/public"` and `listen = "0.0.0.0:8080"` in that
configuration: a listener on `127.0.0.1` inside the container is not
reachable through `-p`.

The image has no PHP. *Containers* in
[LINUX_PACKAGING.md](LINUX_PACKAGING.md) has a tested recipe that copies
Hamster into `php:8.4-cli-bookworm`.

### Checked (2026-12-13, `dev` at `7e22066`)

- Docker 29.10.1: the image built in 1 minute 40 seconds and is 133 MB. It
  validated its configuration with `build=7e220664aa1e`, answered 200 on `/`
  as uid 10001 with `--init`, and `docker stop -t 30` exited 0 after
  `HTTP listeners drained`. With the two `-v` mounts above and a
  configuration listening on `0.0.0.0:8080`, it served the mounted page.
- This host reaches the internet through an intercepting proxy, so the build
  ran from a copy of the context with that proxy's CA added, and the base
  images came from the `mirror.gcr.io` mirror of Docker Hub. Neither change
  is in the repository; on an ordinary network the commands above are used
  as written.
