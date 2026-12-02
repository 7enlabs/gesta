#!/usr/bin/env python3
"""`git import --pulls N` takes the newest N pull refs as branches named `pull/<n>`.

A forge writes `refs/pull/<n>/head` per pull request, and they are not history: each names a commit on
somebody's unmerged branch. Importing all of them puts work in the store that no branch owns, which is
why the refs are skipped by default; importing none of them means a reviewer has to give the author push
access to look at the change.

The number asked for is the newest by pull number, and a pull commit arrives with its history:

    --pulls 0   1 commit    branches: main master
    --pulls 1   2 commits   branches: main master pull/15
    --pulls 2   3 commits   branches: main master pull/12 pull/15

Run: python3 bench/git_pulls.py
"""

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
    base = tempfile.mkdtemp(prefix="gesta-pulls-")
    try:
        src = os.path.join(base, "git")
        os.makedirs(src)

        def git(*a):
            return subprocess.run(["git", *a], cwd=src, capture_output=True, text=True, timeout=180)

        git("init", "-q")
        git("config", "user.email", "t@t")
        git("config", "user.name", "t")
        with open(os.path.join(src, "a.txt"), "w") as fh:
            fh.write("base\n")
        git("add", "-A")
        git("commit", "-qm", "base")
        base_sha = git("rev-parse", "HEAD").stdout.strip()

        for n in (12, 15):
            with open(os.path.join(src, f"pr{n}.txt"), "w") as fh:
                fh.write(f"pr {n}\n")
            git("add", "-A")
            git("commit", "-qm", f"pull {n}")
            sha = git("rev-parse", "HEAD").stdout.strip()
            git("update-ref", f"refs/pull/{n}/head", sha)
            git("reset", "-q", "--hard", base_sha)

        note(git("for-each-ref", "refs/pull").stdout.count("refs/pull") == 2,
             "the fixture has two pull refs no branch reaches")

        def imported(pulls):
            d = os.path.join(base, f"p{pulls}")
            os.makedirs(d)
            subprocess.run([ZF, "init"], cwd=d, capture_output=True, timeout=120)
            args = [ZF, "git", "import", src]
            if pulls:
                args += ["--pulls", str(pulls)]
            r = subprocess.run(args, cwd=d, capture_output=True, text=True, timeout=300)
            listing = subprocess.run([ZF, "branch", "list"], cwd=d, capture_output=True, text=True,
                                     timeout=120).stdout
            names = set()
            for line in listing.splitlines():
                line = line.strip().lstrip("* ").strip()
                if line:
                    names.add(line.split()[0])
            return r, names

        r, names = imported(0)
        note(r.returncode == 0 and "pull/" not in " ".join(names),
             "with no --pulls, no pull ref arrives", " ".join(sorted(names)))
        note("imported 1 commit(s)" in r.stdout, "and only the branch commit is imported",
             r.stdout.splitlines()[0][:50] if r.stdout else "")

        r, names = imported(1)
        note("pull/15" in names, "asking for one takes the newest pull ref", " ".join(sorted(names)))
        note("pull/12" not in names, "and not the older one")
        note("pull refs:" in r.stdout, "the report names the pull refs apart from branches",
             r.stdout.strip().splitlines()[-1][:50] if r.stdout.strip() else "")

        r, names = imported(2)
        note({"pull/12", "pull/15"} <= names, "asking for two takes both", " ".join(sorted(names)))
        note("imported 3 commit(s)" in r.stdout, "each pull commit arrives with its history",
             r.stdout.splitlines()[0][:50] if r.stdout else "")
    finally:
        shutil.rmtree(base, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\na pull ref comes in only when it is asked for, and as its own branch")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
