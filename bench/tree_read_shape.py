#!/usr/bin/env python3
"""Would a flat branch tree, or a 32-byte object hash, make `status` faster at 100,000 files?

The premise was that `status` spends about 118 ms reading `branch_tree`, the view that joins
`branch_tree_bin` to `objects`, and that either a materialised tree or a binary hash would cut it.
Measured on 100,000 files, both are wrong, and the reason is that 118 ms was never the read.

`GESTA_PROFILE=1` on that tree reports:

    committed_tree_sorted    29-33 ms  the branch-tree read, including building the vector
    scan_with_cache         130-139 ms worktree_cache (40-43) + walk and stat + sort
    status, warm            211-222 ms of which 27 ms is the fixed cost of the command

The 118 ms came from `status_breakdown.py`, which subtracts `ls` on one file from `ls` on 100,000.
`ls` also builds a 100,000-entry map and prints 100,000 lines, and both of those grow with the tree,
so the label "reading the tree" was over that whole block.

The two shapes this file measures, on copies of the same store, alternately so that machine drift
cancels (this container moves by up to 25% between sessions). Three runs at 100,000 files:

    shape                          cold min/med     warm min/med     db
    branch_tree view (current)     216-226/227-247  212-226/217-234  43.7 MB
    branch_tree flat table         213-221/221-230  208-213/213-219  53.9 MB

    delta, view minus flat         -2.5 to +21.9 ms  +1.5 to +14.9 ms  +23.4%
    the read itself (both)         29-34 ms

The flat table is a few milliseconds faster on a warm run in every interleaved comparison (1.5 to
14.9 ms, 0.7 to 6.4%) and its direction on a cold one is not stable. The app's own read mark barely
moves - 29-34 ms on the view against 29-30 on the table - so the join was not the cost: both shapes
build the same 100,000 owned pairs, and the difference is which pages the read touches. It costs 23%
more store (53.9 MB against 43.7 MB), a regression in a metric this project tracks against git.

and the hash:

    objects.hash as BLOB(32)       38.3 MB (-12.5%), and the read path does not accept it:
    `status` exits 1 with `Invalid column type Blob at index: 1, name: hash`.

So option B only pays after every reader of `objects.hash` is rewritten - `status`, `ls`, `diff`,
`fsck`, `log`, `blame`, the git bridge, sidecar file names - and even then it is a storage change,
not a `status` change. Option A buys 2-6% of a warm `status` for 23% more store. Neither is worth a
schema version and a migration for this command, and that is the answer this file exists to make
re-checkable.

Run: python3 bench/tree_read_shape.py [--files 100000] [--rounds 9]
"""

import os
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

FILES = 100000
ROUNDS = 9


def sh(args, cwd, timeout=900):
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=timeout)


def make_tree(root, n):
    sh([ZF, "init"], root, timeout=120)
    for i in range(n):
        sub = os.path.join(root, f"d{i // 1000}")
        os.makedirs(sub, exist_ok=True)
        with open(os.path.join(sub, f"f{i}.txt"), "w") as fh:
            fh.write(f"c{i}\n")
    sh([ZF, "changeset", "create", "big", "--commit"], root)


def evict(root):
    """Drop the store's pages from the page cache.

    The worktree files stay cached, so this is a cold *database*, not a cold machine: the point is
    that both shapes are treated the same, and that the join's random probes into `objects` are what
    cold I/O makes expensive.
    """
    for name in ("gesta.db", "gesta.db-wal", "gesta.db-shm"):
        p = os.path.join(root, ".gesta", name)
        if not os.path.exists(p):
            continue
        fd = os.open(p, os.O_RDONLY)
        try:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)


def timed_status(root, cold):
    if cold:
        evict(root)
    t0 = time.perf_counter()
    r = sh([ZF, "status"], root)
    ms = (time.perf_counter() - t0) * 1000
    return ms, r


def profile(root):
    """The app's own marks, so a number is not inferred from another command's total."""
    env = dict(os.environ, GESTA_PROFILE="1")
    r = subprocess.run([ZF, "status"], cwd=root, capture_output=True, text=True, env=env)
    out = {}
    for line in r.stderr.splitlines():
        for key in ("committed_tree_sorted", "scan_with_cache"):
            if key in line:
                try:
                    out[key] = int(line.split(key, 1)[1].split("ms")[0].split(",")[0])
                except ValueError:
                    pass
    return out


def db_path(root):
    return os.path.join(root, ".gesta", "gesta.db")


def mb(path):
    return os.path.getsize(path) / 1e6


def vacuum(root):
    c = sqlite3.connect(db_path(root))
    try:
        c.execute("VACUUM")
    finally:
        c.close()


def flatten(root):
    """Replace the view with a table of the same shape, holding the hash text.

    This is what option A is: one clustered read of `(path, hash)` instead of a row-by-row join
    against `objects`. Everything that writes `INSERT OR REPLACE INTO branch_tree(branch, path,
    hash)` keeps working, because the INSTEAD OF trigger it used to hit is no longer needed.
    """
    c = sqlite3.connect(db_path(root))
    try:
        c.executescript(
            """
            CREATE TABLE bt_new(
                branch TEXT NOT NULL, path TEXT NOT NULL, hash TEXT NOT NULL,
                PRIMARY KEY (branch, path)
            ) WITHOUT ROWID;
            INSERT INTO bt_new SELECT branch, path, hash FROM branch_tree;
            DROP VIEW branch_tree;
            ALTER TABLE bt_new RENAME TO branch_tree;
            """
        )
        c.commit()
    finally:
        c.close()
    vacuum(root)


