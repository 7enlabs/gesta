#!/usr/bin/env python3
"""How many refs a real repository has, and how many of them are `refs/pull/*`.

`docs/limits.md` and `docs/migrating-from-git.md` said "177 of 245 refs in a real repository were
refs/pull/*, and listing them produced 89 KB". Neither number reproduced: `7enlabs/gesta` answers 370
of 510 (32 KB) and `jquery/jquery` 5,286 of 5,465 (325 KB) on the day this was written. A frozen count
in prose rots the moment the next pull request opens, so the claim that survives is the shape - pull
refs are the majority, and listing them costs tens to hundreds of kilobytes - and the exact numbers
live here, dated.

Run: python3 bench/ref_counts.py [url ...]

Not a gate step on purpose: it needs the network and a healthy remote, and a red gate caused by
GitHub's latency teaches nothing about this tool.
"""

from __future__ import annotations

import subprocess
import sys

DEFAULT = ("https://github.com/7enlabs/gesta", "https://github.com/jquery/jquery")


def counts(url: str) -> tuple[int, int, int]:
    out = subprocess.run(["git", "ls-remote", url], capture_output=True, text=True,
                         errors="replace", timeout=180)
    if out.returncode != 0:
        raise SystemExit(f"git ls-remote {url} failed: {out.stderr.strip()[:200]}")
    refs = [line for line in out.stdout.splitlines() if line.strip()]
    pull = [line for line in refs if "refs/pull/" in line]
    return len(refs), len(pull), len(out.stdout)


def main(argv: list) -> int:
    urls = argv or list(DEFAULT)
    failures = []
    print(f"  {'repository':44} {'refs':>6} {'pull':>6} {'share':>7} {'bytes':>8}")
    for url in urls:
        total, pull, size = counts(url)
        share = pull / total if total else 0.0
        print(f"  {url:44} {total:6} {pull:6} {share:6.0%} {size:8}")
        if share < 0.5:
            failures.append(f"{url}: only {share:.0%} of refs are pull refs")
        if size < 10_000:
            failures.append(f"{url}: ls-remote printed only {size} bytes")
    if failures:
        print("FAIL: " + "; ".join(failures))
        return 1
    print("PASS: pull refs are the majority of every repository measured, and listing them is not free")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
