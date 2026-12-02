#!/usr/bin/env python3
"""The guide names real commands, stays one screen, and covers what the model failed on.

`gesta guide` exists because a free model solved 6/6 everyday tasks through git and 2/6 through this
tool, and a verbose transcript showed it inventing flags rather than reading help. The guide is a
curated first screen; this checks the three ways it can rot: a name that is not a command, a size that
turns it into a manual, or a missing verb from the tasks it was written for.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))

# The verbs the six measured tasks needed and the model could not find.
NEEDED = ["init", "status", "changeset", "switch", "merge", "stash", "undo", "remote"]


def main() -> int:
    out = subprocess.run([GESTA, "guide"], capture_output=True, text=True)
    if out.returncode != 0:
        print(f"FAIL: gesta guide exited {out.returncode}: {out.stderr[:200]}")
        return 1
    text = out.stdout
    if len(text) > 1000:
        print(f"FAIL: the guide is {len(text)} characters; a first screen is not a manual")
        return 1

    listed = set(re.findall(r"^gesta ([a-z][a-z-]*)", text, re.M))
    top = subprocess.run([GESTA, "--help"], capture_output=True, text=True).stdout
    known = set(re.findall(r"^  ([a-z][a-z-]*) ", top, re.M))
    unknown = sorted(listed - known)
    if unknown:
        print(f"FAIL: the guide names commands that do not exist: {unknown}")
        return 1

    missing = [v for v in NEEDED if v not in listed]
    if missing:
        print(f"FAIL: the guide omits {missing}, which the measured tasks needed")
        return 1

    print(f"PASS: {len(listed)} commands, {len(text)} characters, every name real")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
