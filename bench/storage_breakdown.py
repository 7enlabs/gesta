#!/usr/bin/env python3
"""Where the bytes go in a tree of many small files.

`bench/storage_real.py` answers "how much against git". This answers "which table", because a tree of
1,000 six-kilobyte files stores 10 KB of delta payload and 1.4 MB of database, and the next change has
to be chosen from the table sizes rather than guessed.

It also pins the change that moved the delta payload out of the `deltas` table and into the object's
own row: `deltas` must be empty and the delta objects must be counted by `base_id`.

Run: python3 bench/storage_breakdown.py
"""
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
FILES = 1000


def sh(cmd, cwd):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=300)


def main():
    root = tempfile.mkdtemp(prefix="storage-breakdown-")
    work = os.path.join(root, "repo")
    os.makedirs(work)
    try:
        prologue = "\n".join(f"// module boilerplate line {j}" for j in range(200))
        for i in range(FILES):
            with open(os.path.join(work, f"f{i:05d}.txt"), "w") as fh:
                fh.write(prologue + f"\n// {i} unique tail value {i * 7919 % 100000}\n")
        sh([ZF, "init"], work)
        made = sh([ZF, "changeset", "create", "one", "--author", "t", "--json"], work)
        import json
        try:
            cid = json.loads(made.stdout).get("changeset")
        except Exception:
            cid = None
        if not cid:
            print("FAIL: could not create the changeset")
            return 1
        sh([ZF, "changeset", "commit", cid], work)

        db_path = os.path.join(work, ".gesta", "gesta.db")
        conn = sqlite3.connect(db_path)
        conn.execute("VACUUM")
        conn.close()
        total = os.path.getsize(db_path)

        conn = sqlite3.connect(db_path)
        rows = conn.execute(
            "SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY 2 DESC LIMIT 12"
        ).fetchall()
        delta_rows = conn.execute("SELECT COUNT(*) FROM deltas").fetchone()[0]
        delta_objects = conn.execute(
            "SELECT COUNT(*) FROM objects WHERE base_id IS NOT NULL"
        ).fetchone()[0]
        conn.close()

        empty = os.path.join(root, "empty")
        os.makedirs(empty)
        sh([ZF, "init"], empty)
        empty_bytes = os.path.getsize(os.path.join(empty, ".gesta", "gesta.db"))

        print(f"  {FILES} files, one commit: {total:,} bytes")
        print(f"  empty schema:              {empty_bytes:,} bytes")
        print(f"  delta objects:             {delta_objects}")
        print(f"  rows in `deltas`:          {delta_rows} (the payload lives in `objects` now)")
        print()
        for name, size in rows:
            print(f"  {size:8,}  {name}")

        ok = (
            delta_rows == 0
            and delta_objects > FILES * 0.7
            and total < 1_700_000
            # 512-byte pages made the empty schema 51 KB; the old floor asserted the page size,
            # not that a repository has a schema at all.
            and empty_bytes > 20_000
        )
        print()
        print("PASS" if ok else "FAIL", "the delta payload lives in the object row")
        return 0 if ok else 1
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
