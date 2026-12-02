#!/usr/bin/env python3
"""The thresholds page and the thresholds table agree about what is not passing.

`docs/thresholds.md` said `status.100k` was 310 ms against a 150 ms budget, `OVER`, and that
`git.import.100k` had no measurement. By the time anyone read it the table said 47 ms `within` and
55.4 s `within`, a new row (`agent.tool_ab`, 3,410 ms against 1,200) was the only one over, and
`grep.history` was the row with no measurement at all. A page that keeps a failure alive after it was
fixed teaches the wrong lesson; a page that hides a new one teaches nothing.

The comparison is by paragraph, because these sentences wrap: any paragraph naming a row and the word
`OVER` is a claim that the row is over, and the page must make exactly the claims the table does.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PAGE = os.path.join(PROJECT, "docs", "thresholds.md")
TABLE = os.path.join(PROJECT, "bench", "thresholds.py")

ROW = re.compile(r"`([a-z][a-z0-9_]*\.[a-z0-9_.]+)`")


def claims(text: str, token: str) -> set:
    found = set()
    # A bullet is a claim unit as much as a paragraph: these sentences wrap and share blank lines.
    for para in re.split(r"\n(?=\s*- )|\n\s*\n", text):
        if token not in para:
            continue
        found.update(ROW.findall(para))
    return found


def verdicts() -> tuple[set, set]:
    out = subprocess.run([sys.executable, TABLE], cwd=PROJECT, capture_output=True, text=True,
                         errors="replace")
    if out.returncode != 0:
        raise SystemExit(f"bench/thresholds.py exited {out.returncode}")
    over, unmeasured = set(), set()
    for line in out.stdout.splitlines():
        parts = line.split()
        if not parts or parts[0] in ("threshold",) or parts[0].startswith("-"):
            continue
        if " OVER" in line:
            over.add(parts[0])
        if "NOT MEASURED" in line:
            unmeasured.add(parts[0])
    return over, unmeasured


def main() -> int:
    text = open(PAGE, encoding="utf-8", errors="replace").read()
    doc_over = claims(text, "`OVER`")
    doc_unmeasured = claims(text, "`NOT MEASURED`")
    table_over, table_unmeasured = verdicts()

    problems = []
    if doc_over != table_over:
        problems.append(f"OVER: page says {sorted(doc_over)}, table says {sorted(table_over)}")
    if doc_unmeasured != table_unmeasured:
        problems.append(
            f"no measurement: page says {sorted(doc_unmeasured)}, table says {sorted(table_unmeasured)}")
    if problems:
        print("FAIL: the thresholds page and the table disagree - " + "; ".join(problems))
        return 1
    print(f"PASS: page and table agree ({len(table_over)} over, {len(table_unmeasured)} unmeasured)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
