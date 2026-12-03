#!/usr/bin/env python3
"""Time `status` on a tree, and the two measurements that decide what to fix.

The first answer here was wrong, and the way it was wrong is the reason this file exists.

A kernel clone reported `status` at 7.9 s against git's 102 ms. The ordered ignore loop runs every
pattern for every entry whenever a negation exists, so it looked like the cost. A rewrite indexed the
simple shapes (literal names, `*.ext`) and kept only the rest in the ordered loop, with a
differential test proving it answered exactly what the loop answered. Measured on a synthetic
100,000-file tree it was *slower* (306.9 ms against 334.3 ms) and the rewrite was thrown away.

The synthetic tree was the problem: it put `.gitignore` files in subdirectories, and the walk never
reads those, so only 8 patterns were in play. The real tree loads 114, and against those:

    tree             ordered loop           indexed
    kernel 6.12      status 2,642 ms        status 718 ms
    (86,453 files)   walk   2,300 ms        walk   375 ms
    (114 patterns)   is_ignored 2,113 ms    is_ignored 314 ms

Interleaved runs, warm cache, same machine, three runs each, medians of 2,642-2,647 and 718-734.
The index is a 3.6x win end to end and 6.1x on the walk. It ships in the same change as this note.

Two lessons worth the file: build the tree out of what the loader actually reads, and time the part
you are about to rewrite instead of the total.

    python3 bench/ignore_time.py /tmp/kern 3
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
