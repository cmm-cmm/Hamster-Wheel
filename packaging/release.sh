#!/usr/bin/env bash
# The release workflow's decisions (.github/workflows/release.yml), kept here so
# that packaging/test-release.sh can check them without publishing anything.
#
#   release.sh plan   prints build=, publish=, create_tag=, tag= and version=
#   release.sh tag    creates TAG on HEAD at origin
#
# plan reads EVENT (github.event_name) and REF (github.ref):
#   push to main       publish Cargo.toml's version when it has no v<version> tag
#                      yet, otherwise do nothing
#   push of a v* tag   publish it; it has to name Cargo.toml's version
#   workflow_dispatch  build every package, publish nothing
# tag reads TAG and RUN_ATTEMPT (github.run_attempt).
set -euo pipefail

fail() {
    echo "release.sh: $*" >&2
    exit 1
}

# The commit a tag names at origin, or nothing when origin has no such tag. A
# failing ls-remote ends the script: an unreachable remote is not a missing tag.
remote_tag_commit() {
    local refs
    refs="$(git ls-remote origin "refs/tags/$1" "refs/tags/$1^{}")" || fail "cannot read the tags at origin"
    # An annotated tag is listed twice; the ^{} line, the commit, comes last.
    awk 'END { print $1 }' <<<"$refs"
}

plan() {
    local version tag build=true publish=false create_tag=false
    version="$(awk '/^\[/ { package = ($0 == "[package]") } package && /^version *=/ { gsub(/[" ]|version *=/, ""); print; exit }' Cargo.toml)"
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || fail "no usable version in Cargo.toml: '$version'"
    tag="v$version"

    case "$EVENT:$REF" in
        workflow_dispatch:*) ;;
        push:refs/tags/v*)
            [[ "$REF" == "refs/tags/$tag" ]] || fail "tag ${REF#refs/tags/} does not match version $version in Cargo.toml"
            publish=true
            ;;
        push:refs/heads/main)
            local existing
            existing="$(remote_tag_commit "$tag")"
            if [[ -n "$existing" ]]; then
                echo "$tag exists already, at $existing: nothing to release" >&2
                build=false
            else
                publish=true
                create_tag=true
            fi
            ;;
        *) fail "no release rule for $EVENT on $REF" ;;
    esac
    printf '%s\n' "build=$build" "publish=$publish" "create_tag=$create_tag" "tag=$tag" "version=$version"
}

create_tag() {
    local head existing
    head="$(git rev-parse HEAD)"
    existing="$(remote_tag_commit "$TAG")"
    if [[ -n "$existing" ]]; then
        # Only an earlier attempt of this run may have made it; a tag someone
        # else pushed meanwhile has a run of its own, which publishes.
        [[ "$existing" == "$head" && "${RUN_ATTEMPT:-1}" -gt 1 ]] || fail "$TAG exists already, at $existing"
        echo "$TAG is there from an earlier attempt"
        return
    fi
    git -c user.name="github-actions[bot]" \
        -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
        tag -f -a "$TAG" -m "Hamster Wheel $TAG" "$head"
    git push origin "refs/tags/$TAG"
}

case "${1:-}" in
    plan) plan ;;
    tag) create_tag ;;
    *) fail "usage: release.sh plan|tag" ;;
esac
