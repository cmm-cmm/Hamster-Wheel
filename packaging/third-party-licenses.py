#!/usr/bin/env python3
"""Writes THIRD_PARTY_LICENSES.md: the Rust crates the hamster-wheel binary
links on any platform, with the license text each one ships.

    python3 packaging/third-party-licenses.py          # rewrite the file
    python3 packaging/third-party-licenses.py --check  # fail if Cargo.lock moved on

Run it after any change to Cargo.lock. The packaging scripts and the
Dockerfile refuse to package a file whose recorded Cargo.lock hash is stale.
It reads `cargo metadata`, so the crate sources must be downloaded (any
`cargo build` or `cargo fetch` does that).
"""

import hashlib
import json
import os
import subprocess
import sys
from collections import OrderedDict

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUTPUT = os.path.join(REPO, "THIRD_PARTY_LICENSES.md")
HASH_PREFIX = "Cargo.lock sha256 (line endings normalised): "
LICENSE_PREFIXES = ("LICEN", "COPYING", "NOTICE", "UNLICENSE")

# Crates that publish no license file of their own. Each maps to a crate from
# the same repository and copyright holder whose file covers it.
SAME_REPOSITORY_LICENSE = {
    # Both are github.com/dropbox/rust-alloc-no-stdlib, BSD-3-Clause.
    "alloc-stdlib": "alloc-no-stdlib",
}

# Crates that carry their license grant and copyright in a file whose name
# does not start with one of LICENSE_PREFIXES.
OWN_LICENSE_FILE = {
    # r-efi (UEFI only, through getrandom 0.4 from quinn-proto): its AUTHORS
    # file holds the copyright lines and the MIT, Apache-2.0 and LGPL grants.
    "r-efi": "AUTHORS",
}


def lock_hash():
    with open(os.path.join(REPO, "Cargo.lock"), "rb") as f:
        return hashlib.sha256(f.read().replace(b"\r", b"")).hexdigest()


def recorded_hash():
    try:
        with open(OUTPUT, encoding="utf-8") as f:
            for line in f:
                if line.startswith(HASH_PREFIX):
                    return line[len(HASH_PREFIX):].strip()
    except FileNotFoundError:
        return None
    return None


def linked_packages(metadata):
    """The root package's dependencies reached through normal edges only:
    build-script and dev dependencies never end up in the binary."""
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    seen, stack = set(), [root]
    while stack:
        current = stack.pop()
        if current in seen:
            continue
        seen.add(current)
        for dependency in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                stack.append(dependency["pkg"])
    seen.discard(root)
    return packages, sorted(
        (packages[i] for i in seen), key=lambda p: (p["name"], p["version"])
    )


def license_files(package):
    directory = os.path.dirname(package["manifest_path"])
    names = sorted(
        name
        for name in os.listdir(directory)
        if name.upper().startswith(LICENSE_PREFIXES)
        and os.path.isfile(os.path.join(directory, name))
    )
    return [(name, os.path.join(directory, name)) for name in names]


def render(packages_by_id, linked):
    by_name = {}
    for package in packages_by_id.values():
        by_name.setdefault(package["name"], package)

    texts = OrderedDict()  # text -> [(crate label, file name)]
    rows = []
    for package in linked:
        label = f'{package["name"]} {package["version"]}'
        files = license_files(package)
        note = ""
        if not files and package["name"] in OWN_LICENSE_FILE:
            name = OWN_LICENSE_FILE[package["name"]]
            path = os.path.join(os.path.dirname(package["manifest_path"]), name)
            if os.path.isfile(path):
                files = [(name, path)]
        if not files and package["name"] in SAME_REPOSITORY_LICENSE:
            source = by_name[SAME_REPOSITORY_LICENSE[package["name"]]]
            files = license_files(source)
            note = f' (text from {source["name"]}, same repository)'
        if not files:
            sys.exit(f"third-party-licenses: {label} ships no license file; "
                     "add it to SAME_REPOSITORY_LICENSE or include its text by hand")
        for name, path in files:
            with open(path, encoding="utf-8", errors="replace") as f:
                text = f.read().replace("\r\n", "\n").strip("\n")
            texts.setdefault(text, []).append((label, name + note))
        rows.append((package["name"], package["version"],
                     package.get("license") or "see text",
                     package.get("repository") or ""))

    out = [
        "# Third-party licenses",
        "",
        "Hamster Wheel is MIT licensed (see `LICENSE`). The binary also contains",
        "the Rust crates below, on one platform or another. Each is listed with its",
        "license as its own manifest declares it, and the license texts the crates",
        "ship follow the table, each text once with the crates that carry it.",
        "",
        "Generated by `packaging/third-party-licenses.py`; do not edit by hand.",
        "",
        HASH_PREFIX + lock_hash(),
        "",
        f"## Crates ({len(rows)})",
        "",
        "| Crate | Version | License | Source |",
        "| --- | --- | --- | --- |",
    ]
    for name, version, license_, repository in rows:
        out.append(f"| {name} | {version} | {license_.replace('|', '/')} | {repository} |")
    out += ["", f"## License texts ({len(texts)})", ""]
    for number, (text, users) in enumerate(texts.items(), 1):
        out.append(f"### Text {number}")
        out.append("")
        out.append("Shipped by: " + ", ".join(f"{label} (`{name}`)" for label, name in users))
        out.append("")
        fence = "````" if "```" in text else "```"
        out += [fence + "text", text, fence, ""]
    return "\n".join(out)


def main():
    if "--check" in sys.argv[1:]:
        if recorded_hash() != lock_hash():
            sys.exit("THIRD_PARTY_LICENSES.md is out of date with Cargo.lock; "
                     "run python3 packaging/third-party-licenses.py")
        return
    metadata = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=REPO, check=True, capture_output=True, text=True).stdout)
    packages, linked = linked_packages(metadata)
    with open(OUTPUT, "w", encoding="utf-8", newline="\n") as f:
        f.write(render(packages, linked))
    print(f"wrote {OUTPUT}: {len(linked)} crates")


if __name__ == "__main__":
    main()
