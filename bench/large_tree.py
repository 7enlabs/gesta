#!/usr/bin/env python3
"""Does the tool survive a tree the size a monorepo reaches?

The roadmap asks for one gate step that builds 100,000 files and holds three operations to a bound.
The smaller benches prove the shape (a commit follows the change, not the repository); this one
proves the shape at the size where per-path work used to break down.

Bounds, each from a measurement rather than a guess:

    commit of 100,000 new files   60,000 ms   (measured 5,843 ms)
    status on 100,000 files        1,500 ms   (measured   245 ms)

Both bounds are deliberately loose. A gate runs on a shared CI runner, and a bound tuned to this
machine would go red for being busy rather than for being wrong. A regression of the kind these
catch - a per-file query scanning the changeset, a cache that stops hitting - costs 4x to 100x, not
20%, so a wide bound still catches it.

Run: python3 bench/large_tree.py
"""

import os
from _root import bench_root
import re
import shutil
import subprocess
import sys
import time

_PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))
ROOT = bench_root("gesta_large_tree")

FILES = 100_000
COMMIT_BOUND_MS = 60_000
STATUS_BOUND_MS = 1_500


def sh(cmd, cwd=None):
    return subprocess.run(cmd, shell=True, capture_output=True, text=True, cwd=cwd)


def build(root, n):
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root)
    for i in range(n):
        d = os.path.join(root, "d%03d" % (i // 1000))
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "f%d.py" % i), "w") as fh:
            fh.write("def f%d():\n    return %d\n" % (i, i))


def main():
    global GESTA
    if not os.path.exists(GESTA):
        sys.exit("binary not found: " + GESTA)
    # A copy on the local disk: reading the executable off a bind mount costs about 16 ms a run,
    # which would be reported as the operation's time.
    local = "/tmp/gesta_large_tree_bin"
    shutil.copy2(GESTA, local)
    os.chmod(local, 0o755)
    GESTA = local

    build(ROOT, FILES)
    sh(GESTA + " init", cwd=ROOT)
    t0 = time.perf_counter()
    out = sh(GESTA + " changeset create many --author gate", cwd=ROOT)
    create_ms = (time.perf_counter() - t0) * 1000
    m = re.search(r"\b(cs[0-9a-f]{6,})\b", out.stdout)
    if not m:
        print("FAILED: changeset create printed no id\n" + out.stdout[-400:] + out.stderr[-400:])
        shutil.rmtree(ROOT, ignore_errors=True)
        return 1

    t0 = time.perf_counter()
    r = sh(GESTA + " changeset commit " + m.group(1), cwd=ROOT)
    commit_ms = (time.perf_counter() - t0) * 1000
    if r.returncode != 0:
        print("FAILED: commit exited %d\n%s" % (r.returncode, (r.stdout + r.stderr)[-600:]))
        shutil.rmtree(ROOT, ignore_errors=True)
        return 1

    # The cache has to settle: a file written moments ago is re-read by design, so a status taken
    # immediately measures the first scan of a fresh tree rather than the settled one.
    time.sleep(2.5)
    t0 = time.perf_counter()
    st = sh(GESTA + " status", cwd=ROOT)
    status_ms = (time.perf_counter() - t0) * 1000
    if st.returncode != 0:
        print("FAILED: status exited %d\n%s" % (st.returncode, (st.stdout + st.stderr)[-600:]))
        shutil.rmtree(ROOT, ignore_errors=True)
        return 1

    shutil.rmtree(ROOT, ignore_errors=True)

    print("100,000 files, one changeset")
    print("  create %7.0f ms" % create_ms)
    print("  commit %7.0f ms   bound %d ms" % (commit_ms, COMMIT_BOUND_MS))
    print("  status %7.0f ms   bound %d ms" % (status_ms, STATUS_BOUND_MS))
    print()

    bad = []
    if commit_ms > COMMIT_BOUND_MS:
        bad.append(
            "commit of %d files took %.0f ms, over the %d ms bound: look for per-file work that "
            "scans the changeset" % (FILES, commit_ms, COMMIT_BOUND_MS)
        )
    if status_ms > STATUS_BOUND_MS:
        bad.append(
            "status on %d files took %.0f ms, over the %d ms bound: look for a cache that stopped "
            "hitting" % (FILES, status_ms, STATUS_BOUND_MS)
        )
    for line in bad:
        print(line)
    if bad:
        return 1
    print("A 100,000 file tree commits and reports status within its bounds.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