def blob_hashes(root):
    """Option B: every object name stored as 32 bytes instead of 64 hex characters."""
    c = sqlite3.connect(db_path(root))
    try:
        c.executescript(
            """
            CREATE TABLE o2(
                id INTEGER PRIMARY KEY, hash BLOB NOT NULL, content BLOB NOT NULL,
                size INTEGER NOT NULL, compressed INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL, group_id INTEGER, offset INTEGER,
                length INTEGER, sidecar INTEGER NOT NULL DEFAULT 0, base_id INTEGER
            );
            INSERT INTO o2
                SELECT id, unhex(hash), content, size, compressed, created_at, group_id,
                       offset, length, sidecar, base_id
                  FROM objects;
            DROP TABLE objects;
            CREATE TABLE objects(
                id INTEGER PRIMARY KEY, hash BLOB NOT NULL, content BLOB NOT NULL,
                size INTEGER NOT NULL, compressed INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL, group_id INTEGER, offset INTEGER,
                length INTEGER, sidecar INTEGER NOT NULL DEFAULT 0, base_id INTEGER
            );
            INSERT INTO objects SELECT * FROM o2;
            DROP TABLE o2;
            CREATE UNIQUE INDEX idx_objects_hash_prefix ON objects(substr(hash, 1, 16));
            """
        )
        c.commit()
    finally:
        c.close()
    vacuum(root)


def main():
    n = FILES
    rounds = ROUNDS
    if "--files" in sys.argv:
        n = int(sys.argv[sys.argv.index("--files") + 1])
    if "--rounds" in sys.argv:
        rounds = int(sys.argv[sys.argv.index("--rounds") + 1])

    if not os.path.exists(ZF):
        print(f"binary not found: {ZF}")
        return 1

    work = tempfile.mkdtemp(prefix=f"gesta-tree-shape-{n}-")
    view = os.path.join(work, "view")
    flat = os.path.join(work, "flat")
    blob = os.path.join(work, "blob")
    try:
        os.makedirs(view)
        make_tree(view, n)

        shutil.copytree(view, flat)
        shutil.copytree(view, blob)
        for name in ("gesta.db-wal", "gesta.db-shm"):
            for r in (flat, blob):
                p = os.path.join(r, ".gesta", name)
                if os.path.exists(p):
                    os.remove(p)

        vacuum(view)
        flatten(flat)
        blob_hashes(blob)

        # Both sides warm once before anything is timed, so the first run is not a cache effect
        # charged to whichever shape ran first.
        timed_status(view, False)
        timed_status(flat, False)

        cold = {"view": [], "flat": []}
        warm = {"view": [], "flat": []}
        for _ in range(rounds):
            # Alternating, because nine runs on one side and then nine on the other measures how
            # busy the machine got in between.
            cold["view"].append(timed_status(view, True)[0])
            cold["flat"].append(timed_status(flat, True)[0])
            warm["view"].append(timed_status(view, False)[0])
            warm["flat"].append(timed_status(flat, False)[0])

        sizes = {"view": mb(db_path(view)), "flat": mb(db_path(flat)), "blob": mb(db_path(blob))}

        print(f"\n{n:,} files, {rounds} interleaved rounds, `status`")
        print(f"  {'shape':<28} {'cold min/med':>16} {'warm min/med':>16} {'db':>9}")
        for shape, label in (
            ("view", "branch_tree view (current)"),
            ("flat", "branch_tree flat table"),
        ):
            c, w = cold[shape], warm[shape]
            print(
                f"  {label:<28} {min(c):9.1f}/{statistics.median(c):<6.1f}"
                f" {min(w):9.1f}/{statistics.median(w):<6.1f} {sizes[shape]:7.1f} MB"
            )

        dc = statistics.median(cold["view"]) - statistics.median(cold["flat"])
        dw = statistics.median(warm["view"]) - statistics.median(warm["flat"])
        dw_pct = 100 * dw / statistics.median(warm["view"])
        storage_pct = 100 * (sizes["flat"] - sizes["view"]) / sizes["view"]
        print(
            f"  {'delta (view - flat)':<28} {dc:+9.1f} ms     {dw:+9.1f} ms  "
            f"({dw_pct:+.1f}%)  {storage_pct:+.1f}%"
        )

        pv, pf = profile(view), profile(flat)
        print(
            f"\n  the read itself (GESTA_PROFILE committed_tree_sorted): "
            f"view {pv.get('committed_tree_sorted')} ms, flat {pf.get('committed_tree_sorted')} ms"
        )
        print(
            f"  scan_with_cache: view {pv.get('scan_with_cache')} ms, "
            f"flat {pf.get('scan_with_cache')} ms"
        )

        b_pct = 100 * (sizes["blob"] - sizes["view"]) / sizes["view"]
        print(
            f"\n  objects.hash as BLOB(32): {sizes['blob']:.1f} MB ({b_pct:+.1f}%), "
            "and the current read path:"
        )
        blob_run = timed_status(blob, False)[1]
        err = (blob_run.stderr or "").strip().splitlines()
        print(f"    status exit {blob_run.returncode}: {err[0] if err else '(no error)'}")
        print(
            f"\n  The flat table is {dw:+.1f} ms on a warm `status` and {dc:+.1f} ms on a cold one "
            f"for {storage_pct:+.1f}% more store."
        )
        print(
            "  The app's own read mark is the same either way, so the join was not the cost;\n"
            "  the binary name needs every reader of `objects.hash` rewritten before it buys anything."
        )
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
