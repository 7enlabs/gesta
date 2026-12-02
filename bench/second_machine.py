#!/usr/bin/env python3
"""One fixture, one binary, two machines - so a slow number can be told from a slow host.

Every timing this project publishes was taken in one place, and a single host cannot separate "the
code is slow" from "this filesystem is slow". This script is the fixture: 20 packages, 1,000 files,
median of five runs, plus two baselines that depend on nothing but the machine (how long a Python
interpreter takes to start, and how long 1,000 file writes and 1,000 stats take).

It prints JSON and has no opinions. Run it on two hosts with the same gesta binary - check `sha256sum`
first - and put the two outputs side by side.

    BASE=/tmp/m4 ZF=/path/to/gesta python3 bench/second_machine.py

Measured, same binary (sha256 66f82c24...), 4 vCPU each:

    step                    Docker Desktop / WSL2   instabox Linux
    python startup                        7.1 ms           9.1 ms
    gesta status, clean                   38.7 ms          7.3 ms
    gesta status, one file changed       106.9 ms         43.2 ms
    gesta log, 20 entries                 22.9 ms          1.3 ms
    gesta first commit                   189.7 ms        129.0 ms
    git status, clean                      1.6 ms          3.7 ms
    git status, one file changed           4.4 ms          9.2 ms
    git log, 20 entries                    0.7 ms          0.7 ms
    git first commit                      12.7 ms         12.9 ms
    write 1,000 files                     17.8 ms         13.1 ms
    stat 1,000 files                       2.3 ms          1.4 ms

The machine baselines are within 1.6x of each other, so neither host is starved. gesta is 5x faster on
one of them and git is 2x slower on the same one: the difference is what each tool does to the
filesystem, not how fast the machine is. A store opened over a bind mount from another operating system
pays for every small write; git reads one packed index and stats the tree.

That is the answer to the question this script exists for: the 17x to 28x gap in
`bench/monorepo.py` is measured here, in that environment, and it is not a property of the code alone.
"""

import json, os, shutil, statistics, subprocess, sys, time

BASE = os.environ.get("BASE", "/tmp/m4")
ZF = os.environ.get("ZF", "/work/gesta/target/release/gesta")
shutil.rmtree(BASE, ignore_errors=True)
os.makedirs(BASE)
z = os.path.join(BASE, "gesta")
g = os.path.join(BASE, "git")
for root in (z, g):
    for p in range(20):
        d = os.path.join(root, "packages", "pkg%02d" % p)
        os.makedirs(d)
        for f in range(50):
            with open(os.path.join(d, "f%02d.ts" % f), "w") as fh:
                fh.write("export const v%d = %d;\n" % (f, p * 100 + f) * 8)

def run(cmd, cwd):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=600)

def med(fn, n=5):
    fn()
    xs = []
    for _ in range(n):
        t0 = time.perf_counter(); fn(); xs.append((time.perf_counter() - t0) * 1000)
    return round(statistics.median(xs), 1), round(min(xs), 1)

def touch(root):
    with open(os.path.join(root, "packages", "pkg07", "f13.ts"), "a") as fh:
        fh.write("// x\n")

out = {}

t0 = time.perf_counter()
run(["python3", "-c", "pass"], BASE)
out["python_startup_ms"] = round((time.perf_counter() - t0) * 1000, 1)

run([ZF, "init"], z)
t0 = time.perf_counter()
run([ZF, "changeset", "create", "base", "--commit"], z)
out["gesta_first_commit_ms"] = round((time.perf_counter() - t0) * 1000, 1)

out["gesta_status_clean"] = med(lambda: run([ZF, "status"], z))
def dirty_status():
    touch(z); run([ZF, "status"], z); run([ZF, "restore", "."], z)
out["gesta_status_dirty"] = med(dirty_status)
out["gesta_log20"] = med(lambda: run([ZF, "log", "--limit", "20"], z))

run(["git", "init", "-q", "-b", "main"], g)
run(["git", "config", "user.email", "t@t"], g)
run(["git", "config", "user.name", "t"], g)
run(["git", "add", "-A"], g)
t0 = time.perf_counter()
run(["git", "commit", "-qm", "base"], g)
out["git_first_commit_ms"] = round((time.perf_counter() - t0) * 1000, 1)
out["git_status_clean"] = med(lambda: run(["git", "status", "--porcelain"], g))
def git_dirty():
    touch(g); run(["git", "status", "--porcelain"], g); run(["git", "checkout", "--", "."], g)
out["git_status_dirty"] = med(git_dirty)
out["git_log20"] = med(lambda: run(["git", "log", "-20", "--oneline"], g))

# dependency-free "how fast is this machine" baseline: 1,000 file writes and stats
t0 = time.perf_counter()
for p in range(20):
    d = os.path.join(BASE, "probe", "p%02d" % p)
    os.makedirs(d, exist_ok=True)
    for f in range(50):
        open(os.path.join(d, "x%02d" % f), "w").write("y\n")
out["write_1000_files_ms"] = round((time.perf_counter() - t0) * 1000, 1)

t0 = time.perf_counter()
n = 0
for p in range(20):
    for f in range(50):
        os.stat(os.path.join(BASE, "probe", "p%02d" % p, "x%02d" % f)); n += 1
out["stat_1000_files_ms"] = round((time.perf_counter() - t0) * 1000, 1)

out["cpu"] = run(["nproc"], BASE).stdout.strip()
out["uname"] = run(["uname", "-r"], BASE).stdout.strip()
print(json.dumps(out, indent=1))
