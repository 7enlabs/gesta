#!/usr/bin/env python3
"""A clean restore must not rewrite files whose bytes already match.

`restore_worktree` used to write every tracked file, so a pull/merge that changed one file gave all
200 files a fresh mtime. The check measures that directly; it is not a proxy through a write counter.
"""

import os
import subprocess
import sys
import tempfile

_PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))


def run(args, cwd):
    return subprocess.run([GESTA] + args, cwd=cwd, capture_output=True, text=True, timeout=300)


def main():
    d = tempfile.mkdtemp(prefix="gesta-restore-mtime-")
    try:
        run(["init"], d)
        for i in range(200):
            with open(os.path.join(d, f"f{i:03}.txt"), "w") as fh:
                fh.write("same bytes\n")
        made = run(["commit", "-m", "base"], d)
        if made.returncode != 0:
            print("FAIL: setup commit failed\n" + made.stdout + made.stderr)
            return 1

        before = {f: os.stat(os.path.join(d, f)).st_mtime_ns for f in os.listdir(d) if f.endswith(".txt")}
        out = run(["restore", "."], d)
        after = {f: os.stat(os.path.join(d, f)).st_mtime_ns for f in before}
        changed = sum(1 for f in before if before[f] != after[f])
        clean = out.returncode == 0 and "0 file(s)" in out.stdout and changed == 0

        # A changed file is still written, and only that one.
        with open(os.path.join(d, "f000.txt"), "w") as fh:
            fh.write("changed bytes\n")
        one = run(["restore", "."], d)
        touched = sum(1 for f in before if os.stat(os.path.join(d, f)).st_mtime_ns != before[f])
        changed_ok = one.returncode == 0 and "1 file(s)" in one.stdout and touched == 1

        print(f"  [{'PASS' if clean else 'FAIL'}] a clean restore keeps every mtime ({changed} changed)")
        print(f"  [{'PASS' if changed_ok else 'FAIL'}] a changed file is still written ({touched} touched)")
        print(f"{int(clean)+int(changed_ok)}/2 restore mtime checks pass")
        return 0 if clean and changed_ok else 1
    finally:
        import shutil
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
