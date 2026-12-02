#!/usr/bin/env python3
"""`--json` means one document on stdout, including when the command refuses to run.

Measured before this bench, on a fixture, one command at a time:

    remote list --json    stdout: "no remotes configured" then {"schema":"gesta@1","error":...}
    hook list --json      stdout: six "absent <hook>" lines then the same object
    bisect status --json  stdout: "no bisect running" then the object
    key list --json       stdout: two sentences then the object
    changeset diff --json stdout: empty, clap's English on stderr
    notifications show --json (same shape)
    changeset --json      clap's English on stderr, nothing on stdout

A parser reading stdout got prose and then JSON, or nothing at all, and the exit code said failure
after the prose had already looked like a result. The rule is one document, on stdout, whenever the
flag was given - a refusal is a document too.

Run: python3 bench/json_refusal.py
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
    d = tempfile.mkdtemp(prefix="jsonrefusal-")
    try:
        run(["init"], d)
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("one\n")
        run(["changeset", "create", "c1", "--commit"], d)

        cases = [
            ("hook list", ["hook", "list"]),
            ("bisect status", ["bisect", "status"]),
            ("key list", ["key", "list"]),
            ("changeset diff", ["changeset", "diff"]),
            ("notes show", ["notes", "show"]),
            ("the group itself", ["changeset"]),
        ]
        for name, args in cases:
            r = run(args + ["--json"], d)
            text = r.stdout.strip()
            parsed = None
            try:
                parsed = json.loads(text)
            except Exception:
                parsed = None
            note(r.returncode == 2, f"{name} --json refuses", f"rc {r.returncode}")
            note(parsed is not None and isinstance(parsed, dict),
                 f"{name} --json writes one document on stdout",
                 text[:60] if parsed is None else "")
            note(bool(parsed) and parsed.get("error", {}).get("code") == "usage",
                 f"{name} --json says why", str(parsed.get("error", {}).get("code")) if parsed else "")
            # The text form must still explain itself: the fix is the document, not silence.
            t = run(args, d)
            note(t.stdout.strip() != "" or t.stderr.strip() != "",
                 f"{name} without --json still says something", f"rc {t.returncode}")

        # `remote list` used to be in the list above. It has a document of its own now - the contract
        # file had `<not json>` recorded for it, which is a defect written down as a promise.
        r = run(["remote", "list", "--json"], d)
        note(r.returncode == 0, "remote list answers with a document", f"rc {r.returncode}")
        note(r.stdout.strip().startswith("["), "and it is an array", r.stdout.strip()[:30])

        # `--help` is not a refusal and keeps clap's text, on stdout, with a zero status.
        h = run(["--json", "--help"], d)
        note(h.returncode == 0 and "Usage" in (h.stdout + h.stderr),
             "--help is still help", f"rc {h.returncode}")
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\none document, whatever the command decided")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
