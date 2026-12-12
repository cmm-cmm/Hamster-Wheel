#!/usr/bin/env bash
# Builds a relocatable Linux tarball:
#   hamster-wheel-VERSION-linux-ARCH/
#     bin/hamster-wheel   hamster.toml   public/   php-worker/
#     systemd/hamster-wheel.service   doc/
# Relative paths in hamster.toml resolve beside it, so the directory runs
# from wherever it is unpacked:  bin/hamster-wheel --config hamster.toml
#
# Usage: packaging/build-tarball.sh [--binary PATH] [--out DIR]
# Without --binary it runs `cargo build --release --locked`.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/stage.sh"

binary= out="$repo_root/target/package"
while [[ $# -gt 0 ]]; do
    case $1 in
        --binary) binary=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        *) echo "usage: $0 [--binary PATH] [--out DIR]" >&2; exit 2 ;;
    esac
done

binary=$(resolve_binary "$binary")
version=$(package_version)
arch=$(uname -m)
name="hamster-wheel-$version-linux-$arch"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/$name"

stage_common "$binary" "$root/bin" "$root/php-worker" "$root/doc"
install -D -m 0644 "$repo_root/packaging/linux/public/index.html" "$root/public/index.html"
install -D -m 0644 "$repo_root/packaging/linux/hamster-wheel.service" "$root/systemd/hamster-wheel.service"
# The packaged configuration with its absolute /usr/share paths made relative
# to the unpacked directory.
sed -e 's#/usr/share/hamster-wheel/##g' \
    -e 's#/etc/hamster-wheel/hamster.toml#hamster.toml#g' \
    -e 's#^\(\# Example configuration installed by the Linux\) packages.#\1 tarball.#' \
    "$repo_root/packaging/linux/hamster.toml" >"$root/hamster.toml"

mkdir -p "$out"
epoch=$(source_date_epoch)
tar --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
    -C "$work" -cf - "$name" | gzip -n -9 >"$out/$name.tar.gz"
(cd "$out" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$out/$name.tar.gz"
