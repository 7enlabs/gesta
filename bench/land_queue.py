#!/usr/bin/env python3
"""The land queue lands a series in order, refuses a branch that moved, and stops at a conflict.

`land` already refuses a target that moved between reading and writing, which is the guard one landing
needs. Nothing recorded that branch B was meant to land after branch A, so a series of reviewed changes
landed in whatever order someone typed them and the later ones failed against a target the earlier ones
had moved.

Three properties, and each is checked because each one is the reason the queue exists:

1. order: two branches queued A then B land as A then B, and both appear on the target;
2. review: a branch that gained a commit after it was queued is refused, not landed, and stays queued;
3. stop: a conflict stops the queue instead of skipping the entry, and everything behind it stays.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def run(args, cwd, expect=0):
    r = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, errors="replace")
    if expect is not None and r.returncode != expect:
        raise SystemExit(
            f"`gesta {' '.join(args)}` returned {r.returncode}, expected {expect}\n"
            f"{r.stdout}{r.stderr}"
        )
    return r


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True) if os.path.dirname(path) else None
    open(path, "w").write(text)


def commit(cwd, message):
    run(["commit", "-m", message], cwd)


def main() -> int:
    d = tempfile.mkdtemp(prefix="land-queue-")
    try:
        run(["init"], d)
        write(os.path.join(d, "a.txt"), "one\ntwo\n")
        commit(d, "base")

        # 1. order
        run(["branch", "create", "feature-a"], d)
        run(["switch", "feature-a"], d)
        write(os.path.join(d, "from_a.txt"), "a\n")
        commit(d, "a")
        run(["switch", "main"], d)
        run(["branch", "create", "feature-b"], d)
        run(["switch", "feature-b"], d)
        write(os.path.join(d, "from_b.txt"), "b\n")
        commit(d, "b")
        run(["switch", "main"], d)

        run(["queue", "add", "feature-a"], d)
        run(["queue", "add", "feature-b"], d)
        listed = run(["queue", "list"], d).stdout
        if "1. feature-a" not in listed or "2. feature-b" not in listed:
            print(f"FAIL: the queue did not keep the order\n{listed}")
            return 1
        out = run(["queue", "land"], d).stdout
        if "2 branch(es) landed in order" not in out:
            print(f"FAIL: landing did not report two landed branches\n{out}")
            return 1
        for name in ("from_a.txt", "from_b.txt"):
            if run(["show", f"main:{name}"], d).returncode != 0:
                print(f"FAIL: {name} is not on main after landing")
                return 1
        if "empty" not in run(["queue", "list"], d).stdout:
            print("FAIL: the queue is not empty after landing everything")
            return 1

        # 2. review: the branch moved after it was queued
        run(["branch", "create", "feature-c"], d)
        run(["switch", "feature-c"], d)
        write(os.path.join(d, "from_c.txt"), "c\n")
        commit(d, "c")
        run(["switch", "main"], d)
        run(["queue", "add", "feature-c"], d)
        run(["switch", "feature-c"], d)
        write(os.path.join(d, "late.txt"), "late\n")
        commit(d, "a commit nobody reviewed")
        run(["switch", "main"], d)
        refused = run(["queue", "land"], d, expect=None)
        if refused.returncode == 0:
            print("FAIL: a branch that moved after it was queued was landed")
            return 1
        if "moved since it was queued" not in (refused.stdout + refused.stderr):
            print(f"FAIL: the refusal did not say why\n{refused.stdout}{refused.stderr}")
            return 1
        if "feature-c" not in run(["queue", "list"], d).stdout:
            print("FAIL: the refused entry left the queue")
            return 1
        run(["queue", "clear"], d)

        # 3. stop: a conflict halts the queue and keeps what is behind it
        run(["branch", "create", "feature-d"], d)
        run(["switch", "feature-d"], d)
        write(os.path.join(d, "a.txt"), "feature change\n")
        commit(d, "d")
        run(["switch", "main"], d)
        write(os.path.join(d, "a.txt"), "main change\n")
        commit(d, "main moves the same line")
        run(["queue", "add", "feature-d"], d)
        run(["queue", "add", "feature-b"], d)
        stopped = run(["queue", "land"], d, expect=None)
        if stopped.returncode == 0:
            print("FAIL: a conflicting branch landed")
            return 1
        listed = run(["queue", "list"], d).stdout
        if "feature-d" not in listed or "feature-b" not in listed:
            print(f"FAIL: the queue skipped past the conflict\n{listed}")
            return 1
        if "main change" not in run(["show", "main:a.txt"], d).stdout:
            print("FAIL: the target moved despite the conflict")
            return 1

        print("PASS: the queue lands in order, refuses a branch that moved, and stops at a conflict")
        return 0
    finally:
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
