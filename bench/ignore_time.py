#!/usr/bin/env python3
"""Time `status` on a tree, and record what an ignore-matcher rewrite was worth.

Built to test one hypothesis: that the 7.9 s `status` on a 97k-file kernel clone comes from the
ordered ignore loop, which runs every pattern for every entry whenever a negation exists. The rewrite
indexed the simple shapes (literal names, `*.ext`) and kept only the rest in the ordered loop, with a
differential test proving it answered exactly what the loop answered.

Measured, three runs, median, same machine, both binaries kept:

    tree                                      ordered loop      indexed
    100,000 files, 40 .gitignore, 92 patterns     306.9 ms      334.3 ms
    102,000 files, 2,000 .gitignore               279.9 ms      290.3 ms

No gain, and slightly worse. The matcher is not where those 300 ms go: at 102,000 entries the whole
walk costs under 3 us per file, which leaves no room for 92 glob matches per entry. The rewrite was
reverted; this script stays because the next attempt should start from a measurement, not a guess.

    GESTA_BIN=/tmp/gesta_old python3 bench/ignore_time.py /tmp/deeptree 3
"""
import os, statistics, subprocess, sys, time

GESTA = os.environ.get("GESTA_BIN", "/work/gesta/target/release/gesta")
tree = sys.argv[1] if len(sys.argv) > 1 else "/tmp/ignoretree"
runs = int(sys.argv[2]) if len(sys.argv) > 2 else 3

if not os.path.isdir(os.path.join(tree, ".gesta")):
    subprocess.run([GESTA, "init"], cwd=tree, capture_output=True, check=True)
    subprocess.run([GESTA, "commit", "-m", "one"], cwd=tree, capture_output=True, check=True)

xs = []
for _ in range(runs):
    t0 = time.perf_counter()
    r = subprocess.run([GESTA, "status"], cwd=tree, capture_output=True, text=True)
    xs.append((time.perf_counter() - t0) * 1000)
    if r.returncode != 0:
        print("status failed:", r.stdout + r.stderr)
        break
print("status runs (ms):", [round(x, 1) for x in xs], "median", round(statistics.median(xs), 1))
