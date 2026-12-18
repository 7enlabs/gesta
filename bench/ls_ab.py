#!/usr/bin/env python3
"""`ls` on 100,000 files, old binary against new, interleaved.

Two binaries, same store, alternating rounds, so a machine that warms up or throttles moves both
numbers together. The output is checked line for line: a command that prints nothing is fast and
wrong.

Run: python3 bench/ls_ab.py --old /path/gesta_old --new /path/gesta_new
"""

import argparse
import statistics
import subprocess
import sys
import time

DIR = "/data/workspace/bench/gesta_scale/g100000"


def run(binary, args):
    t0 = time.perf_counter()
    r = subprocess.run([binary, *args], cwd=DIR, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return (time.perf_counter() - t0) * 1000, r.returncode, r.stdout


def stat(xs):
    xs = sorted(xs)
    n = len(xs)
    return statistics.median(xs), xs[max(0, n // 10)], xs[min(n - 1, n - 1 - n // 10)]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--old", required=True)
    ap.add_argument("--new", required=True)
    ap.add_argument("--rounds", type=int, default=21)
    a = ap.parse_args()

    cases = [("ls", ["ls"]), ("ls --long", ["ls", "--long"]), ("ls --path d0", ["ls", "--path", "d0"])]
    for label, args in cases:
        old_ms, new_ms = [], []
        out_old = out_new = b""
        for i in range(a.rounds):
            # Alternate which binary goes first so neither always pays the cold page cache.
            order = [(a.old, old_ms), (a.new, new_ms)] if i % 2 == 0 else [(a.new, new_ms), (a.old, old_ms)]
            for binary, bucket in order:
                ms, code, out = run(binary, args)
                if code != 0:
                    sys.exit(f"{label}: {binary} exited {code}")
                bucket.append(ms)
                if binary == a.old:
                    out_old = out
                else:
                    out_new = out
        if out_old != out_new:
            sys.exit(f"{label}: output differs ({len(out_old)} vs {len(out_new)} bytes)")
        om, op10, op90 = stat(old_ms)
        nm, np10, np90 = stat(new_ms)
        lines = out_new.count(b"\n")
        print(
            f"{label:>14}  old {om:7.1f} ms (p10 {op10:6.1f} p90 {op90:6.1f})"
            f"  new {nm:7.1f} ms (p10 {np10:6.1f} p90 {np90:6.1f})"
            f"  {om / nm:5.2f}x  {lines} lines, identical"
        )


if __name__ == "__main__":
    main()
