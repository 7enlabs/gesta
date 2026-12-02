#!/usr/bin/env python3
"""Source kept inside `build/` can be tracked, if the repository says so.

`docs/limits.md` said a file under `build/`, `dist/`, `target/`, `node_modules/`, `.venv/` or
`__pycache__/` is never committed and `status` answers "working tree clean" - true, and a repository
that keeps a hand-written `build/Makefile` could not version it at all. Git has no such list: it tracks
whatever is not ignored.

The switch is a file in the store, not a flag on a command, because the answer belongs to the
repository: `.gesta/track-conventions` present means the walk descends into every convention directory.

Both halves are checked here, because a switch that only works in one direction is worse than none:
without the file the directory must stay invisible, with it the file must commit and read back.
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
    return subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, errors="replace")


def main() -> int:
    d = tempfile.mkdtemp(prefix="conventions-")
    try:
        os.makedirs(os.path.join(d, "build"))
        open(os.path.join(d, "build", "Makefile"), "w").write("all:\n\tcc main.c\n")
        open(os.path.join(d, "main.c"), "w").write("int main(void){return 0;}\n")
        run(["init"], d)
        run(["commit", "-m", "first"], d)

        invisible = run(["status"], d).stdout
        if "build/Makefile" in invisible:
            print("FAIL: build/Makefile was visible before the switch")
            return 1
        if run(["show", "main:build/Makefile"], d).returncode == 0:
            print("FAIL: build/Makefile was tracked before the switch")
            return 1
        if "skipped" not in invisible:
            print("FAIL: status did not say it skipped the directory")
            return 1

        open(os.path.join(d, ".gesta", "track-conventions"), "w").write("source lives in build/\n")
        visible = run(["status"], d).stdout
        if "build/Makefile" not in visible:
            print("FAIL: the switch did not make build/Makefile visible")
            return 1
        if run(["commit", "-m", "track build"], d).returncode != 0:
            print("FAIL: committing the tracked directory failed")
            return 1
        shown = run(["show", "main:build/Makefile"], d)
        if shown.returncode != 0 or "cc main.c" not in shown.stdout:
            print(f"FAIL: reading it back gave rc={shown.returncode}")
            return 1
        if "clean" not in run(["status"], d).stdout:
            print("FAIL: the tree is not clean after committing it")
            return 1

        print("PASS: a convention directory is invisible until the repository asks for it, then it commits")
        return 0
    finally:
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
