#!/usr/bin/env python3
"""The pre-push hook refuses a stale bench index, and lets a current one through.

The hook is a shell file nobody executes on purpose: if it is wrong, the failure appears as a push
that either blocks for the wrong reason or does not block at all, and both are discovered at the worst
moment. This runs the real .githooks/pre-push against a scratch repository: stale index, push, expect
refusal; regenerate, push, expect success.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HOOK = ROOT / ".githooks"


def run(cmd, cwd, check=False):
    r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    if check and r.returncode != 0:
        raise SystemExit(f"{' '.join(cmd)} failed: {r.stdout}{r.stderr}")
    return r


    hook = HOOK / "pre-push"
    if not hook.is_file() or not os.access(hook, os.X_OK):
        # Git skips a hook that is not executable and prints a hint nobody reads in a push log. The
        # failure it causes is the opposite of the one this test exists for: a stale index goes
        # through, and the guard reports itself as present.
        print(f"FAIL: {hook} is not executable (git commit --chmod=+x or update-index --chmod=+x)")
        return 1

def main() -> int:
    tmp = Path(tempfile.mkdtemp(prefix="prepush-"))
    try:
        work, remote = tmp / "work", tmp / "remote.git"
        (work / "bench").mkdir(parents=True)
        (work / "docs").mkdir()
        shutil.copy2(ROOT / "bench" / "index.py", work / "bench" / "index.py")
        (work / "bench" / "alpha.py").write_text('"""One script, one line."""\n')
        # Deliberately stale: the index names a script that is not there.
        (work / "docs" / "bench-index.md").write_text("# Bench index\n\ngone.py - not here\n")
        run(["git", "init", "--bare", "-q", str(remote)], tmp, check=True)
        run(["git", "init", "-q"], work, check=True)
        run(["git", "config", "user.email", "hook@test"], work, check=True)
        run(["git", "config", "user.name", "hook"], work, check=True)
        run(["git", "config", "core.hooksPath", str(HOOK)], work, check=True)
        run(["git", "add", "-A"], work, check=True)
        run(["git", "commit", "-qm", "first"], work, check=True)
        run(["git", "remote", "add", "origin", str(remote)], work, check=True)

        stale = run(["git", "push", "-q", "origin", "HEAD:refs/heads/main"], work)
        if stale.returncode == 0:
            print("FAIL: a stale bench index was pushed")
            return 1
        if "bench-index.md is stale" not in (stale.stdout + stale.stderr):
            print(f"FAIL: refused for the wrong reason: {stale.stdout}{stale.stderr}")
            return 1

        run([sys.executable, "bench/index.py"], work, check=True)
        run(["git", "add", "-A"], work, check=True)
        run(["git", "commit", "-qm", "index"], work, check=True)
        fresh = run(["git", "push", "-q", "origin", "HEAD:refs/heads/main"], work)
        if fresh.returncode != 0:
            print(f"FAIL: a current index was refused: {fresh.stdout}{fresh.stderr}")
            return 1
        print("PASS: stale index refused, regenerated index accepted")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
