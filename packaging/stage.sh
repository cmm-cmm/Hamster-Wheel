#!/usr/bin/env bash
# Shared by build-tarball.sh and build-deb.sh: checks the PHP file list and
# copies the files every Linux package carries. Sourced, not run.

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

package_version() {
    sed -n 's/^version = "\(.*\)"$/\1/p' "$repo_root/Cargo.toml" | head -n 1
}

source_date_epoch() {
    if [[ -n "${SOURCE_DATE_EPOCH:-}" ]]; then
        echo "$SOURCE_DATE_EPOCH"
    else
        git -C "$repo_root" log -1 --format=%ct
    fi
}

php_worker_files() {
    grep -v '^#' "$repo_root/packaging/php-worker-files.txt" | grep -v '^$'
}

# Every `require __DIR__ . '/x.php'` in a shipped file must be shipped too,
# or the adapter fails at its first request on the installed system.
check_php_worker_closure() {
    local listed missing=0 file dependency
    listed=$(php_worker_files)
    for file in $listed; do
        [[ -f "$repo_root/fixtures/php-worker/$file" ]] || {
            echo "packaging: $file is listed but fixtures/php-worker/$file does not exist" >&2
            missing=1
            continue
        }
        for dependency in $(grep -oE "__DIR__ \. '/[A-Za-z0-9_]+\.php'" "$repo_root/fixtures/php-worker/$file" \
            | sed "s#__DIR__ . '/##; s#'##"); do
            grep -qx "$dependency" <<<"$listed" || {
                echo "packaging: $file requires $dependency, which php-worker-files.txt does not list" >&2
                missing=1
            }
        done
    done
    return "$missing"
}

# stage_common BINARY DEST_BIN DEST_PHP DEST_DOC
stage_common() {
    local binary=$1 dest_bin=$2 dest_php=$3 dest_doc=$4 file
    check_php_worker_closure
    install -D -m 0755 "$binary" "$dest_bin/hamster-wheel"
    mkdir -p "$dest_php" "$dest_doc"
    for file in $(php_worker_files); do
        install -m 0644 "$repo_root/fixtures/php-worker/$file" "$dest_php/$file"
    done
    for file in LINUX_PACKAGING.md CONFIGURATION.md CONFIG_RELOAD_0_8.md PHP_WORKER.md \
        PHP_APPLICATION_COMPATIBILITY.md LARAVEL_WORKER_0_4.md TLS_V1.md HTTP2.md \
        OBSERVABILITY_0_8.md ACCESS_LOG_0_8.md PACKAGING_UPGRADE_ROLLBACK.md \
        SERVER_LOG.md DEPLOYMENT.md COMPRESSION.md FASTCGI_V1.md BUILDING.md hamster.reference.toml; do
        install -m 0644 "$repo_root/doc/$file" "$dest_doc/$file"
    done
    install -m 0644 "$repo_root/LICENSE" "$dest_doc/LICENSE"
    git -C "$repo_root" describe --always --dirty --abbrev=12 >"$dest_doc/BUILD"
}

# The binary: a path given by the caller, or a fresh `cargo build --release`.
resolve_binary() {
    if [[ -n "${1:-}" ]]; then
        echo "$1"
    else
        (cd "$repo_root" && cargo build --release --locked >&2)
        echo "$repo_root/target/release/hamster-wheel"
    fi
}
