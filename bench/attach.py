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
# What this bench asserts is that `attach` costs about what writing the same 5,001 files with git
# costs, on whatever machine is running. It used to assert an absolute ceiling, and that made it a
# measurement of the runner's CPU: the same commit passed on a 4 vCPU box at 417 ms and failed on a
# 2 vCPU runner, with no change to the code in between. A ratio is the property that matters - an
# attach that walks the tree once cannot be many times slower than `git add`, which also walks it
# once - and it survives the machine changing.
#
# Measured on the 4 vCPU box: `git add` 160 ms, `attach` 417-492 ms, ratio 2.6-3.1x. The bound is
# 6x, so a regression that doubles the work still fails, and the absolute ceiling below stays as a
# backstop for the case where `git add` itself is broken and reports a tiny baseline.
RATIO_BUDGET = 6.0
BUDGET_MS = 30_000.0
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

    # The baseline this bench compares against. `git add` walks the same 5,001 files and writes an
    # index, so on any machine it is the cheapest honest answer to "how expensive is touching this
    # tree here". Timing it is what lets the assertion below be about `attach` rather than about the
    # machine that happens to be running the gate.
    t_add = time.perf_counter()
    rc, out = git("add", "-A", cwd=ROOT)
    git_add_ms = (time.perf_counter() - t_add) * 1000.0
    record("git add", rc == 0, out)
    rc, out = git("commit", "-q", "-m", "imported", cwd=ROOT)
    record("git commit", rc == 0, out)
    rc, head = git("rev-parse", "HEAD", cwd=ROOT)
    record("git head", rc == 0 and len(head) == 40, head)

    t0 = time.perf_counter()
    rc, out = run("attach", ".", cwd=ROOT)
    attach_ms = (time.perf_counter() - t0) * 1000.0
    record("attach exits clean", rc == 0, out)
    ratio = attach_ms / git_add_ms if git_add_ms > 0 else float("inf")
    record(
        f"attach within {RATIO_BUDGET:.0f}x of git add on the same tree",
        ratio <= RATIO_BUDGET and attach_ms < BUDGET_MS,
        f"attach {attach_ms:.0f} ms against git add {git_add_ms:.0f} ms "
        f"({ratio:.2f}x, bound {RATIO_BUDGET:.0f}x) for {FILES} files: {out}",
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
