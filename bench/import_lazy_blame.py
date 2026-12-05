#!/usr/bin/env python3
"""Does a deep import finish without rebuilding blame nobody asked for?

`gesta git import` used to end with `rebuild_all_blame`, which walks every path's whole version
chain. On 20,000 files over 20 commits that was 447 seconds of a 480 second import. The import now
records the paths whose blame is owed, and `blame` builds the one path it is asked about.

This builds a git repository of 2,000 files over 12 commits, times the import, then times the first
`blame` of one file, and checks that only that file's blame exists. A clone that rebuilds everything
shows up as a slow import and as 2,000 paths in `blame_ranges`.

Run: python3 bench/import_lazy_blame.py
"""
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
FILES = 2000
COMMITS = 12


def sh(cmd, cwd=None, timeout=300):
    r = subprocess.run(cmd, cwd=cwd, shell=isinstance(cmd, str), capture_output=True, text=True, timeout=timeout)
    return r.returncode, r.stdout + r.stderr


def main():
    root = tempfile.mkdtemp(prefix="import-lazy-blame-")
    git = os.path.join(root, "git")
    store = os.path.join(root, "store")
    try:
        os.makedirs(git)
        sh("git init -q -b main", git)
        sh("git config user.name Tester && git config user.email t@example.com", git)
        for i in range(FILES):
            with open(os.path.join(git, f"f{i:04d}.txt"), "w") as fh:
                fh.write("first line\n")
        sh("git add -A && git commit -qm c0", git)
        for c in range(1, COMMITS):
            for i in range(FILES):
                with open(os.path.join(git, f"f{i:04d}.txt"), "a") as fh:
                    fh.write(f"line {c}\n")
            sh(f"git add -A && git commit -qm c{c}", git)

        os.makedirs(store)
        sh([ZF, "init"], store)
        t0 = time.time()
        rc, out = sh([ZF, "git", "import", git], store, timeout=600)
        import_s = time.time() - t0
        if rc != 0:
            print(out[-1500:])
            print("FAIL the import did not finish")
            return 1

        t1 = time.time()
        rc_b, blamed = sh([ZF, "blame", "f0000.txt"], store, timeout=300)
        blame_s = time.time() - t1
        lines = len([l for l in blamed.splitlines() if l.strip()])

        db = sqlite3.connect(os.path.join(store, ".gesta", "gesta.db"))
        built_paths = db.execute("SELECT COUNT(DISTINCT path) FROM blame_ranges").fetchone()[0]
        pending = db.execute(
            "SELECT COUNT(*) FROM repo_state WHERE key LIKE 'blame_pending:%'"
        ).fetchone()[0]
        db.close()

        print(f"  import {FILES} files x {COMMITS} commits: {import_s:.1f} s")
        print(f"  first blame of one file:        {blame_s:.2f} s")
        print(f"  paths with blame rows:          {built_paths} (of {FILES + 1})")
        print(f"  paths still owed:               {pending}")
        ok = (
            rc_b == 0
            and lines == COMMITS
            and built_paths == 1
            and import_s < 60
        )
        print()
        print("PASS" if ok else "FAIL", "a deep import defers blame to the first reader")
        return 0 if ok else 1
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
