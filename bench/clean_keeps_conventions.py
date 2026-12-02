#!/usr/bin/env python3
"""`clean --ignored` deleted a file somebody wrote.

The walk steps over `build/`, `dist/`, `target/`, `node_modules/` and friends as convention
directories, and with every ignore rule dropped those files looked exactly like build output. Measured
on a repository holding a hand-written `build/Makefile`:

    clean --ignored --force     rc 0, "removed 1 file(s), 42 byte(s) freed"
    build/Makefile after        gone

Git deletes only what an ignore rule names; a directory it never looked inside is not a verdict on the
files there. A file somebody wrote is not recoverable after `--force`, so the guard is:

    a convention directory is skipped unless the caller names a path inside it

which is the one signal that they meant these particular files.

Run: python3 bench/clean_keeps_conventions.py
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


def main():
    d = tempfile.mkdtemp(prefix="gesta-clean-")
    try:
        def run(*a):
            return subprocess.run([ZF, *a], cwd=d, capture_output=True, text=True, timeout=180)

        run("init")
        with open(os.path.join(d, "main.c"), "w") as fh:
            fh.write("int main(){return 0;}\n")
        run("changeset", "create", "c", "--commit")
        for rel in ("build/Makefile", "dist/app.bin", "trace.tmp"):
            p = os.path.join(d, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w") as fh:
                fh.write("x\n")

        r = run("clean", "--ignored", "--force")
        note(r.returncode == 0, "clean --ignored --force succeeds",
             (r.stdout + r.stderr).strip().splitlines()[0][:50])
        note(os.path.exists(os.path.join(d, "build", "Makefile")),
             "a file in build/ survives when no path is named")
        note(os.path.exists(os.path.join(d, "dist", "app.bin")),
             "a file in dist/ survives when no path is named")
        note(not os.path.exists(os.path.join(d, "trace.tmp")),
             "an ignored file outside a convention directory is still removed")
        note("kept" in (r.stdout + r.stderr) and "convention" in (r.stdout + r.stderr),
             "clean says what it kept and why",
             (r.stdout + r.stderr).strip().splitlines()[-1][:60])

        r = run("clean", "--ignored", "--json")
        try:
            doc = json.loads(r.stdout)
        except json.JSONDecodeError:
            doc = {}
        note(doc.get("would_delete") == [], "the JSON form does not offer a convention file for deletion",
             str(doc.get("would_delete")))
        named = [r.get("path") for r in doc.get("refused", [])]
        note(named == ["build/Makefile", "dist/app.bin"], "the JSON form names what it refused",
             str(named))

        r = run("clean", "--ignored", "--force", "build/")
        note(r.returncode == 0 and not os.path.exists(os.path.join(d, "build", "Makefile")),
             "a named path inside the directory is cleaned", f"rc {r.returncode}")
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\nclean never deletes into a convention directory it was not asked about")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
