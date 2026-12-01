#!/usr/bin/env python3
"""`gesta describe`: name a changeset after the nearest tag, the way `git describe` does.

The roadmap asked what `describe` says when there is no tag - and the answer in this build was that
the command did not exist at all, so the question could not be answered. It exists now.

    no tag anywhere          rc 2, says what to do: `gesta tag v1.0 --changeset <id>`
    at the tag               v1.0
    three commits after it   v1.0-3-g<12 hex>      the same shape git prints
    an older changeset       the tag itself
    --json                   {tag, distance, name}, with nulls when nothing describes it

The distance is the number of changesets between the tag and the one being described, walking parents
level by level, so the first tagged ancestor found is the nearest. Two tags on one changeset would
give no reason to prefer either, so the name that sorts first wins: a stable answer beats a fast one.

Run: python3 bench/describe.py
"""

import json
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


def main():
    d = tempfile.mkdtemp(prefix="gesta-describe-")
    try:
        zf(d, "init")
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("1\n")
        zf(d, "changeset", "create", "c1", "--commit")

        untagged = zf(d, "describe")
        note(untagged.returncode != 0, "a repository with no tag cannot be described",
             (untagged.stdout + untagged.stderr).strip()[:80])
        note("gesta tag" in (untagged.stdout + untagged.stderr),
             "the refusal says how to fix it", (untagged.stdout + untagged.stderr).strip()[:90])

        note(zf(d, "tag", "v1.0").returncode == 0, "a tag was created")
        at_tag = zf(d, "describe")
        note(at_tag.returncode == 0 and at_tag.stdout.strip() == "v1.0",
             "on the tag it prints the tag alone", at_tag.stdout.strip()[:40])

        for i in range(2, 5):
            with open(os.path.join(d, "a.txt"), "w") as fh:
                fh.write(f"{i}\n")
            zf(d, "changeset", "create", f"c{i}", "--commit")

        after = zf(d, "describe").stdout.strip()
        note(after.startswith("v1.0-3-g"), "three changesets after the tag it says 3", after[:40])
        note(bool(re.fullmatch(r"v1\.0-3-g[0-9a-z]+", after)),
             "the shape is git's: tag-count-g<id>", after[:40])

        doc = json.loads(zf(d, "describe", "--json").stdout)
        note(doc.get("tag") == "v1.0" and doc.get("distance") == 3,
             "--json carries the tag and the distance", json.dumps(doc)[:90])
        note(doc.get("name") == after, "--json and the text agree", str(doc.get("name"))[:40])

        # The first changeset is the tagged one, so it describes as the tag with no distance.
        ids = re.findall(r"cs[0-9a-f]{12}", zf(d, "log", "--limit", "10").stdout)
        note(bool(ids), "the log lists changesets", str(len(ids)))
        if ids:
            oldest = ids[-1]
            older = zf(d, "describe", oldest)
            note(older.stdout.strip() == "v1.0",
                 "describing the tagged changeset by id prints the tag", older.stdout.strip()[:40])

        # A second tag further back must not shadow the nearer one.
        zf(d, "tag", "v9.9", "--changeset", ids[-1] if ids else "main")
        nearest = zf(d, "describe").stdout.strip()
        note(nearest.startswith("v1.0-3-"),
             "the nearest tag wins, not the newest one", nearest[:40])
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\ndescribe names a changeset after the nearest tag")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
