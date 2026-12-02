#!/usr/bin/env python3
"""A checkout that finds the tree already on disk writes nothing.

`materialise` wrote every file in the tree unconditionally, so a `pull` with nothing new still rewrote
the whole working tree. Measured on 200 files, before:

    pull with one file changed on the server   rc 0, 120 ms   200/200 files rewritten
    pull with nothing changed                  rc 0,  74 ms   200/200 files rewritten

After:

    pull with nothing changed                  rc 0,  85 ms     0/200 files rewritten

The check is a size comparison first, then the bytes: an attribute rule can turn stored LF into CRLF,
so comparing the object hash to the file on disk would refuse to skip a file that is already right.

## What this does NOT fix

A pull that actually merges still rewrites the tree, because `merge_branch` has its own writer and does
not go through `materialise`. Measured: 200/200 on the merging pull, unchanged by this. Fixing that
means giving the merge path the same check, and it is a separate change.

This bench covers the no-op case only, which is the one it can prove.

Run: python3 bench/materialise_skips_identical.py
"""

import os
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

FILES = 200
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def run(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=300)


def mtimes(root):
    out = {}
    for dirpath, _, names in os.walk(root):
        if ".gesta" in dirpath:
            continue
        for name in names:
            path = os.path.join(dirpath, name)
            out[os.path.relpath(path, root)] = os.stat(path).st_mtime_ns
    return out


def main():
    base = tempfile.mkdtemp(prefix="gesta-materialise-")
    server = os.path.join(base, "server")
    client = os.path.join(base, "client")
    for p in (server, client):
        os.makedirs(p)
    try:
        run(server, "init")
        for i in range(FILES):
            with open(os.path.join(server, f"f{i}.txt"), "w") as fh:
                fh.write(f"v1 {i}\n")
        note(run(server, "changeset", "create", "c1", "--commit").returncode == 0,
             f"{FILES} files committed")
        clone = run(base, "remote", "clone", server, client)
        note(clone.returncode == 0, "the clone succeeded", (clone.stdout + clone.stderr)[:70])

        before = mtimes(client)
        note(len(before) == FILES, "the working tree holds them", f"{len(before)} files")

        started = time.perf_counter()
        pull = run(client, "remote", "pull", "origin")
        elapsed = (time.perf_counter() - started) * 1000
        note(pull.returncode == 0, "a pull with nothing new succeeds",
             (pull.stdout + pull.stderr).strip().splitlines()[-1][:60])

        after = mtimes(client)
        rewritten = [k for k in after if before.get(k) != after[k]]
        print(f"  the no-op pull took {elapsed:.0f} ms and rewrote {len(rewritten)} of {len(after)}")
        note(not rewritten, "a pull with nothing new writes no files", str(rewritten[:5]))

        # And a changed file is still brought over, so the skip is not simply refusing to write.
        with open(os.path.join(server, "f0.txt"), "w") as fh:
            fh.write("v2\n")
        run(server, "changeset", "create", "c2 changed f0", "--commit")
        before = mtimes(client)
        run(client, "remote", "pull", "origin")
        with open(os.path.join(client, "f0.txt")) as fh:
            note(fh.read() == "v2\n", "a changed file still arrives")
    finally:
        shutil.rmtree(base, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\na checkout of a tree already on disk writes nothing")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
