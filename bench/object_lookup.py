#!/usr/bin/env python3
"""Does an object lookup get slower as the store grows?

Issue #848 item 4 proposes replacing the `objects` table with a multi-pack-index-shaped catalog plus
incremental layers and a reachability bitmap. The premise is that a lookup eventually has to open or
scan too much. This bench measures whether it does, at the sizes this box can build, so the work is
gated on a number instead of on the shape of the idea.

The measurement is the one thing a catalog would change: how long one lookup by full hash takes as the
object count grows by an order of magnitude. It is done through the same query `get_object_bytes` uses
(`hash_prefix` then `hash`, both indexed) so it measures the real access path, not an idealised one.

A flat line means the index already does the catalog's job for point lookups, and the remaining case
for item 4 would be clone/fetch over a large pack set rather than reads.

Run: python3 bench/object_lookup.py [--pairs N]
"""

import hashlib
import os
import random
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time

from _root import bench_root

_HERE = os.path.dirname(os.path.abspath(__file__))
_PROJECT = os.path.dirname(_HERE)
ZF = os.environ.get("ZF_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))
ROOT = bench_root("gesta_object_lookup")

# Two sizes an order of magnitude apart. The gate is the ratio between them: a B-tree lookup should
# grow like log(n), which is a few percent over this range, and anything that scans would grow like n.
SIZES = [20_000, 200_000]
LOOKUPS = 500
REPEATS = 5
results = []


def record(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if detail:
        for line in str(detail).split("\n")[:4]:
            print(f"         {line}")


def build(root, n):
    """A store with `n` objects, written straight into the table.

    Straight in, because going through `gesta commit` for 200,000 objects is the bench for a different
    question and would take an hour. The rows are shaped exactly as the tool writes them: `hash_prefix`
    is a generated column, so it is not supplied.
    """
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root, exist_ok=True)
    subprocess.run([ZF, "init"], cwd=root, check=True, capture_output=True)
    db = os.path.join(root, ".gesta", "gesta.db")
    conn = sqlite3.connect(db)
    now = int(time.time())
    rows = []
    for i in range(n):
        body = f"content for object {i}\n".encode()
        rows.append((hashlib.sha256(body).hexdigest(), body, len(body), 0, now, 0))
    conn.executemany(
        "INSERT OR IGNORE INTO objects(hash,content,size,compressed,created_at,sidecar) "
        "VALUES(?,?,?,?,?,?)",
        rows,
    )
    conn.commit()
    count = conn.execute("SELECT COUNT(*) FROM objects").fetchone()[0]
    conn.close()
    return count, db


def lookup_us(db, samples):
    """Median microseconds for one lookup by full hash, over `REPEATS` passes of the same sample."""
    conn = sqlite3.connect(db)
    hashes = [r[0] for r in conn.execute("SELECT hash FROM objects")]
    query = "SELECT content FROM objects WHERE hash_prefix=unhex(substr(?1,1,32)) AND hash=?1"
    pick = random.sample(hashes, min(samples, len(hashes)))
    per_pass = []
    for _ in range(REPEATS):
        t0 = time.perf_counter()
        for h in pick:
            conn.execute(query, (h,)).fetchone()
        per_pass.append((time.perf_counter() - t0) * 1000.0 / len(pick) * 1000.0)
    conn.close()
    return statistics.median(per_pass), min(per_pass), max(per_pass)


def main():
    os.makedirs(os.path.dirname(ROOT), exist_ok=True)
    random.seed(11)
    measured = []

    for n in SIZES:
        root = os.path.join(ROOT, f"store_{n}")
        count, db = build(root, n)
        med, lo, hi = lookup_us(db, LOOKUPS)
        size = os.path.getsize(db)
        measured.append((n, count, med, lo, hi, size))
        print(
            f"  {count:>7} objects  lookup {med:6.2f} us "
            f"(min {lo:.2f}, max {hi:.2f})  db {size / 1e6:6.1f} MB"
        )

    if len(measured) < 2:
        record("two sizes were built", False, "the store sizes did not both build")
        return 1

    small, large = measured[0], measured[-1]
    if small[0] == 0 or large[0] == 0:
        record("two sizes were built", False, "a store ended up with no objects")
        return 1
    record("two sizes were built", True)

    grew = large[1] / small[1]
    record(
        "the store really is an order of magnitude bigger",
        grew >= 5,
        f"{small[1]} -> {large[1]} objects ({grew:.1f}x)",
    )

    # The gate. A B-tree lookup grows like log(n): 20k -> 200k is about 3.3 bits, so a few percent.
    # 2x is generous and still refuses anything linear.
    ratio = large[2] / small[2] if small[2] else 0
    record(
        "one lookup does not track object count (under 2x for 10x the objects)",
        ratio < 2.0,
        f"{small[2]:.2f} us at {small[1]} objects vs {large[2]:.2f} us at {large[1]} "
        f"= {ratio:.2f}x. "
        f"{'The index already answers point lookups; item 4 would be about clone and fetch.' if ratio < 2.0 else 'Item 4 has a case for reads too.'}",
    )

    ok = sum(1 for _, good, _ in results if good)
    print(f"\n{ok}/{len(results)} object-lookup checks pass")
    return 0 if ok == len(results) else 1


if __name__ == "__main__":
    if "--pairs" in sys.argv:
        LOOKUPS = int(sys.argv[sys.argv.index("--pairs") + 1])
    sys.exit(main())
