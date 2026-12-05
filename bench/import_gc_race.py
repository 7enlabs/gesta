#!/usr/bin/env python3
"""Does `git import` survive a repository whose packs change while it reads?

An import opens the git repository once and lists its packs. git's automatic gc packs loose objects
and removes them, and it can run while an import is reading. Measured: an 11 commit, 2,000 file
repository that git packed during the import failed with

    object 9d441bab... is in neither a loose object nor a packfile here (2 pack(s) searched)

The object existed: git could read it from a pack that appeared after the list was taken. This bench
starts gc after the import has begun, three rounds, and requires every round to finish.

Run: python3 bench/import_gc_race.py
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
FILES = 3000
COMMITS = 6


def build(src):
    shutil.rmtree(src, ignore_errors=True)
    os.makedirs(src)
    git = ["git", "-C", src]
    subprocess.run(["git", "init", "-q", src], check=True)
    subprocess.run(git + ["config", "user.email", "a@b.c"], check=True)
    subprocess.run(git + ["config", "user.name", "t"], check=True)
    # Automatic gc is off while the fixture is built, so the repository starts with loose objects
    # and the only gc that can run is the one this bench starts.
    subprocess.run(git + ["config", "gc.auto", "0"], check=True)
    for c in range(COMMITS):
        for i in range(FILES):
            d = os.path.join(src, f"dir{i // 100:03d}")
            os.makedirs(d, exist_ok=True)
            with open(os.path.join(d, f"f{i:05d}.txt"), "w") as fh:
                fh.write(f"file {i} commit {c}\nvalue {i * 7 + c}\n")
        subprocess.run(git + ["add", "-A"], check=True)
        subprocess.run(git + ["commit", "-qm", f"c{c}"], check=True)


def round_once(root, n):
    src = os.path.join(root, f"src{n}")
    dst = os.path.join(root, f"dst{n}")
    build(src)
    os.makedirs(dst)
    subprocess.run([ZF, "init"], cwd=dst, check=True, capture_output=True)
    imp = subprocess.Popen(
        [ZF, "git", "import", src], cwd=dst, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    )
    # Let the import open the repository and start reading, then repack underneath it.
    time.sleep(0.15)
    subprocess.run(["git", "-C", src, "gc", "--quiet"], check=False)
    subprocess.run(["git", "-C", src, "gc", "--quiet", "--aggressive"], check=False)
    out, err = imp.communicate(timeout=600)
    ok = imp.returncode == 0
    m = re.search(r"imported (\d+) commit", out or "")
    changesets = int(m.group(1)) if m else 0
    return ok, changesets, (err or "").strip().splitlines()[-1:] or [""]


def main():
    root = tempfile.mkdtemp(prefix="import-gc-")
    results = []
    try:
        for n in range(3):
            results.append(round_once(root, n))
    finally:
        shutil.rmtree(root, ignore_errors=True)

    for i, (ok, changesets, tail) in enumerate(results, 1):
        # The fixture is a straight line, so an import that finishes must have brought every commit.
        good = ok and changesets == COMMITS
        print(f"  [{'PASS' if good else 'FAIL'}] round {i}: rc_ok={ok} changesets={changesets}/{COMMITS}"
              + ("" if good else f"  ({tail[0] if tail else ''})"))
    n_ok = sum(1 for ok, cs, _ in results if ok and cs == COMMITS)
    print()
    print(f"{n_ok}/{len(results)} import rounds survived a concurrent gc")
    return 0 if n_ok == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
