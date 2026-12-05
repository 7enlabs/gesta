#!/usr/bin/env python3
"""Does deleting a branch reclaim the history only that branch held?

Before this, `branch delete` removed the branch row and called `gc`, but `gc` treated every committed
changeset as reachable, so the commits stayed, their trees stayed reachable, and every body they named
stayed on disk. A branch with an 8 MB file reclaimed nothing and the repository grew by 8 MB per
deleted experiment.

This builds that branch, measures `.gesta` before and after the delete, and requires the bytes and the
chunk files to go, with `fsck` still consistent.

Run: python3 bench/branch_reclaim.py
"""
import os
import random
import shutil
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def sh(cmd, cwd, timeout=300):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)


def dir_bytes(path):
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            try:
                total += os.path.getsize(os.path.join(root, name))
            except OSError:
                pass
    return total


def count_chunk_files(path):
    n = 0
    for _root, _dirs, files in os.walk(os.path.join(path, ".gesta", "chunks")):
        n += len(files)
    return n


def main():
    root = tempfile.mkdtemp(prefix="branch-reclaim-")
    try:
        sh([ZF, "init"], root)
        with open(os.path.join(root, "m.txt"), "w") as fh:
            fh.write("main\n")
        if sh([ZF, "changeset", "create", "main", "--author", "t", "--commit"], root).returncode != 0:
            print("FAIL could not build the main commit")
            return 1
        sh([ZF, "branch", "create", "feat"], root)
        sh([ZF, "branch", "switch", "feat"], root)
        with open(os.path.join(root, "big.bin"), "wb") as fh:
            fh.write(random.Random(1).randbytes(8 * 1024 * 1024))
        if sh([ZF, "changeset", "create", "big", "--author", "t", "--commit"], root).returncode != 0:
            print("FAIL could not build the feat commit")
            return 1
        before = dir_bytes(root)
        chunks_before = count_chunk_files(root)
        sh([ZF, "branch", "switch", "main"], root)

        deleted = sh([ZF, "branch", "delete", "feat"], root)
        after = dir_bytes(root)
        chunks_after = count_chunk_files(root)
        fsck = sh([ZF, "fsck"], root)
        import sqlite3
        conn = sqlite3.connect(os.path.join(root, ".gesta", "gesta.db"))
        changesets = conn.execute("SELECT COUNT(*) FROM changesets").fetchone()[0]
        conn.close()

        print(f"  before:    {before / 1048576:.1f} MiB, {chunks_before} chunk file(s)")
        print(f"  after:     {after / 1048576:.1f} MiB, {chunks_after} chunk file(s)")
        print(f"  reclaimed: {(before - after) / 1048576:.1f} MiB")
        print(f"  changesets left: {changesets}")
        print(f"  fsck:      {'consistent' if fsck.returncode == 0 else fsck.stdout.strip()[-120:]}")

        ok = (
            deleted.returncode == 0
            and fsck.returncode == 0
            and changesets == 1
            and chunks_after == 0
            and after < before / 4
        )
        print()
        print("PASS" if ok else "FAIL", "deleting a branch reclaims its unique history")
        return 0 if ok else 1
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
