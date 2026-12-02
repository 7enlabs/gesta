#!/usr/bin/env python3
"""A push with no `--branch` sends the branch you are on, not a branch called `main`.

`--branch` defaulted to the literal string "main". `init` creates an empty `main`, and `git import` keeps
the branch git had - `master`, on a git whose default is still that. So the ordinary first push of an
imported repository pushed the empty branch and reported success:

    remote push origin                  -> "pushed 0 changeset(s) of main (already up to date)", rc 0
    remote push origin --branch master  -> "pushed 3 changeset(s) of master (new, 3 object(s))", rc 0

The first line is the dangerous one: exit 0, a message about work, and nothing sent.

Run: python3 bench/push_sends_current_branch.py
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
    base = tempfile.mkdtemp(prefix="gesta-push-")
    try:
        src, dst, srv = (os.path.join(base, n) for n in ("git", "repo", "remote"))
        for p in (src, dst, srv):
            os.makedirs(p)

        def git(*a):
            return subprocess.run(["git", *a], cwd=src, capture_output=True, text=True, timeout=180)

        git("init", "-q")
        git("config", "user.email", "t@t")
        git("config", "user.name", "t")
        for i in range(3):
            with open(os.path.join(src, f"f{i}.txt"), "w") as fh:
                fh.write(f"v{i}\n")
            git("add", "-A")
            git("commit", "-qm", f"c{i}")

        def run(*a, cwd=dst):
            return subprocess.run([ZF, *a], cwd=cwd, capture_output=True, text=True, timeout=300)

        run("init")
        r = run("git", "import", src)
        note(r.returncode == 0, "the import succeeds", (r.stdout + r.stderr).strip().splitlines()[-1][:50])

        listing = run("branch", "list").stdout
        current = [l for l in listing.splitlines() if l.strip().startswith("*")]
        note(bool(current) and "master" in current[0], "the branch git had is the one this repo is on",
             current[0].strip()[:40] if current else "no current branch")

        run("init", cwd=srv)
        run("remote", "add", "origin", srv)
        r = run("remote", "push", "origin")
        said = (r.stdout + r.stderr).strip()
        note(r.returncode == 0, "a push with no --branch succeeds", said.splitlines()[-1][:60])
        note("3 changeset(s) of master" in said,
             "it sends the three changesets on the branch we are on", said.splitlines()[-1][:70])
        note("of main" not in said, "it does not name a branch we are not on")

        remote = subprocess.run([ZF, "branch", "list"], cwd=srv, capture_output=True, text=True, timeout=180)
        note("master" in remote.stdout and "cs" in remote.stdout,
             "the remote holds the branch with its head", remote.stdout.strip()[-60:])
    finally:
        shutil.rmtree(base, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\na push sends the branch you are on")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
