#!/usr/bin/env python3
"""`brief` must describe every state an agent can arrive in, in one call.

`brief` is the command an agent runs before its first edit. If a field is missing or wrong for one
state, the agent does not fail loudly - it runs three more commands to find out what `brief` would have
told it, which is exactly the cost `brief` exists to remove.

So this checks each state against the answer that state needs:

    clean            next=ready,       changed=0, no pending
    dirty            next=commit-work, changed>0, advice names the next command
    stashed          stashes=1,        changed back to 0 (the stash reset the tree)
    pending          pending=1,        next=commit-pending
    conflicted       conflicts lists the path, next is not "ready"

A field that exists but always holds the same value is worse than a missing one: it reads as an answer.
The check therefore asserts values, not key presence.

Run: python3 bench/brief_states.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

REQUIRED = {
    "schema", "branch", "head", "changed", "next", "advice",
    "conflicts", "pending", "rebase_pending", "stale", "stashes",
}

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=120)


def brief(cwd):
    r = zf(cwd, "brief", "--json")
    if r.returncode != 0:
        return None, f"rc {r.returncode}: {(r.stdout + r.stderr).strip()[:80]}"
    try:
        return json.loads(r.stdout), ""
    except Exception as e:
        return None, f"not JSON: {e}"


def main():
    d = tempfile.mkdtemp(prefix="gesta-brief-")
    try:
        zf(d, "init")
        open(os.path.join(d, "base.txt"), "w").write("base\n")
        zf(d, "changeset", "create", "c1", "--commit")

        doc, err = brief(d)
        note(doc is not None, "brief answers with JSON", err)
        if doc is None:
            return 1
        missing = REQUIRED - set(doc)
        note(not missing, "every documented field is present", ", ".join(sorted(missing)))
        note(doc.get("next") == "ready", "clean: next is ready", str(doc.get("next")))
        note(doc.get("changed") == 0, "clean: nothing is changed", str(doc.get("changed")))

        open(os.path.join(d, "base.txt"), "w").write("modified\n")
        doc, _ = brief(d)
        note(doc.get("next") == "commit-work", "dirty: next is commit-work", str(doc.get("next")))
        note(doc.get("changed", 0) > 0, "dirty: changed is not zero", str(doc.get("changed")))
        note(bool(doc.get("advice")), "dirty: advice says what to do next", str(doc.get("advice"))[:60])

        zf(d, "stash", "save", "--message", "bench")
        doc, _ = brief(d)
        note(doc.get("stashes") == 1, "stashed: stashes is 1", str(doc.get("stashes")))
        note(doc.get("changed") == 0, "stashed: the tree is back at the head", str(doc.get("changed")))

        open(os.path.join(d, "p.txt"), "w").write("p\n")
        zf(d, "changeset", "create", "pending one")
        doc, _ = brief(d)
        note(len(doc.get("pending") or []) == 1, "pending: one pending changeset",
             str(len(doc.get("pending") or [])))
        note(doc.get("next") == "commit-pending", "pending: next is commit-pending", str(doc.get("next")))
        zf(d, "changeset", "commit")

        # A conflict, made by two branches editing one line.
        zf(d, "branch", "create", "other")
        zf(d, "branch", "switch", "other")
        open(os.path.join(d, "base.txt"), "w").write("other\n")
        zf(d, "changeset", "create", "o", "--commit")
        zf(d, "branch", "switch", "main")
        open(os.path.join(d, "base.txt"), "w").write("main\n")
        zf(d, "changeset", "create", "m", "--commit")
        zf(d, "merge", "other")
        doc, _ = brief(d)
        conflicts = doc.get("conflicts") or []
        note(len(conflicts) == 1, "conflicted: one conflicted path", str(conflicts)[:60])
        note("base.txt" in json.dumps(conflicts), "conflicted: the path is named", json.dumps(conflicts)[:60])
        note(doc.get("next") != "ready", "conflicted: next is not ready", str(doc.get("next")))
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\nbrief describes every state correctly")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
