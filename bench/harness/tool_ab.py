
#!/usr/bin/env python3
"""Drive the same tasks through gesta and through git, on the same model, and report three numbers.

`bench/harness/model.py` drives gesta with the repository's own tasks, whose setup and checks name
`gesta` commands. That answers "can a model use gesta" and cannot answer "how does using gesta compare
with using git", because the two runs would not be doing the same thing.

This file holds a small set of tasks written in terms of what has to be true at the end, not which
command produces it. The solver is told which tool to use and the checks ask the tool for its own
answer, so a task is comparable across the two.

Run:
    OPENROUTER_API_KEY=... python3 bench/harness/tool_ab.py --model <model> --k 1
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import model as M  # noqa: E402

SYSTEM = (
    "You are working in an empty directory on a Unix shell. The version-control tool available is "
    "`{tool}`, a git-like tool. You have sh, printf, cat, grep.\\n\\n"
    "Answer with shell commands only, one per line, no prose and no markdown fences. Use "
    "`{tool} --help` or `{tool} <command> --help` as your first line if you need to learn the commands."
    "{hint}"
)

# A model has read git during pretraining and has never read gesta, so a comparison that gives it no
# hint measures how famous each tool is, not how usable each is. The hint is the same fact a git user
# gets for free: the one call that records and keeps a file. One sentence each, and both tools get it,
# so neither is favoured.
HINTS = {
    "gesta": (
        "\\n\\nTo record a file and keep it in one step: "
        "`gesta changeset create '<message>' --commit`. "
        "To land a branch onto another: `gesta merge <source>`."
    ),
    "git": (
        "\\n\\nTo record a file and keep it in one step: `git add -A && git commit -m '<message>'`. "
        "To land a branch onto another: `git switch <target> && git merge <source>`."
    ),
}

# Each task is (name, goal, setup, checks-per-tool, reference-per-tool).
# A check asks the tool for its own answer, so "the tool did the work" means what that tool calls done.
TOOLS = ("gesta", "git")


def tasks_for(tool: str) -> list:
    g = tool == "gesta"
    return [
        {
            "name": "initial-commit",
            "goal": "Create a repository here, write a file notes.txt containing the single line "
                    "alpha, and record it as one commit with the message 'add notes'.",
            "setup": [f"{tool} init"] + ([] if g else [f"{tool} config user.email t@t", f"{tool} config user.name t"]),
            "checks": (
                [f"{tool} log --json --limit 5", f"{tool} show main:notes.txt"]
                if g else
                [f"{tool} log --oneline", f"{tool} show HEAD:notes.txt"]
            ),
            "want": ["add notes", "alpha"],
        },
        {
            "name": "branch-and-merge",
            "goal": "Create a branch called tidy, on it write file2.txt containing beta and commit "
                    "with the message 'tidy', then merge tidy into main so main holds that file.",
            "setup": [f"{tool} init"] + ([] if g else [f"{tool} config user.email t@t", f"{tool} config user.name t"]),
            "checks": (
                [f"{tool} log --json --limit 10", f"{tool} show main:file2.txt"]
                if g else
                [f"{tool} log --oneline --all", f"{tool} show main:file2.txt"]
            ),
            "want": ["tidy", "beta"],
        },
        {
            "name": "find-the-author",
            "goal": "A file notes.txt already exists with three lines. Report which commit last "
                    "changed its second line, by printing that commit's short id.",
            "setup": [f"{tool} init"] + ([] if g else [f"{tool} config user.email t@t", f"{tool} config user.name t"]),
            "checks": (
                [f"{tool} blame notes.txt"]
                if g else
                [f"{tool} blame notes.txt"]
            ),
            "want": None,
        },
    ]


def run(tool: str, task: dict, key: str, model: str, root: str, seconds_budget: int):
    work = os.path.join(root, f"{tool}-{task['name']}")
    os.makedirs(work, exist_ok=True)
    env = dict(os.environ)
    env["PATH"] = os.path.dirname(os.path.abspath(M.GESTA if tool == "gesta" else shutil.which("git"))) + os.pathsep + env.get("PATH", "")
    for line in task["setup"]:
        subprocess.run(line, shell=True, cwd=work, env=env, capture_output=True, timeout=120)
    if task["name"] == "find-the-author":
        # same starting state for both: three lines, one commit each
        for n, line in enumerate("one two three".split()):
            with open(os.path.join(work, "notes.txt"), "w") as fh:
                fh.write("\\n".join("one two three".split()[: n + 1]) + "\\n")
            if tool == "gesta":
                subprocess.run(f"{tool} changeset create c{n}", shell=True, cwd=work, env=env, capture_output=True)
                subprocess.run(f"{tool} changeset commit", shell=True, cwd=work, env=env, capture_output=True)
            else:
                subprocess.run(f"{tool} add -A && {tool} commit -qm c{n}", shell=True, cwd=work, env=env, capture_output=True)

    messages = [
        {"role": "system", "content": SYSTEM.format(tool=tool, hint=HINTS[tool])},
        {"role": "user", "content": "Task: " + task["goal"]},
    ]
    pt = ct = 0
    turns = 0
    # Every command the model ran and what the tool answered. Without it a row says "3 turns against
    # 1" and nothing about why, and the only way to find out would be to guess - which is how the
    # ignore matcher got blamed for a cost it did not have.
    steps: list = []
    empty_replies = 0
    turns_with_commands = 0
    started = time.monotonic()
    solved = False
    note = ""
    for _ in range(M.MAX_TURNS):
        turns += 1
        try:
            reply, a, b = M.call_model_retrying(key, model, messages)
        except BaseException as exc:  # noqa: BLE001
            note = type(exc).__name__ + ": " + str(exc)[:100]
            break
        pt += a
        ct += b
        cmds = M.commands_from(reply)
        if not cmds:
            # A reasoning model can spend the whole completion budget thinking and return nothing.
            # Measured with particle-ai/particle-1:free: turn 1 arrived with 2,000 completion tokens and
            # an empty string, and turn 2 with the same prompt answered correctly. Counting that as a
            # failed attempt measures the provider's token accounting, not the tool, so an empty reply
            # is asked for again rather than scored.
            empty_replies += 1
            messages.append({"role": "user", "content": "Answer with the shell commands only."})
            continue
        outs = []
        for line in cmds:
            rc, out = M.run_line(line, work, M.GESTA, seconds_budget)
            outs.append(("$ " + line + "\\n" + out[-400:]).rstrip())
        turns_with_commands += 1
        steps.append({"turn": turns, "commands": list(cmds), "outputs": [o[-400:] for o in outs]})
        # grade: every check must run, and each wanted string must appear somewhere in the outputs
        got = []
        for check in task["checks"]:
            rc, out = M.run_line(check, work, M.GESTA, 120)
            got.append(out)
        blob = "\\n".join(got)
        if task["want"] is None:
            solved = bool(blob.strip())
        else:
            solved = all(w in blob for w in task["want"])
        if solved:
            break
        messages.append({"role": "assistant", "content": reply})
        messages.append({"role": "user", "content": "Output:\\n" + "\\n\\n".join(outs) + "\\n\\nThat did not do it yet."})
    return {
        "tool": tool,
        "task": task["name"],
        "solved": solved,
        "tokens": pt + ct,
        "prompt_tokens": pt,
        "completion_tokens": ct,
        "seconds": round(time.monotonic() - started, 2),
        "turns": turns,
        "error": note,
        "steps": steps,
        # Two numbers the row needs to be read honestly: a turn that asked for commands and got an
        # empty string is the provider's accounting, not the tool's friction, and a task that took
        # six turns because five were empty says nothing about how usable the command line is.
        "empty_replies": empty_replies,
        "turns_with_commands": turns_with_commands,
    }


def main(argv: list) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--k", type=int, default=1)
    ap.add_argument("--tasks", default="")
    ap.add_argument("--out", default="")
    args = ap.parse_args(argv)
    key = os.environ.get("OPENROUTER_API_KEY", "")
    if not key:
        print("OPENROUTER_API_KEY is not set", file=sys.stderr)
        return 2
    root = tempfile.mkdtemp(prefix="ab-")
    rows = []
    for tool in TOOLS:
        for task in tasks_for(tool):
            if args.tasks and task["name"] not in args.tasks.split(","):
                continue
            for _ in range(args.k):
                r = run(tool, task, key, args.model, root, 120)
                rows.append(r)
                extra = f"  {r['empty_replies']} empty" if r["empty_replies"] else ""
                print(f"  {tool:6s} {task['name']:20s} {'solved' if r['solved'] else 'unsolved':9s} "
                      f"{r['tokens']:6d} tok  {r['seconds']:6.1f}s  {r['turns']} turn(s)"
                      f"  ({r['turns_with_commands']} with commands){extra}")
    shutil.rmtree(root, ignore_errors=True)
    print()
    summary = {}
    for tool in TOOLS:
        mine = [r for r in rows if r["tool"] == tool]
        if not mine:
            continue
        solved = sum(1 for r in mine if r["solved"])
        tok = sum(r["tokens"] for r in mine)
        secs = sum(r["seconds"] for r in mine)
        # Rows that never hit an empty reply. A retry for an empty reply is the provider's token
        # accounting, not the tool's friction: on 2026-12-03 the same sentence produced 3.41x for
        # gesta in one run and 0.68x in the next, and in both runs the tasks that failed failed with
        # five empty replies each, for both tools. The clean rows are the only ones where the
        # difference between two command lines can be read at all.
        clean = [r for r in mine if r["empty_replies"] == 0]
        clean_solved = sum(1 for r in clean if r["solved"])
        clean_tok = sum(r["tokens"] for r in clean)
        summary[tool] = {
            "attempts": len(mine),
            "solved": solved,
            "tokens": tok,
            "tokens_per_solve": round(tok / solved, 1) if solved else None,
            "seconds": round(secs, 1),
            "empty_replies": sum(r["empty_replies"] for r in mine),
            "clean_attempts": len(clean),
            "clean_solved": clean_solved,
            "clean_tokens_per_solve": round(clean_tok / clean_solved, 1) if clean_solved else None,
        }
        print(f"{tool:6s}: {solved}/{len(mine)} solved  {tok} tokens  {secs:.1f}s  "
              f"{(tok/solved if solved else 0):.0f} tokens per solve  "
              f"[clean {clean_solved}/{len(clean)}: "
              f"{summary[tool]['clean_tokens_per_solve']} tokens per solve, "
              f"{summary[tool]['empty_replies']} empty replies]")
    if len(summary) == 2:
        a, b = summary["gesta"], summary["git"]
        if a["solved"] and b["solved"]:
            print(f"\\ngesta uses {a['tokens_per_solve']/b['tokens_per_solve']:.2f}x the tokens of git per solve")
        if a["clean_tokens_per_solve"] and b["clean_tokens_per_solve"]:
            ratio = a["clean_tokens_per_solve"] / b["clean_tokens_per_solve"]
            print(f"on rows with no empty reply: {ratio:.2f}x")
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            json.dump({"model": args.model, "summary": summary, "rows": rows}, fh, indent=2)
        print("written to " + args.out)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
