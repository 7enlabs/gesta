#!/usr/bin/env python3
"""`undo` says what it did to the disk, including what it deleted.

`materialise` returned one number - the size of the tree it wrote - and `undo` printed it as
"file(s) written". So an undo that **deleted every tracked file** reported zero:

    undo   rc 0   "undid commit cs449f34e86606 (operation 1, 0 file(s) written)"
    files  ['.gesta']      <- a.txt was gone

Deletion is not a write, so one number could not describe it, and reporting zero made a destructive
undo read like a no-op. That is how a repository with 39 files lost all of them to a probe that was
only asking whether `--json` was supported.

Measured after the fix, three files committed then undone and redone:

    undo   "undid ... (operation 1, 0 file(s) written, 3 removed)"    tree: []
    redo   "redid ... (operation 1, 3 file(s) written, 0 removed)"    tree: a, b, c

The check is that the message names the deletions, and that undo then redo round-trips the tree.

Run: python3 bench/undo_reports_deletions.py
"""

import os
import re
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
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=180)


def tracked(d):
    return sorted(f for f in os.listdir(d) if f.endswith(".txt"))


def main():
    d = tempfile.mkdtemp(prefix="gesta-undo-")
    try:
        zf(d, "init")
        for name in ("a", "b", "c"):
            with open(os.path.join(d, f"{name}.txt"), "w") as fh:
                fh.write(f"{name}\n")
        note(zf(d, "changeset", "create", "three files", "--commit").returncode == 0,
             "three files committed")
        note(tracked(d) == ["a.txt", "b.txt", "c.txt"], "the tree holds them", str(tracked(d)))

        undo = zf(d, "undo")
        msg = (undo.stdout + undo.stderr).strip()
        note(undo.returncode == 0, "undo succeeds", msg[:80])
        # The number that matters: the message must name 3 removals, not 0 writes.
        m = re.search(r"(\d+) file\(s\) written, (\d+) removed", msg)
        note(m is not None, "the message reports writes and removals separately", msg[:100])
        if m:
            written, removed = int(m.group(1)), int(m.group(2))
            note(removed == 3, "undo reports the three files it removed", msg[:100])
            note(written == 0, "undo does not claim it wrote files", msg[:100])
        note(tracked(d) == [], "the files really are gone", str(tracked(d)))

        redo = zf(d, "redo")
        rmsg = (redo.stdout + redo.stderr).strip()
        note(redo.returncode == 0, "redo succeeds", rmsg[:80])
        m2 = re.search(r"(\d+) file\(s\) written, (\d+) removed", rmsg)
        note(m2 is not None and int(m2.group(1)) == 3,
             "redo reports the three files it wrote", rmsg[:100])
        note(tracked(d) == ["a.txt", "b.txt", "c.txt"], "the tree came back", str(tracked(d)))
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\nundo and redo say what they did to the disk")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
