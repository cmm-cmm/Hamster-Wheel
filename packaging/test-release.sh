#!/usr/bin/env bash
# Checks packaging/release.sh against a throwaway repository. Publishes nothing.
set -euo pipefail

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/release.sh"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

git init -q --bare "$work/origin.git"
git init -q -b main "$work/repo"
cd "$work/repo"
git remote add origin "$work/origin.git"

release() { # version
    printf '[package]\nname = "x"\nversion = "%s"\n\n[dependencies]\ny = { version = "9.9.9" }\n' "$1" >Cargo.toml
    git add Cargo.toml
    git commit -q --allow-empty -m "$1"
    git push -q origin main
}
expect() { # name, expected, actual
    [[ "$2" == "$3" ]] || { printf 'FAILED %s\nexpected: %s\ngot:      %s\n' "$1" "$2" "$3" >&2; exit 1; }
    echo "ok: $1"
}
plan() { EVENT="$1" REF="$2" bash "$script" plan 2>/dev/null | paste -sd' '; }
refused() { # name, command...
    local name="$1"
    shift
    if "$@" >/dev/null 2>&1; then echo "FAILED $name: accepted" >&2; exit 1; fi
    echo "ok: $name"
}

release 1.0.0
expect "a new version on main is released" \
    "build=true publish=true create_tag=true tag=v1.0.0 version=1.0.0" "$(plan push refs/heads/main)"
expect "a manual run builds and publishes nothing" \
    "build=true publish=false create_tag=false tag=v1.0.0 version=1.0.0" "$(plan workflow_dispatch refs/heads/dev)"

TAG=v1.0.0 bash "$script" tag >/dev/null 2>&1
expect "the tag is on the released commit" \
    "$(git rev-parse HEAD)" "$(git --git-dir="$work/origin.git" rev-parse 'v1.0.0^{commit}')"
expect "a tagged version on main publishes nothing" \
    "build=false publish=false create_tag=false tag=v1.0.0 version=1.0.0" "$(plan push refs/heads/main)"
expect "a pushed tag is released without a second tag" \
    "build=true publish=true create_tag=false tag=v1.0.0 version=1.0.0" "$(plan push refs/tags/v1.0.0)"
refused "a tag that is there already" env TAG=v1.0.0 RUN_ATTEMPT=1 bash "$script" tag
env TAG=v1.0.0 RUN_ATTEMPT=2 bash "$script" tag >/dev/null
echo "ok: a second attempt goes on with its own tag"

release 1.0.0 # a later commit with the same version, such as a website change
expect "a later commit of a tagged version publishes nothing" \
    "build=false publish=false create_tag=false tag=v1.0.0 version=1.0.0" "$(plan push refs/heads/main)"
refused "a second attempt whose tag is on another commit" env TAG=v1.0.0 RUN_ATTEMPT=2 bash "$script" tag

release 1.1.0-rc.1
expect "a pre-release version is released" \
    "build=true publish=true create_tag=true tag=v1.1.0-rc.1 version=1.1.0-rc.1" "$(plan push refs/heads/main)"
refused "a pushed tag that is not Cargo.toml's version" env EVENT=push REF=refs/tags/v1.0.0 bash "$script" plan
refused "another branch" env EVENT=push REF=refs/heads/dev bash "$script" plan
release 'latest"; echo'
refused "a version that is not one" env EVENT=push REF=refs/heads/main bash "$script" plan
release 1.2.0
git remote set-url origin "$work/missing.git"
refused "an unreachable remote" env EVENT=push REF=refs/heads/main bash "$script" plan
