#!/usr/bin/env python3
"""Runs h2spec, the HTTP/2 conformance suite, against a Hamster Wheel binary.

    python3 tests/h2spec.py target/debug/hamster-wheel [php/8.5/php]

Needs Docker and openssl, on Linux. Two sites are tested over TLS in strict
mode: a static file, and a PHP worker when a PHP is given. The run fails on
any failed case that ANSWERED below does not list.
"""

import json
import pathlib
import socket
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET

# h2spec 2.6.0, by digest so the suite cannot change under us.
IMAGE = "summerwind/h2spec@sha256:5f4a65c30cae8569558ced048b4bfe0dcf01a221e36767ae504ccd8348a7aeb0"
TOTAL = 147

# Cases that expect only a reset of the stream. Hamster also answers it (a
# server may, RFC 9113 section 8.1.1), or had answered before the offending
# frame came, so which of these fail differs from run to run.
ANSWERED = {
    ("http2/5.1", "closed: Sends a DATA frame after sending RST_STREAM frame"),
    ("http2/5.1", "closed: Sends a HEADERS frame after sending RST_STREAM frame"),
    ("http2/6.9.1", "Sends multiple WINDOW_UPDATE frames increasing the flow control window to above 2^31-1 on a stream"),
    ("http2/8.1", "Sends a second HEADERS frame without the END_STREAM flag"),
    ("http2/8.1.2.1", "Sends a HEADERS frame that contains a pseudo-header field as trailers"),
    ("http2/8.1.2.6", 'Sends a HEADERS frame with the "content-length" header field which does not equal the DATA frame payload length'),
    ("http2/8.1.2.6", 'Sends a HEADERS frame with the "content-length" header field which does not equal the sum of the multiple DATA frames payload length'),
}


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait_for(port, server):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if server.poll() is not None:
            break
        try:
            socket.create_connection(("127.0.0.1", port), 1).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def failures(report):
    """The number of cases run, and those that failed as (section, name, why)."""
    cases, failed = 0, []
    for case in ET.parse(report).iter("testcase"):
        cases += 1
        problem = case.find("failure")
        if problem is None:
            problem = case.find("error")
        if problem is not None:
            failed.append((case.get("package"), case.get("classname"), problem.text or ""))
    return cases, failed


def run(binary, name, location, scratch):
    port = free_port()
    config = scratch / f"{name}.toml"
    config.write_text(
        f"""[server.tls]
listen = "127.0.0.1:{port}"
[[server.tls.certificates]]
cert = {json.dumps(str(scratch / "cert.pem"))}
key = {json.dumps(str(scratch / "key.pem"))}
names = ["localhost"]
default = true
[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]
[[hosts.locations]]
path = "/"
{location}
"""
    )
    report = scratch / f"{name}.xml"
    log = scratch / f"{name}.log"
    with log.open("w") as output:
        server = subprocess.Popen([binary, "--config", config], stdout=output, stderr=output)
    try:
        if not wait_for(port, server):
            raise SystemExit(f"the server did not start:\n{log.read_text()}")
        done = subprocess.run(
            ["docker", "run", "--rm", "--network", "host", "-v", f"{scratch}:/report", IMAGE,
             "-h", "127.0.0.1", "-p", str(port), "-t", "-k", "--strict", "-j", f"/report/{report.name}"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=300,
        )
        if not report.exists():
            raise SystemExit(f"h2spec wrote no report:\n{done.stdout}")
        alive = server.poll() is None
    finally:
        server.terminate()
        server.wait(30)
    cases, failed = failures(report)
    new = [case for case in failed if case[:2] not in ANSWERED]
    print(f"{name}: {cases} cases, {len(failed) - len(new)} answered instead of reset, {len(new)} failed")
    for section, title, why in new:
        print(f"  {section}: {title}\n    {why.strip()}")
    if cases != TOTAL:
        print(f"  expected {TOTAL} cases")
    if not alive:
        print("  the server stopped during the run")
    passed = not new and cases == TOTAL and alive
    if not passed:
        print(log.read_text())
    return passed


def main():
    if len(sys.argv) not in (2, 3):
        raise SystemExit(__doc__)
    root = pathlib.Path(__file__).resolve().parent.parent
    binary = pathlib.Path(sys.argv[1]).resolve()
    sites = {"static": f'handler = "static"\nroot = {json.dumps(str(root / "public"))}'}
    if len(sys.argv) == 3:
        # Not resolved: `php/8.5/php` is usually a link, as the tests use it.
        php = pathlib.Path(sys.argv[2]).absolute()
        sites["php"] = (
            f'handler = "php_worker"\n[hosts.locations.php]\nexecutable = {json.dumps(str(php))}\n'
            f'script = {json.dumps(str(root / "fixtures/php-worker/worker.php"))}\nworkers = 2\nstartup_timeout = 30'
        )
    with tempfile.TemporaryDirectory() as name:
        scratch = pathlib.Path(name)
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
             "-nodes", "-days", "2", "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
             "-keyout", scratch / "key.pem", "-out", scratch / "cert.pem"],
            check=True, stderr=subprocess.DEVNULL,
        )
        passed = [run(binary, name, location, scratch) for name, location in sites.items()]
    raise SystemExit(0 if all(passed) else 1)


if __name__ == "__main__":
    main()
