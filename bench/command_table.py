#!/usr/bin/env python3
"""Compare the command table `gesta` offers with the one `git` offers, by asking both.

`docs/git-parity.md` is 755 lines of prose and had never been checked against the commands that exist:
a reader could not tell which of its claims still held. `bench/parity.py` already answers a different
question (does a daily user's workflow work end to end, 87 checks); this one counts the table.

    python3 bench/command_table.py            # the counts and what has no git namesake
    python3 bench/command_table.py --check    # fail if the document quotes stale counts

The document carries

    <!-- parity: 59 gesta commands -->

and `--check` compares that line with what is true now, so a count cannot drift from its source.

Run: python3 bench/command_table.py
"""

import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))
DOC = os.path.join(ROOT, "docs", "git-parity.md")
MARK = re.compile(r"<!-- parity: (\d+) gesta commands")


def gesta_commands():
    out = subprocess.run([ZF, "--help"], capture_output=True, text=True, timeout=120).stdout
    block = out.split("Commands:", 1)[-1]
    names = []
    for line in block.splitlines()[1:]:
        if line.strip().startswith("-"):
            continue
        token = line.strip().split()[0] if line.strip() else ""
        if token and re.fullmatch(r"[a-z][a-z-]*", token):
            names.append(token)
    return sorted(set(names))


def git_commands():
    out = subprocess.run(["git", "help", "-a"], capture_output=True, text=True, timeout=120).stdout
    names = []
    for line in out.splitlines():
        line = line.strip()
        if not line or line.startswith("Available") or "git commands" in line:
            continue
        for token in line.split():
            if re.fullmatch(r"[a-z][a-z-]*", token):
                names.append(token)
    return sorted(set(names))


def main():
    ours, theirs = gesta_commands(), git_commands()
    shared = [c for c in ours if c in theirs]
    only_ours = [c for c in ours if c not in theirs]
    print(f"{len(ours)} gesta commands, {len(shared)} with a same-named git command")
    print(f"\nno same-named git command ({len(only_ours)}): {' '.join(only_ours)}")

    if "--check" not in sys.argv:
        return 0
    text = open(DOC, encoding="utf-8").read()
    found = MARK.search(text)
    if not found:
        print(f"\nno parity line in {os.path.relpath(DOC, ROOT)}; add one", file=sys.stderr)
        return 1
    # Only our own count is asserted. The git side depends on the version of git installed: this check
    # ran green in the container and red on CI because the same command table met a different
    # `git help -a`. A number that moves with somebody else's release notes is reported, not promised.
    said = int(found.group(1))
    if said != len(ours):
        print(f"\nthe document says {said} commands; it is now {len(ours)}", file=sys.stderr)
        return 1
    print("\nthe document quotes the counts that are true now")
    return 0


if __name__ == "__main__":
    sys.exit(main())
