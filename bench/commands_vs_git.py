#!/usr/bin/env python3
"""Other commands at the 100,000 file fixture, against git.

`status_vs_git.py` measures the walk; this measures the commands an agent runs after it: listing a
revision, reading one file, reading the recent history, one file's history and blame. Each pair is
timed interleaved on the same tree, and the output is checked so a command that exits 0 with an
empty answer is not reported as fast.

Run: python3 bench/commands_vs_git.py --dir /tmp/gesta_scale/g100000 --git-dir /tmp/gesta_scale/t100000
"""

import argparse
import os
import shlex
import statistics
import subprocess
import sys
import time

_HERE = os.path.dirname(os.path.abspath(__file__))
_PROJECT = os.path.dirname(_HERE)
GESTA = os.environ.get("GESTA_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))


def timed(cmd, cwd):
    t0 = time.perf_counter()
    r = subprocess.run(shlex.split(cmd), cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return (time.perf_counter() - t0) * 1000, r.returncode, len(r.stdout)


def summarise(xs):
    xs = sorted(xs)
    n = len(xs)
    return statistics.median(xs), xs[min(n - 1, max(1, n // 10))], xs[min(n - 1, -(max(1, n // 10)))]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", default="/tmp/gesta_scale/g100000")
    ap.add_argument("--git-dir", default="/tmp/gesta_scale/t100000")
    ap.add_argument("--file", default="d0/f0.py")
    ap.add_argument("--rounds", type=int, default=11)
    args = ap.parse_args()
    if not os.path.isdir(os.path.join(args.dir, ".gesta")):
        sys.exit(f"not a gesta repository: {args.dir} (build with bench/scale.py)")
    if not os.path.isdir(os.path.join(args.git_dir, ".git")):
        sys.exit(f"not a git repository: {args.git_dir}")

    count = 0
    total = 0
    for root, _, files in os.walk(args.dir):
        if ".gesta" in root:
            continue
        for name in files:
            count += 1
            try:
                total += os.path.getsize(os.path.join(root, name))
            except OSError:
                pass
    shape = f"{count} files, {total // max(1, count)} bytes each on average"

    pairs = [
        ("ls", f"{GESTA} ls main", "git ls-tree -r --name-only HEAD"),
        ("log", f"{GESTA} log --limit 12 --oneline", "git log --oneline -n 12"),
        ("show", f"{GESTA} show main:{args.file}", f"git show HEAD:{args.file}"),
        (
            "history",
            f"{GESTA} history {args.file}",
            f"git log --follow --oneline -- {args.file}",
        ),
        ("blame", f"{GESTA} blame {args.file}", f"git blame --line-porcelain {args.file}"),
    ]
    results = []
    for name, ours_cmd, theirs_cmd in pairs:
        ours, theirs = [], []
        for _ in range(args.rounds):
            a, ra, na = timed(ours_cmd, args.dir)
            b, rb, nb = timed(theirs_cmd, args.git_dir)
            if ra != 0 or rb != 0:
                sys.exit(f"{name}: a run failed (gesta {ra}, git {rb})")
            if na == 0 or nb == 0:
                sys.exit(f"{name}: a run answered nothing (gesta {na} bytes, git {nb})")
            ours.append(a)
            theirs.append(b)
        gm, g10, g90 = summarise(ours)
        tm, t10, t90 = summarise(theirs)
        results.append((name, gm, g10, g90, tm, t10, t90))

    print(f"tree: {shape}")
    print(f"{'command':10} {'gesta med':>10} {'p10':>8} {'p90':>8} {'git med':>9} {'p10':>8} {'p90':>8} {'ratio':>7}")
    print("-" * 76)
    for name, gm, g10, g90, tm, t10, t90 in results:
        print(
            f"{name:10} {gm:9.1f}ms {g10:7.1f}ms {g90:7.1f}ms"
            f" {tm:8.1f}ms {t10:7.1f}ms {t90:7.1f}ms {gm / tm:6.2f}x"
        )
    print(f"over {args.rounds} interleaved rounds")
    return 0


if __name__ == "__main__":
    sys.exit(main())
