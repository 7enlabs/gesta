#!/usr/bin/env python3
"""`undo --keep` moves the log and leaves the disk, so a commit can be redone differently.

The task "undo the last commit but keep its change in the working tree" had no command: `undo` moved
the branch and the disk together, so the change was gone and the next commit answered "nothing to
snapshot". Measured by hand before this existed. This runs the whole sequence through the binary,
because the unit tests in `ops.rs` work on recorded operations rather than on a real repository.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def run(args, cwd):
    return subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True)


def main() -> int:
    d = tempfile.mkdtemp(prefix="undo-keep-")
    try:
        run(["init"], d)
        open(os.path.join(d, "notes.txt"), "w").write("v1\n")
        if run(["commit", "-m", "first"], d).returncode != 0:
            print("FAIL: the first commit did not land")
            return 1
        open(os.path.join(d, "notes.txt"), "w").write("v2\n")
        if run(["commit", "-m", "second"], d).returncode != 0:
            print("FAIL: the second commit did not land")
            return 1

        undone = run(["undo", "--keep"], d)
        if undone.returncode != 0:
            print(f"FAIL: undo --keep exited {undone.returncode}: {undone.stderr[:200]}")
            return 1
        kept = open(os.path.join(d, "notes.txt")).read()
        if kept != "v2\n":
            print(f"FAIL: undo --keep changed the file on disk: {kept!r}")
            return 1

        again = run(["commit", "-m", "redo"], d)
        if again.returncode != 0:
            print(f"FAIL: committing the kept change failed: {again.stderr[:200]}")
            return 1
        log = run(["log", "--limit", "3"], d).stdout
        if "redo" not in log:
            print("FAIL: the redo commit is not in the log")
            return 1
        if run(["status"], d).stdout.count("clean") == 0:
            print("FAIL: the tree is not clean after redoing the kept change")
            return 1

        print("PASS: undo --keep moves the log, leaves the file, and the change commits again")
        return 0
    finally:
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
