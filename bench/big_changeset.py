#!/usr/bin/env python3
"""Does committing one changeset of N files cost N, or N squared?

This is a different claim from `scale.py`. That one asks whether committing *one file* gets slower
as the *repository* grows, and answers no. This one asks whether committing *one changeset* gets
quadratically slower as the *changeset* grows, and the answer used to be yes.

Measured before the fix, one changeset, one commit, release build:

    2000 files   1,087 ms
    4000 files   4,213 ms
    8000 files  17,092 ms
   20000 files  21,223 ms   (blame priced out: 688 ms)
  100000 files  did not finish inside the time a person waits

The curve was quadratic because blame asked "did this changeset delete content equal to this
file's hash" once per file, and each ask scanned every `changeset_files` row of the changeset. A
changeset of N new files holds N rows and none of them is a deletion, so every one of the N asks
read N rows to learn nothing.

After the fix the same sizes read 395 / 1,022 / 3,915 / 1,172 ms, and 100,000 files commit in
5,754 ms.

Why this bench has to exist: three unit tests were written for this bug and all three passed with
the quadratic deliberately reintroduced. They checked data, statement counts and row counts, none
of which change when the same query runs N times instead of once. The defect is a cost, so only a
measurement of that cost can hold it down.

Run: python3 bench/big_changeset.py
     python3 bench/big_changeset.py --sizes 2000,20000 --huge    (adds the 100,000 file point)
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
ROOT = bench_root("gesta_big_changeset")

# A commit of N files adds N rows of history and N blame rows, so it cannot be flat. What it must
# not be is quadratic. The trip is a multiple of the file ratio, not a fixed number: comparing a
# 5x change in files against a fixed 6x threshold would leave 15% of headroom and call a linear
# run "almost quadratic", while comparing a 2x change against 6x would let a real quadratic slip
# through. Linear costs `files_grown`, quadratic costs `files_grown` squared, so a band of 1.5x
# above linear separates them at every ratio above 1.5.
SLACK_OVER_LINEAR = 1.5


def sh(cmd, cwd=None):
    return subprocess.run(cmd, shell=True, capture_output=True, text=True, cwd=cwd)


def build(root, n):
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root)
    for i in range(n):
        d = os.path.join(root, "d%d" % (i // 200))
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "f%d.py" % i), "w") as fh:
            fh.write("def f%d():\n    return %d\n" % (i, i))


def one_changeset_of(root, n):
    """Build a tree of n files, commit all of it as one changeset, return (create, commit) in ms."""
    build(root, n)
    sh(GESTA + " init", cwd=root)
    t0 = time.perf_counter()
    o = sh(GESTA + " changeset create many --author bench", cwd=root)
    create = (time.perf_counter() - t0) * 1000
    m = re.search(r"\b(cs[0-9a-f]{6,})\b", o.stdout)
    if not m:
        return None
    t0 = time.perf_counter()
    r = sh(GESTA + " changeset commit " + m.group(1), cwd=root)
    commit = (time.perf_counter() - t0) * 1000
    if r.returncode != 0:
        return None
    return create, commit


def measure(root, n, runs=3):
    """Median of the runs, because the first run on a cold page cache is not the number.

    The tree is rebuilt each run so the commit always writes a fresh tree. Reusing one repository
    would measure a second commit of the same changeset, which takes a different path.
    """
    samples = []
    for _ in range(runs):
        got = one_changeset_of(root, n)
        if got is None:
            shutil.rmtree(root, ignore_errors=True)
            return None
        samples.append(got)
        shutil.rmtree(root, ignore_errors=True)
    creates = sorted(s[0] for s in samples)
    commits = sorted(s[1] for s in samples)
    return creates[len(creates) // 2], commits[len(commits) // 2]


def main():
    global GESTA
    if not os.path.exists(GESTA):
        sys.exit("binary not found: " + GESTA)
    # Reading an executable off the bind mount costs about 16 ms per run on this setup, which would
    # be reported as commit time. The copy is refreshed every run so a stale build is never measured.
    local = "/tmp/gesta_big_changeset_bin"
    shutil.copy2(GESTA, local)
    os.chmod(local, 0o755)
    GESTA = local

    sizes = (2000, 8000)
    if "--sizes" in sys.argv:
        sizes = tuple(int(x) for x in sys.argv[sys.argv.index("--sizes") + 1].split(","))
    if "--huge" in sys.argv:
        sizes = sizes + (100000,)

    print("One changeset, all files new, one commit. Median of three runs.")
    print()
    print("%7s %11s %11s  %12s" % ("files", "create", "commit", "commit/file"))

    rows = []
    for n in sizes:
        root = os.path.join(ROOT, "g%d" % n)
        got = measure(root, n)
        if got is None:
            print("%7d %11s" % (n, "FAILED"))
            return 1
        create, commit = got
        rows.append((n, create, commit))
        print("%7d %8.0fms %8.0fms  %9.1fus" % (n, create, commit, commit / n * 1000))

    shutil.rmtree(ROOT, ignore_errors=True)
    if len(rows) < 2:
        return 0

    first, last = rows[0], rows[-1]
    files_grown = last[0] / first[0]
    commit_grown = last[2] / first[2]
    trip = files_grown * SLACK_OVER_LINEAR
    print()
    print("changeset grew %.0fx (%d to %d files)" % (files_grown, first[0], last[0]))
    print("  commit: %.0f -> %.0f ms  (%.2fx)" % (first[2], last[2], commit_grown))
    print()
    if commit_grown <= trip:
        print(
            "Committing %s files in one changeset costs %.2fx the time of %s, for %.0fx the files."
            % (format(last[0], ","), commit_grown, format(first[0], ","), files_grown)
        )
        print("The commit follows the change, not the square of it.")
        return 0
    print(
        "Committing %s files in one changeset costs %.2fx the time of %s, for %.0fx the files."
        % (format(last[0], ","), commit_grown, format(first[0], ","), files_grown)
    )
    print(
        "Linear for %.0fx the files would be about %.1fx, and %.1fx is the ceiling for that. "
        "Above it is the shape of a per-file query scanning the changeset: look at blame's "
        "deletion lookup and anything else run once per path." % (files_grown, files_grown, trip)
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
