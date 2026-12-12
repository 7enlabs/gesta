#!/usr/bin/env python3
"""Attach gesta to an existing git checkout and prove git still agrees.

The claim `attach` makes is narrow and checkable: the store learns git's history,
the working tree is left alone, and every later gesta commit lands in `.git` with
the right parent. This drives that on a 5,000-file repository and times the attach,
because an attach that takes ten seconds is one nobody runs on a real checkout.

Run: python3 bench/attach.py
"""

import os
import subprocess
import sys
import time

from _root import bench_root

_HERE = os.path.dirname(os.path.abspath(__file__))
_PROJECT = os.path.dirname(_HERE)
ZF = os.environ.get("ZF_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))
ROOT = bench_root("zf_attach")
FILES = 5000
# The ceiling this bench enforces, kept in step with bench/thresholds.py row `attach.5000`; it read
# 1000 ms until a 2 vCPU GitHub runner, slower at 5,001 small writes than the box it was measured on,
# crossed it. A broken attach is dozens of seconds, so 2000 still refuses one.
BUDGET_MS = 2000.0
results = []


def record(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if not ok and detail:
        for line in str(detail).split("\n")[:6]:
            print(f"         {line}")


def run(*args, cwd=None, env=None):
    r = subprocess.run(
        [ZF, *args], capture_output=True, text=True, cwd=cwd, env=env
    )
    return r.returncode, (r.stdout + r.stderr).strip()


def git(*args, cwd=None):
    r = subprocess.run(
        ["git", *args], capture_output=True, text=True, cwd=cwd
    )
    return r.returncode, (r.stdout + r.stderr).strip()


def main():
    subprocess.run(["rm", "-rf", ROOT], check=True)
    os.makedirs(ROOT)
    rc, out = git("init", "-q", cwd=ROOT)
    record("git init", rc == 0, out)
    git("config", "user.email", "bench@7enlabs.com", cwd=ROOT)
    git("config", "user.name", "bench", cwd=ROOT)

    for i in range(FILES):
        d = os.path.join(ROOT, f"d{i % 50:02d}")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, f"f{i}.txt"), "w") as fh:
            fh.write(f"line {i}\n")
    with open(os.path.join(ROOT, "README.md"), "w") as fh:
        fh.write("attached repo\n")

    rc, out = git("add", "-A", cwd=ROOT)
    record("git add", rc == 0, out)
    rc, out = git("commit", "-q", "-m", "imported", cwd=ROOT)
    record("git commit", rc == 0, out)
    rc, head = git("rev-parse", "HEAD", cwd=ROOT)
    record("git head", rc == 0 and len(head) == 40, head)

    t0 = time.perf_counter()
    rc, out = run("attach", ".", cwd=ROOT)
    attach_ms = (time.perf_counter() - t0) * 1000.0
    record("attach exits clean", rc == 0, out)
    record(
        f"attach under {BUDGET_MS:.0f} ms",
        attach_ms < BUDGET_MS,
        f"{attach_ms:.0f} ms for {FILES} files: {out}",
    )
    record(
        f"attach reports {FILES + 1} files",
        f"{FILES + 1} file(s)" in out,
        out,
    )

    rc, st = git("status", "--porcelain", cwd=ROOT)
    record("git status clean after attach", rc == 0 and st == "", st or "(clean)")
    rc, tracked = git("ls-files", cwd=ROOT)
    record(
        f"git still tracks {FILES + 1} paths",
        len(tracked.splitlines()) == FILES + 1,
        f"{len(tracked.splitlines())} tracked",
    )

    rc, st = run("status", cwd=ROOT)
    record("gesta status sees a clean tree", rc == 0 and "working tree clean" in st, st)

    with open(os.path.join(ROOT, "README.md"), "a") as fh:
        fh.write("second commit from gesta\n")
    rc, out = run("commit", "-m", "from gesta", cwd=ROOT)
    record("gesta commit", rc == 0, out)
    record("gesta wrote back to git", "written back" in out, out)

    rc, log = git("log", "--format=%s%x09%P", "-n", "2", cwd=ROOT)
    lines = [ln for ln in log.splitlines() if ln]
    record(
        "git received the commit",
        len(lines) == 2 and lines[0].startswith("from gesta"),
        log,
    )
    record(
        "the new commit has the imported one as parent",
        len(lines) == 2 and lines[1].split("\t")[0] == "imported" and head in lines[0],
        log,
    )

    rc, out = git("status", "--porcelain", cwd=ROOT)
    record("git status clean after write-back", rc == 0 and out == "", out or "(clean)")
    rc, out = git("fsck", "--strict", "--no-progress", cwd=ROOT)
    record("git fsck is silent", rc == 0 and out.strip() == "", out)
    rc, log = git("log", "--format=%s", cwd=ROOT)
    record(
        "gesta history matches git's",
        [ln for ln in log.splitlines() if ln] == ["from gesta", "imported"],
        log,
    )

    passed = sum(1 for _, ok, _ in results if ok)
    print(f"{passed}/{len(results)} attach checks pass")
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
