#!/usr/bin/env python3
"""Where `status` spends its time on a large tree, measured by removing one cost at a time.

`status` on 100,000 files took ~300 ms and the roadmap said the breakdown was "scan 142, tree_at 81,
committed_tree 33" with "need another phase, not found yet". Measuring by subtraction rather than by
reading the code gives a different answer:

    100,000 files                       min     median
      --version  (process start)        11.5      16.3
      ls                               128.2     135.9
      status                           297.6     318.4
      ls      with the tree deleted    124.6     130.3
      status  with the tree deleted    189.4     196.2

     10,000 files
      ls                                33.8      36.0
      status                            95.5      98.5

     1 file  (the fixed cost)
      --version                         11.3      13.3
      ls                                21.7      22.5
      status                            24.6      26.3

So, subtracting:

    fixed cost              status on one file                    25 ms
    reading the tree        ls 100k minus ls 1 file             ~107 ms
    walk and compare        status minus status-without-tree    ~108 ms
    database and the rest   status minus ls                     ~169 ms

`database and the rest` is a remainder and should be read as one: `ls` opens the store too, and at 100k
it costs 128 ms of which ~20 ms is fixed, so `status` spends about 170 ms more than `ls` on something
other than reading the tree and walking. Nothing here separates that further.

Four things this changes:

1. **The fixed cost is small.** 24.6 ms for `status` on one file means 273 of the 298 ms at 100k is
   work that grows with the tree. A slow machine is not the explanation.

2. **Reading the tree is one large block, ~107 ms**, and deleting the worktree does not make `ls`
   cheaper (124.6 against 128.2), so `ls` does not walk - it reads the stored tree.

3. **`status` on a tree that is not on disk is still 189 ms.** So about 164 ms is spent before any
   comparison can happen, and the walk adds the other ~108 ms.

4. **`.gestaignore` that hides everything saves nothing.** Measured separately at 321 ms against
   323 ms: the walk happens and the filter runs afterwards, so an ignore rule cannot shorten it.

The roadmap's own numbers were "scan 142, tree_at 81, committed_tree 33" from a different build and a
different tree. These are this one, so the planning that follows should use them.

The roadmap's own numbers were a different tree and a different build. These are this one, so the
planning that follows should use them.

One correction, measured later: "reading the tree" above is `ls` minus `ls` on one file, and `ls`
also builds a 100,000-entry map and prints 100,000 lines. `GESTA_PROFILE=1` reports the read itself -
`committed_tree_sorted` - at 29-33 ms on a 100,000-file store, not 121. The script now prints the
line under the name that says what it contains, and `bench/tree_read_shape.py` measures the read
against a materialised tree.

Run: python3 bench/status_breakdown.py [--files 100000]
"""

import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

FILES = 100000
CONTROL = 10000
REPEATS = 5


def timed(cwd, args, repeats=REPEATS):
    """min and median of N runs, in ms."""
    xs = []
    for _ in range(repeats):
        t0 = time.perf_counter()
        r = subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=900)
        xs.append((time.perf_counter() - t0) * 1000)
        if r.returncode != 0:
            return None, None, r
    return min(xs), statistics.median(xs), r


def make_tree(root, n):
    subprocess.run([ZF, "init"], cwd=root, capture_output=True, check=True, timeout=120)
    for i in range(n):
        sub = os.path.join(root, f"d{i // 1000}")
        os.makedirs(sub, exist_ok=True)
        with open(os.path.join(sub, f"f{i}.txt"), "w") as fh:
            fh.write(f"c{i}\n")
    subprocess.run([ZF, "changeset", "create", "big", "--commit"], cwd=root,
                   capture_output=True, check=True, timeout=900)


def main():
    n = FILES
    if "--files" in sys.argv:
        n = int(sys.argv[sys.argv.index("--files") + 1])

    rows = {}
    for label, count in (("fixed", 1), ("main", n), ("control", CONTROL)):
        root = tempfile.mkdtemp(prefix=f"gesta-status-{count}-")
        try:
            make_tree(root, count)

            def put(key, args):
                mn, med, r = timed(root, args)
                rows[f"{label}.{key}"] = (mn, med)
                print(f"  {count:7d} files  {key:22s} min {mn:7.1f}  median {med:7.1f} ms")

            put("version", ["--version"])
            put("ls", ["ls"])
            put("status", ["status"])

            if label == "main":
                # Remove the worktree: what is left cannot walk, so the difference is the walk.
                for i in range(count // 1000 + 1):
                    shutil.rmtree(os.path.join(root, f"d{i}"), ignore_errors=True)
                put("ls_no_worktree", ["ls"])
                put("status_no_worktree", ["status"])
        finally:
            shutil.rmtree(root, ignore_errors=True)

    print("\n  breakdown (min):")
    fixed = rows["fixed.status"][0]
    tree = rows["main.ls"][0] - rows["fixed.ls"][0]
    walk = rows["main.status"][0] - rows["main.status_no_worktree"][0]
    rest = rows["main.status"][0] - rows["main.ls"][0]

    # "status minus status-without-tree" was the walk, on the reasoning that a command with nothing to
    # walk measures the fixed cost. That stopped being true when the missing-path lookup moved from
    # `tree_at` (whole tree, constant cost) to `paths_in_tree` (only the missing paths): delete the
    # working tree and every path in the repository is missing, so the "without tree" run does the
    # largest lookup the code can be asked to do. The subtraction now comes out negative, which is the
    # measurement telling the truth rather than a bug - so it is reported as what it is.
    walk_note = (
        "status minus status-without-tree"
        if walk > 0
        else "negative: deleting the tree makes every path missing, so that run pays the largest\n"
        "                                         lookup; this subtraction cannot isolate the walk"
    )
    print(f"    fixed cost            {fixed:7.1f} ms   (status on a one-file repository)")
    # `ls` over the tree read, built a 100,000-entry map and printed 100,000 lines. Only the first
    # of those is the branch-tree read, and `GESTA_PROFILE` reports it directly (29-33 ms at 100k).
    print(f"    ls over the tree      {tree:7.1f} ms   (ls 100k minus ls on one file: tree read,\n"
          "                                         the 100k-entry map, and 100k printed lines)")
    print(f"    walk and compare      {walk:7.1f} ms   ({walk_note})")
    print(f"    database and the rest {rest:7.1f} ms   (status minus ls, a remainder)")
    print(f"    floor, tree not on disk {rows['main.status_no_worktree'][0]:5.1f} ms   "
          f"(status with the worktree deleted)")
    print("\n  .gestaignore hiding every directory was measured separately at 321 ms against 323 ms:")
    print("  the walk happens and the filter runs after it, so an ignore rule cannot shorten this.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
