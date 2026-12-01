#!/usr/bin/env python3
"""gesta -> git -> gesta: does a round trip keep the history and the content?

`export` producing a repo git accepts was already measured; importing it back was not. The questions
this answers, in order of how bad a failure would be:

  1. Does `git fsck` accept the exported repository?      (an export nobody can check out is not an export)
  2. Does the imported history hold the same number of changesets?
  3. Do the file lists match?
  4. Does every file hold the same bytes?
  5. Are the changeset messages the same, in the same order?

A mismatch in (3) or (4) is data loss. A mismatch in (5) is history that reads differently after a
migration, which is what makes a migration hard to trust.

Run: python3 bench/git_roundtrip.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=200)


def tree(cwd):
    return sorted(l.strip() for l in zf(cwd, "ls").stdout.splitlines() if l.strip())


def contents(cwd):
    return {p: zf(cwd, "show", f"main:{p}").stdout for p in tree(cwd)}


def messages(cwd):
    """The message of every changeset, newest first.

    `log --json` answers with a bare array, not an object with a `changesets` key - the first version
    of this function assumed the wrapper and reported "0 messages" for a history that had twelve, which
    read as data loss and was a parser bug in the bench.
    """
    try:
        doc = json.loads(zf(cwd, "log", "--json").stdout)
        rows = doc if isinstance(doc, list) else doc.get("changesets", [])
        return [c.get("message") for c in rows]
    except Exception:
        return None


def main():
    base = tempfile.mkdtemp(prefix="gesta-rt-")
    src, dst, gdir = (os.path.join(base, n) for n in ("src", "dst", "git"))
    os.makedirs(src)
    os.makedirs(dst)
    try:
        zf(src, "init")
        # Twelve commits touching two files each: history and tree both matter, and a round trip that
        # kept only the head tree would still show twelve rows with one file each.
        for i in range(12):
            open(os.path.join(src, f"a{i % 4}.txt"), "w").write(f"a payload {i}\n" * 5)
            open(os.path.join(src, f"b{i % 3}.txt"), "w").write(f"b payload {i}\n" * 3)
            zf(src, "changeset", "create", f"c{i}", "--commit")

        r = zf(src, "git", "export", gdir)
        note(r.returncode == 0, "export succeeds", (r.stdout + r.stderr).strip()[:80])
        if r.returncode != 0:
            return 1

        fs = subprocess.run(["git", "-C", gdir, "fsck", "--no-progress"],
                            capture_output=True, text=True, timeout=200)
        note(fs.returncode == 0, "git fsck accepts the exported repository",
             (fs.stdout + fs.stderr).strip()[:80] or "clean")

        count = subprocess.run(["git", "-C", gdir, "rev-list", "--count", "HEAD"],
                               capture_output=True, text=True, timeout=200).stdout.strip()
        note(count == "12", "the exported repository holds every commit", f"{count} commits")

        zf(dst, "init")
        r = zf(dst, "git", "import", gdir)
        note(r.returncode == 0, "import succeeds", (r.stdout + r.stderr).strip().splitlines()[0][:80]
             if (r.stdout + r.stderr).strip() else "")

        want, got = tree(src), tree(dst)
        note(want == got, "the file list survives", f"{len(want)} files")

        cs, cd = contents(src), contents(dst)
        differing = [p for p in set(cs) | set(cd) if cs.get(p) != cd.get(p)]
        note(not differing, "every file holds the same bytes", ", ".join(differing[:3]))

        ms, md = messages(src), messages(dst)
        note(ms is not None and ms == md, "the messages survive, in order", f"{len(ms or [])} messages")
    finally:
        shutil.rmtree(base, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\nround trip is clean")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
