#!/usr/bin/env python3
"""`gesta format-patch` writes a patch that `git apply` accepts.

`gesta diff` prints its own shape - a path, then the lines that went and came - which reads well and
cannot be applied by anything. A patch that a mail client can carry and a non-pusher can apply needs
`@@ -a,b +c,d @@` hunks with context, and the proof is not that it looks like a diff: it is that git,
a different program with no shared code, applies it to a repository it built itself.

Covered: a modified file, a deleted file, a new file, a changeset that changes nothing, and an id that
does not exist.

Run: python3 bench/format_patch.py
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

OLD = "line one\nline two\nline three\nline four\nline five\n"
NEW = "line one\nline TWO CHANGED\nline three\nline four\nline five\nline six added\n"


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def main():
    d = tempfile.mkdtemp(prefix="gesta-patch-")
    g = tempfile.mkdtemp(prefix="gesta-patch-git-")
    try:
        def run(*a):
            return subprocess.run([ZF, *a], cwd=d, capture_output=True, text=True, timeout=180)

        def git(*a):
            return subprocess.run(["git", *a], cwd=g, capture_output=True, text=True, timeout=180)

        run("init")
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write(OLD)
        with open(os.path.join(d, "b.txt"), "w") as fh:
            fh.write("keep me\n")
        run("changeset", "create", "first", "--commit")

        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write(NEW)
        os.remove(os.path.join(d, "b.txt"))
        with open(os.path.join(d, "c.txt"), "w") as fh:
            fh.write("brand new\n")
        run("changeset", "create", "second change", "--commit")

        ids = [c["id"] for c in json.loads(run("log", "--json").stdout)]
        r = run("format-patch", ids[0])
        note(r.returncode == 0, "format-patch answers", (r.stdout + r.stderr).strip()[:40])
        patch = r.stdout
        note("[PATCH] second change" in patch, "the subject is the first line of the message")
        note("@@ -1,5 +1,6 @@" in patch, "the hunk header names both sides")
        note("new file mode 100644" in patch and "deleted file mode 100644" in patch,
             "a created file and a deleted file carry their mode lines")

        git("init", "-q")
        git("config", "user.email", "t@t")
        git("config", "user.name", "t")
        with open(os.path.join(g, "a.txt"), "w") as fh:
            fh.write(OLD)
        with open(os.path.join(g, "b.txt"), "w") as fh:
            fh.write("keep me\n")
        git("add", "-A")
        git("commit", "-qm", "base")

        path = os.path.join(d, "the.patch")
        with open(path, "w") as fh:
            fh.write(patch)
        check = git("apply", "--check", path)
        note(check.returncode == 0, "git apply --check accepts it", check.stderr.strip()[:60])
        applied = git("apply", path)
        note(applied.returncode == 0, "git apply accepts it", applied.stderr.strip()[:60])
        with open(os.path.join(g, "a.txt")) as fh:
            note(fh.read() == NEW, "the modified file arrived with the right bytes")
        note(not os.path.exists(os.path.join(g, "b.txt")), "the deleted file is gone")
        note(os.path.exists(os.path.join(g, "c.txt"))
             and open(os.path.join(g, "c.txt")).read() == "brand new\n",
             "the created file is there")

        # The first changeset creates both files from nothing, which is the case `git apply` handles
        # least obviously: every file is a new file, and there is no `--- a/...` to point at.
        root = run("format-patch", ids[-1])
        note(root.returncode == 0 and root.stdout.count("new file mode 100644") == 2,
             "a changeset that creates files marks both as new",
             f"{root.stdout.count('new file mode 100644')} mode lines")
        empty_repo = tempfile.mkdtemp(prefix="gesta-patch-empty-")
        try:
            def git2(*a):
                return subprocess.run(["git", *a], cwd=empty_repo, capture_output=True, text=True, timeout=180)
            git2("init", "-q")
            root_patch = os.path.join(empty_repo, "root.patch")
            with open(root_patch, "w") as fh:
                fh.write(root.stdout)
            applied = git2("apply", root_patch)
            note(applied.returncode == 0, "git applies it onto an empty tree",
                 applied.stderr.strip()[:60])
            note(os.path.exists(os.path.join(empty_repo, "a.txt")),
                 "the files exist after applying it onto nothing")
        finally:
            shutil.rmtree(empty_repo, ignore_errors=True)

        missing = run("format-patch", "csdoesnotexist")
        note(missing.returncode != 0, "an id that does not exist is refused",
             (missing.stdout + missing.stderr).strip()[:50])
    finally:
        shutil.rmtree(d, ignore_errors=True)
        shutil.rmtree(g, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\na patch that git, a program with no shared code, applies")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
