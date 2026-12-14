#!/usr/bin/env bash
# Builds a Debian/Ubuntu package with dpkg-deb. It installs
#   /usr/bin/hamster-wheel
#   /etc/hamster-wheel/hamster.toml                  (conffile)
#   /usr/lib/systemd/system/hamster-wheel.service
#   /usr/share/hamster-wheel/{public,php-worker}/
#   /usr/share/doc/hamster-wheel/
# and creates the system user hamster-wheel. It does not enable or start the
# service; `systemctl enable --now hamster-wheel` does.
#
# Usage: packaging/build-deb.sh [--binary PATH] [--out DIR] [--revision N]
# Environment: DEB_MAINTAINER overrides the default Maintainer field.
# This is a local build; publishing a package is a separate decision
# (doc/LINUX_PACKAGING.md, "Before publishing").
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/stage.sh"

binary= out="$repo_root/target/package" revision=1
while [[ $# -gt 0 ]]; do
    case $1 in
        --binary) binary=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --revision) revision=$2; shift 2 ;;
        *) echo "usage: $0 [--binary PATH] [--out DIR] [--revision N]" >&2; exit 2 ;;
    esac
done

binary=$(resolve_binary "$binary")
version="$(package_version)-$revision"
arch=$(dpkg --print-architecture)
maintainer=${DEB_MAINTAINER:-"KonexForge <contact@konexforge.com>"}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/root"

stage_common "$binary" "$root/usr/bin" "$root/usr/share/hamster-wheel/php-worker" \
    "$root/usr/share/doc/hamster-wheel"
install -D -m 0644 "$repo_root/packaging/linux/public/index.html" \
    "$root/usr/share/hamster-wheel/public/index.html"
# Debian's machine-readable copyright file, with the license text from LICENSE.
{
    printf 'Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n'
    printf 'Upstream-Name: hamster-wheel\n\n'
    printf 'Files: *\nCopyright: 2026 The Hamster Wheel authors\nLicense: MIT\n'
    sed -n '/^Permission is hereby granted/,$p' "$repo_root/LICENSE" \
        | sed -e 's/^$/./' -e 's/^/ /'
} >"$root/usr/share/doc/hamster-wheel/copyright"
chmod 0644 "$root/usr/share/doc/hamster-wheel/copyright"
# 0640: the configuration is where a PHP pool's `env` (database passwords, app
# keys) is written. postinst gives the service's group read access.
install -D -m 0640 "$repo_root/packaging/linux/hamster.toml" "$root/etc/hamster-wheel/hamster.toml"
install -D -m 0644 "$repo_root/packaging/linux/hamster-wheel.service" \
    "$root/usr/lib/systemd/system/hamster-wheel.service"

# The newest glibc symbol version the binary imports is the lowest libc6 that
# can load it; a build on Ubuntu 24.04 needs 2.39.
glibc=$(objdump -T "$root/usr/bin/hamster-wheel" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' \
    | sed 's/GLIBC_//' | sort -Vu | tail -n 1)
installed_size=$(du -sk "$root" | cut -f1)

mkdir -p "$root/DEBIAN"
cat >"$root/DEBIAN/control" <<CONTROL
Package: hamster-wheel
Version: $version
Architecture: $arch
Maintainer: $maintainer
Homepage: https://konexforge.com
Installed-Size: $installed_size
Depends: libc6 (>= $glibc), libgcc-s1, passwd
Recommends: php-cli
Section: httpd
Priority: optional
Description: HTTP server with static files and persistent PHP workers
 Hamster Wheel serves static files, reverse-proxies, speaks FastCGI and keeps
 persistent PHP worker pools (plain PHP, PSR-15, Symfony, Laravel Octane).
 The service is installed but not enabled.
CONTROL
echo /etc/hamster-wheel/hamster.toml >"$root/DEBIAN/conffiles"

cat >"$root/DEBIAN/postinst" <<'SCRIPT'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    if ! getent group hamster-wheel >/dev/null; then
        groupadd --system hamster-wheel
    fi
    if ! getent passwd hamster-wheel >/dev/null; then
        useradd --system --gid hamster-wheel --home-dir /nonexistent --no-create-home \
            --shell /usr/sbin/nologin --comment "Hamster Wheel" hamster-wheel
    fi
    # dpkg installs the configuration root:root 0640, on first install and
    # when an upgrade replaces an unmodified copy. Only that exact state is
    # changed, so an administrator's own ownership or mode is left alone.
    config=/etc/hamster-wheel/hamster.toml
    if [ -f "$config" ] && [ "$(stat -c %U:%G:%a "$config")" = root:root:640 ]; then
        chgrp hamster-wheel "$config"
    fi
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload || true
        # An upgrade restarts a running server onto the new binary; the unit
        # validates the configuration first. A stopped server stays stopped.
        if [ -n "$2" ]; then
            systemctl try-restart hamster-wheel.service || true
        fi
    fi
fi
SCRIPT
cat >"$root/DEBIAN/prerm" <<'SCRIPT'
#!/bin/sh
set -e
if [ "$1" = remove ] && [ -d /run/systemd/system ]; then
    systemctl stop hamster-wheel.service || true
    systemctl disable hamster-wheel.service || true
fi
SCRIPT
cat >"$root/DEBIAN/postrm" <<'SCRIPT'
#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi
# Purge removes the logs and state the unit created. The system user stays,
# as Debian convention has it, so its id is never reused for other files.
if [ "$1" = purge ]; then
    rm -rf /var/log/hamster-wheel /var/lib/hamster-wheel
fi
SCRIPT
chmod 0755 "$root/DEBIAN/postinst" "$root/DEBIAN/prerm" "$root/DEBIAN/postrm"

mkdir -p "$out"
epoch=$(source_date_epoch)
find "$root" -exec touch -h -d "@$epoch" {} +
deb="$out/hamster-wheel_${version}_${arch}.deb"
SOURCE_DATE_EPOCH=$epoch dpkg-deb --root-owner-group -Zxz --build "$root" "$deb" >/dev/null
(cd "$out" && sha256sum "$(basename "$deb")" >"$(basename "$deb").sha256")
echo "$deb"
