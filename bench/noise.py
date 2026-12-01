#!/usr/bin/env python3
"""How much of a timing figure is the machine, and how much is the work.

Four times in one session a measurement was read as a finding and was noise:

  `status` on 100,000 files "over budget" at 310 ms   -> min 47.3 ms, an empty repository is 47.1
  `blame` on a 20-line file at 142.6 ms               -> 27.3 ms on the next run
  a "fixed cost of 130 ms" per command                -> `--version` itself swung 15.1 to 59.0
  `--depth` "saves nothing"                           -> true for one tree shape, false for another

The container has a CPU share on a busy host: `loadavg` reads 1.0 to 1.3 with no process of ours
running. A single sample of anything is therefore a sample of the host as much as of the command.

This prints min, p25, median and max for a set of commands, and the ratio between max and min. That
ratio is the figure to look at: when it is above about 3, a single measurement of that command cannot
tell a regression from a busy minute.

    python3 bench/noise.py                    # the default set
    python3 bench/noise.py --runs 40 --repo /tmp/bench100k
"""

from __future__ import annotations

import argparse
import os
import statistics
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
PROJECT = os.path.dirname(HERE)
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))

# The commands every run measures. Chosen for cost, not for coverage: one cheap command that opens no
# database at all is the control. Without it, a slow sample looks like the command's fault.
DEFAULT_SET = [
    ("--version", ["--version"], "the control: opens no repository"),
    ("status", ["status"], "a scan and a comparison"),
    ("log", ["log"], "20 changesets"),
    ("brief", ["brief"], "the first call an agent makes"),
    ("blame", ["blame", "f1.txt"], "one file, one commit"),
]


def measure(args: list, cwd: str, runs: int) -> list:
    out = []
    for _ in range(runs):
        started = __import__("time").perf_counter()
        subprocess.run([ZF] + args, cwd=cwd, capture_output=True)
        out.append((__import__("time").perf_counter() - started) * 1000)
    return out


def main(argv: list) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=25)
    ap.add_argument("--repo", default=os.getcwd())
    args = ap.parse_args(argv)
    if not os.path.isdir(os.path.join(args.repo, ".gesta")):
        print(f"{args.repo} is not a repository", file=sys.stderr)
        return 2
    load = open("/proc/loadavg").read().split()[:3] if os.path.exists("/proc/loadavg") else ["?", "?", "?"]
    print(f"repo {args.repo}, {args.runs} runs each, loadavg {' '.join(load)}\n")
    print(f"{'command':12s} {'min':>7s} {'p25':>7s} {'median':>7s} {'max':>7s} {'max/min':>8s}  note")
    worst = []
    for name, cmd, note in DEFAULT_SET:
        xs = sorted(measure(cmd, args.repo, args.runs))
        if not xs:
            continue
        lo = xs[0]
        ratio = xs[-1] / lo if lo > 0 else float("inf")
        print(f"{name:12s} {lo:7.1f} {xs[len(xs)//4]:7.1f} {statistics.median(xs):7.1f} "
              f"{xs[-1]:7.1f} {ratio:8.1f}x  {note}")
        worst.append((ratio, name))
    print()
    worst.sort(reverse=True)
    over = [n for r, n in worst if r >= 3.0]
    if over:
        print(f"above 3x between min and max: {', '.join(over)}")
        print("a single sample of these cannot separate a regression from a busy minute; compare mins")
    else:
        print("every command stayed inside 3x, so a single sample is worth something today")
    return 0


def _selftest() -> int:
    """The tool's own check: a control command must show spread, or the host is quiet and the
    ratios above mean nothing.

    A noise meter that reports 1.0x everywhere is not evidence the machine is steady; it is evidence
    that the thing being measured was cached or never ran. This asserts the opposite of a normal test:
    it requires the spread to be **visible** on a command that does no work, because if `--version`
    is flat then the run is measuring something other than what it thinks.
    """
    xs = sorted(measure(["--version"], PROJECT, 12))
    if len(xs) < 12:
        print("selftest: not enough samples", file=sys.stderr)
        return 1
    ratio = xs[-1] / xs[0] if xs[0] > 0 else 0
    print(f"selftest: --version min {xs[0]:.1f} max {xs[-1]:.1f} ratio {ratio:.1f}x")
    if ratio < 1.2:
        print("selftest: the control is flat, which on this host would be surprising; "
              "check the binary path and that the repository exists", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv:
        sys.exit(_selftest())
    sys.exit(main(sys.argv[1:]))
