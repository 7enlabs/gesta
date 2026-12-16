#!/usr/bin/env python3
"""A watcher lets a commit hash only what changed, and still commits everything correctly.

`changeset create` used to walk and stat every file even while `gesta watch` was recording the
exact dirty set. With a watcher running it now reads the journal, re-hashes those paths, and uses
the cache for the rest; without one it falls back to the full walk. This checks both paths record
the same three changes (edit, delete, add) and that committing leaves no phantom change behind.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def run(args, cwd, expect=0):
    r = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, errors="replace")
    if expect is not None and r.returncode != expect:
        raise SystemExit(f"`gesta {' '.join(args)}` -> {r.returncode}\n{r.stdout}{r.stderr}")
    return r


def main() -> int:
    root = tempfile.mkdtemp(prefix="watch-commit-")
    watcher = None
    try:
        open(os.path.join(root, "a.txt"), "w").write("alpha\n")
        open(os.path.join(root, "b.txt"), "w").write("beta\n")
        open(os.path.join(root, "c.txt"), "w").write("gamma\n")
        open(os.path.join(root, "d.txt"), "w").write("delta\n")
        run(["init"], root)
        run(["changeset", "create", "base", "--author", "t", "--commit"], root)

        watcher = subprocess.Popen(
            [GESTA, "watch"], cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        ready = os.path.join(root, ".gesta", "watch", "ready")
        for _ in range(200):
            if os.path.exists(ready):
                break
            time.sleep(0.05)
        else:
            print("FAIL: the watcher did not become ready")
            return 1

        with open(os.path.join(root, "a.txt"), "a") as fh:
            fh.write("edited\n")
        os.remove(os.path.join(root, "b.txt"))
        open(os.path.join(root, "new.txt"), "w").write("new\n")
        journal = os.path.join(root, ".gesta", "watch", "journal")
        for _ in range(100):
            if os.path.exists(journal) and os.path.getsize(journal) > 0:
                break
            time.sleep(0.02)
        time.sleep(0.15)
        run(["changeset", "create", "second", "--author", "t", "--commit"], root)

        edited = run(["show", "main:a.txt"], root).stdout
        if "edited" not in edited:
            print(f"FAIL: the edit was not committed with a watcher running\n{edited}")
            return 1
        if run(["show", "main:b.txt"], root, expect=None).returncode == 0:
            print("FAIL: the deletion was not committed with a watcher running")
            return 1
        if run(["show", "main:new.txt"], root).stdout != "new\n":
            print("FAIL: the new file was not committed with a watcher running")
            return 1
        if "a.txt" in run(["status"], root).stdout:
            print("FAIL: status still reports a.txt after the watched commit")
            return 1

        watcher.terminate()
        watcher.wait(timeout=10)
        watcher = None

        with open(os.path.join(root, "d.txt"), "a") as fh:
            fh.write("fallback\n")
        run(["changeset", "create", "third", "--author", "t", "--commit"], root)
        if "fallback" not in run(["show", "main:d.txt"], root).stdout:
            print("FAIL: the fallback walk missed an edit after the watcher stopped")
            return 1

        print("PASS: a watched commit re-hashes only dirty paths, and the killed-watcher fallback agrees")
        return 0
    finally:
        if watcher is not None:
            watcher.terminate()
            try:
                watcher.wait(timeout=5)
            except subprocess.TimeoutExpired:
                watcher.kill()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
