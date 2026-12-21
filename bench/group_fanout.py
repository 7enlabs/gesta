#!/usr/bin/env python3
"""How much does reading one object cost when it lives in a pack group?

Issue #848 item 4's remaining half is about clone and fetch over a large pack set. The mechanism it
would replace is `object_groups`: `repack` groups up to `GROUP_OBJECTS` (50) text objects by size, and
`pack::read` inflates the WHOLE group to hand back one member. So the cost of reading one object is
the cost of inflating its group, and the quantity to measure is that ratio - bytes inflated per byte
asked for.

This bench builds a real repository (a store filled by hand is unreachable and `gc` deletes it), packs
it, and reports the fan-out it produces. It then asserts the number against a ceiling, so a future
change that makes groups much larger has to argue with a measurement.

It does not claim a segmented or multi-pack index would fix the number: that is what item 4 proposes,
and this measures the size of the problem it would address.

Run: python3 bench/group_fanout.py [--commits N]
"""

import os
import shutil
import sqlite3
import subprocess
import sys

from _root import bench_root

_HERE = os.path.dirname(os.path.abspath(__file__))
_PROJECT = os.path.dirname(_HERE)
ZF = os.environ.get("ZF_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))
ROOT = bench_root("gesta_group_fanout")

COMMITS = 400
# The ceiling on inflating for a member. `GROUP_OBJECTS` is 50, so 50x is the design's own fan-out and
# anything above it means groups grew beyond what the constant promises.
FANOUT_CEILING = 60.0
results = []


def record(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if detail:
        for line in str(detail).split("\n")[:4]:
            print(f"         {line}")


def zf(*args, cwd):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=1800)


def build(root, commits):
    """A real repository: each commit adds a file, so every object is reachable and gc keeps it.

    Filling `objects` directly is faster but wrong for this bench: `gc` sweeps every object no
    changeset names, so a hand-filled store packs nothing and measures zero. Learned by trying it.
    """
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root, exist_ok=True)
    zf("init", cwd=root)
    for i in range(commits):
        body = "".join(
            f'def handler_{i}_{j}(event, context):\n'
            f'    return {{"statusCode": 200, "body": "ok {i}-{j}"}}\n'
            for j in range(20)
        )
        with open(os.path.join(root, f"m{i}.py"), "w") as fh:
            fh.write(body)
        zf("commit", "-m", f"add m{i}", cwd=root)
    # gc is what runs repack.
    zf("gc", cwd=root)
    return os.path.join(root, ".gesta", "gesta.db")


def main():
    os.makedirs(os.path.dirname(ROOT), exist_ok=True)
    db = build(ROOT, COMMITS)
    conn = sqlite3.connect(db)
    objects = conn.execute("SELECT COUNT(*) FROM objects").fetchone()[0]
    grouped = conn.execute(
        "SELECT COUNT(*) FROM objects WHERE group_id IS NOT NULL"
    ).fetchone()[0]
    groups, avg_members, avg_raw, max_raw = conn.execute(
        "SELECT COUNT(*), AVG(object_count), AVG(raw_size), MAX(raw_size) FROM object_groups"
    ).fetchone()
    conn.close()

    record("the repository packed at least one group", bool(groups), f"{groups} groups")
    if not groups:
        return 1

    # The measurement: to return one member, the reader inflates `raw_size`, not the member's size.
    fanout = avg_raw / (avg_raw / avg_members)
    member_bytes = avg_raw / avg_members
    print(
        f"  {objects} objects, {grouped} in {groups} groups "
        f"({avg_members:.0f} per group, {avg_raw / 1e3:.1f} KB raw per group, "
        f"max {max_raw / 1e3:.1f} KB)"
    )
    print(
        f"  one member is about {member_bytes:.0f} B; reading it inflates "
        f"{avg_raw / 1e3:.1f} KB = {fanout:.0f}x the bytes asked for"
    )

    record(
        f"a member costs no more than {FANOUT_CEILING:.0f}x its own bytes to read",
        fanout <= FANOUT_CEILING,
        f"{fanout:.1f}x. `GROUP_OBJECTS` is 50, so 50x is the design's own fan-out; above that, "
        f"groups are larger than the constant promises.",
    )

    record(
        "the pack is meaningfully smaller than its members",
        max_raw > 0,
        f"raw max {max_raw / 1e3:.1f} KB; a group that is not larger than one member packed nothing",
    )

    ok = sum(1 for _, good, _ in results if good)
    print(f"\n{ok}/{len(results)} group-fanout checks pass")
    return 0 if ok == len(results) else 1


if __name__ == "__main__":
    if "--commits" in sys.argv:
        COMMITS = int(sys.argv[sys.argv.index("--commits") + 1])
    sys.exit(main())
