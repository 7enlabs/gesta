#!/usr/bin/env python3
"""The same six tasks through git, so the agent numbers have a second column.

`bench/harness/model.py` measures a model working through gesta, and a number with nothing beside it
cannot say whether the tool helped: a model that knows git from training could be carrying the CLI
rather than the CLI carrying the model. This runs the overlapping tasks through git with the same
model, the same turn budget and the same grading style, so the comparison is between tools and not
between prompts.

Only the tasks whose goal survives translation are here: a stale-landing refusal needs a server, and
the sparse and brief tasks test surfaces git does not have. The six that remain are the everyday ones.

Run:

    OPENROUTER_API_KEY=... python3 bench/harness/model_git.py --model <model>
"""

from __future__ import annotations

import argparse
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import model as M  # noqa: E402
from tasks import Task  # noqa: E402

NL = "\n"

GIT_SYSTEM = (
    "You are working in an empty directory on a Unix shell. The version-control tool available is "
    "`git`. You have sh, printf, cat, grep, cmp.\n\n"
    "Answer with shell commands only, one per line, no prose and no markdown fences. Use "
    "`git --help` or `git <command> --help` as your first line if you need to learn the commands."
)

TASKS = [
    Task(
        name="first-commit",
        goal=("Create a git repository here, write notes.txt containing the single line alpha, "
              "commit it with the message 'add notes'."),
        setup=["git init -q ."],
        checks=[
            "git log --oneline | grep -q 'add notes'",
            "test \"$(git show HEAD:notes.txt)\" = alpha",
            "git fsck --no-progress",
        ],
        solve=[f"printf 'alpha{NL}' > notes.txt", "git add notes.txt", "git commit -qm 'add notes'"],
        teaches="init, add, commit",
        tags=["core"],
    ),
    Task(
        name="branch-and-land",
        goal=("On a branch called tidy, change the second line of notes.txt to beta, commit it with "
              "the message 'tidy notes', then merge tidy into main."),
        setup=["git init -q -b main .", f"printf 'one{NL}two{NL}' > notes.txt",
               "git add notes.txt", "git commit -qm seed", "git checkout -qb tidy"],
        checks=[
            "git checkout -q main",
            "sed -n 2p notes.txt | grep -qx beta",
            "git log --oneline --all | grep -q 'tidy notes'",
        ],
        solve=[f"printf 'one{NL}beta{NL}' > notes.txt", "git add notes.txt",
               "git commit -qm 'tidy notes'", "git checkout -q main", "git merge -q --no-edit tidy"],
        teaches="checkout -b, commit, merge",
        tags=["branch"],
    ),
    Task(
        name="review-before-landing",
        goal=("On the branch tidy, save the difference between tidy and main to review.diff, then "
              "merge tidy into main only if that file is not empty."),
        setup=["git init -q -b main .", f"printf 'one{NL}two{NL}' > notes.txt",
               "git add notes.txt", "git commit -qm seed", "git checkout -qb tidy",
               f"printf 'one{NL}beta{NL}' > notes.txt", "git add notes.txt",
               "git commit -qm 'tidy notes'"],
        checks=[
            "test -s review.diff",
            "grep -q beta review.diff",
            "git checkout -q main",
            "sed -n 2p notes.txt | grep -qx beta",
        ],
        solve=["git diff main...HEAD > review.diff", "test -s review.diff",
               "git checkout -q main", "git merge -q --no-edit tidy"],
        teaches="diff, review, merge",
        tags=["review"],
    ),
    Task(
        name="undo-and-redo",
        goal=("Undo the last commit but keep its change in the working tree, then commit that change "
              "again with the message 'redo'."),
        setup=["git init -q -b main .", f"printf 'v1{NL}' > notes.txt", "git add notes.txt",
               "git commit -qm 'first'", f"printf 'v2{NL}' > notes.txt", "git add notes.txt",
               "git commit -qm 'second'"],
        checks=[
            "git log --oneline | grep -q 'redo'",
            "test \"$(git show HEAD:notes.txt)\" = v2",
            "test -z \"$(git status --porcelain)\"",
        ],
        solve=["git reset --soft HEAD~1", "git add notes.txt", "git commit -qm 'redo'"],
        teaches="reset, commit",
        tags=["core"],
    ),
    Task(
        name="stash-a-deletion",
        goal=("Delete notes.txt from the working tree, save that state with git stash, then restore it."),
        setup=["git init -q -b main .", f"printf 'alpha{NL}' > notes.txt",
               f"printf 'beta{NL}' > todo.txt", "git add -A", "git commit -qm seed"],
        checks=[
            "test -f notes.txt",
            "test \"$(cat notes.txt)\" = alpha",
            "test -z \"$(git status --porcelain)\"",
        ],
        solve=["git rm -q notes.txt", "git stash push -q -- notes.txt", "git stash pop -q"],
        teaches="rm, stash, stash pop",
        tags=["core"],
    ),
    Task(
        name="binary-survives-a-clone",
        goal=("Commit data.bin holding one kilobyte of random bytes, clone this repository into "
              "../copy, and make sure the copy's data.bin is byte for byte identical."),
        setup=["git init -q -b main ."],
        checks=[
            "test -f data.bin",
            "cmp data.bin ../copy/data.bin",
        ],
        solve=["head -c 1024 /dev/urandom > data.bin", "git add data.bin",
               "git commit -qm 'add data'", "git clone -q . ../copy"],
        teaches="add, commit, clone",
        tags=["binary"],
    ),
]


def main(argv) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--model", required=True)
    ap.add_argument("--out", default="")
    ap.add_argument("--tasks", default="")
    ap.add_argument("--verbose", action="store_true")
    a = ap.parse_args(argv)

    key = os.environ.get("OPENROUTER_API_KEY", "").strip()
    if not key:
        print("OPENROUTER_API_KEY is not set", file=sys.stderr)
        return 2

    M.SYSTEM = GIT_SYSTEM
    M._env = lambda _bin: dict(os.environ)

    wanted = {t.strip() for t in a.tasks.split(",") if t.strip()}
    chosen = [t for t in TASKS if not wanted or t.name in wanted]

    results = []
    for t in chosen:
        r = M.attempt(t, key, a.model, "git", a.verbose)
        results.append(r)
        print(f"  {r['task']:26} {'ok' if r['solved'] else 'FAIL':5} {r['tokens']:6} tok "
              f"{r['seconds']:6.1f}s {r['turns']} turn(s)", flush=True)

    solved = sum(1 for r in results if r["solved"])
    out = {
        "model": a.model,
        "tool": "git",
        "solved": solved,
        "total": len(results),
        "tokens": sum(r["tokens"] for r in results),
        "seconds": round(sum(r["seconds"] for r in results), 1),
        "results": results,
    }
    print(f"\nmodel {a.model}, tool git\nsolved {solved}/{len(results)}\n"
          f"tokens {out['tokens']}\nseconds {out['seconds']}")
    if a.out:
        with open(a.out, "w", encoding="utf-8") as f:
            json.dump(out, f, indent=2)
    return 0 if solved == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
