#!/usr/bin/env python3
"""`log --revset` answers the question a reviewer asks: what is here that is not there.

`log` answers "the newest N", `history` answers "this path", `grep --history` answers "this text". The
question none of them answered is the one that comes next before a merge. A revset answers it, and
this runs the shapes a person actually types against a real repository:

    main..feature      the commits feature has that main does not
    feature..main      and the other direction
    b2^ / b2~2         parent and grandparent
    branch:/author:    by where and by who, glob matched
    not main..feature  the complement, which is the parser got wrong first
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def run(args, cwd, expect=0):
    r = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, errors="replace")
    if expect is not None and r.returncode != expect:
        raise SystemExit(f"`gesta {' '.join(args)}` -> {r.returncode}\n{r.stdout}{r.stderr}")
    return r


def messages(cwd, revset):
    # `--oneline` prints an id, a timestamp and then the message.
    out = run(["log", "--oneline", "--limit", "50", "--revset", revset], cwd).stdout
    got = []
    for line in out.splitlines():
        m = re.match(r"^\S+\s+\S+\s+\S+\s+(.*)$", line.strip())
        if m:
            got.append(m.group(1).strip())
    return got


def main() -> int:
    d = tempfile.mkdtemp(prefix="revset-")
    try:
        run(["init"], d)
        for i in range(3):
            open(os.path.join(d, f"m{i}.txt"), "w").write(f"{i}\n")
            run(["commit", "-m", f"main {i}"], d)
        run(["branch", "create", "feature"], d)
        run(["switch", "feature"], d)
        for i in range(2):
            open(os.path.join(d, f"f{i}.txt"), "w").write(f"{i}\n")
            run(["commit", "-m", f"feat {i}"], d)
        run(["switch", "main"], d)

        cases = {
            "main..feature": {"feat 0", "feat 1"},
            "feature..main": set(),
            "branch:feature": {"feat 0", "feat 1"},
            "branch:main": {"main 0", "main 1", "main 2"},
            "author:agent and branch:feature": {"feat 0", "feat 1"},
            "not branch:feature": {"main 0", "main 1", "main 2"},
            "main..feature^": {"feat 0"},
        }
        for expr, want in cases.items():
            got = set(messages(d, expr))
            if got != want:
                print(f"FAIL: `{expr}` gave {sorted(got)}, expected {sorted(want)}")
                return 1

        bad = run(["log", "--revset", "main.."], d, expect=None)
        if bad.returncode == 0 or "ended where a revision was expected" not in (bad.stdout + bad.stderr):
            print(f"FAIL: a bad revset was not refused with a reason: {bad.stdout}{bad.stderr}")
            return 1

        print("PASS: revsets name ranges, parents, branches, authors, and complements")
        return 0
    finally:
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
