#!/usr/bin/env python3
"""What a caller learns from a failure: the right exit code, and an answer to the question asked.

Two defects measured on a fixture:

    gesta show cs21b7b2485b2b   rc 3  "cs21b7b2485b2b was read as a file, and no file by that name
                                       is at main" - a true sentence about a question nobody asked
    gesta checkout nope.txt     rc 2  "no committed version of nope.txt"
    gesta restore nope.txt      rc 2  same

The table says not-found is 3 and usage is 2, so a missing file was reported as a mistake in how the
command was typed. And `show <changeset>` is what a git user types; it answered about a path.

Fixed: `show` resolves a changeset id to that changeset - the document `changeset diff <id>` prints -
and a missing file is not-found.

Run: python3 bench/what_a_failure_says.py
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


def run(args, cwd):
    return subprocess.run([ZF] + args, cwd=cwd, capture_output=True, text=True, timeout=120,
                          stdin=subprocess.DEVNULL)


def main():
    d = tempfile.mkdtemp(prefix="failure-codes-")
    try:
        run(["init"], d)
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("one\n")
        run(["changeset", "create", "c1", "--commit"], d)
        listing = json.loads(run(["log", "--json"], d).stdout)
        cs = listing[0]["id"]

        r = run(["show", cs], d)
        note(r.returncode == 0, "show answers a changeset id", f"rc {r.returncode}")
        note(cs in r.stdout and "changeset" in r.stdout, "and names it", r.stdout.strip().splitlines()[0][:50]
             if r.stdout.strip() else "")

        r = run(["show", cs, "--json"], d)
        doc = None
        try:
            doc = json.loads(r.stdout)
        except Exception:
            doc = None
        note(doc is not None and doc.get("changeset") == cs, "show --json answers in one document",
             (r.stdout or "")[:50])

        r = run(["show", "a.txt"], d)
        note(r.returncode == 0 and r.stdout.strip() == "one", "a file is still a file", r.stdout.strip()[:20])

        for name, args in (("show", ["show", "nope.txt"]), ("checkout", ["checkout", "nope.txt"]),
                           ("restore", ["restore", "nope.txt"])):
            r = run(args, d)
            note(r.returncode == 3, f"{name} of a missing path is not-found", f"rc {r.returncode}")

        r = run(["switch", "nope"], d)
        note(r.returncode == 3, "a missing branch is not-found too", f"rc {r.returncode}")

        r = run(["status", "--nope"], d)
        note(r.returncode == 2, "a bad flag is still a usage mistake", f"rc {r.returncode}")
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\nthe code says what happened, and the answer is to the question asked")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
