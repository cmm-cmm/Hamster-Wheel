#!/usr/bin/env python3
"""Concurrency sweep with a declared saturation point, for Linux.

The roadmap asks for release benchmarks "with declared saturation points
rather than best-run headlines". For each cell this runs the same closed-loop
load as benchmarks/linux_http.py at rising concurrency, takes the median of
--runs runs at each step, and declares:

- peak: the highest median RPS of the sweep;
- saturation: the lowest concurrency whose median reaches 95% of the peak;
  past it, more concurrency buys queueing, not throughput;
- the p50 and p99 at that point, and at the highest concurrency measured,
  so the latency cost of going past it is on the record too.

  benchmarks/linux_saturation.py [--runs N] [--oha PATH] [--bin PATH] [CELL ...]

CELL is static, php_w1, php_w4 or all (the default). One JSON line per step,
then one summary line per cell. Port 8080 must be free.
"""
import argparse
import json
import os
import statistics
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from linux_http import REPO, configs, measure  # noqa: E402

STEPS = (1, 2, 4, 8, 16, 32, 64, 128, 256)
# name: (config, path, requests per step at concurrency c, highest c).
# The PHP pools are configured with queue_capacity = 64, so above
# workers + 64 connections the pool answers 503 by design; the sweep stops
# at 64 there so every response it counts was served by PHP.
CELLS = {
    "static": ("static", "/", lambda c: max(20000, 2000 * c), 256),
    "php_w1": ("php_w1", "/hello", lambda c: max(10000, 500 * c), 64),
    "php_w4": ("php_w4", "/hello", lambda c: max(20000, 1000 * c), 64),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("cells", nargs="*", default=["all"])
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--bin", default=f"{REPO}/target/release/hamster-wheel")
    parser.add_argument("--oha", default="oha")
    args = parser.parse_args()
    binary = os.path.abspath(args.bin)
    names = list(CELLS) if "all" in args.cells else args.cells

    with tempfile.TemporaryDirectory(prefix="hamster-saturation-") as directory:
        paths = configs(directory)
        for name in names:
            config, path, requests_at, highest = CELLS[name]
            steps = []
            for concurrency in (c for c in STEPS if c <= highest):
                requests = requests_at(concurrency)
                runs = [measure(args, binary, paths[config], path, requests, concurrency, 200,
                                "GET", None, False) for _ in range(args.runs)]
                median = sorted(runs, key=lambda r: r["rps"])[len(runs) // 2]
                step = dict(cell=name, concurrency=concurrency, requests=requests,
                            rps_min=min(r["rps"] for r in runs), rps_median=median["rps"],
                            rps_max=max(r["rps"] for r in runs), p50=median["p50"],
                            p99=median["p99"], hamster_us=median["hamster_us"],
                            php_us=median["php_us"],
                            unexpected=sum(r["unexpected"] for r in runs),
                            errors=sum(r["errors"] for r in runs))
                steps.append(step)
                print(json.dumps(step), flush=True)
            peak = max(steps, key=lambda s: s["rps_median"])
            knee = next(s for s in steps if s["rps_median"] >= 0.95 * peak["rps_median"])
            last = steps[-1]
            print(json.dumps(dict(
                cell=name, summary=True, peak_rps=peak["rps_median"],
                peak_concurrency=peak["concurrency"], saturation_concurrency=knee["concurrency"],
                saturation_rps=knee["rps_median"], saturation_p50=knee["p50"],
                saturation_p99=knee["p99"], last_concurrency=last["concurrency"],
                last_rps=last["rps_median"], last_p50=last["p50"], last_p99=last["p99"],
                spread=statistics.median((s["rps_max"] - s["rps_min"]) / s["rps_median"]
                                         for s in steps))), flush=True)


if __name__ == "__main__":
    main()
