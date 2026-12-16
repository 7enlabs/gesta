#!/usr/bin/env python3
"""No tracked file carries a merge conflict marker.

Two markers once sat in a documentation page through a merge and a release because nothing checked: the merge
resolved by keeping both sides and left the fences behind, and every later gate passed over them. A
document with `=======` in it is worse than a missing one - it reads as a decision nobody made.

Scanned here rather than left to review, because a reviewer reads a diff and the markers are only
visible in the file they were merged into.
"""

from __future__ import annotations

import os
import subprocess
import sys

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# The exact fence shapes git writes. `=======` is deliberately anchored to the whole line: a markdown
# underline of equals signs is legal text and not a conflict.
MARKERS = ("<<<<<<< ", ">>>>>>> ", "||||||| ")


def main() -> int:
    listing = subprocess.run(
        ["git", "ls-files", "*.md", "*.rs", "*.py", "*.toml", "*.yml"],
        cwd=PROJECT, capture_output=True, text=True, errors="replace",
    )
    if listing.returncode != 0:
        print("FAIL: git ls-files did not run")
        return 1
    bad = []
    for rel in listing.stdout.splitlines():
        path = os.path.join(PROJECT, rel)
        try:
            text = open(path, encoding="utf-8", errors="replace").read()
        except OSError:
            continue
        for n, line in enumerate(text.splitlines(), 1):
            if line.strip() == "=======" or any(line.startswith(m) for m in MARKERS):
                bad.append(f"{rel}:{n}")
    if bad:
        print("FAIL: merge conflict markers in " + ", ".join(bad[:8]))
        return 1
    print("PASS: no merge conflict markers in the tracked files")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
